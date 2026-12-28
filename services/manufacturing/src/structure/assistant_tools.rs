//! The assistant's typed read tools over released BOM structures: which assemblies contain an
//! article, and what an assembly consists of. They run the same where-used and explosion reads
//! as the API, with the caller's own credentials.
use super::{Api, Reply, explosion, model::times, plausibility, where_used};
use crate::{App, PLAN_READ};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nabs_assistant_tools::{
    CATALOG_PATH, Catalog, Column, ColumnType, Param, ParamType, Spec, Table, quantity,
};
use nabs_identity::Denial;
use nabs_values::Quantity;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn sku_param() -> Param {
    Param::new("sku", ParamType::Text, "The SKU of the article").required()
}

fn revision_param() -> Param {
    Param::new(
        "revision",
        ParamType::Text,
        "The version, for example v1.1, or draft for the one being written; without it the \
         released version that applies today",
    )
}

fn where_used_spec() -> Spec {
    Spec {
        name: "bom_where_used".into(),
        description: "Which assemblies and machines contain an article in their released bill \
                      of materials, and how much of it each one needs: quantity is the \
                      whole need with every sub-assembly inside; direct_quantity is what its own \
                      list names. Never add the two or the rows: they contain each other."
            .into(),
        permission: PLAN_READ.into(),
        kind: "article".into(),
        parameters: vec![
            sku_param(),
            Param::new(
                "level",
                ParamType::Choice,
                "all (default): every assembly that contains it; direct: only those that list \
                 it; top_level: only the finished products",
            )
            .choices(&["all", "direct", "top_level"]),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("revision", "Version", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("relation", "Relation", ColumnType::Text),
            Column::new("direct_quantity", "Directly in it", ColumnType::Quantity),
            Column::new("quantity", "Whole need per piece", ColumnType::Quantity),
        ],
    }
}

fn components_spec() -> Spec {
    Spec {
        name: "bom_components".into(),
        description: "What an assembly or machine consists of according to its released bill \
                      of materials, with the quantity per piece."
            .into(),
        permission: PLAN_READ.into(),
        kind: "article".into(),
        parameters: vec![
            sku_param(),
            revision_param(),
            Param::new(
                "level",
                ParamType::Choice,
                "direct (default): the lines of its own bill of materials; materials: every \
                 part to buy over all levels",
            )
            .choices(&["direct", "materials"]),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("revision", "Version", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("quantity", "Quantity per piece", ColumnType::Quantity),
        ],
    }
}

fn plausibility_spec() -> Spec {
    Spec {
        name: "bom_plausibility".into(),
        description: "Whether a bill of materials is plausible, compared with the closest \
                      reference version of its family: missing, extra or replaced parts, \
                      quantities far off, price and material cost differences, parts without \
                      price or supplier. Explain and prioritise only these findings, as a \
                      suggestion for a person to check."
            .into(),
        permission: PLAN_READ.into(),
        kind: "article".into(),
        parameters: vec![sku_param(), revision_param()],
        columns: vec![
            Column::new("severity", "Severity", ColumnType::Text),
            Column::new("finding", "Finding", ColumnType::Text),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("quantity", "Quantity per piece", ColumnType::Quantity),
            Column::new(
                "reference_quantity",
                "Reference quantity",
                ColumnType::Quantity,
            ),
            Column::new("change", "Change in percent", ColumnType::Text),
            Column::new("reference", "Reference", ColumnType::Text),
            Column::new("suggestion", "Suggestion", ColumnType::Text),
        ],
    }
}

fn specs() -> [Spec; 3] {
    [where_used_spec(), components_spec(), plausibility_spec()]
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(CATALOG_PATH, get(catalog))
        .route("/v1/assistant/tools/{name}", post(run))
}

/// The tools the caller may run in the requested scope.
async fn catalog(State(app): State<App>, headers: HeaderMap) -> Reply<Json<Catalog>> {
    let mut tools = Vec::new();
    for spec in specs() {
        match app.auth.authorize(&headers, &spec.permission) {
            Ok(_) => tools.push(spec),
            Err(Denial::Forbidden) => {}
            Err(denial) => return Err(Denial::scoped_http_status(denial).into()),
        }
    }
    Ok(Json(Catalog { tools }))
}

async fn run(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(spec) = specs().into_iter().find(|spec| spec.name == name) else {
        return Api::not_found("Unknown assistant tool").into_response();
    };
    if let Err(denial) = app.auth.authorize(&headers, &spec.permission) {
        return Api::from(Denial::scoped_http_status(denial)).into_response();
    }
    let invalid = |detail: &'static str| {
        Api::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_arguments",
            detail,
        )
        .into_response()
    };
    let Ok(arguments) = serde_json::from_slice::<Value>(&body) else {
        return invalid("Arguments must be a JSON object");
    };
    let arguments = match spec.arguments(&arguments) {
        Ok(arguments) => arguments,
        Err(detail) => return invalid(detail),
    };
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let sku = text("sku").unwrap_or_default().to_ascii_uppercase();
    if !crate::bom::valid_sku(&sku) {
        return invalid("Invalid SKU");
    }
    let revision = text("revision").map(|revision| {
        Some(revision.to_ascii_lowercase())
            .filter(|label| label == crate::bom::DRAFT || crate::bom::numbers(label).is_some())
            .unwrap_or_else(|| revision.to_ascii_uppercase())
    });
    if revision
        .as_deref()
        .is_some_and(|revision| !crate::bom::valid_revision(revision))
    {
        return invalid("Invalid version");
    }
    let rows = if spec.name == "bom_plausibility" {
        let revision = match revision {
            Some(revision) => revision,
            None => {
                let Ok(scope) = super::require(&app, &headers, PLAN_READ) else {
                    return Api::from(StatusCode::FORBIDDEN).into_response();
                };
                let today = super::today();
                match explosion::released(&app, scope, &sku, None, Some(&today)).await {
                    Ok(document) => document.revision,
                    Err(error) => return error.into_response(),
                }
            }
        };
        match plausibility::check(State(app), Path((sku, revision)), headers, Bytes::new()).await {
            Ok(Json(report)) => findings(&value(&report)),
            Err(error) => return error.into_response(),
        }
    } else if spec.name == "bom_where_used" {
        let Ok(uri) = "/?mode=paths&limit=100".parse::<Uri>() else {
            return invalid("Invalid SKU");
        };
        match where_used::list(State(app), Path(sku), headers, uri).await {
            Ok(Json(usage)) => using(&value(&usage), text("level").as_deref()),
            Err(error) => return error.into_response(),
        }
    } else {
        let level = text("level");
        let view = if level.as_deref() == Some("materials") {
            "summary"
        } else {
            "tree"
        };
        let today = super::today();
        let pin = revision.map_or_else(String::new, |revision| format!("&revision={revision}"));
        let Ok(uri) = format!("/?sku={sku}&view={view}&as_of={today}{pin}").parse::<Uri>() else {
            return invalid("Invalid SKU");
        };
        match explosion::explode_revision(State(app), headers, uri).await {
            Ok(Json(exploded)) => parts(&value(&exploded), view),
            Err(error) => return error.into_response(),
        }
    };
    let total = rows.len() as u64;
    Json(Table::new(&spec, arguments, rows, total)).into_response()
}

