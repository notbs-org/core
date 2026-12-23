//! How long the stock on hand has been there and what no longer moves, from the stock
//! directory, the journal and the booked receipts, shipments and assemblies. The API and the assistant read the same figures.
use super::{
    directory::{self, Filter as Stock, Order},
    journal, store,
};
use crate::{assembly, order_receipt, shipment, stock_correction, values::count_unit};
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{Bson, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
};

/// The stock age reads at most this many warehouses and recent movements per warehouse.
const MAX_WAREHOUSES: i64 = 20;
const MAX_MOVEMENTS: usize = 5000;
/// The newest records read of each kind: receipts, corrections, shipments and assemblies.
const MAX_RECORDS: i64 = 5000;
/// Stock directory rows the stock age reads per page and in all.
const DIRECTORY_PAGE: usize = 500;
const MAX_DIRECTORY_ROWS: usize = 5000;
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sort {
    /// Longest in stock first.
    Oldest,
    /// Longest without an issue first.
    Slowest,
}

pub(super) struct Filter {
    pub skus: Option<Vec<String>>,
    pub sort: Sort,
    pub min_days: Option<i64>,
    pub limit: usize,
}

#[derive(Serialize)]
pub(super) struct Pieces {
    pub value: String,
    unit: &'static str,
}

impl Pieces {
    fn new(value: i64) -> Self {
        Self {
            value: value.to_string(),
            unit: count_unit(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Row {
    pub sku: String,
    pub on_hand: Pieces,
    pub in_stock_since: Option<String>,
    pub days_in_stock: Option<i64>,
    pub last_issue: Option<String>,
    pub days_without_issue: Option<i64>,
    pub issued_last_year: Pieces,
    /// The first booking of the article; unknown when not all bookings were read.
    pub recorded_since: Option<String>,
    pub at_least: bool,
}

#[derive(Serialize)]
pub(super) struct Page {
    pub rows: Vec<Row>,
    pub total: u64,
}

pub(super) async fn read(db: &Database, scope: Scope, filter: Filter) -> Result<Page> {
    let mut on_hand: BTreeMap<String, i64> = stocked(db, scope)
        .await?
        .into_iter()
        .map(|(sku, (on_hand, _))| (sku, on_hand))
        .collect();
    if let Some(skus) = &filter.skus {
        on_hand.retain(|sku, _| skus.contains(sku));
    }
    let (mut flows, mut complete) = booked(db, scope).await?;
    for warehouse in store::list(db, scope, "", "", MAX_WAREHOUSES).await? {
        let (more, whole) = journal::flows(db, scope, warehouse.id, MAX_MOVEMENTS).await?;
        flows.extend(more);
        complete &= whole;
    }
    flows.sort_by_key(|flow| Reverse(flow.at));
    let now = DateTime::now().timestamp_millis();
    Ok(page(ages(&on_hand, &flows, complete, now), &filter, now))
}

/// What goods receipts, corrections, shipments and assemblies changed. They keep their own records
/// and write no warehouse journal. A correction downwards is no issue: nobody used the pieces.
/// `true` when these are all records.
async fn booked(db: &Database, scope: Scope) -> Result<(Vec<journal::Flow>, bool)> {
    let minus = |quantity: Bson| doc! {"$multiply": [-1, quantity]};
    let lines = || vec![doc! {"$unwind": "$lines"}];
    let completed = || doc! {"$unwind": "$completions"};
    let mut flows = Vec::new();
    let mut complete = true;
    for (collection, at, steps, sku, delta) in [
        (
            order_receipt::RECEIPTS,
            "$recordedAt",
            lines(),
            "$lines.sku",
            doc! {"$add": ["$lines.quantity"]},
        ),
        (
            stock_correction::CORRECTIONS,
            "$recordedAt",
            Vec::new(),
            "$sku",
            doc! {"$max": [0, {"$subtract": ["$outcome.counted", "$outcome.expected"]}]},
        ),
        (
            shipment::SHIPMENTS,
            "$shippedAt",
            lines(),
            "$lines.sku",
            minus("$lines.quantity".into()),
        ),
        (
            assembly::RECORDS,
            "$completions.completedAt",
            vec![completed()],
            "$sku",
            doc! {"$add": ["$completions.quantity"]},
        ),
        (
            assembly::RECORDS,
            "$completions.completedAt",
            vec![completed(), doc! {"$unwind": "$components"}],
            "$components.sku",
            minus(doc! {"$multiply": ["$completions.quantity", "$components.perUnit"]}.into()),
        ),
    ] {
        let records = db.collection::<Document>(collection);
        let filter = doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
        };
        let count = records.count_documents(filter.clone());
        complete &= count.limit(MAX_RECORDS as u64 + 1).await? <= MAX_RECORDS as u64;
        let newest = match collection {
            shipment::SHIPMENTS => "shippedAt",
            assembly::RECORDS => "createdAt",
            _ => "recordedAt",
        };
        let mut pipeline = vec![
            doc! {"$match": filter},
            doc! {"$sort": {newest: -1}},
            doc! {"$limit": MAX_RECORDS},
        ];
        pipeline.extend(steps);
        pipeline.push(doc! {"$project": {
            "_id": 0, "sku": sku, "at": at, "delta": {"$toLong": delta},
        }});
        pipeline.push(doc! {"$match": {"delta": {"$ne": 0}}});
        let mut rows = records.aggregate(pipeline).await?;
        while let Some(row) = rows.try_next().await? {
            flows.push(journal::Flow {
                sku: row.get_str("sku").map_err(Error::custom)?.to_owned(),
                at: *row.get_datetime("at").map_err(Error::custom)?,
                delta: row.get_i64("delta").map_err(Error::custom)?,
            });
        }
    }
    Ok((flows, complete))
}

fn page(ages: Vec<Age>, filter: &Filter, now: i64) -> Page {
    let days = |at: Option<i64>| at.map(|at| (now - at).max(0) / DAY_MILLIS);
    let mut rows: Vec<(Option<i64>, Row)> = ages
        .into_iter()
        .map(|age| {
            let in_stock = days(age.since);
            // Never issued: idle since the stock came.
            let idle = days(age.last_issue.or(age.since));
            let key = match filter.sort {
                Sort::Oldest => in_stock,
                Sort::Slowest => idle,
            };
            let row = Row {
                sku: age.sku,
                on_hand: Pieces::new(age.on_hand),
                in_stock_since: age.since.and_then(date),
                days_in_stock: in_stock,
                last_issue: age.last_issue.and_then(date),
                days_without_issue: idle,
                issued_last_year: Pieces::new(age.issued_last_year),
                recorded_since: age.recorded_since.and_then(date),
                at_least: age.at_least,
            };
            (key, row)
        })
        .filter(|(key, _)| filter.min_days.is_none_or(|min| *key >= Some(min)))
        .collect();
    rows.sort_by(|(l, left), (r, right)| r.cmp(l).then_with(|| left.sku.cmp(&right.sku)));
    let total = rows.len() as u64;
    let rows = rows
        .into_iter()
        .take(filter.limit)
        .map(|(_, row)| row)
        .collect();
    Page { rows, total }
}

/// Physical and available stock per SKU on hand over all warehouses.
pub(super) async fn stocked(db: &Database, scope: Scope) -> Result<BTreeMap<String, (i64, i64)>> {
    let mut stock = BTreeMap::new();
    let mut after = None;
    let mut read = 0;
    while read < MAX_DIRECTORY_ROWS {
        let filter = Stock {
            sku: None,
            revision: None,
            warehouse: None,
            location: None,
            placement: None,
            include_empty: false,
            sort: directory::Sort::Article,
            order: Order::Asc,
        };
        let page = directory::list(db, scope, filter, after, DIRECTORY_PAGE).await?;
        let page = serde_json::to_value(&page).unwrap_or_default();
        for row in page["rows"].as_array().into_iter().flatten() {
            read += 1;
            let count = |key: &str| row[key].as_str().and_then(|q| q.parse::<i64>().ok());
            let Some(sku) = row["sku"].as_str() else {
                continue;
            };
            let sum = stock.entry(sku.to_owned()).or_insert((0, 0));
            sum.0 += count("physical").unwrap_or(0);
            sum.1 += count("available").unwrap_or(0);
        }
        match page["next_after"].as_str() {
            Some(next) => after = Some(journal::decode_cursor(next)?),
            None => break,
        }
    }
    stock.retain(|_, (on_hand, _)| *on_hand > 0);
    Ok(stock)
}

/// How old one article's stock on hand is.
#[derive(Debug, PartialEq)]
struct Age {
    sku: String,
    on_hand: i64,
    /// The receipt that the oldest piece still on hand came with (first in, first out).
    since: Option<i64>,
    last_issue: Option<i64>,
    issued_last_year: i64,
    recorded_since: Option<i64>,
    /// The receipts read do not cover all stock on hand; the stock is at least this old.
    at_least: bool,
}

/// The ages of the stock on hand from the stock changes, newest first.
fn ages(
    on_hand: &BTreeMap<String, i64>,
    flows: &[journal::Flow],
    complete: bool,
    now: i64,
) -> Vec<Age> {
    let mut by_sku = HashMap::<&str, Vec<&journal::Flow>>::new();
    for flow in flows {
        by_sku.entry(&flow.sku).or_default().push(flow);
    }
    on_hand
        .iter()
        .map(|(sku, &on_hand)| {
            let mut covered = 0;
            let mut since = None;
            let mut last_issue = None;
            let mut issued_last_year = 0;
            let mut first = None;
            for flow in by_sku.get(sku.as_str()).into_iter().flatten() {
                let at = flow.at.timestamp_millis();
                first = Some(first.unwrap_or(at).min(at));
                if flow.delta < 0 {
                    last_issue = Some(last_issue.unwrap_or(at).max(at));
                    if now - at <= 365 * DAY_MILLIS {
                        issued_last_year -= flow.delta;
                    }
                } else if covered < on_hand {
                    covered += flow.delta;
                    since = Some(since.unwrap_or(at).min(at));
                }
            }
            Age {
                sku: sku.clone(),
                on_hand,
                since,
                last_issue,
                issued_last_year,
                recorded_since: first.filter(|_| complete),
                at_least: covered < on_hand || !complete && last_issue.is_none(),
            }
        })
        .collect()
}

fn date(millis: i64) -> Option<String> {
    journal::timestamp(mongodb::bson::DateTime::from_millis(millis))
        .ok()
        .map(|text| text[..10].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_ages_first_in_first_out() {
        let day = |n: i64| mongodb::bson::DateTime::from_millis(n * DAY_MILLIS);
        let flow = |sku: &str, at: i64, delta: i64| journal::Flow {
            sku: sku.into(),
            at: day(at),
            delta,
        };
        // Newest first: 5 came on day 30, 4 left on day 20, 10 came on day 10, 3 on day 1.
        let flows = [
            flow("NM-MOTOR-48", 30, 5),
            flow("NM-MOTOR-48", 20, -4),
            flow("NM-MOTOR-48", 10, 10),
            flow("NM-MOTOR-48", 1, 3),
            flow("NM-FRAME-1", 5, 2),
        ];
        let on_hand = BTreeMap::from([("NM-MOTOR-48".to_owned(), 12), ("NM-FRAME-1".into(), 4)]);
        let ages = ages(&on_hand, &flows, true, 100 * DAY_MILLIS);
        assert_eq!(
            ages[1],
            Age {
                sku: "NM-MOTOR-48".into(),
                on_hand: 12,
                since: Some(10 * DAY_MILLIS),
                last_issue: Some(20 * DAY_MILLIS),
                issued_last_year: 4,
                recorded_since: Some(DAY_MILLIS),
                at_least: false,
            }
        );
        // More on hand than the receipts read: the age is a lower bound.
        assert!(ages[0].at_least);
        assert_eq!(ages[0].since, Some(5 * DAY_MILLIS));
    }
}
