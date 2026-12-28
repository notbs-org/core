use super::{Reject, stock, stock_run, store};
use crate::values::{shown, unit_of, valid_unit};
use mongodb::{
    ClientSession, Database, IndexModel,
    bson::{self, Bson, DateTime, Document, doc},
    error::{Error, Result},
    options::{Hint, IndexOptions},
};
use nabs_identity::Scope;
use serde::Serialize;
use std::{collections::VecDeque, fmt::Write};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const MAX_CURSOR_BYTES: usize = 512;
const MAX_TEXT: usize = 120;

/// Bookings that keep their own record and only list their stock change here.
pub(crate) const GOODS_RECEIPT: &str = "goods-receipt";
pub(crate) const SHIPMENT: &str = "shipment";
pub(crate) const ASSEMBLY: &str = "assembly";
pub(crate) const CORRECTION: &str = "stock-correction";
const BOOKED: [&str; 4] = [GOODS_RECEIPT, SHIPMENT, ASSEMBLY, CORRECTION];

/// One stock change of a booking, written in the booking's own transaction.
pub(crate) struct Booked<'a> {
    pub kind: &'static str,
    /// The receipt, shipment, completion or correction.
    pub id: Uuid,
    /// Tells the rows of one booking apart.
    pub line: usize,
    pub stock: &'a Document,
    pub location: Option<Uuid>,
    pub delta: i32,
    pub actor: Uuid,
    pub at: DateTime,
    /// The document number a person knows it by.
    pub number: Option<&'a str>,
    pub reason: Option<&'a str>,
}

pub(crate) async fn book(
    session: &mut ClientSession,
    db: &Database,
    booked: Booked<'_>,
) -> Result<()> {
    let line = i32::try_from(booked.line).map_err(Error::custom)?;
    let mut row = doc! {
        "_id": {
            "stock": booked.stock, "kind": booked.kind,
            "bookingId": booked.id.to_string(), "line": line,
        },
        "schemaVersion": stock::SCHEMA, "createdAt": booked.at,
        "quantity": booked.delta, "actor": booked.actor.to_string(),
    };
    if let Some(location) = booked.location {
        row.insert("locationId", location.to_string());
    }
    if let Some(number) = booked.number {
        row.insert("businessReference", number);
    }
    if let Some(reason) = booked.reason {
        // One line of the length the journal shows; the booking keeps the full text.
        let line: String = reason
            .chars()
            .map(|sign| if sign.is_control() { ' ' } else { sign })
            .take(MAX_TEXT)
            .collect();
        row.insert("reason", line.trim_end());
    }
    store::ledger(db)
        .insert_one(row)
        .session(&mut *session)
        .await
        .map_err(crate::stock_admission::retry_first_write)?;
    Ok(())
}

// Historical physical postings store the warehouse in _id.stock. Placement
// and transfer store it directly on _id. Both streams are immutable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Location,
    Physical,
}

impl Stream {
    fn index_name(self) -> &'static str {
        match self {
            Self::Location => "stock_journal_location_v1",
            Self::Physical => "stock_journal_physical_v1",
        }
    }

    fn scope(self, key: &Document) -> Document {
        match self {
            Self::Location => store::scoped_warehouse(key),
            Self::Physical => key
                .iter()
                .map(|(field, value)| (format!("_id.stock.{field}"), value.clone()))
                .collect(),
        }
    }

    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Location => &[
                store::PLACEMENT,
                store::TRANSFER,
                store::REVERSAL,
                store::RECEIPT,
            ],
            Self::Physical => &[
                "preview-opening",
                "purchase-receipt",
                "production-posting",
                stock_run::MOVEMENT_KIND,
                "dispatch-posting",
                GOODS_RECEIPT,
                SHIPMENT,
                ASSEMBLY,
                CORRECTION,
            ],
        }
    }

    fn filter(self, key: &Document) -> Document {
        let mut filter = self.scope(key);
        filter.extend(supported());
        filter.insert("_id.kind", doc! {"$in": self.kinds()});
        filter
    }
}

fn supported() -> Document {
    doc! {"schemaVersion": stock::SCHEMA, "createdAt": {"$type": "date"}}
}

