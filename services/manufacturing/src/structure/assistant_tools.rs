//! The assistant's typed read tools over released BOM structures: which assemblies contain an
//! article, and what an assembly consists of. They run the same where-used and explosion reads
//! as the API, with the caller's own credentials.
use super::{Api, Reply, explosion, model::times, plausibility, where_used};
use crate::{
    App, PLAN_READ,
    workload::{self, Kind, Workload},
};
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
use nabs_values::{Decimal, Quantity};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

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
            Column::new("reference_cost", "Cost in the reference", ColumnType::Money),
            Column::new("reference", "Reference", ColumnType::Text),
            Column::new("suggestion", "Suggestion", ColumnType::Text),
        ],
    }
}

fn workload_spec() -> Spec {
    Spec {
        name: "machine_workload".into(),
        description: "How full the machine groups are per week: the hours they have, the hours \
                      the customer orders need and the hours open quotations would need on top. \
                      Over 100 percent the group is overbooked. Answers where it gets tight, \
                      which week still has room, in which shifts a group works, which machines stand \
                      still and on which holidays the company is closed."
            .into(),
        permission: workload::READ.into(),
        kind: "machine_group".into(),
        parameters: vec![
            Param::new(
                "group",
                ParamType::Text,
                "Part of the name of a machine group",
            ),
            Param::new(
                "weeks",
                ParamType::Integer,
                "How many weeks from this one on, 1 to 26; 8 without it",
            ),
        ],
        columns: vec![
            Column::new("group", "Machine group", ColumnType::Text),
            Column::new("week", "Week from", ColumnType::Date),
            Column::new("capacity", "Hours available", ColumnType::Quantity),
            Column::new("orders", "Hours for orders", ColumnType::Quantity),
            Column::new("quotations", "Hours for quotations", ColumnType::Quantity),
            Column::new("shifts", "Shifts", ColumnType::Text),
            Column::new("standing", "Standing still", ColumnType::Text),
            Column::new("closed", "Company closed", ColumnType::Text),
            Column::new("percent", "Orders in percent", ColumnType::Number),
            Column::new(
                "percent_with_quotations",
                "With quotations in percent",
                ColumnType::Number,
            ),
        ],
    }
}

fn steps_spec() -> Spec {
    Spec {
        name: "order_work_steps".into(),
        description: "The work steps of open customer orders and quotations on the machine \
                      groups, with open hours, when each is planned, what began or is done, and whether \
                      the order is ready before its delivery date, behind the orders due \
                      earlier. At risk: a week with its work is over 100 percent. Asked for one \
                      quotation, the note says what would bring it in time and who would wait."
            .into(),
        permission: workload::READ.into(),
        kind: "order".into(),
        parameters: vec![
            Param::new(
                "order",
                ParamType::Text,
                "Number of an order or quotation, or part of the customer's name",
            ),
            Param::new(
                "group",
                ParamType::Text,
                "Part of the name of a machine group",
            ),
            Param::new(
                "late",
                ParamType::Choice,
                "yes: only orders that are not ready in time or at risk",
            )
            .choices(&["yes"]),
        ],
        columns: vec![
            Column::new("number", "Number", ColumnType::Text),
            Column::new("order_id", "Order ID", ColumnType::Id),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("step", "Step", ColumnType::Text),
            Column::new("group", "Machine group", ColumnType::Text),
            Column::new("hours", "Hours", ColumnType::Quantity),
            Column::new("from", "From", ColumnType::Date),
            Column::new("to", "To", ColumnType::Date),
            Column::new("begun", "Begun", ColumnType::Date),
            Column::new("done", "Done", ColumnType::Text),
            Column::new("ready", "Ready", ColumnType::Date),
            Column::new("delivery_date", "Delivery date", ColumnType::Date),
            Column::new("late", "Too late", ColumnType::Text),
            Column::new("waits_at", "Waits at", ColumnType::Text),
        ],
    }
}

fn specs() -> [Spec; 5] {
    [
        where_used_spec(),
        components_spec(),
        plausibility_spec(),
        workload_spec(),
        steps_spec(),
    ]
}

