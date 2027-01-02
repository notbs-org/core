//! One record per serial number of an article: started when a unit is built here, else when it
//! ships. Its key keeps a number from being used twice.
use super::components::Component;
use super::{ArticleVersion, Command, Pick, Rejected, SERIAL_NUMBERS, ShippedQuantity, reject};
use super::{tools, warranty};
use crate::query::{Inventory, authorize};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use mongodb::{
    Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::IndexOptions,
};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table, canonical};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

const READ: &str = "inventory.instance.read";

pub(super) async fn indexes(db: &Database) -> Result<()> {
    let by = |field: &str| {
        IndexModel::builder()
            .keys(doc! {
                "_id.tenantId": 1, "_id.organizationId": 1, field: 1, "shippedAt": -1,
            })
            .build()
    };
    db.collection::<Instance>(SERIAL_NUMBERS)
        .create_indexes([
            by("_id.serialNumber"),
            by("customerId"),
            by("articleVersion.versionId"),
            by("components.article_id"),
            by("components.version_id"),
            by("components.components.article_id"),
            by("assemblyOrderId"),
            IndexModel::builder()
                .keys(doc! {"instanceId": 1})
                .options(IndexOptions::builder().unique(true).sparse(true).build())
                .build(),
        ])
        .await?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Key {
    tenant_id: String,
    organization_id: String,
    pub(super) sku: String,
    pub(super) serial_number: String,
}

impl Key {
    pub(super) fn new(scope: Scope, sku: &str, serial: &str) -> Self {
        Self {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            sku: sku.to_owned(),
            serial_number: serial.to_owned(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Instance {
    #[serde(rename = "_id")]
    pub(super) key: Key,
    pub(super) instance_id: String,
    /// Absent while the unit is in house.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) shipment_id: Option<String>,
    /// The order it ships with, before that the one it was built for; a bought tool has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sales_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) line_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) shipped_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) shipped_by: Option<String>,
    // Old orders and unversioned stock may lack evidence. Never substitute
    // today's catalogue version or a guessed customer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) customer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) article_version: Option<ArticleVersion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) components: Vec<Component>,
    /// Set when it was built here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) assembly_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) started_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) built_at: Option<DateTime>,
    /// The unit it sits in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) installed_in: Option<String>,
    /// What service added since the delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) service: Option<warranty::Service>,
    /// Set while the company uses it as a tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool: Option<tools::Tool>,
    /// Computed by a search, never stored.
    #[serde(default, skip_serializing)]
    pub(super) warranty_end: Option<String>,
}

impl Instance {
    /// SKU and serial number.
    pub(super) fn names(&self) -> (&str, &str) {
        (&self.key.sku, &self.key.serial_number)
    }
}

pub(super) struct Delivery<'a> {
    pub command: &'a Command,
    pub customer: Option<Uuid>,
    pub shipped_at: DateTime,
    pub sku: &'a str,
}

impl Delivery<'_> {
    pub(super) fn records(&self, line: &ShippedQuantity, picks: &[Pick]) -> Result<Vec<Instance>> {
        let invalid = || {
            reject(Rejected::SerialNumbers(
                "Assign each serial number to its actual picked version and check the counts",
            ))
        };
        if line.serial_numbers.is_empty() && line.version_ids.is_empty() {
            return Ok(vec![]);
        }
        let explicit = !line.version_ids.is_empty();
        if (explicit && line.version_ids.len() != line.serial_numbers.len())
            || (!explicit && picks.len() > 1)
        {
            return Err(invalid());
        }
        let mut remaining = picks.to_vec();
        let mut rows = Vec::new();
        for (index, serial) in line.serial_numbers.iter().enumerate() {
            let version = if picks.is_empty() && !explicit {
                None
            } else {
                let pick = remaining
                    .iter_mut()
                    .find(|p| {
                        p.quantity > 0
                            && (!explicit
                                || p.article_version.version_id.to_string()
                                    == line.version_ids[index])
                    })
                    .ok_or_else(invalid)?;
                pick.quantity -= 1;
                Some(pick.article_version.clone())
            };
            let scope = self.command.scope;
            let instance = Instance {
                key: Key::new(scope, self.sku, serial),
                instance_id: Uuid::new_v4().to_string(),
                shipment_id: Some(self.command.shipment_id.to_string()),
                sales_order_id: Some(self.command.order_id.to_string()),
                line_id: Some(line.line_id.to_string()),
                shipped_at: Some(self.shipped_at),
                shipped_by: Some(scope.actor.to_string()),
                customer_id: self.customer.map(|id| id.to_string()),
                article_version: version,
                components: line.components.get(index).cloned().unwrap_or_default(),
                assembly_order_id: None,
                started_at: None,
                built_at: None,
                installed_in: None,
                service: None,
                tool: None,
                warranty_end: None,
            };
            rows.push(instance);
        }
        if remaining.iter().any(|pick| pick.quantity != 0) {
            return Err(invalid());
        }
        Ok(rows)
    }
}

/// The units a tool call names by serial number or ID.
pub(super) async fn named(
    db: &Database,
    scope: Scope,
    args: &Map<String, Value>,
) -> Result<Vec<Instance>> {
    const MOST: i64 = 5;
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(), "_id.organizationId": scope.organization.to_string(),
        "instanceId": {"$exists": true},
    };
    let mut named = false;
    for (param, field) in [
        ("serial_number", "_id.serialNumber"),
        ("instance_id", "instanceId"),
    ] {
        if let Some(value) = args.get(param).and_then(Value::as_str) {
            filter.insert(field, value);
            named = true;
        }
    }
    if !named {
        return Ok(Vec::new());
    }
    if let Some(number) = args.get("serial_number").and_then(Value::as_str) {
        let (rows, _) = by_number(db, scope, args, number).await?;
        let ids: Vec<&str> = rows
            .iter()
            .filter_map(|row| row["instance_id"].as_str())
            .collect();
        filter.remove("_id.serialNumber");
        filter.insert("instanceId", doc! {"$in": ids});
    }
    let mut cursor = db
        .collection::<Instance>(super::SERIAL_NUMBERS)
        .find(filter)
        .limit(MOST)
        .await?;
    let mut units = Vec::new();
    while cursor.advance().await? {
        units.push(cursor.deserialize_current()?);
    }
    Ok(units)
}

/// The units with exactly this serial number, else those with such a part in them.
async fn by_number(
    db: &Database,
    scope: Scope,
    args: &Map<String, Value>,
    number: &str,
) -> Result<(Vec<Map<String, Value>>, u64)> {
    let own = find(db, scope, args).await?;
    if own.1 > 0 {
        return Ok(own);
    }
    let mut args = args.clone();
    args.remove("serial_number");
    args.insert("query".into(), number.into());
    find(db, scope, &args).await
}

pub(crate) const TOOL: &str = "delivered_instances";

pub(crate) fn spec() -> Spec {
    Spec {
        name: TOOL.into(),
        description: "Products and their file (Produktakte): to whom a unit went, when and with which delivery note. By serial, customer, version, installed part or state (Inbetriebnahme, Gewährleistung; in_house: hier gebaut, nicht ausgeliefert), with acceptance, warranty, software. installed_in: the machine it sits in. For parts use current=true after service, otherwise as delivered. Blank means missing evidence.".into(),
        permission: "inventory.instance.read".into(),
        kind: "instance".into(),
        parameters: vec![
            Param::new("serial_number", ParamType::Text, "Serial number of the product or of a part in it").maximum(64),
            Param::new("instance_id", ParamType::Id, "Unit from an installed part"),
            Param::new("customer_id", ParamType::Id, "Customer"),
            Param::new("version_id", ParamType::Id, "Shipped version"),
            Param::new("contains_article_id", ParamType::Id, "Installed article, also inside a numbered part"),
            Param::new("contains_version_id", ParamType::Id, "Installed version"),
            Param::new("current", ParamType::Boolean, "Match parts after service changes"),
            Param::new("state", ParamType::Choice, "Being commissioned, the warranty runs or is over, built here and not delivered, or a tool of the company (Werkzeug, Prüfmittel) with who has it")
                .choices(&["commissioning", "in_warranty", "warranty_over", "in_house", "tool"]),
            Param::new("limit", ParamType::Integer, "Newest deliveries first").maximum(50),
        ],
        columns: [
            ("serial_number", "Serial number"), ("sku", "SKU"), ("version", "Version"),
            ("customer_id", "Customer ID"), ("shipped_at", "Shipped at"),
            ("state", "Service state"), ("holder", "Tool is with"), ("installed_in", "Installed in"), ("accepted_on", "Accepted on"), ("warranty_until", "Warranty until"), ("open_cases", "Open service cases"),
            ("details", "Details"), ("found_by", "Found by"),
            ("article_id", "Article ID"), ("version_id", "Version ID"),
            ("instance_id", "Instance ID"), ("delivery_note", "Delivery note"),
            ("sales_order_id", "Sales order ID"),
        ].into_iter().map(|(key, label)| {
            // A name takes the place of this ID where the reader has one.
            let kind = match key {
                "customer_id" => ColumnType::Id,
                "accepted_on" | "warranty_until" => ColumnType::Date,
                _ => ColumnType::Text,
            };
            Column::new(key, label, kind)
        }).collect(),
    }
}

pub(crate) async fn search(
    db: &Database,
    scope: Scope,
    spec: &Spec,
    args: Map<String, Value>,
) -> Result<Table> {
    let (mut rows, total) = match args.get("serial_number").and_then(Value::as_str) {
        Some(number) => by_number(db, scope, &args, number).await?,
        None => find(db, scope, &args).await?,
    };
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("instance_id")?.as_str().map(str::to_owned))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let open = super::cases::open_per_unit(db, scope, &ids).await?;
    let details = super::changes::details(db, scope, &ids).await?;
    let notes = delivery_notes(db, scope, &rows).await?;
    for row in &mut rows {
        // People know a delivery by its number, not by its ID.
        if let Some(note) = row
            .remove("shipment_id")
            .and_then(|id| notes.get(id.as_str()?))
        {
            row.insert("delivery_note".into(), note.as_str().into());
        }
        let id = row.get("instance_id").and_then(Value::as_str);
        let cases = id.and_then(|id| open.get(id)).copied().unwrap_or_default();
        let kept = id.and_then(|id| details.get(id)).cloned();
        if let Some(kept) = kept {
            row.insert("details".into(), kept.into());
        }
        row.insert("open_cases".into(), cases.to_string().into());
    }
    Ok(Table::new(spec, args, rows, total))
}

/// The delivery note number of each shipment the rows name.
async fn delivery_notes(
    db: &Database,
    scope: Scope,
    rows: &[Map<String, Value>],
) -> Result<HashMap<String, String>> {
    let keys: Vec<Document> = rows
        .iter()
        .filter_map(|row| row.get("shipment_id")?.as_str())
        .map(|id| {
            doc! {"tenantId": scope.tenant.to_string(), "organizationId": scope.organization.to_string(), "shipmentId": id}
        })
        .collect();
    let mut cursor = db
        .collection::<Document>(super::SHIPMENTS)
        .find(doc! {"_id": {"$in": keys}})
        .projection(doc! {"deliveryNoteNumber": 1})
        .await?;
    let mut notes = HashMap::new();
    while cursor.advance().await? {
        let found: Document = cursor.deserialize_current()?;
        if let (Ok(key), Ok(number)) = (
            found.get_document("_id"),
            found.get_str("deliveryNoteNumber"),
        ) && let Ok(id) = key.get_str("shipmentId")
        {
            notes.insert(id.to_owned(), number.to_owned());
        }
    }
    Ok(notes)
}

/// The text itself inside a regular expression.
fn literal(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            (!c.is_alphanumeric())
                .then_some('\\')
                .into_iter()
                .chain([c])
        })
        .collect()
}