pub(super) fn indexes() -> [IndexModel; 2] {
    let sample_scope = doc! {"tenantId": "", "organizationId": "", "warehouseId": ""};
    [Stream::Location, Stream::Physical].map(|stream| {
        let mut keys: Document = stream
            .scope(&sample_scope)
            .keys()
            .map(|field| (field.clone(), Bson::Int32(1)))
            .collect();
        keys.extend(sort());
        IndexModel::builder()
            .keys(keys)
            .options(
                IndexOptions::builder()
                    .name(stream.index_name().to_owned())
                    .partial_filter_expression(supported())
                    .build(),
            )
            .build()
    })
}

fn sort() -> Document {
    doc! {"createdAt": -1, "_id": -1}
}

pub(super) fn decode_cursor(text: &str) -> Result<Document> {
    let invalid = || Error::custom(Reject::Invalid);
    if !(10..=2 * MAX_CURSOR_BYTES).contains(&text.len())
        || !text.len().is_multiple_of(2)
        || !text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid());
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    let key = bson::from_slice::<Document>(&bytes).map_err(|_| invalid())?;
    if key.get_str("kind").is_err() || bson::to_vec(&key).map_err(|_| invalid())? != bytes {
        return Err(invalid());
    }
    Ok(key)
}

pub(super) fn encode_cursor(key: &Document) -> Result<String> {
    let bytes = bson::to_vec(key).map_err(Error::custom)?;
    if bytes.len() > MAX_CURSOR_BYTES {
        return Err(Error::custom(
            "Stock journal cursor exceeds supported length",
        ));
    }
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut text, "{byte:02x}").map_err(Error::custom)?;
    }
    Ok(text)
}

struct Anchor {
    stream: Stream,
    id: Document,
    at: DateTime,
}

impl Anchor {
    async fn load(
        db: &Database,
        key: &Document,
        id: Document,
        session: &mut ClientSession,
    ) -> Result<Self> {
        let stream = if id.contains_key("stock") {
            Stream::Physical
        } else {
            Stream::Location
        };
        let mut filter = stream.filter(key);
        filter.insert("_id", doc! {"$eq": &id});
        let row = store::ledger(db)
            .find_one(filter)
            .projection(doc! {"createdAt": 1})
            .session(session)
            .await?
            .ok_or_else(|| Error::custom(Reject::Invalid))?;
        Ok(Self {
            stream,
            id,
            at: *row.get_datetime("createdAt").map_err(Error::custom)?,
        })
    }

    fn constrain(&self, stream: Stream, filter: &mut Document) {
        if self.stream == stream {
            filter.insert("createdAt", doc! {"$type": "date", "$lte": self.at});
            filter.insert(
                "$or",
                vec![
                    doc! {"createdAt": {"$lt": self.at}},
                    doc! {"createdAt": self.at, "_id": {"$lt": &self.id}},
                ],
            );
        } else if stream == Stream::Physical {
            filter.insert("createdAt", doc! {"$type": "date", "$lte": self.at});
        } else {
            filter.insert("createdAt", doc! {"$type": "date", "$lt": self.at});
        }
    }
}

struct Entry {
    key: Document,
    at: DateTime,
    row: Movement,
}

async fn entries(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    stream: Stream,
    anchor: Option<&Anchor>,
    limit: usize,
) -> Result<VecDeque<Entry>> {
    let mut filter = stream.filter(key);
    if let Some(anchor) = anchor {
        anchor.constrain(stream, &mut filter);
    }
    let mut cursor = store::ledger(db)
        .find(filter)
        .hint(Hint::Name(stream.index_name().into()))
        .sort(sort())
        .limit((limit + 1) as i64)
        .session(&mut *session)
        .await?;
    let mut entries = VecDeque::new();
    while let Some(row) = cursor.next(&mut *session).await {
        entries.push_back(Entry::read(row?, stream)?);
    }
    Ok(entries)
}

#[derive(Serialize)]
pub(super) struct Page {
    rows: Vec<Movement>,
    next_after: Option<String>,
}

