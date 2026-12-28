//! The open orders and quotations with the hours of their calculations, for Manufacturing.
use super::{SavedOrder, SavedQuotation, Store, calculation::CALCULATIONS, scoped};
use crate::{
    costs,
    domain::calculation::{CostKind, HoursLine, hundredths},
};
use futures_util::TryStreamExt;
use mongodb::{
    bson::{Document, doc},
    error::Error,
};
use nabs_identity::Scope;
use nabs_values::Quantity;
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use time::OffsetDateTime;
use uuid::Uuid;

/// The most open orders, and the most open quotations, one answer looks at.
const MAX_JOBS: usize = 500;
/// Orders that are complete are only found out by reading them.
const MAX_READ: i64 = 5000;
const DEADLINE: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
struct Version {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(default = "first")]
    version: u32,
}

fn first() -> u32 {
    1
}

/// The part of a saved calculation that says how much work it is.
#[derive(Deserialize)]
struct Saved {
    #[serde(with = "uuid::serde::hyphenated")]
    quotation_id: Uuid,
    state: State,
}

#[derive(Deserialize)]
struct State {
    #[serde(default)]
    packages: Vec<Package>,
    #[serde(default)]
    shared: Vec<Line>,
}

#[derive(Deserialize)]
struct Package {
    title: String,
    #[serde(default)]
    costs: Vec<Line>,
}

#[derive(Deserialize)]
struct Line {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    kind: CostKind,
    name: String,
    #[serde(default)]
    sku: Option<String>,
    #[serde(default)]
    quantity: Option<Quantity>,
}

impl State {
    fn hours(self) -> Vec<HoursLine> {
        let line = |package: Option<&str>, line: Line| HoursLine {
            id: line.id,
            hours: hundredths(line.kind, line.quantity.as_ref()),
            name: line.name,
            package: package.map(str::to_owned),
            sku: line.sku,
        };
        let mut lines = Vec::new();
        for package in self.packages {
            let title = package.title;
            let own = package.costs.into_iter();
            lines.extend(own.map(|cost| line(Some(&title), cost)));
        }
        lines.extend(self.shared.into_iter().map(|cost| line(None, cost)));
        lines.retain(|line| line.hours > 0);
        lines
    }
}

impl Store {
    /// The confirmed orders with something left to ship or do, newest first, and whether there
    /// are more.
    pub(crate) async fn open_orders(&self, scope: Scope) -> Result<(Vec<SavedOrder>, bool), Error> {
        let mut filter = scoped(scope);
        filter.insert("draft.status", "confirmed");
        let mut cursor = self
            .orders
            .find(filter)
            .sort(doc! {"draft.created_at": -1, "draft.id": 1})
            .limit(MAX_READ)
            .max_time(DEADLINE)
            .await?;
        let (mut open, mut read) = (Vec::new(), 0);
        while cursor.advance().await? {
            read += 1;
            let order = cursor.deserialize_current()?;
            if costs::complete(&order) {
                continue;
            }
            if open.len() == MAX_JOBS {
                return Ok((open, true));
            }
            open.push(order);
        }
        Ok((open, read == MAX_READ))
    }

    /// The issued quotations that can still become an order, with the version the customer has,
    /// newest first, and whether there are more. `asked` is one that may still be written.
    pub(crate) async fn quotations_to_fit(
        &self,
        scope: Scope,
        asked: Option<Uuid>,
        now: OffsetDateTime,
    ) -> Result<(Vec<(u32, SavedQuotation)>, bool), Error> {
        let mut filter = scoped(scope);
        filter.insert("conversion", doc! {"$exists": false});
        filter.insert(
            "$or",
            vec![
                doc! {"issuance": {"$exists": true}, "decision": {"$exists": false}},
                doc! {"decision.outcome": "accepted"},
                doc! {"id": asked.unwrap_or_default().to_string()},
            ],
        );
        let found: Vec<SavedQuotation> = self
            .quotations
            .find(filter)
            .sort(doc! {"updated_at": -1, "id": 1})
            .limit(MAX_JOBS as i64 + 1)
            .max_time(DEADLINE)
            .await?
            .try_collect()
            .await?;
        let more = found.len() > MAX_JOBS;
        let open = found
            .into_iter()
            .take(MAX_JOBS)
            .filter_map(|quotation| {
                if Some(quotation.id()) == asked {
                    let working = quotation.working().map(|(version, _)| version);
                    return Some((working.unwrap_or(quotation.version()), quotation));
                }
                ["issued", "accepted"]
                    .contains(&quotation.state(now))
                    .then(|| (quotation.version(), quotation))
            })
            .collect();
        Ok((open, more))
    }

    /// The version of each quotation the customer has.
    pub(crate) async fn quotation_versions(
        &self,
        scope: Scope,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, u32)>, Error> {
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let mut filter = scoped(scope);
        filter.insert("id", doc! {"$in": ids});
        let found: Vec<Version> = self
            .quotations
            .clone_with_type::<Version>()
            .find(filter)
            .projection(doc! {"_id": 0, "id": 1, "version": 1})
            .max_time(DEADLINE)
            .await?
            .try_collect()
            .await?;
        Ok(found.into_iter().map(|own| (own.id, own.version)).collect())
    }

    /// The hours of the calculations of these quotations; one without a calculation is absent.
    pub(crate) async fn calculated_hours(
        &self,
        scope: Scope,
        wanted: &[(Uuid, u32)],
    ) -> Result<HashMap<Uuid, Vec<HoursLine>>, Error> {
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        let keys: Vec<Document> = wanted
            .iter()
            .map(|(id, version)| doc! {"quotation_id": id.to_string(), "version": i64::from(*version)})
            .collect();
        let mut filter = scoped(scope);
        filter.insert("$or", keys);
        let line = |list: &str| {
            ["id", "kind", "name", "sku", "quantity"].map(|field| (format!("{list}.{field}"), 1))
        };
        let mut fields = doc! {"_id": 0, "quotation_id": 1, "state.packages.title": 1};
        for (field, shown) in line("state.packages.costs")
            .into_iter()
            .chain(line("state.shared"))
        {
            fields.insert(field, shown);
        }
        let saved: Vec<Saved> = self
            .db
            .collection::<Saved>(CALCULATIONS)
            .find(filter)
            .projection(fields)
            .max_time(DEADLINE)
            .await?
            .try_collect()
            .await?;
        Ok(saved
            .into_iter()
            .map(|own| (own.quotation_id, own.state.hours()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson;

    #[test]
    fn only_hours_are_work_in_the_order_of_the_calculation() {
        let line = |id: u128, kind: &str, unit: &str, value: &str| {
            doc! {"id": Uuid::from_u128(id).to_string(), "kind": kind, "name": format!("Line {id}"),
            "quantity": {"value": value, "unit": unit}}
        };
        let state: State = bson::from_document(doc! {
            "packages": [{"title": "Housing", "costs": [
                line(1, "material", "EA", "4"), line(2, "labour", "H", "7.5"),
                line(3, "labour", "LS", "1"),
            ]}],
            "shared": [line(4, "labour", "H", "12"), {"id": Uuid::from_u128(5).to_string(),
                "kind": "other", "name": "Travel"}],
        })
        .unwrap();
        let lines: Vec<_> = (state.hours().into_iter())
            .map(|line| (line.name, line.package, line.hours))
            .collect();
        assert_eq!(
            lines,
            [
                ("Line 2".to_owned(), Some("Housing".to_owned()), 750),
                ("Line 4".to_owned(), None, 1200)
            ]
        );
    }
}
