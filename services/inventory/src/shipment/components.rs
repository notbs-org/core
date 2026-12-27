//! A shipper identifies installed parts explicitly. A planned BOM or a second
//! line on a delivery note does not establish that one part is inside another.
use super::{Command, SERIAL_NUMBERS, articles, instances::Instance, shipment_key, shipments};
use crate::{
    order_receipt::{ArticleVersion, releases},
    values::counted,
};
use axum::http::{HeaderMap, StatusCode};
use mongodb::{
    Database,
    bson::{Document, doc},
    error::Error,
};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table, canonical};
use nabs_identity::Scope;
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(super) const MAX: usize = 50;
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

const MAX_DETAILS: usize = 20;

/// What people keep about a unit or a part, such as "Firmware" 3.2.1. Without a value it is a note.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Detail {
    pub(super) name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) value: String,
}

/// Each name once, short enough to read.
pub(super) fn valid_details(details: &[Detail]) -> bool {
    let short = |text: &str, most: usize| {
        text.trim() == text && text.chars().count() <= most && !text.chars().any(char::is_control)
    };
    let mut names = BTreeSet::new();
    details.len() <= MAX_DETAILS
        && details.iter().all(|detail| {
            !detail.name.is_empty()
                && short(&detail.name, 60)
                && short(&detail.value, 200)
                && names.insert(detail.name.to_lowercase())
        })
}

/// `Firmware: 3.2.1, Leihgerät`
pub(super) fn in_words(details: &[Detail]) -> String {
    let words: Vec<_> = details
        .iter()
        .map(|detail| match detail.value.as_str() {
            "" => detail.name.clone(),
            value => format!("{}: {value}", detail.name),
        })
        .collect();
    words.join(", ")
}

fn begins(value: &str, text: &str) -> bool {
    value.to_lowercase().starts_with(&text.to_lowercase())
}

pub(super) fn every(parts: &[Component]) -> impl Iterator<Item = &Component> {
    parts
        .iter()
        .flat_map(|part| std::iter::once(part).chain(&part.components))
}

/// The serial number or the lot of a part that starts like this.
pub(super) fn number_like(parts: &[Component], text: &str) -> Option<String> {
    every(parts)
        .flat_map(|part| [&part.serial_number, &part.lot])
        .filter_map(Option::as_deref)
        .find(|number| begins(number, text))
        .map(str::to_owned)
}

/// The detail of the unit or of a part whose name or value starts like this.
pub(super) fn detail_like(unit: &[Detail], parts: &[Component], text: &str) -> Option<String> {
    unit.iter()
        .chain(every(parts).flat_map(|part| &part.details))
        .find(|detail| begins(&detail.value, text) || begins(&detail.name, text))
        .map(|detail| in_words(std::slice::from_ref(detail)))
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Component {
    pub(super) article_id: String,
    pub(super) version_id: String,
    pub(super) quantity: Quantity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) instance_id: Option<String>,
    /// A bought part's own number, for parts without a delivery record here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) serial_number: Option<String>,
    /// The supplier's lot the part comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) details: Vec<Detail>,
    /// Parts inside a serial-numbered part; one level only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) components: Vec<Component>,
}

impl Component {
    /// The same piece or batch for removal: children do not identify a part.
    pub(super) fn same(&self, other: &Self) -> bool {
        self.article_id == other.article_id
            && self.version_id == other.version_id
            && self.instance_id == other.instance_id
            && self.serial_number == other.serial_number
            && self.lot == other.lot
            && self.quantity.unit == other.quantity.unit
    }

    /// One piece with its own identity: a delivered unit or a numbered bought part.
    pub(super) fn numbered(&self) -> bool {
        self.instance_id.is_some() || self.serial_number.is_some()
    }
}

/// The parts and the parts inside them, flat, after checking the nesting rules.
pub(super) fn flatten<'a>(parts: &[&'a Component]) -> Result<Vec<&'a Component>, StatusCode> {
    let mut flat = Vec::new();
    for part in parts {
        if !part.components.is_empty()
            && (part.serial_number.is_none()
                || part
                    .components
                    .iter()
                    .any(|child| !child.components.is_empty()))
        {
            return Err(INVALID);
        }
        flat.push(*part);
        flat.extend(part.components.iter());
    }
    if flat.len() > MAX || !flat.iter().all(|part| valid_details(&part.details)) {
        return Err(INVALID);
    }
    Ok(flat)
}