pub(super) async fn list(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    after: Option<Document>,
    limit: usize,
) -> Result<Page> {
    let key = store::key(scope, warehouse);
    let mut session = db.client().start_session().snapshot(true).await?;
    let anchor = match after {
        Some(id) => Some(Anchor::load(db, &key, id, &mut session).await?),
        None => None,
    };
    let mut locations = entries(
        db,
        &mut session,
        &key,
        Stream::Location,
        anchor.as_ref(),
        limit,
    )
    .await?;
    let mut physical = entries(
        db,
        &mut session,
        &key,
        Stream::Physical,
        anchor.as_ref(),
        limit,
    )
    .await?;
    let mut rows = Vec::with_capacity(limit);
    let mut last_key = None;
    while rows.len() < limit {
        let entry = match (locations.front(), physical.front()) {
            (Some(location), Some(posting)) if location.at >= posting.at => locations.pop_front(),
            (_, Some(_)) => physical.pop_front(),
            (Some(_), None) => locations.pop_front(),
            (None, None) => break,
        };
        if let Some(entry) = entry {
            rows.push(entry.row);
            last_key = Some(entry.key);
        }
    }
    let next_after = last_key
        .filter(|_| !locations.is_empty() || !physical.is_empty())
        .as_ref()
        .map(encode_cursor)
        .transpose()?;
    Ok(Page { rows, next_after })
}

/// One change of an article's stock in a warehouse, as the stock age reads it.
pub(super) struct Flow {
    pub sku: String,
    pub at: DateTime,
    /// In steps of the article's unit.
    pub delta: i64,
}

/// A warehouse's stock changes of catalog articles, newest first, at most `max` movements.
/// Moving stock to another warehouse is no change: it neither came nor was it used. Bookings
/// with their own record are read from there.
/// `true` when that is the whole journal.
pub(super) async fn flows(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    max: usize,
) -> Result<(Vec<Flow>, bool)> {
    const PAGE: usize = 500;
    let mut flows = Vec::new();
    let mut seen = 0;
    let mut after = None;
    loop {
        let page = list(db, scope, warehouse, after, PAGE.min(max - seen)).await?;
        seen += page.rows.len();
        for row in page.rows {
            let kind = row.kind.as_str();
            if Stream::Location.kinds().contains(&kind) || BOOKED.contains(&kind) {
                continue;
            }
            let Item::Catalog { sku, .. } = row.item else {
                continue;
            };
            if row.delta != 0 {
                let at = DateTime::parse_rfc3339_str(&row.recorded_at).map_err(Error::custom)?;
                flows.push(Flow {
                    sku,
                    at,
                    delta: row.delta,
                });
            }
        }
        match page.next_after {
            None => return Ok((flows, true)),
            Some(_) if seen >= max => return Ok((flows, false)),
            Some(next) => after = Some(decode_cursor(&next)?),
        }
    }
}

#[derive(Serialize)]
struct Movement {
    kind: String,
    recorded_at: String,
    actor: String,
    item: Item,
    unit: String,
    quantity: String,
    warehouse_delta: String,
    /// The warehouse delta in steps, for sums.
    #[serde(skip)]
    delta: i64,
    source: Option<Endpoint>,
    destination: Option<Endpoint>,
    references: References,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Item {
    Catalog {
        sku: String,
        revision: Option<String>,
    },
    Article {
        article_id: Uuid,
    },
}

#[derive(Serialize)]
struct Endpoint {
    location_id: Option<Uuid>,
    // Only recorded when stock crosses a warehouse boundary.
    #[serde(skip_serializing_if = "Option::is_none")]
    warehouse_id: Option<Uuid>,
}

#[derive(Default, Serialize)]
struct References {
    #[serde(skip_serializing_if = "Option::is_none")]
    movement_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    posting_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatch_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reverses: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    business_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl Entry {
    fn read(document: Document, stream: Stream) -> Result<Self> {
        let key = document.get_document("_id").map_err(Error::custom)?;
        let at = *document.get_datetime("createdAt").map_err(Error::custom)?;
        let kind = string(key, "kind")?;
        let row = match stream {
            Stream::Location => Movement::location(&document, key, kind, at)?,
            Stream::Physical => Movement::physical(&document, key, kind, at)?,
        };
        Ok(Self {
            key: key.clone(),
            at,
            row,
        })
    }
}

impl Movement {
    fn location(document: &Document, key: &Document, kind: String, at: DateTime) -> Result<Self> {
        let intent = document.get_document("intent").map_err(Error::custom)?;
        let source_key = intent.get_document("source").map_err(Error::custom)?;
        let destination_key = intent.get_document("destination").map_err(Error::custom)?;
        let source = Endpoint::from_key(source_key)?;
        let destination = Endpoint::from_key(destination_key)?;
        let crossing = source.warehouse_id != destination.warehouse_id;
        let item_key = if source.location_id.is_some() {
            source_key.get_document("item").map_err(Error::custom)?
        } else {
            source_key
        };
        let unit = unit_of(item_key)?;
        let quantity = intent.get_i32("quantity").map_err(Error::custom)?;
        if quantity <= 0 {
            return Err(Error::custom("Invalid recorded movement quantity"));
        }
        let warehouse_delta = match (crossing, kind.as_str()) {
            (false, _) => 0,
            (true, store::RECEIPT) => quantity,
            (true, _) => -quantity,
        };
        let (source, destination) = if crossing {
            (source, destination)
        } else {
            (source.local(), destination.local())
        };
        Ok(Self {
            kind,
            recorded_at: timestamp(at)?,
            actor: string(intent, "actor")?,
            item: Item::read(item_key)?,
            unit: unit.to_owned(),
            quantity: shown(quantity, unit),
            warehouse_delta: shown(warehouse_delta, unit),
            delta: i64::from(warehouse_delta),
            source: Some(source),
            destination: Some(destination),
            references: References {
                movement_id: uuid(key, "movementId")?,
                reverses: uuid(intent, "reverses")?,
                business_reference: optional_string(intent, "businessReference")?,
                reason: optional_string(intent, "reason")?,
                ..References::default()
            },
        })
    }

