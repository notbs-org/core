use super::{
    Rejection, Result,
    discovery::{Page, page_position},
    exact_path,
    model::{
        Assignment, Attribute, CatalogFilter, Class, Nominal, Object, Predicate, valid_choice_id,
    },
    repository::{ATTRIBUTES, CLASSES, Record, collection, list_assigned, read},
    require_boolean_opt_in, require_multi_select_opt_in,
};
use crate::{
    article_pack_rules::article_id,
    domain::{ArticleSummary, Scope, validate_article_name},
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::HeaderMap,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogQuery {
    criteria: Option<String>,
    after: Option<String>,
    limit: Option<u8>,
}

#[derive(Deserialize)]
pub(super) struct Criterion {
    attribute_id: String,
    #[serde(flatten)]
    predicate: Predicate,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MultiSelect {
    MultiSelect,
}

/// Contains one choice of a multi-select slot; only valid as the single criterion.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contains {
    attribute_id: String,
    #[serde(rename = "type")]
    _kind: MultiSelect,
    value: String,
}

impl CatalogQuery {
    fn filters(self) -> Result<CatalogFilter> {
        let Some(json) = self.criteria else {
            return Ok(CatalogFilter::Criteria(Vec::new()));
        };
        if json.len() > 8192 {
            return Err(Rejection::BadQuery);
        }
        if let Ok([Object(contains)]) = serde_json::from_str::<[Object<Contains>; 1]>(&json) {
            let attribute = article_id(&contains.attribute_id).ok_or(Rejection::BadQuery)?;
            if !valid_choice_id(&contains.value) {
                return Err(Rejection::BadQuery);
            }
            return Ok(CatalogFilter::Contains {
                attribute,
                choice: contains.value,
            });
        }
        let criteria: Vec<Object<Criterion>> =
            serde_json::from_str(&json).map_err(|_| Rejection::BadQuery)?;
        if criteria.is_empty() {
            return Err(Rejection::BadQuery);
        }
        criteria_filter(
            criteria
                .into_iter()
                .map(|Object(criterion)| criterion)
                .collect(),
        )
    }
}

pub(super) fn criteria_filter(criteria: Vec<Criterion>) -> Result<CatalogFilter> {
    if criteria.len() > 4 {
        return Err(Rejection::BadQuery);
    }
    let mut filters = Vec::with_capacity(criteria.len());
    for Criterion {
        attribute_id,
        predicate,
    } in criteria
    {
        let id = article_id(&attribute_id).ok_or(Rejection::BadQuery)?;
        if filters.iter().any(|(seen, _)| *seen == id) {
            return Err(Rejection::BadQuery);
        }
        match &predicate {
            Predicate::Exact(Nominal::Text { value } | Nominal::Enum { value }) => {
                validate_article_name(value).map_err(|_| Rejection::BadQuery)?;
            }
            Predicate::Exact(Nominal::MultiSelect { .. }) => return Err(Rejection::BadQuery),
            _ => {}
        }
        filters.push((id, predicate));
    }
    filters.sort_unstable_by_key(|(id, _)| *id);
    Ok(CatalogFilter::Criteria(filters))
}

#[derive(Serialize)]
pub(super) struct Match {
    #[serde(flatten)]
    pub(super) article: ArticleSummary,
    pub(super) assignment_revision: i32,
}

async fn filter_definition(
    store: &Store,
    scope: Scope,
    class: &Class,
    id: Uuid,
) -> Result<Attribute> {
    if !class.attribute_ids().any(|slot| slot == id) {
        return Err(Rejection::Invalid(
            "Attribute does not belong to this class revision",
        ));
    }
    let definition: Record<Attribute> = read(
        &collection(store.database(), ATTRIBUTES),
        scope,
        id,
        Some(1),
    )
    .await?
    .ok_or_else(|| mongodb::error::Error::custom("Missing published attribute"))?;
    Ok(definition.body)
}

pub(super) async fn list_articles(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    query: std::result::Result<Query<CatalogQuery>, QueryRejection>,
) -> Result<Json<Page<Match>>> {
    let (class_id, revision) = exact_path(path)?;
    let Query(query) = query.map_err(|_| Rejection::BadQuery)?;
    let (after, limit) = page_position(query.after.as_deref(), query.limit)?;
    let filters = query.filters()?;
    let class = (class_id, revision);
    validate_filters(&store, scope, class, &filters, &headers).await?;
    let (rows, next_after) =
        list_assigned(&store, scope, class, &filters, after, limit.into()).await?;
    let items = summaries(&store, scope, rows).await?;
    Ok(Json(Page { items, next_after }))
}

pub(super) async fn validate_filters(
    store: &Store,
    scope: Scope,
    (class_id, revision): (Uuid, i32),
    filters: &CatalogFilter,
    headers: &HeaderMap,
) -> Result<()> {
    let class: Record<Class> = read(
        &collection(store.database(), CLASSES),
        scope,
        class_id,
        Some(revision),
    )
    .await?
    .ok_or(Rejection::Missing)?;
    match filters {
        CatalogFilter::Criteria(criteria) => {
            require_boolean_opt_in(
                headers,
                criteria.iter().any(|(_, predicate)| {
                    matches!(predicate, Predicate::Exact(Nominal::Boolean { .. }))
                }),
            )?;
            for (id, predicate) in criteria {
                let definition = filter_definition(store, scope, &class.body, *id).await?;
                match predicate {
                    Predicate::Exact(nominal) if !definition.compatible_nominal(nominal) => {
                        return Err(Rejection::Invalid(
                            "Incompatible nominal value, type or unit",
                        ));
                    }
                    Predicate::Interval(interval) if !definition.compatible_interval(interval) => {
                        return Err(Rejection::Invalid("Invalid interval bounds, type or unit"));
                    }
                    _ => {}
                }
            }
        }
        CatalogFilter::Contains { attribute, choice } => {
            require_multi_select_opt_in(headers, true)?;
            let definition = filter_definition(store, scope, &class.body, *attribute).await?;
            if !definition.allows_choice(choice) {
                return Err(Rejection::Invalid(
                    "Incompatible multi-select choice or type",
                ));
            }
        }
    }
    Ok(())
}

pub(super) async fn summaries(
    store: &Store,
    scope: Scope,
    rows: Vec<Record<Assignment>>,
) -> Result<Vec<Match>> {
    let mut articles = store
        .article_summaries(scope, rows.iter().map(|row| row.id))
        .await?;
    rows.into_iter()
        .map(|row| {
            let article = articles
                .remove(&row.id)
                .ok_or_else(|| mongodb::error::Error::custom("Missing classified Article"))?;
            Ok(Match {
                article,
                assignment_revision: row.revision,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classification::model::Interval;
    use serde_json::json;

    #[test]
    fn criteria_keep_exact_values_and_intervals_distinct() {
        let integer = Uuid::new_v4();
        let decimal = Uuid::new_v4();
        let query = serde_json::from_value::<CatalogQuery>(json!({
            "criteria": json!([
                {"attribute_id": integer, "type": "integer", "value": 0},
                {"attribute_id": decimal, "type": "decimal_interval", "min": "9.999999", "max": "10", "unit": "G"},
            ]).to_string()
        }))
        .unwrap();
        let Ok(CatalogFilter::Criteria(criteria)) = query.filters() else {
            panic!("expected both catalog criteria");
        };
        assert_eq!(criteria.len(), 2);
        assert!(criteria.iter().any(|(id, predicate)| {
            *id == integer && matches!(predicate, Predicate::Exact(Nominal::Integer { value: 0 }))
        }));
        assert!(criteria.iter().any(|(id, predicate)| {
            *id == decimal
                && matches!(
                    predicate,
                    Predicate::Interval(Interval::Decimal { min, max, unit })
                        if min.as_deref() == Some("9.999999") && max.as_deref() == Some("10") && unit == "G"
                )
        }));
    }

    #[test]
    fn one_criterion_of_any_kind_is_a_filter() {
        let id = Uuid::new_v4();
        let query = |criteria: serde_json::Value| CatalogQuery {
            criteria: Some(criteria.to_string()),
            after: None,
            limit: None,
        };
        let text = query(json!([{"attribute_id": id, "type": "text", "value": "M8"}]));
        assert!(
            matches!(text.filters(), Ok(CatalogFilter::Criteria(criteria)) if criteria.len() == 1)
        );
        let contains =
            query(json!([{"attribute_id": id, "type": "multi_select", "value": "oiled"}]));
        assert!(matches!(
            contains.filters(),
            Ok(CatalogFilter::Contains { attribute, choice }) if attribute == id && choice == "oiled"
        ));
        for bad in [
            json!([]),
            json!([{"attribute_id": id, "type": "multi_select", "value": "Oiled"}]),
            json!([{"attribute_id": id, "type": "multi_select", "values": ["oiled"]}]),
            json!([
                {"attribute_id": id, "type": "multi_select", "value": "oiled"},
                {"attribute_id": Uuid::new_v4(), "type": "text", "value": "M8"},
            ]),
        ] {
            assert!(matches!(query(bad).filters(), Err(Rejection::BadQuery)));
        }
    }

    #[test]
    fn interval_criteria_reject_duplicate_and_unexpected_fields() {
        let id = Uuid::new_v4();
        for fields in [r#""max":1,"max":2"#, r#""max":1,"value":0"#] {
            let query = CatalogQuery {
                criteria: Some(format!(
                    r#"[{{"attribute_id":"{id}","type":"integer_interval","min":0,{fields}}}]"#
                )),
                after: None,
                limit: None,
            };
            assert!(matches!(query.filters(), Err(Rejection::BadQuery)));
        }
    }
}
