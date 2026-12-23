//! How long the stock on hand has been there and what no longer moves, from the stock
//! directory and the journal. The API and the assistant read the same figures.
use super::{
    directory::{self, Filter as Stock, Order},
    journal, store,
};
use crate::values::count_unit;
use mongodb::{Database, bson::DateTime, error::Result};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The stock age reads at most this many warehouses and recent movements per warehouse.
const MAX_WAREHOUSES: i64 = 20;
const MAX_MOVEMENTS: usize = 5000;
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
    let mut flows = Vec::new();
    let mut complete = true;
    for warehouse in store::list(db, scope, "", "", MAX_WAREHOUSES).await? {
        let (more, whole) = journal::flows(db, scope, warehouse.id, MAX_MOVEMENTS).await?;
        flows.extend(more);
        complete &= whole;
    }
    let now = DateTime::now().timestamp_millis();
    Ok(page(ages(&on_hand, &flows, complete, now), &filter, now))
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
    on_hand
        .iter()
        .map(|(sku, &on_hand)| {
            let mut covered = 0;
            let mut since = None;
            let mut last_issue = None;
            let mut issued_last_year = 0;
            for flow in flows.iter().filter(|flow| &flow.sku == sku) {
                let at = flow.at.timestamp_millis();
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
                at_least: false,
            }
        );
        // More on hand than the receipts read: the age is a lower bound.
        assert!(ages[0].at_least);
        assert_eq!(ages[0].since, Some(5 * DAY_MILLIS));
    }
}
