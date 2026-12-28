//! Received supplier invoices, one document each with the original file, in Procurement's
//! database. The checksum and the supplier's invoice number are unique per company.
use super::{
    Check,
    einvoice::{DocumentKind, Invoice},
};
use crate::{
    Scope,
    db::{DB_TIMEOUT, ensure_collection, majority_collection},
    manual_drafts::optional_id,
    order_purchasing::{Unit, material_cost::Billed},
    wire::canonical_id,
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, Binary, DateTime, Document, doc, spec::BinarySubtype},
    error::{ErrorKind, WriteFailure},
    options::IndexOptions,
};
use nabs_values::{Currency, Decimal, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    io,
};
use uuid::Uuid;

const INVOICES: &str = "supplier_invoices";
const SCHEMA_VERSION: i32 = 1;
pub(crate) const MAX_PAGE: i64 = 50;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Failure {
    NotFound,
    Conflict,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    /// Checked without deviations; waits for approval.
    Matched,
    /// Checked with deviations; waits for a decision.
    Exception,
    /// Approved for payment; open until marked paid.
    Approved,
    /// Disputed with the supplier; not to be paid as is.
    Disputed,
    /// Approved and marked paid.
    Paid,
}

impl Status {
    pub(crate) fn waiting(self) -> bool {
        matches!(self, Self::Matched | Self::Exception)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Source {
    /// An attachment of a received mail in Documents.
    Mail {
        #[serde(with = "canonical_id")]
        mail_id: Uuid,
        attachment_index: u32,
    },
    /// A file a person uploaded.
    Upload,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct File {
    pub file_name: String,
    /// `application/xml`, or `application/pdf` for a ZUGFeRD/Factur-X PDF.
    pub media_type: String,
    pub size_bytes: i64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Step {
    pub at: DateTime,
    #[serde(with = "canonical_id")]
    pub actor_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Decision {
    #[serde(flatten)]
    pub step: Step,
    /// approved or disputed
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The deviations the approver accepted; empty for a matched invoice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_deviations: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Payment {
    #[serde(flatten)]
    pub step: Step,
    pub paid_on: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Record {
    #[serde(rename = "_id", with = "canonical_id")]
    pub id: Uuid,
    pub tenant_id: String,
    pub organization_id: String,
    pub schema_version: i32,
    pub revision: i32,
    pub status: Status,
    pub source: Source,
    pub file: File,
    pub duplicate_key: String,
    pub invoice: Invoice,
    pub check: Check,
    #[serde(default, with = "optional_id", skip_serializing_if = "Option::is_none")]
    pub purchase_order_id: Option<Uuid>,
    pub received: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment: Option<Payment>,
}

#[derive(Deserialize)]
struct Original {
    original: Binary,
}

pub(crate) enum Received {
    Created(Box<Record>),
    /// The same file was received before.
    Again(Box<Record>),
    /// Another file with the same supplier and invoice number was received before.
    Duplicate(Box<Record>),
}

pub(crate) struct Selection {
    pub status: Option<Status>,
    pub purchase_order_id: Option<Uuid>,
    /// The supplier of the purchase order the invoice matched.
    pub supplier_id: Option<Uuid>,
    pub before: Option<(DateTime, Uuid)>,
    pub limit: i64,
}

#[derive(Clone)]
pub(crate) struct Store(Collection<Record>);

fn scoped(scope: Scope) -> Document {
    doc! {
        "tenant_id": scope.tenant_id.to_string(),
        "organization_id": scope.organization_id.to_string(),
        "schema_version": SCHEMA_VERSION,
    }
}

fn without_original() -> Document {
    doc! {"original": 0}
}

fn duplicate(error: &mongodb::error::Error) -> bool {
    matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000)
}

impl Store {
    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        let failed = |_| io::Error::other("Cannot initialize Procurement supplier invoices");
        ensure_collection(db, INVOICES).await.map_err(failed)?;
        let collection: Collection<Record> =
            db.collection_with_options(INVOICES, majority_collection());
        let unique = |keys| {
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(true).build())
                .build()
        };
        let index = |keys| IndexModel::builder().keys(keys).build();
        collection
            .create_indexes([
                unique(doc! {"tenant_id": 1, "organization_id": 1, "file.sha256": 1}),
                unique(doc! {"tenant_id": 1, "organization_id": 1, "duplicate_key": 1}),
                index(doc! {"tenant_id": 1, "organization_id": 1, "received.at": -1, "_id": -1}),
                index(doc! {"tenant_id": 1, "organization_id": 1, "purchase_order_id": 1}),
                index(doc! {"tenant_id": 1, "organization_id": 1, "invoice.number": 1}),
            ])
            .max_time(DB_TIMEOUT)
            .await
            .map_err(failed)?;
        Ok(Self(collection))
    }

    async fn find_one(&self, filter: Document) -> Result<Option<Record>, Failure> {
        self.0
            .find_one(filter)
            .projection(without_original())
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    async fn existing(&self, scope: Scope, record: &Record) -> Result<Option<Received>, Failure> {
        let mut same_file = scoped(scope);
        same_file.insert("file.sha256", &record.file.sha256);
        if let Some(found) = self.find_one(same_file).await? {
            return Ok(Some(Received::Again(Box::new(found))));
        }
        let mut same_number = scoped(scope);
        same_number.insert("duplicate_key", &record.duplicate_key);
        Ok(self
            .find_one(same_number)
            .await?
            .map(|found| Received::Duplicate(Box::new(found))))
    }

    /// Stores a checked invoice with its original bytes, unless the same file or the same
    /// supplier's invoice number is already there.
    pub(crate) async fn receive(
        &self,
        scope: Scope,
        record: Record,
        original: Vec<u8>,
    ) -> Result<Received, Failure> {
        if let Some(found) = self.existing(scope, &record).await? {
            return Ok(found);
        }
        let mut document = bson::to_document(&record).map_err(|_| Failure::Unavailable)?;
        document.insert(
            "original",
            Binary {
                subtype: BinarySubtype::Generic,
                bytes: original,
            },
        );
        match self
            .0
            .clone_with_type::<Document>()
            .insert_one(document)
            .await
        {
            Ok(_) => Ok(Received::Created(Box::new(record))),
            // A concurrent receipt of the same file or number won.
            Err(error) if duplicate(&error) => self
                .existing(scope, &record)
                .await?
                .ok_or(Failure::Unavailable),
            Err(_) => Err(Failure::Unavailable),
        }
    }

    pub(crate) async fn get(&self, scope: Scope, id: Uuid) -> Result<Record, Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", id.to_string());
        self.find_one(filter).await?.ok_or(Failure::NotFound)
    }

    /// Up to two invoices with exactly this supplier invoice number: two suppliers can use the
    /// same number.
    pub(crate) async fn by_number(
        &self,
        scope: Scope,
        number: &str,
    ) -> Result<Vec<Record>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("invoice.number", doc! {"$eq": number});
        self.0
            .find(filter)
            .projection(without_original())
            .sort(doc! {"received.at": -1, "_id": -1})
            .limit(2)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)
    }

    pub(crate) async fn original(&self, scope: Scope, id: Uuid) -> Result<Vec<u8>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", id.to_string());
        self.0
            .clone_with_type::<Original>()
            .find_one(filter)
            .projection(doc! {"original": 1})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .map(|found| found.original.bytes)
            .ok_or(Failure::NotFound)
    }

    /// Newest first; one more than `limit` when there is a next page.
    pub(crate) async fn list(
        &self,
        scope: Scope,
        selection: &Selection,
    ) -> Result<Vec<Record>, Failure> {
        let mut filter = scoped(scope);
        if let Some(status) = selection.status {
            filter.insert(
                "status",
                bson::to_bson(&status).map_err(|_| Failure::Unavailable)?,
            );
        }
        if let Some(id) = selection.purchase_order_id {
            filter.insert("purchase_order_id", id.to_string());
        }
        if let Some(id) = selection.supplier_id {
            filter.insert("check.purchase_order.supplier.id", id.to_string());
        }
        if let Some((at, id)) = selection.before {
            filter.insert(
                "$or",
                vec![
                    doc! {"received.at": {"$lt": at}},
                    doc! {"received.at": at, "_id": {"$lt": id.to_string()}},
                ],
            );
        }
        self.0
            .find(filter)
            .projection(without_original())
            .sort(doc! {"received.at": -1, "_id": -1})
            .limit(selection.limit + 1)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)
    }