fn value(item: &impl Serialize) -> Value {
    serde_json::to_value(item).unwrap_or_default()
}

fn row(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(cells) => cells.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        _ => Map::new(),
    }
}

/// How much of the article one piece of the first assembly takes along `steps`.
fn along(steps: &[Value]) -> Option<Quantity> {
    let mut taken: Option<Quantity> = None;
    for step in steps {
        let next: Quantity = serde_json::from_value(step["quantity"].clone()).ok()?;
        taken = Some(match taken {
            Some(taken) => Quantity::new(times(&taken.value, &next.value)?, next.unit),
            None => next,
        });
    }
    taken
}

fn sum(total: Option<Quantity>, more: &Quantity) -> Option<Quantity> {
    match total {
        Some(total) => total.checked_add(more).ok(),
        None => Some(more.clone()),
    }
}

fn shown(amount: &Quantity) -> Value {
    quantity(&amount.value.to_string(), amount.unit.as_str())
}

/// Every assembly on a path to the article, with how much of the article one piece of it needs
/// over all its paths.
fn using(usage: &Value, level: Option<&str>) -> Vec<Map<String, Value>> {
    #[derive(Default)]
    struct Found {
        name: String,
        direct: bool,
        top: bool,
        total: Option<Quantity>,
        /// What its own list names, without what is inside its sub-assemblies.
        own: Option<Quantity>,
        /// The ways down from this assembly to the article, each counted once.
        below: BTreeSet<String>,
    }
    let mut found: BTreeMap<(String, String), Found> = BTreeMap::new();
    for path in usage["items"].as_array().into_iter().flatten() {
        let steps = path["steps"].as_array().cloned().unwrap_or_default();
        let last = steps.len().saturating_sub(1);
        for (index, step) in steps.iter().enumerate() {
            let below: Vec<&str> = steps[index..]
                .iter()
                .map(|step| step["identifier"].as_str().unwrap_or_default())
                .collect();
            let Some(taken) = along(&steps[index..]) else {
                continue;
            };
            let key = (
                step["sku"].as_str().unwrap_or_default().to_owned(),
                step["revision"].as_str().unwrap_or_default().to_owned(),
            );
            let entry = found.entry(key).or_default();
            entry.name = step["name"].as_str().unwrap_or_default().to_owned();
            entry.direct |= index == last;
            entry.top |= index == 0;
            if entry.below.insert(below.join(">")) {
                entry.total = sum(entry.total.take(), &taken);
                if index == last {
                    entry.own = sum(entry.own.take(), &taken);
                }
            }
        }
    }
    found
        .into_iter()
        .filter(|(_, found)| match level {
            Some("direct") => found.direct,
            Some("top_level") => found.top,
            _ => true,
        })
        .map(|((sku, revision), found)| {
            row(json!({
                "sku": sku,
                "revision": revision,
                "name": found.name,
                "relation": if found.direct { "direct" } else { "indirect" },
                "direct_quantity": found.own.as_ref().map(shown),
                "quantity": found.total.as_ref().map(shown),
            }))
        })
        .collect()
}

