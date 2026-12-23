//! Discoverable facets of one class revision.
//!
//! The summary answers "what can I filter by, and what is in stock of values?"
//! for the current assignments of a published class revision. It reads the same
//! owner data and applies the same typed criteria as the article list, so the
//! counts always describe the Articles that list would return.
//!
//! Attributes come in the order that helps to find an Article: the one a person set for
//! the class, then by relevance over all Articles of the class. Filters never reorder them.
use super::{
    Rejection, Result, accepts_boolean, accepts_multi_select, accepts_range, body,
    catalog::{Criterion, criteria_filter, validate_filters},
    exact_path, id,
    model::{Attribute, Class, FacetKind, Object},
    repository::{
        ATTRIBUTE_ORDERS, CLASSES, CURRENT_CLASSES, MAX_LISTED_VALUES, Record, attributes,
        collection, facet_counts, read, set_attribute_order,
    },
};
use crate::{domain::Scope, store::Store};
use axum::{
    Extension, Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::HeaderMap,
};
use mongodb::bson::{Bson, Document};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FacetQuery {
    criteria: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Facets {
    class_id: Uuid,
    class_revision: i32,
    articles: u64,
    /// A person set the order; otherwise it follows the relevance.
    ordered_by_hand: bool,
    attributes: Vec<Facet>,
}

#[derive(Serialize)]
pub(super) struct Facet {
    attribute_id: Uuid,
    name: String,
    #[serde(rename = "type")]
    kind: &'static str,
    required: bool,
    recorded: u64,
    unknown: u64,
    /// 0 to 100: how well the attribute tells the Articles of the class apart.
    relevance: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Vec<Count>>,
}

#[derive(Serialize)]
struct Count {
    value: Value,
    count: u64,
}

fn count(value: Option<&Bson>) -> u64 {
    match value {
        Some(Bson::Int32(n)) => u64::try_from(*n).unwrap_or(0),
        Some(Bson::Int64(n)) => u64::try_from(*n).unwrap_or(0),
        _ => 0,
    }
}

fn rows<'a>(result: &'a Document, field: &str) -> impl Iterator<Item = &'a Document> {
    result
        .get_array(field)
        .into_iter()
        .flatten()
        .filter_map(Bson::as_document)
}

fn by_attribute(result: &Document, field: &str) -> HashMap<String, Document> {
    rows(result, field)
        .filter_map(|row| Some((row.get_str("_id").ok()?.to_owned(), row.clone())))
        .collect()
}

/// Counts per (attribute, value) pair, keyed by attribute ID text and value text.
fn pairs(result: &Document, field: &str) -> HashMap<(String, String), u64> {
    rows(result, field)
        .filter_map(|row| {
            let key = row.get_document("_id").ok()?;
            let value = match key.get("v")? {
                Bson::String(text) => text.clone(),
                Bson::Boolean(flag) => flag.to_string(),
                _ => return None,
            };
            Some((
                (key.get_str("a").ok()?.to_owned(), value),
                count(row.get("n")),
            ))
        })
        .collect()
}

/// Recorded for many Articles, with values that differ: that is what narrows a search. A free
/// text counts half, because it differs everywhere without grouping anything.
fn relevance(articles: u64, recorded: u64, squares: u64, text: bool) -> u8 {
    if articles == 0 || recorded == 0 {
        return 0;
    }
    let (articles, recorded, squares) = (
        u128::from(articles),
        u128::from(recorded),
        u128::from(squares),
    );
    let differing = (recorded * recorded).saturating_sub(squares);
    let weight = if text { 50 } else { 100 };
    u8::try_from(weight * differing / (articles * recorded)).unwrap_or(100)
}

/// The attribute order of a class, first the most important. An empty list goes back to the
/// order by relevance.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AttributeOrder {
    attribute_ids: Vec<Uuid>,
}