/// Delivered units matching the tool arguments, newest first, with the total match count.
/// Rows omit customer and version where the delivery recorded no evidence.
async fn find(
    db: &Database,
    scope: Scope,
    args: &Map<String, Value>,
) -> Result<(Vec<Map<String, Value>>, u64)> {
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(), "_id.organizationId": scope.organization.to_string(),
        "instanceId": {"$exists": true},
    };
    for (param, field) in [
        ("serial_number", "_id.serialNumber"),
        ("sku", "_id.sku"),
        ("instance_id", "instanceId"),
        ("customer_id", "customerId"),
        ("version_id", "articleVersion.versionId"),
    ] {
        if let Some(value) = args.get(param).and_then(Value::as_str) {
            filter.insert(field, value);
        }
    }
    let mut installed = Document::new();
    for (param, field) in [
        ("contains_article_id", "article_id"),
        ("contains_version_id", "version_id"),
    ] {
        if let Some(value) = args.get(param).and_then(Value::as_str) {
            installed.insert(field, value);
        }
    }
    let mut pipeline = Vec::new();
    if !installed.is_empty() && args.get("current").and_then(Value::as_bool) == Some(true) {
        pipeline.push(doc! {"$match": filter});
        pipeline.push(super::changes::latest_parts(scope));
        pipeline.push(doc! {"$set": {"components": {
            "$ifNull": [{"$first": "$latest.resulting"}, "$components"]
        }}});
        filter = Document::new();
    }
    let text = args.get("query").and_then(Value::as_str);
    let mut holding = HashMap::new();
    if let Some(text) = text {
        let starts = doc! {"$regex": format!("^{}", literal(text)), "$options": "i"};
        holding = super::changes::holding(db, scope, text, &starts).await?;
        filter.insert(
            "$or",
            vec![
                doc! {"_id.serialNumber": starts.clone()},
                doc! {"_id.sku": starts.clone()},
                doc! {"components.serial_number": starts.clone()},
                doc! {"components.components.serial_number": starts},
                doc! {"instanceId": {"$in": holding.keys().collect::<Vec<_>>()}},
            ],
        );
    }
    if !installed.is_empty() {
        // Directly or inside a numbered part one level down.
        filter.insert(
            "$or",
            vec![
                doc! {"components": {"$elemMatch": installed.clone()}},
                doc! {"components.components": {"$elemMatch": installed}},
            ],
        );
    }
    // The list shows what customers have; whoever names a unit or a part also finds it in house.
    let named = [
        "serial_number",
        "sku",
        "instance_id",
        "query",
        "state",
        "contains_article_id",
        "contains_version_id",
    ];
    if !named.iter().any(|param| args.contains_key(*param)) {
        filter.insert("shippedAt", doc! {"$exists": true});
    }
    let commissioning = super::cases::commissioning(db, scope).await?;
    let today = warranty::today();
    pipeline.push(doc! {"$match": filter});
    pipeline.push(warranty::end(warranty::months(db, scope).await?));
    match args.get("state").and_then(Value::as_str) {
        Some("commissioning") => {
            pipeline.push(doc! {"$match": {"instanceId": {"$in": &commissioning}}});
        }
        Some("in_house") => {
            pipeline.push(doc! {"$match": {
                "shippedAt": {"$exists": false}, "installedIn": {"$exists": false},
                "tool": {"$exists": false},
            }});
        }
        Some("tool") => pipeline.push(doc! {"$match": {"tool": {"$exists": true}}}),
        Some(state) => {
            let day = if state == "in_warranty" {
                doc! {"$gte": &today}
            } else {
                doc! {"$lt": &today, "$ne": null}
            };
            pipeline.push(
                doc! {"$match": {"instanceId": {"$nin": &commissioning}, "warrantyEnd": day}},
            );
        }
        None => {}
    }
    let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(25);
    let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(0);
    // Count and page the same matches; never limit the candidate units before
    // checking the last change, which can add or remove the searched part.
    pipeline.push(doc! {"$unset": "latest"});
    if text.is_none() {
        pipeline.push(doc! {"$unset": "components"});
    }
    pipeline.extend([
        doc! {"$facet": {
            "units": [{"$sort": {"shippedAt": -1, "tool.since": -1, "startedAt": -1, "_id": 1}}, {"$skip": offset}, {"$limit": limit}],
            "counts": [{"$count": "total"}],
        }},
        doc! {"$project": {"units": 1, "total": {"$ifNull": [{"$first": "$counts.total"}, 0]}}},
    ]);
    #[derive(Deserialize)]
    struct Matches {
        units: Vec<Instance>,
        total: u64,
    }
    let mut cursor = db
        .collection::<Instance>(SERIAL_NUMBERS)
        .aggregate(pipeline)
        .max_time(std::time::Duration::from_secs(5))
        .await?;
    if !cursor.advance().await? {
        return Err(Error::custom("Missing instance search result"));
    }
    let Matches { units, total } = bson::from_document(cursor.deserialize_current()?)?;
    let mut rows = Vec::new();
    let mut parents = Vec::new();
    for instance in units {
        let found_by = text
            .filter(|text| {
                let (sku, number) = instance.names();
                let text = text.to_lowercase();
                ![sku, number]
                    .iter()
                    .any(|own| own.to_lowercase().starts_with(&text))
            })
            .and_then(|text| {
                super::components::number_like(&instance.components, text)
                    .or_else(|| holding.get(&instance.instance_id).cloned())
            });
        let mut row = Map::from_iter([
            ("serial_number".into(), instance.key.serial_number.into()),
            ("sku".into(), instance.key.sku.into()),
            ("instance_id".into(), instance.instance_id.clone().into()),
        ]);
        let delivered = instance.shipped_at.is_some();
        let building = instance.assembly_order_id.is_some() && instance.built_at.is_none();
        for (field, at) in [
            ("shipped_at", instance.shipped_at),
            ("built_at", instance.built_at),
        ] {
            if let Some(at) = at {
                let at = at.try_to_rfc3339_string().map_err(Error::custom)?;
                row.insert(field.into(), at.into());
            }
        }
        for (field, id) in [
            ("sales_order_id", instance.sales_order_id),
            ("shipment_id", instance.shipment_id),
            ("assembly_order_id", instance.assembly_order_id),
        ] {
            if let Some(id) = id {
                row.insert(field.into(), id.into());
            }
        }
        warranty::describe(
            &mut row,
            commissioning.contains(&instance.instance_id),
            instance.service,
            instance.warranty_end,
            &today,
        );
        if !delivered {
            let state = match (&instance.installed_in, building) {
                (Some(_), _) => "installed",
                (None, false) => "in_house",
                (None, true) => "building",
            };
            row.insert("state".into(), state.into());
        }
        if let Some(tool) = instance.tool {
            tool.describe(&mut row)?;
        }
        parents.push(instance.installed_in);
        if let Some(found_by) = found_by {
            row.insert("found_by".into(), found_by.into());
        }
        if let Some(id) = instance.customer_id {
            row.insert("customer_id".into(), id.into());
        }
        if let Some(version) = instance.article_version {
            row.insert("article_id".into(), version.article_id.to_string().into());
            row.insert("version_id".into(), version.version_id.to_string().into());
            row.insert("version".into(), version.label.into());
        }
        rows.push(row);
    }
    let above = super::building::outermost(db, scope, parents.iter().flatten().cloned()).await?;
    for (row, parent) in rows.iter_mut().zip(parents) {
        if let Some((id, number, sku)) = parent.and_then(|id| above.get(&id)) {
            row.insert("installed_in_id".into(), id.as_str().into());
            row.insert("installed_in".into(), number.as_str().into());
            row.insert("installed_in_sku".into(), sku.as_str().into());
        }
    }
    Ok((rows, total))
}