/// Machine groups are an extra; a company without any is not offered tools about them.
fn about_machines(spec: &Spec) -> bool {
    spec.permission == workload::READ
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
            Ok(scope) => {
                if !about_machines(&spec) || workload::used(&app, scope).await? {
                    tools.push(spec);
                }
            }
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
    let scope = match app.auth.authorize(&headers, &spec.permission) {
        Ok(scope) => scope,
        Err(denial) => return Api::from(Denial::scoped_http_status(denial)).into_response(),
    };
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
    if about_machines(&spec) {
        let weeks = arguments.get("weeks").and_then(Value::as_u64).unwrap_or(8);
        if !(1..=26).contains(&weeks) {
            return invalid("weeks must be 1 to 26");
        }
        let asked = workload::Asked {
            weeks: u32::try_from(weeks).ok(),
            quotation: None,
        };
        let load = match workload::read(&app, &headers, scope, asked).await {
            Ok(load) => load,
            Err(error) => return error.into_response(),
        };
        let (group, order) = (text("group"), text("order"));
        let rows = if spec.name == "machine_workload" {
            machine_weeks(&load, group.as_deref())
        } else {
            let late = text("late").is_some();
            work_steps(&load, order.as_deref(), group.as_deref(), late)
        };
        let total = rows.len() as u64;
        let mut table = Table::new(&spec, arguments, rows, total);
        table.note = (load.relief.first()).and_then(|best| best.told(&load));
        if let Some(id) = one_quotation(&load, order.as_deref())
            && let Ok(Some(told)) = workload::promise::told(&app, &headers, scope, id).await
        {
            table.note = Some(told);
        }
        return Json(table).into_response();
    }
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
    let mut note = None;
    let mut checked = None;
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
        let pin = (sku, revision);
        checked = Some(pin.clone());
        match plausibility::check(State(app), Path(pin), headers, Bytes::new()).await {
            Ok(Json(report)) => {
                let report = value(&report);
                let rows = findings(&report);
                note = Some(findings_note(&report, &rows));
                rows
            }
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
    let mut table = Table::new(&spec, arguments, rows, total);
    table.note = note;
    if let Some((sku, revision)) = checked {
        // Without a version the one in use was checked: the answer links to it.
        table.query.arguments.insert("sku".into(), sku.into());
        (table.query.arguments).insert("revision".into(), revision.into());
    }
    Json(table).into_response()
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
            "reference_cost": finding["evidence"]["reference_cost"],
            "reference": reference,
            "suggestion": finding["suggestion"],
        })));
    }
    if report["costs_withheld"] == true {
        // First, so that it is not cut off behind many findings.
        let withheld = row(json!({
            "severity": "info",
            "finding": "prices_withheld",
            "reference": reference,
            "suggestion": "Prices and material cost were not checked: the person may not see \
                           purchase prices.",
        }));
        rows.insert(0, withheld);
    }
    rows
}

/// Whether prices were checked, whether there was a reference, and how many findings there are
/// of each severity and of each kind. The assistant keeps the first 300 characters.
fn findings_note(report: &Value, rows: &[Map<String, Value>]) -> String {
    let count = |key: &str| {
        let mut counted: Vec<(String, usize)> = Vec::new();
        for word in rows
            .iter()
            .filter(|row| row["finding"] != "prices_withheld")
            .map(|row| row.get(key).and_then(Value::as_str).unwrap_or_default())
        {
            match counted.iter_mut().find(|(known, _)| known == word) {
                Some((_, count)) => *count += 1,
                None => counted.push((word.to_owned(), 1)),
            }
        }
        counted
    };
    let list = |counted: &[(String, usize)]| {
        let said: Vec<String> = (counted.iter())
            .map(|(word, count)| format!("{count} {word}"))
            .collect();
        said.join(", ")
    };
    // Each finding is in both: one kind may be a warning for one part and a note for another.
    let (severities, kinds) = (count("severity"), count("finding"));
    let all: usize = kinds.iter().map(|(_, count)| count).sum();
    let compared = !report["reference"].is_null();
    let prices = if report["costs_withheld"] == true {
        "Prices were NOT checked: no permission."
    } else if !compared {
        "Missing prices were checked."
    } else if report["cost"].is_null() || report["reference_cost"].is_null() {
        "Prices were checked, NOT the material cost: a price is missing."
    } else {
        "Prices and material cost were checked."
    };
    let parts = if compared {
        ""
    } else {
        " Parts were NOT compared: no reference."
    };
    if all == 0 {
        return format!("{prices}{parts} 0 findings.");
    }
    format!(
        "{prices}{parts} {all} findings: {}. By kind: {}",
        list(&severities),
        list(&kinds)
    )
}

