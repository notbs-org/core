use super::{
    SavedOrder, Sequence, Store, after_timestamp, duplicate_key, issued::Paper, newest_first,
    older, order_filter, scoped, scoped_ids,
};
mod outbox;
use crate::domain::{
    Status,
    invoice::{Billing, Invoice, Issue},
    payment::{Item, Payment, RecordPayment},
};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Document, doc},
    error::Error,
    options::{CollectionOptions, IndexOptions, ReadConcern, ReturnDocument, WriteConcern},
};
use nabs_identity::Scope;
use nabs_values::{Currency, Decimal, Money};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedInvoice {
    tenant_id: String,
    organization_id: String,
    input: Issue,
    pub invoice: Invoice,
    // The immutable invoice doubles as the durable source of the issuance event.
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    pending: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payments: Vec<SavedPayment>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedPayment {
    pub entry: Payment,
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    pending: bool,
}

pub(crate) enum PaymentResult {
    Saved(Payment),
    Missing,
    Conflict,
}

pub(crate) enum ResultOfIssue {
    Created(Box<Invoice>),
    Replay(Box<Invoice>),
    Conflict,
    Invalid,
    Missing,
}

impl SavedInvoice {
    pub(super) fn owner(&self) -> Option<Scope> {
        scoped_ids(&self.tenant_id, &self.organization_id)
    }

    pub fn item(&self, today: Date) -> Item {
        let remaining = self
            .payments
            .last()
            .map_or(self.invoice.total, |p| p.entry.remaining);
        self.invoice.item(remaining, today)
    }

    fn replay_payment(self, scope: Scope, input: &RecordPayment) -> PaymentResult {
        self.payments
            .into_iter()
            .find(|p| p.entry.recorded_by == scope.actor && p.entry.payment == *input)
            .map_or(PaymentResult::Conflict, |p| PaymentResult::Saved(p.entry))
    }

    pub fn replay(self, scope: Scope, order: Uuid, input: &Issue) -> ResultOfIssue {
        if self.invoice.issued_by == scope.actor
            && self.invoice.order_id == order
            && self.input == *input
        {
            ResultOfIssue::Replay(Box::new(self.invoice))
        } else {
            ResultOfIssue::Conflict
        }
    }
}

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    db.collection::<SavedInvoice>("invoices")
        .create_index(newest_first("invoice.issued_at", "invoice.id"))
        .await?;
    db.collection::<SavedInvoice>("invoices")
        .create_indexes(["invoice.issued_at", "invoice.order_id"].map(|field| {
            let mut keys = doc! {"tenant_id": 1, "organization_id": 1};
            keys.insert(field, 1);
            IndexModel::builder().keys(keys).build()
        }))
        .await?;
    db.collection::<SavedInvoice>("invoices")
        .create_indexes(
            ["pending", "payments.pending"]
                .map(|field| IndexModel::builder().keys(doc! {(field):1}).build()),
        )
        .await?;
    // An invoice for services only has no delivery note, so only named notes are unique.
    let indexes = [
        ("invoice.id", false),
        ("invoice.invoice_number", false),
        ("invoice.delivery_notes.shipment_id", true),
    ]
    .map(|(field, partial)| {
        let mut keys = doc! {"tenant_id": 1, "organization_id": 1};
        keys.insert(field, 1);
        IndexModel::builder()
            .keys(keys)
            .options(
                IndexOptions::builder()
                    .unique(true)
                    .name(partial.then(|| "one_invoice_per_delivery_note".to_owned()))
                    .partial_filter_expression(partial.then(|| doc! {(field): {"$exists": true}}))
                    .build(),
            )
            .build()
    });
    let invoices = db.collection::<SavedInvoice>("invoices");
    // Databases from before services were invoiced have this index over every invoice, which
    // allows only one without a delivery note.
    let every = "tenant_id_1_organization_id_1_invoice.delivery_notes.shipment_id_1";
    if invoices
        .list_index_names()
        .await?
        .iter()
        .any(|name| name == every)
    {
        invoices.drop_index(every).await?;
    }
    invoices.create_indexes(indexes).await?;
    db.collection::<SavedInvoice>("invoices")
        .create_index(
            IndexModel::builder()
                .keys(
                    doc! {"tenant_id":1,"organization_id":1,"payments.entry.payment.command_id":1},
                )
                .options(
                    IndexOptions::builder()
                        .unique(true)
                        .partial_filter_expression(
                            doc! {"payments.entry.payment.command_id":{"$exists":true}},
                        )
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

fn filter(scope: Scope, id: Uuid) -> Document {
    let mut filter = scoped(scope);
    filter.insert("invoice.id", id.to_string());
    filter
}

/// Which invoices a list shows: all, only those with a balance, only overdue ones, or only
/// settled ones.
#[derive(Clone, Copy, Default)]
pub(crate) struct Balances {
    pub unpaid: bool,
    pub overdue: bool,
    pub paid: bool,
    /// Only the invoices of this customer.
    pub customer: Option<Uuid>,
}

fn balances(scope: Scope, today: Date, wanted: Balances) -> Document {
    let Balances {
        unpaid,
        overdue,
        paid,
        customer,
    } = wanted;
    let mut query = scoped(scope);
    if let Some(customer) = customer {
        query.insert("invoice.customer.id", customer.to_string());
    }
    if paid {
        // Only the last payment can leave nothing to pay.
        query.insert(
            "$or",
            vec![
                doc! {"invoice.total.amount":"0.00"},
                doc! {"payments.entry.remaining.amount":"0.00"},
            ],
        );
    }
    if unpaid || overdue {
        query.insert("invoice.total.amount", doc! {"$ne":"0.00"});
        query.insert("payments.entry.remaining.amount", doc! {"$ne":"0.00"});
    }
    if overdue {
        query.insert("invoice.due_date", doc! {"$lt":today.to_string()});
    }
    query
}

/// The invoice these delivery notes and services make, without a number; nothing is written.
fn bill(
    order: &SavedOrder,
    scope: Scope,
    (id, billable): (Uuid, &Issue),
    profile: Option<u32>,
    article_vat: &HashMap<String, Decimal>,
) -> Result<ResultOfIssue, Error> {
    let draft = order.current();
    let Some(order_number) = order.document_number() else {
        return Ok(ResultOfIssue::Conflict);
    };
    let any =
        |billed: &[String], ids: &[Uuid]| ids.iter().any(|id| billed.contains(&id.to_string()));
    if draft.status() != Status::Confirmed
        || draft.revision() != billable.expected_revision
        || any(&order.billed_shipments, &billable.shipment_ids)
        || any(&order.billed_services, &billable.service_line_ids)
    {
        return Ok(ResultOfIssue::Conflict);
    }
    let now = OffsetDateTime::now_utc();
    let billing = Billing {
        order_id: id,
        order_number,
        offer: draft.offer(),
        shipments: &order.shipments,
        billed: &order.billed_shipments,
        services_done: &order.services_done,
        billed_services: &order.billed_services,
        article_vat,
    };
    let issued_at = after_timestamp(now)?;
    Ok(billing
        .issue(billable, now.date(), scope.actor, issued_at, profile)
        .map_or(ResultOfIssue::Invalid, |invoice| {
            ResultOfIssue::Created(Box::new(invoice))
        }))
}

/// What issuing `input` now would invoice, by the same rules; nothing is written.
pub(crate) fn preview(
    order: &SavedOrder,
    scope: Scope,
    input: &Issue,
    article_vat: &HashMap<String, Decimal>,
) -> Result<ResultOfIssue, Error> {
    let billable = order.billable(input);
    bill(order, scope, (order.draft.id, &billable), None, article_vat)
}

impl Store {
    pub(super) fn invoices(&self) -> Collection<SavedInvoice> {
        self.db.collection_with_options(
            "invoices",
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(WriteConcern::majority())
                .build(),
        )
    }

    pub(crate) async fn invoice(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> Result<Option<SavedInvoice>, Error> {
        self.invoices().find_one(filter(scope, id)).await
    }

    pub(crate) async fn invoice_by_number(
        &self,
        scope: Scope,
        number: &str,
    ) -> Result<Option<Invoice>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.invoice_number", number);
        Ok(self
            .invoices()
            .find_one(query)
            .await?
            .map(|saved| saved.invoice))
    }

    /// A page of invoices, newest first.
    pub(crate) async fn items(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: usize,
        today: Date,
        wanted: Balances,
    ) -> Result<(Vec<Item>, Option<Uuid>), Error> {
        let mut query = balances(scope, today, wanted);
        if let Some(after) = after {
            let Some(last) = self.invoice(scope, after).await? else {
                return Ok((Vec::new(), None));
            };
            let position = older(
                ("invoice.issued_at", &last.invoice.issued_at),
                ("invoice.id", after),
            );
            query.insert("$and", vec![position]);
        }
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":-1,"invoice.id":-1})
            .limit((limit + 1) as i64)
            .await?;
        let mut items: Vec<Item> = Vec::new();
        while cursor.advance().await? {
            if items.len() == limit {
                let next = items.last().map(|item| item.invoice_id);
                return Ok((items, next));
            }
            items.push(cursor.deserialize_current()?.item(today));
        }
        Ok((items, None))
    }

    /// How many invoices a list with these filters holds, without reading them.
    pub(crate) async fn count_items(
        &self,
        scope: Scope,
        today: Date,
        wanted: Balances,
    ) -> Result<u64, Error> {
        self.invoices()
            .count_documents(balances(scope, today, wanted))
            .await
    }

    /// The invoices of one order, oldest first. An order has at most one invoice per delivery
    /// note, so the list stays short.
    pub(crate) async fn order_invoices(
        &self,
        scope: Scope,
        order: Uuid,
        today: Date,
    ) -> Result<Vec<Item>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.order_id", order.to_string());
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":1,"invoice.id":1})
            .limit(200)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?.item(today));
        }
        Ok(items)
    }

    /// The invoices of one order with their payments, oldest first, for the order file.
    pub(crate) async fn saved_order_invoices(
        &self,
        scope: Scope,
        order: Uuid,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.order_id", order.to_string());
        self.invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":1,"invoice.id":1})
            .limit(200)
            .await?
            .try_collect()
            .await
    }

    /// The invoices of these orders with their payments, for the order board.
    pub(crate) async fn invoices_of_orders(
        &self,
        scope: Scope,
        orders: &[Uuid],
    ) -> Result<Vec<SavedInvoice>, Error> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = scoped(scope);
        let ids: Vec<String> = orders.iter().map(Uuid::to_string).collect();
        query.insert("invoice.order_id", doc! {"$in": ids});
        self.invoices()
            .find(query)
            .limit(5000)
            .max_time(std::time::Duration::from_secs(4))
            .await?
            .try_collect()
            .await
    }

    pub(crate) async fn outstanding(
        &self,
        scope: Scope,
        today: Date,
        overdue: bool,
    ) -> Result<(Vec<Item>, u64), Error> {
        let wanted = Balances {
            unpaid: true,
            overdue,
            paid: false,
            customer: None,
        };
        let query = balances(scope, today, wanted);
        let invoices = self.invoices();
        let mut cursor = invoices
            .find(query.clone())
            .sort(doc! {"invoice.due_date":1,"invoice.id":1})
            .limit(50)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?.item(today));
        }
        let count = if items.len() == 50 {
            invoices.count_documents(query).await?
        } else {
            items.len() as u64
        };
        Ok((items, count))
    }

    pub(crate) async fn monthly_revenue(&self, scope: Scope, today: Date) -> Result<Money, Error> {
        #[derive(Deserialize)]
        struct Amount {
            invoice: Net,
        }
        #[derive(Deserialize)]
        struct Net {
            net: Money,
        }
        let first = today.replace_day(1).map_err(Error::custom)?;
        let mut query = scoped(scope);
        query.insert(
            "invoice.issued_at",
            doc! {"$gte":first.to_string(),"$lt":format!("{today}~")},
        );
        let mut cursor = self
            .invoices()
            .clone_with_type::<Amount>()
            .find(query)
            .projection(doc! {"invoice.net":1,"_id":0})
            .await?;
        // Sales currently issues in EUR only. Mixed currencies must never be added.
        let mut total = Money::zero(Currency::EUR).map_err(Error::custom)?;
        while cursor.advance().await? {
            total = total
                .checked_add(&cursor.deserialize_current()?.invoice.net)
                .map_err(Error::custom)?;
        }
        Ok(total)
    }

    pub(crate) async fn record_payment(
        &self,
        (scope, name): (Scope, Option<&str>),
        id: Uuid,
        input: RecordPayment,
    ) -> Result<PaymentResult, Error> {
        let Some(saved) = self.invoice(scope, id).await? else {
            return Ok(PaymentResult::Missing);
        };
        if saved
            .payments
            .iter()
            .any(|p| p.entry.payment.command_id == input.command_id)
        {
            return Ok(saved.replay_payment(scope, &input));
        }
        let now = OffsetDateTime::now_utc();
        let Some(remaining) = input.apply(saved.item(now.date()).remaining) else {
            return Ok(PaymentResult::Conflict);
        };
        let payment = SavedPayment {
            entry: Payment {
                payment: input,
                recorded_by: scope.actor,
                recorded_by_name: name.map(str::to_owned),
                recorded_at: after_timestamp(now)?,
                remaining,
            },
            message_id: Uuid::new_v4(),
            pending: true,
        };
        // Only append to the exact ledger prefix we priced. A concurrent append requires a
        // fresh balance check, while a repeated command returns its original receipt.
        let mut guard = filter(scope, id);
        guard.insert(
            format!("payments.{}", saved.payments.len()),
            doc! {"$exists":false},
        );
        let update = doc! {"$push":{"payments":mongodb::bson::to_document(&payment).map_err(Error::custom)?}};
        match self.invoices().update_one(guard, update).await {
            Ok(result) if result.modified_count == 1 => Ok(PaymentResult::Saved(payment.entry)),
            Err(error) if !duplicate_key(&error) => Err(error),
            _ => Ok(self
                .invoice(scope, id)
                .await?
                .map_or(PaymentResult::Conflict, |saved| {
                    saved.replay_payment(scope, &payment.entry.payment)
                })),
        }
    }

    pub(crate) async fn issue(
        &self,
        (scope, name): (Scope, Option<&str>),
        order: Uuid,
        input: &Issue,
        profile: Option<u32>,
        article_vat: &HashMap<String, Decimal>,
    ) -> Result<ResultOfIssue, Error> {
        let numbers = self.db.collection::<Sequence>("invoice_sequences");
        numbers
            .update_one(
                doc! {"_id": scoped(scope)},
                doc! {"$setOnInsert":{"last":0_i64}},
            )
            .upsert(true)
            .await?;
        let result = self
            .db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, input, &numbers, article_vat), |session, context| {
                let (store, input, numbers, article_vat) = *context;
                Box::pin(store.issue_once(
                    session,
                    (scope, name),
                    (order, input),
                    profile,
                    article_vat,
                    numbers,
                ))
            })
            .await;
        match result {
            Err(error) if duplicate_key(&error) => Ok(self
                .invoice(scope, input.command_id)
                .await?
                .map_or(ResultOfIssue::Conflict, |old| {
                    old.replay(scope, order, input)
                })),
            other => other,
        }
    }

    async fn issue_once(
        &self,
        session: &mut ClientSession,
        (scope, name): (Scope, Option<&str>),
        (id, input): (Uuid, &Issue),
        profile: Option<u32>,
        article_vat: &HashMap<String, Decimal>,
        numbers: &Collection<Sequence>,
    ) -> Result<ResultOfIssue, Error> {
        let invoices = self.invoices();
        if let Some(old) = invoices
            .find_one(filter(scope, input.command_id))
            .session(&mut *session)
            .await?
        {
            return Ok(old.replay(scope, id, input));
        }
        let key = order_filter(scope, id);
        let Some(order) = self
            .orders
            .find_one(key.clone())
            .session(&mut *session)
            .await?
        else {
            return Ok(ResultOfIssue::Missing);
        };
        let billable = order.billable(input);
        let mut invoice = match bill(&order, scope, (id, &billable), profile, article_vat)? {
            ResultOfIssue::Created(invoice) => *invoice,
            refused => return Ok(refused),
        };
        let notes: Vec<_> = billable.shipment_ids.iter().map(Uuid::to_string).collect();
        let services: Vec<_> = billable
            .service_line_ids
            .iter()
            .map(Uuid::to_string)
            .collect();
        // Concurrent issues and reductions contend on the same order. A transaction retry
        // re-reads both the billed set and the current order before allocating a number.
        self.orders
            .update_one(
                key,
                doc! {"$push":{
                    "billed_shipments":{"$each":notes},
                    "billed_services":{"$each":services},
                }},
            )
            .session(&mut *session)
            .await?;
        let number = numbers
            .find_one_and_update(
                doc! {"_id": scoped(scope), "last":{"$gte":0_i64,"$lt":i64::MAX}},
                doc! {"$inc":{"last":1_i64}},
            )
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(|| Error::custom("Invoice sequence unavailable"))?;
        invoice.invoice_number = format!("INV-{:08}", number.last);
        invoice.issued_by_name = name.map(str::to_owned);
        let saved = SavedInvoice {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            input: input.clone(),
            invoice,
            message_id: Uuid::new_v4(),
            pending: true,
            payments: Vec::new(),
        };
        invoices.insert_one(&saved).session(&mut *session).await?;
        self.issue_paper(session, scope, Paper::Invoice(&saved.invoice))
            .await?;
        self.issue_paper(session, scope, Paper::EInvoice(&saved.invoice))
            .await?;
        Ok(ResultOfIssue::Created(Box::new(saved.invoice)))
    }
}