/// The delivered unit of each serial number a shipment recorded, keyed by SKU and serial number.
/// Units shipped before delivery records have none.
pub(super) async fn of_shipment(
    db: &Database,
    scope: Scope,
    shipment_id: &str,
) -> Result<HashMap<(String, String), String>> {
    let mut cursor = db
        .collection::<Instance>(SERIAL_NUMBERS)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "shipmentId": shipment_id,
            "instanceId": {"$exists": true},
        })
        .projection(doc! {"_id": 1, "instanceId": 1})
        .await?;
    let mut ids = HashMap::new();
    while cursor.advance().await? {
        let unit = cursor.current();
        let key = unit.get_document("_id").map_err(Error::custom)?;
        ids.insert(
            (
                key.get_str("sku").map_err(Error::custom)?.to_owned(),
                key.get_str("serialNumber")
                    .map_err(Error::custom)?
                    .to_owned(),
            ),
            unit.get_str("instanceId")
                .map_err(Error::custom)?
                .to_owned(),
        );
    }
    Ok(ids)
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route("/v1/inventory/instances", get(lookup))
        .route("/v1/inventory/instances/{instance_id}", get(one))
        .route(
            "/v1/inventory/instances/{instance_id}/document-attach-check",
            get(attach_check),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    #[serde(default)]
    serial_number: Option<String>,
    #[serde(default)]
    sku: Option<String>,
    #[serde(default)]
    contains_article_id: Option<String>,
    #[serde(default)]
    contains_version_id: Option<String>,
    #[serde(default)]
    current: Option<bool>,
    #[serde(default)]
    customer_id: Option<String>,
    /// How the serial number, the SKU, a part's serial number or a detail starts.
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    state: Option<warranty::Stage>,
    #[serde(default)]
    offset: Option<u32>,
}