pub(super) async fn put_order(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(key): Path<String>,
    command: std::result::Result<Json<Object<AttributeOrder>>, JsonRejection>,
) -> Result<Json<AttributeOrder>> {
    let id = id(&key)?;
    let order = body(command)?;
    let class: Record<Class> = read(
        &collection(store.database(), CURRENT_CLASSES),
        scope,
        id,
        None,
    )
    .await?
    .ok_or(Rejection::Missing)?;
    let known: HashSet<Uuid> = class.body.attribute_ids().collect();
    let chosen: HashSet<Uuid> = order.attribute_ids.iter().copied().collect();
    if chosen.len() != order.attribute_ids.len() || !chosen.is_subset(&known) {
        return Err(Rejection::Invalid(
            "The order names an attribute twice or one the class does not have",
        ));
    }
    set_attribute_order(&store, scope, id, order.clone()).await?;
    Ok(Json(order))
}

/// The recorded values of a text or number while they are few enough to choose from, in order.
fn listed(row: Option<&Document>, numeric: bool) -> Option<Vec<Count>> {
    let mut values: Vec<(f64, String, Count)> = rows(row?, "values")
        .filter_map(|entry| {
            let value = match entry.get("v")? {
                Bson::String(text) => Value::from(text.clone()),
                Bson::Int32(n) => Value::from(*n),
                Bson::Int64(n) => Value::from(*n),
                _ => return None,
            };
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            // Only for sorting; the value itself stays exact.
            let place = if numeric { text.parse().ok()? } else { 0.0 };
            let count = count(entry.get("n"));
            Some((place, text, Count { value, count }))
        })
        .collect();
    if values.is_empty() || i32::try_from(values.len()).ok()? > MAX_LISTED_VALUES {
        return None;
    }
    values.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Some(values.into_iter().map(|(_, _, count)| count).collect())
}

fn hidden(definition: &Attribute, headers: &HeaderMap) -> bool {
    (definition.is_boolean() && !accepts_boolean(headers))
        || (definition.is_multi_select() && !accepts_multi_select(headers))
        || (definition.has_range() && !accepts_range(headers))
}

fn criteria(query: Option<String>) -> Result<super::model::CatalogFilter> {
    let items: Vec<Object<Criterion>> = match query {
        None => Vec::new(),
        Some(json) if json.len() <= 8192 => {
            serde_json::from_str(&json).map_err(|_| Rejection::BadQuery)?
        }
        Some(_) => return Err(Rejection::BadQuery),
    };
    criteria_filter(items.into_iter().map(|Object(item)| item).collect())
}