fn parts(exploded: &Value, view: &str) -> Vec<Map<String, Value>> {
    let list = if view == "summary" {
        &exploded["materials"]
    } else {
        &exploded["tree"]
    };
    list.as_array()
        .into_iter()
        .flatten()
        .map(|part| {
            row(json!({
                "sku": part["sku"],
                "revision": part["revision"],
                "name": part["name"],
                "quantity": quantity(
                    part["quantity"].as_str().unwrap_or_default(),
                    part["unit"].as_str().unwrap_or_default(),
                ),
            }))
        })
        .collect()
}

/// One row per finding, with the reference it compares with. A part without a price and without
/// a supplier is one row.
fn findings(report: &Value) -> Vec<Map<String, Value>> {
    let reference = report["reference"]["identifier"].clone();
    let amount = |key: &str, unit: &str, finding: &Value| {
        let evidence = &finding["evidence"];
        Some(quantity(evidence[key].as_str()?, evidence[unit].as_str()?))
    };
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for finding in report["findings"].as_array().into_iter().flatten() {
        if finding["code"] == "no_supplier"
            && let Some(row) = rows
                .iter_mut()
                .find(|row| row["finding"] == "no_price" && row.get("sku") == finding.get("sku"))
        {
            row.insert("finding".into(), json!("no_price_no_supplier"));
            let both = [&row["suggestion"], &finding["suggestion"]]
                .map(|text| text.as_str().unwrap_or_default())
                .join(" ");
            row.insert("suggestion".into(), json!(both));
            continue;
        }
        rows.push(row(json!({
            "severity": finding["severity"],
            "finding": finding["code"],
            "sku": finding["sku"],
            "name": finding["name"],
            "quantity": amount("quantity", "unit", finding),
            "reference_quantity": amount("reference_quantity", "reference_unit", finding),
            "change": finding["evidence"]["percent"],
            "reference": reference,
            "suggestion": finding["suggestion"],
        })));
    }
    if report["costs_withheld"] == true {
        rows.push(row(json!({
            "severity": "info",
            "finding": "prices_withheld",
            "reference": reference,
            "suggestion": "Prices and material cost were not checked: the person may not see \
                           purchase prices.",
        })));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_valid() {
        for spec in specs() {
            assert!(spec.valid(), "{}", spec.name);
        }
    }

    #[test]
    fn many_findings_are_cut_and_counted_never_refused() {
        let report = |parts: usize| {
            let findings: Vec<Value> = (0..parts)
                .flat_map(|n| {
                    ["no_price", "no_supplier"].map(|code| {
                        json!({"severity": "warning", "code": code, "sku": format!("P-{n}"),
                            "name": "Synthetic part", "evidence": {}, "suggestion": code})
                    })
                })
                .collect();
            json!({"reference": null, "findings": findings})
        };
        let rows = findings(&report(82));
        assert_eq!(rows.len(), 82);
        assert_eq!(rows[81]["finding"], "no_price_no_supplier");
        assert_eq!(rows[81]["suggestion"], "no_price no_supplier");
        let mut hidden = report(1);
        hidden["costs_withheld"] = json!(true);
        assert_eq!(findings(&hidden)[1]["finding"], "prices_withheld");
        let rows = findings(&report(130));
        let table = Table::new(&plausibility_spec(), Map::new(), rows, 130);
        assert_eq!((table.rows.len(), table.total), (100, 130));
    }

    #[test]
    fn where_used_sums_every_path_per_assembly() {
        let step = |sku: &str, pieces: u32| json!({"sku": sku, "revision": "A", "identifier": format!("{sku}/A"), "name": sku, "pieces": pieces, "quantity": {"value": pieces.to_string(), "unit": "EA"}});
        let usage = json!({"items": [
            {"steps": [step("M-1", 2), step("SUB-1", 3)]},
            {"steps": [step("M-1", 1)]},
            {"steps": [step("M-2", 4)]},
            {"steps": [step("M-3", 1), step("SUB-1", 3)]},
        ]});
        let rows = using(&usage, None);
        let get = |sku: &str| rows.iter().find(|row| row["sku"] == sku).cloned().unwrap();
        assert_eq!(get("M-1")["quantity"], quantity("7", "EA"));
        assert_eq!(get("M-1")["direct_quantity"], quantity("1", "EA"));
        assert_eq!(get("M-1")["relation"], "direct");
        assert_eq!(get("SUB-1")["quantity"], quantity("3", "EA"));
        assert_eq!(using(&usage, Some("top_level")).len(), 3);
        assert_eq!(using(&usage, Some("direct")).len(), 3);

        let mut cable = step("SUB-1", 1);
        cable["quantity"] = json!({"value": "2.35", "unit": "M"});
        let usage = json!({"items": [{"steps": [step("M-1", 3), cable]}]});
        let rows = using(&usage, None);
        assert_eq!(rows[0]["quantity"], quantity("7.05", "M"));
        assert!(!rows[0].contains_key("direct_quantity"));
        assert_eq!(rows[1]["direct_quantity"], quantity("2.35", "M"));
    }
}