/// Far beyond what a person pages through.
const MAX_OFFSET: u32 = 10_000;

#[derive(Serialize)]
struct Found {
    items: Vec<Map<String, Value>>,
    total: u64,
}

/// All delivered units, newest first, or those of a customer; or any unit with a serial number
/// (exact or by how it starts) or containing an article or version (where-used), optionally of one SKU.
async fn lookup(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(query): Query<Lookup>,
) -> std::result::Result<Json<Found>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let mut args = Map::from_iter([("limit".into(), 50.into())]);
    let contained = [
        ("contains_article_id", &query.contains_article_id),
        ("contains_version_id", &query.contains_version_id),
    ];
    let used = contained.iter().any(|(_, id)| id.is_some());
    let listed = query.customer_id.is_some()
        || query.query.is_some()
        || query.state.is_some()
        || query.offset.is_some();
    match &query.serial_number {
        Some(number) if !used && !listed => {
            let serial = super::serial_number(number)
                .filter(|serial| serial == number)
                .ok_or(StatusCode::BAD_REQUEST)?;
            args.insert("serial_number".into(), serial.into());
        }
        None if used && !listed => {
            for (param, id) in contained {
                if let Some(id) = id {
                    canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
                    args.insert(param.into(), id.clone().into());
                }
            }
            args.insert("current".into(), query.current.unwrap_or(false).into());
        }
        None if !used => {
            if let Some(id) = &query.customer_id {
                canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
                args.insert("customer_id".into(), id.clone().into());
            }
            if let Some(text) = &query.query {
                let text = super::serial_number(text).ok_or(StatusCode::BAD_REQUEST)?;
                args.insert("query".into(), text.into());
            }
            if let Some(state) = query.state {
                args.insert("state".into(), state.name().into());
            }
            let offset = query.offset.unwrap_or(0);
            if offset > MAX_OFFSET {
                return Err(StatusCode::BAD_REQUEST);
            }
            args.insert("offset".into(), offset.into());
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    }
    if query.current.is_some() && !used {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(sku) = query.sku {
        let valid = (1..=32).contains(&sku.len())
            && sku
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err(StatusCode::BAD_REQUEST);
        }
        args.insert("sku".into(), sku.into());
    }
    let (items, total) = bounded(described(&state.db, scope, &args)).await?;
    Ok(Json(Found { items, total }))
}