pub(super) fn scoped(scope: Scope) -> Document {
    doc! {"_id.tenantId": scope.tenant.to_string(), "_id.organizationId": scope.organization.to_string()}
}

pub(super) fn filter(scope: Scope, id: &str) -> Document {
    let mut unit = scoped(scope);
    unit.insert("instanceId", id);
    unit
}

/// The parts may go in; `noted` are parts that are only described and are already in the unit, so
/// an article version withdrawn since then does not matter. Gives the version of each part.
pub(super) async fn verify(
    db: &Database,
    headers: &HeaderMap,
    scope: Scope,
    parts: &[&Component],
    noted: &[&Component],
) -> Result<HashMap<String, ArticleVersion>, StatusCode> {
    let parts = flatten(parts)?;
    let mut wanted = BTreeMap::<_, BTreeSet<_>>::new();
    let mut children = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    let mut versions = HashMap::new();
    for part in parts {
        let article = canonical(&part.article_id).ok_or(INVALID)?;
        let version = canonical(&part.version_id).ok_or(INVALID)?;
        if !part.quantity.value.is_positive() {
            return Err(INVALID);
        }
        if let Some(lot) = &part.lot
            && super::serial_number(lot).as_ref() != Some(lot)
        {
            return Err(INVALID);
        }
        if let Some(number) = &part.serial_number
            && (part.instance_id.is_some()
                || super::serial_number(number).as_ref() != Some(number)
                || !numbers.insert((&part.article_id, number))
                || counted(&part.quantity, 1) != Some(1))
        {
            return Err(INVALID);
        }
        if let Some(id) = &part.instance_id {
            if canonical(id).is_none()
                || !children.insert(id)
                || counted(&part.quantity, 1) != Some(1)
            {
                return Err(INVALID);
            }
            let child = db
                .collection::<Instance>(SERIAL_NUMBERS)
                .find_one(filter(scope, id))
                .await
                .map_err(|_| UNAVAILABLE)?
                .ok_or(StatusCode::CONFLICT)?;
            let known = child
                .article_version
                .filter(|v| v.article_id == article && v.version_id == version)
                .ok_or(StatusCode::CONFLICT)?;
            versions.insert(part.version_id.clone(), known);
        } else if !noted
            .iter()
            .any(|known| known.article_id == part.article_id && known.version_id == part.version_id)
        {
            wanted.entry(article).or_default().insert(version);
        }
    }
    let released = releases::resolve(
        headers,
        nabs_owner_http::Scope {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
        },
        wanted,
    )
    .await?;
    versions.extend(
        released
            .into_iter()
            .map(|(id, version)| (id.to_string(), version)),
    );
    Ok(versions)
}

pub(super) async fn verify_shipment(
    db: &Database,
    headers: &HeaderMap,
    command: &Command,
) -> Result<(), StatusCode> {
    let key = shipment_key(command).map_err(|_| UNAVAILABLE)?;
    // The transaction checks the actor and exact request on replay. A later
    // catalogue change must not make an already recorded shipment unrepeatable.
    if shipments(db)
        .find_one(doc! {"_id":key})
        .await
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Ok(());
    }
    let parts: Vec<_> = command
        .lines
        .iter()
        .flat_map(|l| l.components.iter().flatten())
        .collect();
    verify(db, headers, command.scope, &parts, &[])
        .await
        .map(|_| ())
}

pub(crate) const TOOL: &str = "instance_components";

