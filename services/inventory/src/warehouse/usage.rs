use super::{Reject, stock, store};
use crate::values::{CountUnit, count_unit, whole_count};
use mongodb::{
    Database,
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{cmp::Ordering, collections::HashMap};
use uuid::Uuid;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capacity {
    #[serde(serialize_with = "text", deserialize_with = "pieces")]
    pub value: i32,
    pub unit: CountUnit,
}

fn text<S: Serializer>(value: &i32, output: S) -> std::result::Result<S::Ok, S::Error> {
    output.collect_str(value)
}

fn pieces<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<i32, D::Error> {
    whole_count(&String::deserialize(input)?, i32::MAX)
        .ok_or_else(|| de::Error::custom("Expected a positive whole number of pieces"))
}

#[derive(Serialize)]
pub(super) struct Usage {
    warehouse_revision: i32,
    pub rows: Vec<Bin>,
}

#[derive(Serialize)]
pub(super) struct Bin {
    pub warehouse: String,
    location_id: Uuid,
    pub code: String,
    pub capacity: Option<Capacity>,
    #[serde(serialize_with = "used_text")]
    pub used: Option<i64>,
}

fn used_text<S: Serializer>(used: &Option<i64>, output: S) -> std::result::Result<S::Ok, S::Error> {
    used.map(|n| n.to_string()).serialize(output)
}

impl Bin {
    pub fn fullest(a: &Self, b: &Self) -> Ordering {
        match (a.used.zip(a.capacity), b.used.zip(b.capacity)) {
            (Some((x, c)), Some((y, d))) => {
                (i128::from(y) * i128::from(c.value)).cmp(&(i128::from(x) * i128::from(d.value)))
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            _ => Ordering::Equal,
        }
        .then_with(|| (&a.warehouse, &a.code).cmp(&(&b.warehouse, &b.code)))
    }
}

// Read the layout and every located balance at the same instant. Reservations
// still occupy space; unplaced stock and child bins do not count towards a bin.
pub(super) async fn read(db: &Database, scope: Scope, warehouse: Uuid) -> Result<Usage> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let key = store::key(scope, warehouse);
    let layout = store::snapshot(db, &key, &mut session)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    let mut totals = HashMap::<String, i64>::new();
    let mut filter = store::scoped_warehouse(&key);
    filter.insert("_id.locationId", mongodb::bson::doc! {"$exists": true});
    filter.insert("schemaVersion", stock::LOCATED);
    // A capacity is a number of pieces, so measured articles do not count toward it.
    filter.insert("_id.item.unit", count_unit());
    let mut cursor = store::balances(db)
        .find(filter)
        .session(&mut session)
        .await?;
    while let Some(row) = cursor.next(&mut session).await {
        let row = row?;
        let id = row
            .get_document("_id")
            .and_then(|id| id.get_str("locationId"))
            .map_err(Error::custom)?;
        let total = totals.entry(id.to_owned()).or_default();
        *total = total
            .checked_add(i64::from(stock::Spot::read(&row)?.physical))
            .ok_or_else(|| Error::custom("Bin quantity exceeds range"))?;
    }
    Ok(summarize(layout, totals))
}

fn summarize(layout: super::Layout, mut totals: HashMap<String, i64>) -> Usage {
    let mut rows: Vec<_> = layout
        .locations
        .into_iter()
        .filter(|loc| loc.active)
        .map(|loc| Bin {
            warehouse: layout.warehouse.code.clone(),
            location_id: loc.id,
            code: loc.code,
            capacity: loc.capacity,
            used: loc
                .capacity
                .map(|_| totals.remove(&loc.id.to_string()).unwrap_or_default()),
        })
        .collect();
    rows.sort_unstable_by(Bin::fullest);
    Usage {
        warehouse_revision: layout.warehouse.revision,
        rows,
    }
}

#[test]
fn compares_ratios_including_overflow_and_keeps_unset_bins_unknown() {
    use super::{Layout, Location, Reject};
    let mut layout = Layout::new(Uuid::new_v4(), "W".into(), "Main".into(), false);
    layout.advance(1).unwrap();
    assert_eq!(layout.advance(1), Err(Reject::Conflict));
    let mut totals = HashMap::new();
    for (code, value, used) in [("A", 100, 50), ("B", 5, 6), ("C", 10, 0)] {
        let id = Uuid::new_v4();
        layout
            .put_location(Location {
                id,
                code: code.into(),
                name: code.into(),
                parent_id: None,
                active: true,
                capacity: Some(Capacity {
                    value,
                    unit: CountUnit,
                }),
            })
            .unwrap();
        if used > 0 {
            totals.insert(id.to_string(), used);
        }
    }
    let usage = summarize(layout, totals);
    assert_eq!(usage.warehouse_revision, 2);
    assert_eq!(
        usage
            .rows
            .iter()
            .map(|b| (b.code.as_str(), b.used))
            .collect::<Vec<_>>(),
        [
            ("B", Some(6)),
            ("A", Some(50)),
            ("C", Some(0)),
            ("GENERAL", None)
        ]
    );
}