async fn bounded<T>(work: impl Future<Output = Result<T>>) -> std::result::Result<T, StatusCode> {
    tokio::time::timeout(Duration::from_secs(8), work)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

/// The units with how many service cases are open for each.
async fn described(
    db: &Database,
    scope: Scope,
    args: &Map<String, Value>,
) -> Result<(Vec<Map<String, Value>>, u64)> {
    let (mut items, total) = find(db, scope, args).await?;
    let ids: Vec<String> = items
        .iter()
        .filter_map(|row| row["instance_id"].as_str().map(str::to_owned))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let open = super::cases::open_per_unit(db, scope, &ids).await?;
    for (row, id) in items.iter_mut().zip(ids) {
        row.insert(
            "open_cases".into(),
            open.get(id).copied().unwrap_or(0).into(),
        );
    }
    Ok((items, total))
}

/// One unit by its ID, with when its next maintenance is due.
async fn one(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> std::result::Result<Json<Map<String, Value>>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    bounded(unit(&state.db, scope, &id))
        .await?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

pub(super) async fn unit(
    db: &Database,
    scope: Scope,
    id: &str,
) -> Result<Option<Map<String, Value>>> {
    let args = Map::from_iter([("instance_id".into(), id.into())]);
    let Some(mut unit) = described(db, scope, &args).await?.0.pop() else {
        return Ok(None);
    };
    if let Some(maintenance) = super::maintenance::of_unit(db, scope, id).await? {
        unit.insert(
            "maintenance".into(),
            serde_json::to_value(maintenance).map_err(Error::custom)?,
        );
    }
    Ok(Some(unit))
}

/// Whether the caller may tie documents and mail to this unit: who may record work on it.
async fn attach_check(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> std::result::Result<StatusCode, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    authorize(&state.auth, &headers, "inventory.instance.change")?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let args = Map::from_iter([("instance_id".into(), id.into())]);
    let (_, total) = bounded(find(&state.db, scope, &args)).await?;
    if total == 1 {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