pub(crate) fn spec() -> Spec {
    Spec {
        name: TOOL.into(),
        description: "Parts and lots (Chargen) of a product, also inside its assemblies, by serial_number, with their status: in it at delivery (bei Auslieferung), now (heute verbaut), or both. delivered_quantity: the old quantity; changed_on: day a part was put in or taken out (Tausch), not of a later check. within_serial_number: the part it sits in. details: firmware and notes.".into(),
        permission: "inventory.instance.read".into(),
        kind: "component".into(),
        parameters: vec![
            Param::new("serial_number", ParamType::Text, "Serial number of the product or of a part in it").maximum(64),
            Param::new("instance_id", ParamType::Id, "Unit, instead of the serial number"),
        ],
        columns: vec![
            Column::new("product", "Product", ColumnType::Text),
            Column::new("state", "Status", ColumnType::Text),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("article_id", "Article", ColumnType::Id),
            Column::new("version_id", "Version", ColumnType::Id),
            Column::new("quantity", "Quantity", ColumnType::Quantity),
            Column::new("delivered_quantity", "At delivery", ColumnType::Quantity),
            Column::new("changed_on", "Changed on", ColumnType::Date),
            Column::new("instance_id", "Installed unit", ColumnType::Id),
            Column::new("serial_number", "Serial number", ColumnType::Text),
            Column::new("lot", "Lot", ColumnType::Text),
            Column::new("within_serial_number", "Inside", ColumnType::Text),
            Column::new("details", "Details", ColumnType::Text),
        ],
    }
}

pub(crate) async fn read(
    db: &Database,
    scope: Scope,
    spec: &Spec,
    args: Map<String, Value>,
) -> Result<Table, Error> {
    let mut rows = vec![];
    // Two articles can carry the same serial number, so every part names its product.
    for unit in super::instances::named(db, scope, &args).await? {
        let (id, product) = (unit.instance_id, unit.key.sku);
        let mut now = unit.components.clone();
        let was = flat(unit.components, &product)?;
        let mut is = was.clone();
        let mut swapped = Vec::new();
        for (day, parts) in super::changes::after_each(db, scope, &id).await? {
            let next = flat(parts.clone(), &product)?;
            now = parts;
            if let Some(day) = day {
                swapped.push((day, differing(&is, &next)));
            }
            is = next;
        }
        let mut found = if unit.shipped_at.is_some() {
            compared(was, is)
        } else {
            here(is)
        };
        let inside = super::building::inside(db, scope, &now).await?;
        for row in &mut found {
            if let Some(unit) = inside.iter().find(|unit| {
                row.get("instance_id").and_then(Value::as_str) == Some(&unit.instance_id)
            }) {
                row.insert("serial_number".into(), unit.serial_number.as_str().into());
            }
        }
        for row in &mut found {
            let day = swapped
                .iter()
                .rfind(|(_, parts)| parts.iter().any(|part| same(part, row)));
            if let Some((day, _)) = day {
                row.insert("changed_on".into(), day.as_str().into());
            }
        }
        rows.extend(found);
        // What an assembly built beforehand holds belongs to the product as well.
        for unit in &inside {
            let mut parts = here(flat(unit.components.clone(), &product)?);
            for row in &mut parts {
                if !row.contains_key("within_serial_number") {
                    row.insert(
                        "within_serial_number".into(),
                        unit.serial_number.as_str().into(),
                    );
                }
                if let Some(child) = inside.iter().find(|child| {
                    row.get("instance_id").and_then(Value::as_str) == Some(&child.instance_id)
                }) {
                    row.insert("serial_number".into(), child.serial_number.as_str().into());
                }
            }
            rows.extend(parts);
        }
    }
    let total = rows.len() as u64;
    Ok(Table::new(spec, args, rows, total))
}

/// Every part of a unit as a row, the parts inside a numbered part after it.
fn flat(parts: Vec<Component>, product: &str) -> Result<Vec<Map<String, Value>>, Error> {
    let mut rows = Vec::new();
    for mut component in parts {
        let children = std::mem::take(&mut component.components);
        let within = component.serial_number.clone();
        rows.push(row(component, product, None)?);
        for child in children {
            rows.push(row(child, product, within.clone())?);
        }
    }
    Ok(rows)
}

fn same(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    [
        "article_id",
        "version_id",
        "serial_number",
        "lot",
        "within_serial_number",
    ]
    .iter()
    .all(|key| a.get(*key) == b.get(*key))
}