    fn physical(document: &Document, key: &Document, kind: String, at: DateTime) -> Result<Self> {
        let quantity = document.get_i32("quantity").map_err(Error::custom)?;
        let stock = key.get_document("stock").map_err(Error::custom)?;
        let unit = unit_of(stock)?;
        let location_id = uuid(document, "locationId")?;
        if kind == stock_run::MOVEMENT_KIND {
            let invalid = || Error::custom("Invalid standalone production movement");
            let location_id = location_id.ok_or_else(invalid)?;
            let movement_id = uuid(key, "movementId")?.ok_or_else(invalid)?;
            let posting_id = uuid(document, "postingId")?.ok_or_else(invalid)?;
            if quantity == 0 || uuid(document, "runId")?.is_none() {
                return Err(invalid());
            }
            let bin = || Endpoint {
                location_id: Some(location_id),
                warehouse_id: None,
            };
            return Ok(Self {
                kind: "production-posting".into(),
                recorded_at: timestamp(at)?,
                actor: string(document, "actor")?,
                item: Item::read(stock)?,
                unit: unit.to_owned(),
                quantity: shown(quantity, unit),
                warehouse_delta: shown(quantity, unit),
                delta: i64::from(quantity),
                source: (quantity < 0).then(bin),
                destination: (quantity > 0).then(bin),
                references: References {
                    movement_id: Some(movement_id),
                    posting_id: Some(posting_id),
                    ..References::default()
                },
            });
        }
        if BOOKED.contains(&kind.as_str()) {
            let side = || Endpoint {
                location_id,
                warehouse_id: None,
            };
            return Ok(Self {
                kind,
                recorded_at: timestamp(at)?,
                actor: string(document, "actor")?,
                item: Item::read(stock)?,
                unit: unit.to_owned(),
                quantity: shown(quantity, unit),
                warehouse_delta: shown(quantity, unit),
                delta: i64::from(quantity),
                source: (quantity < 0).then(side),
                destination: (quantity > 0).then(side),
                references: References {
                    business_reference: optional_string(document, "businessReference")?,
                    reason: optional_string(document, "reason")?,
                    ..References::default()
                },
            });
        }
        let source_location_id = uuid(document, "sourceLocationId")?;
        let receipt_id = uuid(key, "receiptId")?;
        let posting_id = uuid(document, "postingId")?;
        let purchase_order_id = uuid(document, "purchaseOrderId")?;
        let purchase_line_id = uuid(document, "purchaseLineId")?;
        if location_id.is_some()
            && (kind != "purchase-receipt"
                || quantity <= 0
                || purchase_order_id.is_none()
                || purchase_line_id.is_none())
        {
            return Err(Error::custom("Invalid located purchase receipt movement"));
        }
        let plan = if key.contains_key("planId") {
            key
        } else {
            document
        };
        let plan_id = uuid(plan, "planId")?;
        if source_location_id.is_some()
            && (kind != "production-posting"
                || quantity >= 0
                || location_id.is_some()
                || receipt_id.is_none()
                || posting_id.is_none()
                || plan_id.is_none())
        {
            return Err(Error::custom("Invalid located production consumption"));
        }
        Ok(Self {
            kind,
            recorded_at: timestamp(at)?,
            actor: string(document, "actor")?,
            item: Item::read(stock)?,
            unit: unit.to_owned(),
            quantity: shown(quantity, unit),
            warehouse_delta: shown(quantity, unit),
            delta: i64::from(quantity),
            source: (quantity < 0).then_some(Endpoint {
                location_id: source_location_id,
                warehouse_id: None,
            }),
            destination: (quantity > 0).then_some(Endpoint {
                location_id,
                warehouse_id: None,
            }),
            references: References {
                receipt_id,
                plan_id,
                posting_id,
                dispatch_id: uuid(key, "dispatchId")?,
                ..References::default()
            },
        })
    }
}

impl Endpoint {
    fn from_key(key: &Document) -> Result<Self> {
        Ok(Self {
            location_id: uuid(key, "locationId")?,
            warehouse_id: uuid(key, "warehouseId")?,
        })
    }