    /// What other invoices for this order claim per order line, leaving out disputed ones and
    /// credit notes.
    pub(crate) async fn invoiced_elsewhere(
        &self,
        scope: Scope,
        purchase_order_id: Uuid,
        except: Option<Uuid>,
    ) -> Result<HashMap<Uuid, Decimal>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("purchase_order_id", purchase_order_id.to_string());
        filter.insert("status", doc! {"$ne": "disputed"});
        if let Some(id) = except {
            filter.insert("_id", doc! {"$ne": id.to_string()});
        }
        let records: Vec<Record> = self
            .0
            .find(filter)
            .projection(without_original())
            .limit(500)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut claimed: HashMap<Uuid, Decimal> = HashMap::new();
        for record in records
            .iter()
            .filter(|record| record.invoice.kind == DocumentKind::Invoice)
        {
            for line in &record.check.lines {
                if let Some(id) = line.purchase_line_id {
                    let total = claimed.entry(id).or_insert(Decimal::ZERO);
                    *total = total
                        .checked_add(&line.quantity)
                        .map_err(|_| Failure::Unavailable)?;
                }
            }
        }
        Ok(claimed)
    }

    /// Invoices waiting for a decision, those of them with deviations, and approved invoices
    /// past their due date, without credit notes.
    pub(crate) async fn attention(
        &self,
        scope: Scope,
        today: &str,
    ) -> Result<(u64, u64, u64), Failure> {
        let count = |extra: Document| {
            let mut filter = scoped(scope);
            filter.extend(extra);
            self.0.count_documents(filter).max_time(DB_TIMEOUT)
        };
        let failed = |_| Failure::Unavailable;
        Ok((
            count(doc! {"status": {"$in": ["matched", "exception"]}})
                .await
                .map_err(failed)?,
            count(doc! {"status": "exception"}).await.map_err(failed)?,
            count(doc! {
                "status": "approved",
                "invoice.kind": "invoice",
                "invoice.due_date": {"$lt": today},
            })
            .await
            .map_err(failed)?,
        ))
    }

    /// Replaces the changing parts of an invoice if it is still at `revision`.
    pub(crate) async fn update(&self, scope: Scope, record: &Record) -> Result<(), Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", record.id.to_string());
        filter.insert("revision", record.revision - 1);
        let result = self
            .0
            .update_one(
                filter,
                doc! {"$set": {
                    "revision": record.revision,
                    "status": to_bson(&record.status)?,
                    "check": to_bson(&record.check)?,
                    "decision": to_bson(&record.decision)?,
                    "payment": to_bson(&record.payment)?,
                }},
            )
            .await
            .map_err(|_| Failure::Unavailable)?;
        if result.matched_count == 1 {
            Ok(())
        } else {
            Err(Failure::Conflict)
        }
    }
}