impl Store {
    /// Invoices with a balance, by due date; `limit` + 1 to tell whether there are more.
    pub(crate) async fn open_invoices(
        &self,
        scope: Scope,
        today: Date,
        overdue: bool,
        due_until: Option<Date>,
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let wanted = Balances {
            unpaid: true,
            overdue,
            paid: false,
            customer: None,
        };
        let mut query = balances(scope, today, wanted);
        if let Some(until) = due_until {
            let mut due = query
                .get_document("invoice.due_date")
                .cloned()
                .unwrap_or_default();
            due.insert("$lte", until.to_string());
            query.insert("invoice.due_date", due);
        }
        self.saved_invoices(query, doc! {"invoice.due_date":1,"invoice.id":1}, limit + 1)
            .await
    }

    /// Invoices issued from `from` to `to` (UTC dates), oldest first; `limit` + 1 at most.
    pub(crate) async fn issued_between(
        &self,
        scope: Scope,
        (from, to): (Date, Date),
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        query.insert(
            "invoice.issued_at",
            doc! {"$gte":from.to_string(),"$lt":format!("{to}~")},
        );
        self.saved_invoices(
            query,
            doc! {"invoice.issued_at":1,"invoice.id":1},
            limit + 1,
        )
        .await
    }

    /// The invoices with these IDs, oldest first.
    pub(crate) async fn invoices_by_id(
        &self,
        scope: Scope,
        ids: &[Uuid],
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        query.insert("invoice.id", doc! {"$in": ids.clone()});
        self.saved_invoices(
            query,
            doc! {"invoice.issued_at":1,"invoice.id":1},
            ids.len(),
        )
        .await
    }

    async fn saved_invoices(
        &self,
        query: Document,
        sort: Document,
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(sort)
            .limit(i64::try_from(limit).map_err(Error::custom)?)
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            found.push(cursor.deserialize_current()?);
        }
        Ok(found)
    }
}