pub(super) async fn facets(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    query: std::result::Result<Query<FacetQuery>, QueryRejection>,
) -> Result<Json<Facets>> {
    let class = exact_path(path)?;
    let Query(query) = query.map_err(|_| Rejection::BadQuery)?;
    let narrowed = query.criteria.is_some();
    let filters = criteria(query.criteria)?;
    let record: Record<Class> = read(
        &collection(store.database(), CLASSES),
        scope,
        class.0,
        Some(class.1),
    )
    .await?
    .ok_or(Rejection::Missing)?;
    validate_filters(&store, scope, class, &filters, &headers).await?;

    let definitions = attributes(&store, scope, record.body.attribute_ids()).await?;
    let result = facet_counts(&store, scope, class, &filters).await?;
    // The relevance describes the class, so it stays the same while a person narrows the list.
    let whole = if narrowed {
        Some(facet_counts(&store, scope, class, &criteria(None)?).await?)
    } else {
        None
    };
    let whole = whole.as_ref().unwrap_or(&result);
    let class_articles = rows(whole, "total")
        .next()
        .map_or(0, |row| count(row.get("n")));
    let class_recorded = by_attribute(whole, "recorded");
    let spread = by_attribute(whole, "spread");
    let order: Vec<Uuid> = read::<AttributeOrder>(
        &collection(store.database(), ATTRIBUTE_ORDERS),
        scope,
        class.0,
        None,
    )
    .await?
    .map(|record| record.body.attribute_ids)
    .unwrap_or_default();
    let articles = rows(&result, "total")
        .next()
        .map_or(0, |row| count(row.get("n")));
    let recorded = by_attribute(&result, "recorded");
    let numeric = by_attribute(&result, "numeric");
    let few = by_attribute(&result, "few");
    let scalar = pairs(&result, "scalar");
    let choices = pairs(&result, "choices");

    let mut summary = Vec::new();
    for (id, required) in record.body.slots() {
        let definition = definitions
            .get(&id)
            .ok_or_else(|| mongodb::error::Error::custom("Missing published attribute"))?;
        if hidden(definition, &headers) {
            continue;
        }
        let key = id.to_string();
        let seen = recorded.get(&key).map_or(0, |row| count(row.get("n")));
        let of_class = |source: &HashMap<String, Document>| {
            source.get(&key).map_or(0, |row| count(row.get("n")))
        };
        let mut facet = Facet {
            attribute_id: id,
            name: definition.name.clone(),
            kind: "text",
            required,
            recorded: seen,
            unknown: articles.saturating_sub(seen),
            relevance: relevance(
                class_articles,
                of_class(&class_recorded),
                of_class(&spread),
                matches!(definition.facet_kind(), FacetKind::Text),
            ),
            unit: None,
            min: None,
            max: None,
            values: None,
        };
        let tally = |source: &HashMap<(String, String), u64>, value: &str| Count {
            value: Value::from(value),
            count: source
                .get(&(key.clone(), value.to_owned()))
                .copied()
                .unwrap_or(0),
        };
        match definition.facet_kind() {
            FacetKind::Text => facet.values = listed(few.get(&key), false),
            FacetKind::Boolean => {
                facet.kind = "boolean";
                facet.values = Some(
                    [true, false]
                        .into_iter()
                        .map(|flag| Count {
                            value: Value::from(flag),
                            count: scalar
                                .get(&(key.clone(), flag.to_string()))
                                .copied()
                                .unwrap_or(0),
                        })
                        .collect(),
                );
            }
            FacetKind::Enum(allowed) => {
                facet.kind = "enum";
                facet.values = Some(allowed.iter().map(|value| tally(&scalar, value)).collect());
            }
            FacetKind::MultiSelect(allowed) => {
                facet.kind = "multi_select";
                facet.values = Some(allowed.iter().map(|value| tally(&choices, value)).collect());
            }
            FacetKind::Integer | FacetKind::Decimal(_) => {
                let bound = |field: &str| {
                    let text = numeric.get(&key)?.get_str(field).ok()?;
                    if matches!(definition.facet_kind(), FacetKind::Integer) {
                        text.parse::<i64>().ok().map(Value::from)
                    } else {
                        Some(Value::from(text))
                    }
                };
                facet.min = bound("min");
                facet.max = bound("max");
                facet.values = listed(few.get(&key), true);
                if let FacetKind::Decimal(unit) = definition.facet_kind() {
                    facet.kind = "decimal";
                    facet.unit = Some(unit.to_owned());
                } else {
                    facet.kind = "integer";
                }
            }
        }
        summary.push(facet);
    }
    // Stable: attributes of equal relevance keep the order of the class.
    summary.sort_by_key(|facet| {
        let place = order
            .iter()
            .position(|id| *id == facet.attribute_id)
            .unwrap_or(usize::MAX);
        (place, std::cmp::Reverse(facet.relevance))
    });
    Ok(Json(Facets {
        class_id: class.0,
        class_revision: class.1,
        articles,
        ordered_by_hand: !order.is_empty(),
        attributes: summary,
    }))
}

#[cfg(test)]
mod tests {
    use super::relevance;

    #[test]
    fn relevance_favours_recorded_values_that_differ() {
        // Four values spread evenly over all 100 articles.
        assert_eq!(relevance(100, 100, 4 * 25 * 25, false), 75);
        // Everyone has the same value: nothing to narrow.
        assert_eq!(relevance(100, 100, 100 * 100, false), 0);
        // Recorded for half of the articles only.
        assert_eq!(relevance(100, 50, 2 * 25 * 25, false), 25);
        // A free text that differs everywhere counts half.
        assert_eq!(relevance(100, 100, 100, true), 49);
        assert_eq!(relevance(0, 0, 0, false), 0);
    }
}