fn to_bson<T: Serialize>(value: &T) -> Result<bson::Bson, Failure> {
    bson::to_bson(value).map_err(|_| Failure::Unavailable)
}

impl Store {
    async fn records(
        &self,
        filter: Document,
        sort: Document,
        limit: i64,
    ) -> Result<Vec<Record>, Failure> {
        self.0
            .find(filter)
            .projection(without_original())
            .sort(sort)
            .limit(limit)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)
    }

    /// Approved, unpaid invoices by due date; at most `limit` + 1. `overdue` keeps those due
    /// before `today`, `due_until` those due on or before that date.
    pub(crate) async fn payable(
        &self,
        scope: Scope,
        today: &str,
        overdue: bool,
        due_until: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Record>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("status", "approved");
        let mut due = Document::new();
        if overdue {
            due.insert("$lt", today);
        }
        if let Some(until) = due_until {
            due.insert("$lte", until);
        }
        if !due.is_empty() {
            filter.insert("invoice.due_date", due);
        }
        self.records(filter, doc! {"invoice.due_date": 1, "_id": 1}, limit + 1)
            .await
    }

    /// Invoices dated from `from` to `to` in these states, oldest first; at most `limit` + 1.
    pub(crate) async fn dated_between(
        &self,
        scope: Scope,
        (from, to): (&str, &str),
        statuses: &[Status],
        limit: i64,
    ) -> Result<Vec<Record>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("invoice.issue_date", doc! {"$gte": from, "$lte": to});
        filter.insert("status", doc! {"$in": to_bson(&statuses)?});
        self.records(filter, doc! {"invoice.issue_date": 1, "_id": 1}, limit + 1)
            .await
    }

    /// How many invoices dated from `from` to `to` are in these states.
    pub(crate) async fn count_dated_between(
        &self,
        scope: Scope,
        (from, to): (&str, &str),
        statuses: &[Status],
    ) -> Result<u64, Failure> {
        let mut filter = scoped(scope);
        filter.insert("invoice.issue_date", doc! {"$gte": from, "$lte": to});
        filter.insert("status", doc! {"$in": to_bson(&statuses)?});
        self.0
            .count_documents(filter)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    /// Invoices in these states, `sort`ed, at most `limit` of them; and how many there are.
    pub(crate) async fn in_states(
        &self,
        scope: Scope,
        statuses: &[Status],
        sort: Document,
        limit: i64,
    ) -> Result<(Vec<Record>, u64), Failure> {
        let mut filter = scoped(scope);
        filter.insert("status", doc! {"$in": to_bson(&statuses)?});
        let total = self
            .0
            .count_documents(filter.clone())
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?;
        Ok((self.records(filter, sort, limit).await?, total))
    }

    /// The net price the suppliers billed per line of these purchase orders, without disputed
    /// invoices and credit notes: what was billed in all for the pieces billed in all.
    pub(crate) async fn billed(
        &self,
        scope: Scope,
        purchase_orders: impl Iterator<Item = Uuid>,
    ) -> Result<Billed, Failure> {
        let orders: BTreeSet<String> = purchase_orders.map(|id| id.to_string()).collect();
        if orders.is_empty() {
            return Ok(Billed::new());
        }
        let mut filter = scoped(scope);
        filter.insert(
            "purchase_order_id",
            doc! {"$in": orders.into_iter().collect::<Vec<_>>()},
        );
        filter.insert("status", doc! {"$ne": "disputed"});
        filter.insert("check.deviations.code", doc! {"$nin": ["unit", "currency"]});
        let records = self.records(filter, doc! {"_id": 1}, 500).await?;
        let mut sums: HashMap<Uuid, (Decimal, Decimal, Currency, Unit)> = HashMap::new();
        for record in records
            .iter()
            .filter(|record| record.invoice.kind == DocumentKind::Invoice)
        {
            let Ok(currency) = record.invoice.currency.parse::<Currency>() else {
                continue;
            };
            for line in &record.check.lines {
                let Some(id) = line.purchase_line_id else {
                    continue;
                };
                let Some(stated) = record.invoice.lines.iter().find(|l| l.id == line.line) else {
                    continue;
                };
                let unit = line.ordered.map_or_else(Unit::count, super::Counted::unit);
                let sum = sums
                    .entry(id)
                    .or_insert((Decimal::ZERO, Decimal::ZERO, currency, unit));
                let add = |a: &Decimal, b| a.checked_add(b).map_err(|_| Failure::Unavailable);
                (sum.0, sum.1) = (add(&sum.0, &stated.net)?, add(&sum.1, &line.quantity)?);
            }
        }
        Ok(sums
            .into_iter()
            .filter_map(|(id, (net, quantity, currency, unit))| {
                let per = Quantity::new(quantity, unit.as_str().parse().ok()?);
                Some((id, UnitPrice::new(net, currency, per).ok()?))
            })
            .collect())
    }

    /// The invoices with these IDs, in any order.
    pub(crate) async fn by_ids(&self, scope: Scope, ids: &[Uuid]) -> Result<Vec<Record>, Failure> {
        let mut filter = scoped(scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let limit = i64::try_from(ids.len()).map_err(|_| Failure::Unavailable)?;
        filter.insert("_id", doc! {"$in": ids});
        self.records(filter, doc! {"_id": 1}, limit).await
    }
}