/// The parts one work put in, took out or changed in number.
fn differing(
    before: &[Map<String, Value>],
    after: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let only = |these: &[Map<String, Value>], those: &[Map<String, Value>]| {
        let kept = |row: &Map<String, Value>| {
            those
                .iter()
                .any(|other| same(row, other) && row.get("quantity") == other.get("quantity"))
        };
        these
            .iter()
            .filter(|row| !kept(row))
            .cloned()
            .collect::<Vec<_>>()
    };
    [only(before, after), only(after, before)].concat()
}

/// The parts of a unit that has no delivery to compare with.
fn here(mut rows: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    for row in &mut rows {
        row.insert("state".into(), "in it now".into());
    }
    rows
}

/// What is in the unit now, then what was taken out, so that nobody has to compare two answers.
fn compared(
    mut was: Vec<Map<String, Value>>,
    is: Vec<Map<String, Value>>,
) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    for mut row in is {
        let state = match was.iter().position(|old| same(old, &row)) {
            Some(at) => {
                let old = was.remove(at);
                if old.get("quantity") == row.get("quantity") {
                    "at delivery and now"
                } else {
                    if let Some(quantity) = old.get("quantity") {
                        row.insert("delivered_quantity".into(), quantity.clone());
                    }
                    "at delivery and now, other quantity"
                }
            }
            None => "now only, built in after delivery",
        };
        row.insert("state".into(), state.into());
        rows.push(row);
    }
    for mut row in was {
        row.insert("state".into(), "at delivery only, removed since".into());
        rows.push(row);
    }
    rows
}

#[cfg(test)]
#[test]
fn a_part_says_whether_it_is_still_in_the_unit() {
    let part = |serial: &str, pieces: &str| {
        Map::from_iter([
            ("article_id".into(), "a".into()),
            ("serial_number".into(), serial.into()),
            ("quantity".into(), pieces.into()),
        ])
    };
    let rows = compared(
        vec![part("DR-0002", "1"), part("", "4"), part("GR-1", "1")],
        vec![part("DR-9002", "1"), part("", "3"), part("GR-1", "1")],
    );
    let states: Vec<_> = rows
        .iter()
        .map(|row| (row["serial_number"].as_str(), row["state"].as_str()))
        .collect();
    assert_eq!(
        states,
        [
            (Some("DR-9002"), Some("now only, built in after delivery")),
            (Some(""), Some("at delivery and now, other quantity")),
            (Some("GR-1"), Some("at delivery and now")),
            (Some("DR-0002"), Some("at delivery only, removed since")),
        ]
    );
    assert_eq!(rows[1]["delivered_quantity"], "4");
    let swap = differing(
        &[part("DR-0002", "1"), part("GR-1", "1")],
        &[part("DR-9002", "1"), part("GR-1", "1")],
    );
    assert_eq!(swap, [part("DR-0002", "1"), part("DR-9002", "1")]);
}

fn row(
    mut component: Component,
    product: &str,
    within: Option<String>,
) -> Result<Map<String, Value>, Error> {
    let details = in_words(&std::mem::take(&mut component.details));
    let Value::Object(mut row) = serde_json::to_value(component).map_err(Error::custom)? else {
        return Err(Error::custom("Invalid component"));
    };
    row.insert("product".into(), product.into());
    if !details.is_empty() {
        row.insert("details".into(), details.into());
    }
    if let Some(serial) = within {
        row.insert("within_serial_number".into(), serial.into());
    }
    Ok(row)
}

/// Give the parts their article number and name.
pub(crate) async fn name(headers: &HeaderMap, scope: Scope, table: &mut Table) {
    let id = |row: &Map<String, Value>| row.get("article_id")?.as_str().map(str::to_owned);
    let names = articles::names(headers, scope, table.rows.iter().filter_map(id).collect()).await;
    for row in &mut table.rows {
        if let Some((sku, name)) = id(row).and_then(|id| names.get(&id)) {
            row.insert("sku".into(), sku.as_str().into());
            row.insert("name".into(), name.as_str().into());
        }
    }
}