    fn local(self) -> Self {
        Self {
            warehouse_id: None,
            ..self
        }
    }
}

impl Item {
    pub(super) fn read(key: &Document) -> Result<Self> {
        if !valid_unit(unit_of(key)?) {
            return Err(Error::custom("Unsupported recorded movement unit"));
        }
        if let Some(article_id) = uuid(key, "articleId")? {
            return Ok(Self::Article { article_id });
        }
        let revision = match key.get("productRevision") {
            Some(Bson::Null) => None,
            Some(Bson::String(revision)) => Some(revision.clone()),
            _ => return Err(Error::custom("Invalid recorded product revision")),
        };
        Ok(Self::Catalog {
            sku: string(key, "catalogSku")?,
            revision,
        })
    }
}

pub(super) fn timestamp(at: DateTime) -> Result<String> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(at.timestamp_millis()) * 1_000_000)
        .map_err(Error::custom)?
        .format(&Rfc3339)
        .map_err(Error::custom)
}

pub(super) fn string(row: &Document, field: &str) -> Result<String> {
    row.get_str(field).map(str::to_owned).map_err(Error::custom)
}

pub(super) fn optional_string(row: &Document, field: &str) -> Result<Option<String>> {
    row.contains_key(field)
        .then(|| string(row, field))
        .transpose()
}

fn uuid(row: &Document, field: &str) -> Result<Option<Uuid>> {
    row.contains_key(field)
        .then(|| Uuid::parse_str(row.get_str(field).map_err(Error::custom)?).map_err(Error::custom))
        .transpose()
}

#[test]
fn located_production_reports_the_receipt_and_source_bin_in_the_existing_journal_shape() {
    let receipt = Uuid::new_v4();
    let posting = Uuid::new_v4();
    let location = Uuid::new_v4();
    let plan = Uuid::new_v4();
    let key = doc! {
        "kind": "production-posting", "receiptId": receipt.to_string(),
        "stock": {"unit": "EA", "catalogSku": "NM-SENSOR", "productRevision": Bson::Null},
    };
    let debit = doc! {
        "sourceLocationId": location.to_string(), "postingId": posting.to_string(),
        "planId": plan.to_string(), "quantity": -6, "actor": Uuid::new_v4().to_string(),
    };
    let movement =
        Movement::physical(&debit, &key, "production-posting".into(), DateTime::now()).unwrap();
    let row = serde_json::to_value(movement).unwrap();
    assert_eq!(row["source"], serde_json::json!({"location_id": location}));
    assert!(row["destination"].is_null());
    assert_eq!(row["warehouse_delta"], "-6");
    assert_eq!(
        row["references"],
        serde_json::json!({"receipt_id": receipt, "posting_id": posting, "plan_id": plan})
    );
}

#[test]
fn a_booking_names_its_document_and_shelf() {
    let location = Uuid::new_v4();
    let key = doc! {
        "kind": SHIPMENT, "bookingId": Uuid::new_v4().to_string(), "line": 0,
        "stock": {"unit": "EA", "catalogSku": "NM-SENSOR", "productRevision": "A"},
    };
    let row = doc! {
        "quantity": -2, "actor": Uuid::new_v4().to_string(),
        "locationId": location.to_string(), "businessReference": "DN-00000001",
    };
    let movement = Movement::physical(&row, &key, SHIPMENT.into(), DateTime::now()).unwrap();
    let row = serde_json::to_value(movement).unwrap();
    assert_eq!(row["source"], serde_json::json!({"location_id": location}));
    assert!(row["destination"].is_null());
    assert_eq!(row["warehouse_delta"], "-2");
    assert_eq!(
        row["references"],
        serde_json::json!({"business_reference": "DN-00000001"})
    );
}
