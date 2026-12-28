//! Scope-wide stock directory: the pieces at each location and each pool's rest at none.
//! One aggregation reads a keyset page; warehouse and location names come from
//! one bulk layout read, so a page never costs a request per row.
use super::{Layout, MAX_LOCATIONS, Reject, journal, stock, store};
use crate::exact_stock;
use crate::values::count_unit;
use mongodb::{
    Database,
    bson::{Bson, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

const CURSOR_KIND: &str = "stock-directory";
// Separates the parts of the tie-break key. It sorts below every identifier byte.
const PART: &str = "\u{1}";

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sort {
    Article,
    Physical,
    Available,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Order {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Placement {
    Located,
    Pool,
}

pub(super) enum Sku {
    Exact(String),
    Prefix(String),
}

pub(super) struct Filter {
    pub sku: Option<Sku>,
    pub revision: Option<String>,
    pub warehouse: Option<Uuid>,
    pub location: Option<Uuid>,
    pub placement: Option<Placement>,
    pub include_empty: bool,
    pub sort: Sort,
    pub order: Order,
}

impl Sort {
    fn name(self) -> &'static str {
        match self {
            Self::Article => "article",
            Self::Physical => "physical",
            Self::Available => "available",
        }
    }

    // Stock without a recorded physical count sorts below every counted bucket. A unit weighs
    // the same whatever its steps are, so three pieces sort below four metres.
    fn number(self) -> Option<Bson> {
        let steps: Bson = match self {
            Self::Article => return None,
            Self::Physical => doc! {"$ifNull": ["$onHand", -1]}.into(),
            Self::Available => "$available".into(),
        };
        let whole = count_unit();
        let weight =
            nabs_stock_steps::per_unit("", whole) / nabs_stock_steps::per_unit(whole, whole);
        let weight = doc! {"$cond": [{"$eq": ["$_unit", whole]}, weight, 1]};
        Some(doc! {"$multiply": [steps, weight]}.into())
    }
}

impl Order {
    fn name(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    fn direction(self) -> i32 {
        match self {
            Self::Asc => 1,
            Self::Desc => -1,
        }
    }

    fn after(self) -> &'static str {
        match self {
            Self::Asc => "$gt",
            Self::Desc => "$lt",
        }
    }
}

#[derive(Serialize)]
struct Row {
    warehouse_id: Uuid,
    warehouse_code: Option<String>,
    warehouse_name: Option<String>,
    location_id: Option<Uuid>,
    location_code: Option<String>,
    location_name: Option<String>,
    location_path: Option<Vec<String>>,
    sku: String,
    revision: Option<String>,
    unit: String,
    #[serde(flatten)]
    quantities: stock::Quantities,
}

/// What there is of one article, in steps of its unit.
pub(super) struct Held {
    pub unit: String,
    pub physical: i64,
    pub available: i64,
}

impl Page {
    /// Adds the rows to the totals per SKU and returns how many there were.
    pub(super) fn sum(&self, totals: &mut BTreeMap<String, Held>) -> usize {
        for row in &self.rows {
            let held = totals.entry(row.sku.clone()).or_insert_with(|| Held {
                unit: row.unit.clone(),
                physical: 0,
                available: 0,
            });
            // An article has one unit; steps of two never add up.
            if held.unit == row.unit {
                held.physical += row.quantities.steps.0.unwrap_or(0);
                held.available += row.quantities.steps.1;
            }
        }
        self.rows.len()
    }
}

#[derive(Serialize)]
pub(super) struct Page {
    rows: Vec<Row>,
    pub next_after: Option<String>,
}

struct Hit {
    row: Row,
    number: Option<i64>,
    key: String,
}

fn invalid<T>() -> Result<T> {
    Err(Error::custom(Reject::Invalid))
}

fn pipeline(
    scope: Scope,
    filter: &Filter,
    after: Option<&Document>,
    limit: usize,
) -> Result<Vec<Document>> {
    let mut base = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
        "$nor": [
            exact_stock::pool_shape(),
            // Old rows that could not join are reported, not shown.
            {"_id.locationId": {"$exists": true}, "schemaVersion": {"$ne": super::stock::LOCATED}},
        ],
    };
    if let Some(warehouse) = filter.warehouse {
        base.insert("_id.warehouseId", warehouse.to_string());
    }
    if let Some(location) = filter.location {
        base.insert("_id.locationId", location.to_string());
    }
    // Located stock stores its item below _id.item, the pool directly on _id.
    // Pool rows of the separate article-id namespace have no catalog SKU.
    let fields = doc! {
        "_sku": {"$ifNull": ["$_id.item.catalogSku", "$_id.catalogSku"]},
        "_rev": {"$ifNull": ["$_id.item.productRevision", "$_id.productRevision", Bson::Null]},
        "_loc": {"$ifNull": ["$_id.locationId", Bson::Null]},
        "_unit": {"$ifNull": ["$_id.item.unit", "$_id.unit"]},
    };
    // $addFields reads the input document, so the key needs a second stage.
    let mut keys = doc! {
        "_k": {"$concat": [
            {"$ifNull": ["$_sku", ""]}, PART, {"$ifNull": ["$_rev", ""]}, PART,
            "$_id.warehouseId", PART, {"$ifNull": ["$_loc", ""]},
        ]},
    };
    // A pool with located pieces lists only its rest here; its locations are rows of their own.
    let rest = doc! {
        "onHand": {"$ifNull": ["$unshelved.onHand", "$onHand"]},
        "available": {"$ifNull": ["$unshelved.available", "$available"]},
    };
    let number = filter.sort.number();
    if let Some(number) = &number {
        keys.insert("_n", number.clone());
    }
    let mut select = doc! {"_sku": {"$type": "string"}};
    let wanted = match &filter.sku {
        Some(Sku::Exact(sku)) => Some(Bson::String(sku.clone())),
        Some(Sku::Prefix(prefix)) => {
            // SKUs use a fixed ASCII alphabet. "~" sorts above every allowed byte.
            Some(doc! {"$gte": prefix, "$lt": format!("{prefix}~")}.into())
        }
        None => None,
    };
    if let Some(wanted) = wanted {
        // Repeat the article condition on both id shapes so the SKU indexes narrow the scan.
        base.insert(
            "$or",
            vec![
                doc! {"_id.item.catalogSku": wanted.clone()},
                doc! {"_id.catalogSku": wanted.clone()},
            ],
        );
        select.insert("_sku", wanted);
    }
    if let Some(revision) = &filter.revision {
        select.insert("_rev", revision);
    }
    match filter.placement {
        Some(Placement::Located) => select.insert("_loc", doc! {"$ne": Bson::Null}),
        Some(Placement::Pool) => select.insert("_loc", Bson::Null),
        None => None,
    };
    // An empty rest is no place that ran empty.
    base.insert("unshelved.onHand", doc! {"$ne": 0});
    if !filter.include_empty {
        select.insert("$nor", vec![doc! {"onHand": 0, "available": 0}]);
    }
    if let Some(cursor) = after {
        let key = cursor.get_str("k").or_else(|_| invalid())?;
        let op = filter.order.after();
        if number.is_some() {
            let n = cursor.get_i64("n").or_else(|_| invalid())?;
            select.insert(
                "$or",
                vec![doc! {"_n": {op: n}}, doc! {"_n": n, "_k": {op: key}}],
            );
        } else {
            select.insert("_k", doc! {op: key});
        }
    }
    let direction = filter.order.direction();
    let sort = if number.is_some() {
        doc! {"_n": direction, "_k": direction}
    } else {
        doc! {"_k": direction}
    };
    Ok(vec![
        doc! {"$match": base},
        doc! {"$addFields": rest},
        doc! {"$addFields": fields},
        doc! {"$addFields": keys},
        doc! {"$match": select},
        doc! {"$sort": sort},
        doc! {"$limit": (limit + 1) as i64},
        doc! {"$project": {
            "_id.warehouseId": 1, "_sku": 1, "_rev": 1, "_loc": 1, "_unit": 1, "_n": 1, "_k": 1,
            "onHand": 1, "available": 1, "held": 1, "stockRevision": 1, "schemaVersion": 1,
            "_id.locationId": 1,
        }},
    ])
}

fn check_cursor(cursor: &Document, filter: &Filter) -> Result<()> {
    if cursor.get_str("kind") != Ok(CURSOR_KIND)
        || cursor.get_str("sort") != Ok(filter.sort.name())
        || cursor.get_str("order") != Ok(filter.order.name())
    {
        return invalid();
    }
    Ok(())
}

pub(super) async fn list(
    db: &Database,
    scope: Scope,
    filter: Filter,
    after: Option<Document>,
    limit: usize,
) -> Result<Page> {
    if let Some(cursor) = &after {
        check_cursor(cursor, &filter)?;
    }
    let pipeline = pipeline(scope, &filter, after.as_ref(), limit)?;
    let mut session = db.client().start_session().snapshot(true).await?;
    let mut cursor = store::balances(db)
        .aggregate(pipeline)
        .allow_disk_use(true)
        .session(&mut session)
        .await?;
    let mut found = Vec::with_capacity(limit + 1);
    while let Some(row) = cursor.next(&mut session).await {
        found.push(read(&row?)?);
    }
    let has_more = found.len() > limit;
    found.truncate(limit);
    let mut warehouses: Vec<Uuid> = found.iter().map(|hit| hit.row.warehouse_id).collect();
    warehouses.sort_unstable();
    warehouses.dedup();
    let layouts = store::snapshot_many(db, scope, &warehouses, &mut session).await?;
    let next_after = match found.last().filter(|_| has_more) {
        Some(last) => {
            let mut cursor = doc! {
                "kind": CURSOR_KIND, "sort": filter.sort.name(),
                "order": filter.order.name(), "k": &last.key,
            };
            if let Some(n) = last.number {
                cursor.insert("n", n);
            }
            Some(journal::encode_cursor(&cursor)?)
        }
        None => None,
    };
    let rows = found
        .into_iter()
        .map(|mut hit| {
            let layout = layouts.get(&hit.row.warehouse_id);
            describe(&mut hit.row, layout);
            hit.row
        })
        .collect();
    Ok(Page { rows, next_after })
}

fn read(row: &Document) -> Result<Hit> {
    let text = |value: Option<&Bson>| match value {
        Some(Bson::String(text)) => Ok(Some(text.clone())),
        None | Some(Bson::Null) => Ok(None),
        _ => Err(Error::custom("Invalid stock directory row")),
    };
    let id = |value: Option<String>| {
        value
            .map(|id| Uuid::parse_str(&id).map_err(Error::custom))
            .transpose()
    };
    let location_id = id(text(row.get("_loc"))?)?;
    let warehouse_id = id(text(
        row.get_document("_id")
            .map_err(Error::custom)?
            .get("warehouseId"),
    )?)?
    .ok_or_else(|| Error::custom("Invalid stock directory row"))?;
    let number = match row.get("_n") {
        Some(Bson::Int32(n)) => Some(i64::from(*n)),
        Some(Bson::Int64(n)) => Some(*n),
        _ => None,
    };
    let unit = row.get_str("_unit").map_err(Error::custom)?;
    Ok(Hit {
        number,
        key: row.get_str("_k").map_err(Error::custom)?.to_owned(),
        row: Row {
            warehouse_id,
            warehouse_code: None,
            warehouse_name: None,
            location_id,
            location_code: None,
            location_name: None,
            location_path: None,
            sku: row.get_str("_sku").map_err(Error::custom)?.to_owned(),
            revision: text(row.get("_rev"))?,
            unit: unit.to_owned(),
            quantities: stock::Quantities::from_row(row, unit)?,
        },
    })
}

fn describe(row: &mut Row, layout: Option<&Layout>) {
    let Some(layout) = layout else { return };
    row.warehouse_code = Some(layout.warehouse.code.clone());
    row.warehouse_name = Some(layout.warehouse.name.clone());
    let Some(location) = row.location_id.and_then(|id| layout.location(id).ok()) else {
        return;
    };
    row.location_code = Some(location.code.clone());
    row.location_name = Some(location.name.clone());
    let mut path = vec![location.code.clone()];
    let mut parent = location.parent_id;
    while let Some(next) = parent.and_then(|id| layout.location(id).ok()) {
        if path.len() >= MAX_LOCATIONS {
            return;
        }
        path.push(next.code.clone());
        parent = next.parent_id;
    }
    path.reverse();
    row.location_path = Some(path);
}