fn part_of(name: &str, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| name.to_lowercase().contains(&wanted.trim().to_lowercase()))
}

fn hours(hours: &Decimal) -> Value {
    quantity(&hours.to_string(), "H")
}

fn machine_weeks(load: &Workload, group: Option<&str>) -> Vec<Map<String, Value>> {
    let groups = load.groups.iter().filter(|own| part_of(&own.name, group));
    groups
        .flat_map(|own| {
            let now = load.weeks.first().map(|week| &week.start);
            load.weeks.iter().zip(&own.weeks).map(move |(week, load)| {
                row(json!({
                    "group": own.name,
                    "week": week.start,
                    "capacity": hours(&load.capacity),
                    "orders": hours(&load.orders),
                    "quotations": hours(&load.quotations),
                    "shifts": (Some(&week.start) == now).then_some(own.works.as_ref()).flatten(),
                    "standing": (Some(&week.start) == now).then(|| own.standing()).flatten(),
                    "closed": week.closed(),
                    "percent": load.percent,
                    "percent_with_quotations": load.percent_with_quotations,
                }))
            })
        })
        .collect()
}

/// The order or quotation has this number, or a customer with this name.
fn named(job: &workload::JobView, order: Option<&str>) -> bool {
    let known = [&job.number, &job.customer].into_iter().flatten();
    order.is_none() || known.into_iter().any(|text| part_of(text, order))
}

/// The quotation that is asked for, if it is the only record meant.
fn one_quotation(load: &Workload, order: Option<&str>) -> Option<Uuid> {
    let mut meant = (load.jobs.iter()).filter(|job| order.is_some() && named(job, order));
    let job = meant.next()?;
    (job.kind == Kind::Quotation && meant.next().is_none()).then_some(job.id)
}

fn work_steps(
    load: &Workload,
    order: Option<&str>,
    group: Option<&str>,
    late: bool,
) -> Vec<Map<String, Value>> {
    let name = |id| {
        (load.groups.iter())
            .find(|group| Some(group.id) == id)
            .map(|group| group.name.as_str())
    };
    let mut rows = Vec::new();
    for job in &load.jobs {
        if (late && !job.late && !job.full_week) || !named(job, order) {
            continue;
        }
        for step in &job.steps {
            let own = name(step.group());
            if group.is_some() && !own.is_some_and(|own| part_of(own, group)) {
                continue;
            }
            let outside = step
                .external_days()
                .map(|days| format!("outside, {days} working days"));
            rows.push(row(json!({
                "number": job.number,
                "order_id": (job.kind == Kind::Order).then(|| job.id.to_string()),
                "customer": job.customer,
                "step": step.title(),
                "group": own.map(str::to_owned).or(outside),
                "hours": step.hours().map(hours),
                "from": step.from,
                "to": step.to,
                "begun": step.begun(),
                "done": if step.done() { "yes" } else { "no" },
                "ready": job.ready,
                "delivery_date": job.delivery_date,
                "late": match (job.late, job.full_week) {
                    (true, _) => "yes",
                    (false, true) => "at risk",
                    (false, false) => "no",
                },
                "waits_at": name(job.waits_at),
            })));
        }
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
        let rows = findings(&hidden);
        assert_eq!(rows[0]["finding"], "prices_withheld");
        assert_eq!(
            findings_note(&hidden, &rows),
            "Prices were NOT checked: no permission. Parts were NOT compared: no reference. \
             1 findings: 1 warning. By kind: 1 no_price_no_supplier"
        );
        let rows = findings(&report(130));
        assert!(findings_note(&report(130), &rows).contains(" 130 findings: 130 warning. "));
        let table = Table::new(&plausibility_spec(), Map::new(), rows, 130);
        let kinds = [
            ("error", "missing_part"),
            ("info", "extra_part"),
            ("info", "replaced_part"),
            ("warning", "replaced_part"),
        ];
        let found = kinds.map(|(severity, code)| {
            json!({"severity": severity, "code": code, "sku": code, "evidence": {}})
        });
        let compared = json!({"reference": {"identifier": "P-0/v1.0"}, "findings": found,
            "cost": {}, "reference_cost": {}});
        assert_eq!(
            findings_note(&compared, &findings(&compared)),
            "Prices and material cost were checked. 4 findings: 1 error, 2 info, 1 warning. \
             By kind: 1 missing_part, 1 extra_part, 2 replaced_part"
        );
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
