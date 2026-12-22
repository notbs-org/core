//! Exports of lists and records as Excel or CSV, as a Registry tool. The owners write the files:
//! Registry asks only how many rows one would have, with the caller's own credentials, and names
//! the path. The person's browser reads the file; its contents never pass the assistant or a
//! model.
use super::super::owner::{Owner, Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value, json};

pub(super) const TOOL: &str = "table_export";

/// What can be exported: a list with its filters, or one record.
pub(super) struct Exportable {
    pub(super) table: &'static str,
    pub(super) owner: Owner,
    pub(super) permission: &'static str,
    pub(super) at: At,
    /// `only` with the query that says it to the owner.
    pub(super) only: &'static [(&'static str, &'static str)],
    pub(super) german: &'static str,
    pub(super) english: &'static str,
}

pub(super) enum At {
    /// The list with fixed query parameters and, where it can search, the name of that parameter.
    List(&'static str, &'static str, Option<&'static str>),
    /// A quotation version, or its calculation.
    Quotation { calculation: bool },
    /// The bill of materials of an article, or what is missing to build it.
    Bom { missing: bool },
}

pub(super) const EXPORTABLE: &[Exportable] = &[
    Exportable {
        table: "articles",
        owner: Owner::MasterData,
        permission: "master-data.article.read",
        at: At::List("/v1/articles:catalog", "", Some("q")),
        only: &[],
        german: "Artikel",
        english: "Articles",
    },
    Exportable {
        table: "stock",
        owner: Owner::Inventory,
        permission: "inventory.warehouse-stock.directory.read",
        at: At::List("/v1/inventory/stock", "", None),
        only: &[],
        german: "Bestand",
        english: "Stock",
    },
    Exportable {
        table: "partners",
        owner: Owner::MasterData,
        permission: "master-data.partner.read",
        at: At::List("/v1/partners", "", Some("query")),
        only: &[],
        german: "Partner",
        english: "Partners",
    },
    Exportable {
        table: "customers",
        owner: Owner::MasterData,
        permission: "master-data.partner.read",
        at: At::List("/v1/partners", "role=customer", Some("query")),
        only: &[],
        german: "Kunden",
        english: "Customers",
    },
    Exportable {
        table: "suppliers",
        owner: Owner::MasterData,
        permission: "master-data.partner.read",
        at: At::List("/v1/partners", "role=supplier", Some("query")),
        only: &[],
        german: "Lieferanten",
        english: "Suppliers",
    },
    Exportable {
        table: "calculations",
        owner: Owner::Sales,
        permission: "sales.calculation.read",
        at: At::List("/v1/sales/calculations", "", Some("text")),
        only: &[],
        german: "Kalkulationen (intern)",
        english: "Calculations (internal)",
    },
    Exportable {
        table: "quotations",
        owner: Owner::Sales,
        permission: "sales.quotation.read",
        at: At::List("/v1/sales/quotations", "", Some("q")),
        only: &[("open", "status=issued")],
        german: "Angebote",
        english: "Quotations",
    },
    Exportable {
        table: "orders",
        owner: Owner::Sales,
        permission: "sales.order.read",
        at: At::List("/v1/sales/order-directory/combined", "", None),
        only: &[("open", "open=true")],
        german: "Aufträge",
        english: "Orders",
    },
    Exportable {
        table: "purchase_orders",
        owner: Owner::Procurement,
        permission: "procurement.purchase-order.read",
        at: At::List("/v1/procurement/order-purchase-orders", "", None),
        only: &[("open", "open=true"), ("overdue", "overdue=true")],
        german: "Bestellungen",
        english: "Purchase orders",
    },
    Exportable {
        table: "invoices",
        owner: Owner::Sales,
        permission: "sales.invoice.read",
        at: At::List("/v1/sales/invoices", "", Some("q")),
        only: &[("open", "unpaid=true"), ("overdue", "overdue=true")],
        german: "Rechnungen",
        english: "Invoices",
    },
    Exportable {
        table: "supplier_invoices",
        owner: Owner::Procurement,
        permission: "procurement.supplier-invoice.read",
        at: At::List("/v1/procurement/supplier-invoices", "", Some("q")),
        only: &[("open", "status=approved"), ("overdue", "overdue=true")],
        german: "Eingangsrechnungen",
        english: "Supplier invoices",
    },
    Exportable {
        table: "quotation",
        owner: Owner::Sales,
        permission: "sales.quotation.read",
        at: At::Quotation { calculation: false },
        only: &[],
        german: "Angebot",
        english: "Quotation",
    },
    Exportable {
        table: "calculation",
        owner: Owner::Sales,
        permission: "sales.calculation.read",
        at: At::Quotation { calculation: true },
        only: &[],
        german: "Kalkulation (intern) zu",
        english: "Calculation (internal) for",
    },
    Exportable {
        table: "bill_of_materials",
        owner: Owner::Manufacturing,
        permission: "manufacturing.plan.read",
        at: At::Bom { missing: false },
        only: &[],
        german: "Stückliste",
        english: "Bill of materials",
    },
    Exportable {
        table: "missing_parts",
        owner: Owner::Procurement,
        permission: "procurement.purchase-order.read",
        at: At::Bom { missing: true },
        only: &[],
        german: "Fehlende Teile für",
        english: "Missing parts for",
    },
];

/// Whether a question may want a file at all.
pub(super) fn asked(question: &str) -> bool {
    let question = question.to_lowercase();
    [
        "export",
        "excel",
        "csv",
        "xlsx",
        "datei",
        "file",
        "download",
        "herunter",
        "runterlad",
    ]
    .iter()
    .any(|word| question.contains(word))
}

pub(super) fn exportable(table: &str) -> Option<&'static Exportable> {
    EXPORTABLE.iter().find(|known| known.table == table)
}

/// The tool with the tables the caller may read; the owner checks again. `None` without any.
pub(super) fn spec(owners: &Owners, may: impl Fn(&str) -> bool) -> Option<Spec> {
    let offered: Vec<&Exportable> = EXPORTABLE
        .iter()
        .filter(|known| owners.serves(known.owner) && may(known.permission))
        .collect();
    let tables: Vec<&str> = offered.iter().map(|known| known.table).collect();
    Some(Spec {
        name: TOOL.into(),
        description: "Export a list or one record as an Excel or CSV file the person downloads \
                      (exportieren, herunterladen, als Excel, als CSV). It answers how many rows \
                      the file has, never its contents. For one quotation or calculation give \
                      number, for bill_of_materials and missing_parts give sku."
            .into(),
        permission: offered.first()?.permission.into(),
        kind: TOOL.into(),
        parameters: vec![
            Param::new("table", ParamType::Choice, "What to export")
                .choices(&tables)
                .required(),
            Param::new("format", ParamType::Choice, "The file (default xlsx)")
                .choices(&["xlsx", "csv"]),
            Param::new(
                "only",
                ParamType::Choice,
                "Only open ones (quotations, orders, purchase orders, invoices) or overdue ones \
                 (purchase orders, invoices)",
            )
            .choices(&["open", "overdue"]),
            Param::new(
                "search",
                ParamType::Text,
                "Only rows with this text (not for stock, orders and purchase orders)",
            ),
            Param::new(
                "number",
                ParamType::Text,
                "The quotation number, SQ- and eight digits",
            ),
            Param::new("sku", ParamType::Text, "The article to build"),
            Param::new(
                "revision",
                ParamType::Text,
                "Its bill of materials revision (default: the released one)",
            ),
            Param::new(
                "quantity",
                ParamType::Integer,
                "How many to build (default 1)",
            )
            .maximum(1_000_000),
        ],
        columns: vec![
            Column::new("content", "Content", ColumnType::Text),
            Column::new("rows", "Rows", ColumnType::Number),
            Column::new("format", "Format", ColumnType::Text),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("file", "File", ColumnType::Text),
        ],
    })
}

pub(super) fn query(pairs: &[(&str, &str)]) -> String {
    let mut text = form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        text.append_pair(name, value);
    }
    text.finish()
}

/// Whether the caller's tool offers the table the arguments name.
pub(super) fn offers(spec: &Spec, name: &str, arguments: &Value) -> bool {
    let table = arguments[name].as_str();
    (spec.parameters.iter())
        .filter(|param| param.name == name)
        .flat_map(|param| &param.choices)
        .any(|choice| Some(choice.as_str()) == table)
}

/// The export's path with its filters, and what it holds beyond the table's name.
struct Target {
    path: String,
    query: String,
    named: String,
}

async fn target(
    known: &Exportable,
    arguments: &Map<String, Value>,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Target>, StatusCode> {
    const REJECTED: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
    let given = |name: &str| arguments.get(name).and_then(Value::as_str);
    let only = given("only");
    let state = match only {
        None => "",
        Some(only) => {
            let says = known.only.iter().find(|(name, _)| *name == only);
            says.ok_or(REJECTED)?.1
        }
    };
    match known.at {
        At::List(path, fixed, searched) => {
            let text = match (given("search"), searched) {
                (None, _) => String::new(),
                (Some(text), Some(name)) => query(&[(name, text)]),
                (Some(_), None) => return Err(REJECTED),
            };
            let parts: Vec<&str> = [fixed, state, &text]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            Ok(Some(Target {
                path: path.to_owned(),
                query: parts.join("&"),
                named: given("search")
                    .map(|text| format!("“{text}”"))
                    .unwrap_or_default(),
            }))
        }
        At::Quotation { calculation } => {
            let number = given("number").ok_or(REJECTED)?.trim().to_uppercase();
            let digits = number.strip_prefix("SQ-").unwrap_or_default();
            if !(8..=19).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(REJECTED);
            }
            let path = format!("/v1/sales/quotations/by-number/{number}");
            let Some(found) = owners.get(Owner::Sales, &path, scope, bearer).await? else {
                return Ok(None);
            };
            let id = found["id"]
                .as_str()
                .and_then(nabs_assistant_tools::canonical)
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let version = found["version"]
                .as_u64()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            Ok(Some(if calculation {
                Target {
                    path: format!("/v1/sales/quotations/{id}/calculation"),
                    query: format!("version={version}"),
                    named: number,
                }
            } else {
                Target {
                    path: format!("/v1/sales/quotations/{id}/versions/{version}"),
                    query: String::new(),
                    named: number,
                }
            }))
        }
        At::Bom { missing } => {
            let sku = given("sku").ok_or(REJECTED)?.trim().to_uppercase();
            let quantity = arguments
                .get("quantity")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .to_string();
            let mut asked = vec![("sku", sku.as_str()), ("quantity", &quantity)];
            if let Some(revision) = given("revision") {
                asked.push(("revision", revision));
            }
            // Without a revision Manufacturing names the released one.
            let path = format!(
                "/v1/manufacturing/explosions?{}&view=summary",
                query(&asked)
            );
            let Some(found) = owners
                .get(Owner::Manufacturing, &path, scope, bearer)
                .await?
            else {
                return Ok(None);
            };
            let revision = found["root"]["revision"]
                .as_str()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let named = match quantity.as_str() {
                "1" => format!("{sku}/{revision}"),
                pieces => format!("{pieces} × {sku}/{revision}"),
            };
            let (path, pin, view) = if missing {
                ("/v1/procurement/material-needs", "product_revision", None)
            } else {
                ("/v1/manufacturing/explosions", "revision", Some("full"))
            };
            let mut pairs = vec![("sku", sku.as_str()), (pin, revision)];
            pairs.push(("quantity", &quantity));
            pairs.extend(view.map(|view| ("view", view)));
            Ok(Some(Target {
                path: path.to_owned(),
                query: query(&pairs),
                named,
            }))
        }
    }
}

/// How many revisions one answer offers.
const REVISIONS: usize = 5;

/// One row: what the file holds, how many rows, and where it is. A file that cannot be made says
/// why in `status` and has no path. An article with several valid revisions gets a row for each,
/// so the person chooses the file instead of asking again.
pub(super) async fn run(
    spec: &Spec,
    arguments: Map<String, Value>,
    scope: Scope,
    owners: &Owners,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let rows = match file(&arguments, owners, scope, bearer).await {
        Ok(row) => vec![row],
        // Several released revisions apply.
        Err(StatusCode::CONFLICT) => {
            let sku = arguments.get("sku").and_then(Value::as_str);
            let sku = sku.unwrap_or_default().trim().to_uppercase();
            let limit = REVISIONS.to_string();
            let path = query(&[("sku", &sku), ("status", "released"), ("limit", &limit)]);
            let path = format!("/v1/manufacturing/boms?{path}");
            let found = owners.get(Owner::Manufacturing, &path, scope, bearer);
            let found = found.await?.unwrap_or_default();
            let mut rows = Vec::new();
            for bom in found["items"].as_array().into_iter().flatten() {
                let mut one = arguments.clone();
                one.insert("revision".into(), bom["revision"].clone());
                rows.push(file(&one, owners, scope, bearer).await?);
            }
            rows
        }
        Err(status) => return Err(status),
    };
    let total = rows.len() as u64;
    Ok(Table::new(spec, arguments, rows, total))
}

async fn file(
    arguments: &Map<String, Value>,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Map<String, Value>, StatusCode> {
    let known = arguments
        .get("table")
        .and_then(Value::as_str)
        .and_then(exportable)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let format = match arguments.get("format").and_then(Value::as_str) {
        Some("csv") => "csv",
        _ => "xlsx",
    };
    let mut row = Map::from_iter([("format".into(), format.into())]);
    let Some(target) = target(known, arguments, owners, scope, bearer).await? else {
        row.insert("status".into(), "not_found".into());
        return Ok(row);
    };
    row.insert("content".into(), target.named.clone().into());
    let path = |more: &str| match target.query.as_str() {
        "" => format!("{}/export?{more}", target.path),
        query => format!("{}/export?{query}&{more}", target.path),
    };
    match owners
        .rows(known.owner, &path("count=true"), scope, bearer)
        .await?
    {
        None => row.insert("status".into(), "too_large".into()),
        Some(0) => row.insert("status".into(), "empty".into()),
        Some(rows) => {
            row.insert("rows".into(), rows.into());
            row.insert("file".into(), path(&format!("format={format}")).into());
            row.insert("status".into(), "ready".into())
        }
    };
    Ok(row)
}

/// "Offene Aufträge: 14 Zeilen als Excel. Lade die Datei hier herunter."
pub(super) fn text(table: &Table, english: bool) -> String {
    let row = table.rows.first();
    let of = |key: &str| {
        row.and_then(|row| row.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let argument = |key: &str| {
        let value = table.query.arguments.get(key);
        value.and_then(Value::as_str).unwrap_or_default()
    };
    let known = exportable(argument("table"));
    let noun = known.map_or(
        "",
        |known| {
            if english { known.english } else { known.german }
        },
    );
    let only = match (argument("only"), english) {
        ("open", true) => "only open",
        ("open", false) => "nur offene",
        ("overdue", true) => "only overdue",
        ("overdue", false) => "nur überfällige",
        _ => "",
    };
    let mut what = noun.to_owned();
    if !of("content").is_empty() {
        what.push(' ');
        what.push_str(of("content"));
    }
    if !only.is_empty() {
        what.push_str(&format!(", {only}"));
    }
    let rows = row
        .and_then(|row| row.get("rows"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let format = if of("format") == "csv" {
        "CSV"
    } else {
        "Excel"
    };
    if table.rows.len() > 1 {
        let files: Vec<String> = (table.rows.iter())
            .map(|row| {
                let rows = row.get("rows").and_then(Value::as_u64).unwrap_or(0);
                let named = row.get("content").and_then(Value::as_str);
                let unit = match (rows, english) {
                    (1, true) => "row",
                    (_, true) => "rows",
                    (1, false) => "Zeile",
                    (_, false) => "Zeilen",
                };
                format!("{} ({rows} {unit})", named.unwrap_or_default())
            })
            .collect();
        let files = files.join(", ");
        let sku = argument("sku").trim().to_uppercase();
        return if english {
            format!(
                "{noun} {sku}: there are several valid revisions: {files}. Choose the {format} file."
            )
        } else {
            format!(
                "{noun} {sku}: Es gibt mehrere gültige Revisionen: {files}. Wähle die {format}-Datei."
            )
        };
    }
    match (of("status"), english) {
        ("ready", true) => format!(
            "{what}: {rows} {} as {format}. Download the file here.",
            if rows == 1 { "row" } else { "rows" }
        ),
        ("ready", false) => format!(
            "{what}: {rows} {} als {format}. Lade die Datei hier herunter.",
            if rows == 1 { "Zeile" } else { "Zeilen" }
        ),
        ("empty", true) => format!("{what}: nothing to export."),
        ("empty", false) => format!("{what}: Es gibt nichts zu exportieren."),
        ("too_large", true) => format!(
            "{what}: more than 10,000 rows, which is the most one file holds. Narrow the list with a filter and export it there."
        ),
        ("too_large", false) => format!(
            "{what}: Das sind mehr als 10.000 Zeilen, so viele fasst eine Datei höchstens. Grenze die Liste mit einem Filter ein und exportiere sie dort."
        ),
        (_, true) => "I did not find that record.".to_owned(),
        (_, false) => "Das habe ich nicht gefunden.".to_owned(),
    }
}

const FORMATS: &[(&str, &str)] = &[
    (" als excel", "xlsx"),
    (" als excel-datei", "xlsx"),
    (" als exceldatei", "xlsx"),
    (" als xlsx", "xlsx"),
    (" nach excel", "xlsx"),
    (" als csv", "csv"),
    (" als csv-datei", "csv"),
    (" as excel", "xlsx"),
    (" as an excel file", "xlsx"),
    (" as xlsx", "xlsx"),
    (" to excel", "xlsx"),
    (" as csv", "csv"),
    (" as a csv file", "csv"),
];

/// The nouns of the lists, without filler words.
const NOUNS: &[(&str, &str, bool)] = &[
    ("artikel", "articles", false),
    ("articles", "articles", true),
    ("bestand", "stock", false),
    ("bestände", "stock", false),
    ("lagerbestand", "stock", false),
    ("stock", "stock", true),
    ("partner", "partners", false),
    ("partners", "partners", true),
    ("kunden", "customers", false),
    ("customers", "customers", true),
    ("lieferanten", "suppliers", false),
    ("suppliers", "suppliers", true),
    ("kalkulationen", "calculations", false),
    ("calculations", "calculations", true),
    ("angebote", "quotations", false),
    ("quotations", "quotations", true),
    ("quotes", "quotations", true),
    ("aufträge", "orders", false),
    ("orders", "orders", true),
    ("bestellungen", "purchase_orders", false),
    ("purchase orders", "purchase_orders", true),
    ("rechnungen", "invoices", false),
    ("ausgangsrechnungen", "invoices", false),
    ("invoices", "invoices", true),
    ("eingangsrechnungen", "supplier_invoices", false),
    ("lieferantenrechnungen", "supplier_invoices", false),
    ("supplier invoices", "supplier_invoices", true),
];

/// The nouns that name one record, with what stands between them and it.
const RECORDS: &[(&str, &str, bool)] = &[
    ("angebot ", "quotation", false),
    ("quotation ", "quotation", true),
    ("kalkulation zu ", "calculation", false),
    ("kalkulation von ", "calculation", false),
    ("kalkulation für ", "calculation", false),
    ("kalkulation ", "calculation", false),
    ("calculation for ", "calculation", true),
    ("calculation of ", "calculation", true),
    ("calculation ", "calculation", true),
    ("stückliste von ", "bill_of_materials", false),
    ("stückliste für ", "bill_of_materials", false),
    ("stückliste ", "bill_of_materials", false),
    ("bill of materials of ", "bill_of_materials", true),
    ("bill of materials for ", "bill_of_materials", true),
    ("bill of materials ", "bill_of_materials", true),
    ("bom of ", "bill_of_materials", true),
    ("bom ", "bill_of_materials", true),
    ("fehlenden teile für ", "missing_parts", false),
    ("fehlende teile für ", "missing_parts", false),
    ("fehlteile für ", "missing_parts", false),
    ("missing parts for ", "missing_parts", true),
    ("missing parts of ", "missing_parts", true),
];

/// "Exportiere alle offenen Aufträge als Excel", "Gib mir die fehlenden Teile für 3 MCH-1001 als
/// CSV": the arguments, and whether it is English. `text` is lower case. Anything else in the
/// sentence, such as a customer or a date, leaves it to the model.
pub(super) fn recognize(text: &str) -> Option<(Value, bool)> {
    let text = ["bitte ", "please "]
        .iter()
        .find_map(|word| text.strip_prefix(word))
        .unwrap_or(text);
    let (format, rest) = FORMATS
        .iter()
        .find_map(|(suffix, format)| Some((Some(*format), text.strip_suffix(suffix)?)))
        .unwrap_or((None, text));
    let exports = ["exportiere ", "exportier ", "export "]
        .iter()
        .find_map(|verb| rest.strip_prefix(verb));
    // "Give me the orders" asks to see them; only with a format it asks for a file.
    let rest = exports.or_else(|| {
        format?;
        ["gib ", "erstelle ", "give ", "download "]
            .iter()
            .find_map(|verb| rest.strip_prefix(verb))
    })?;
    let mut rest = rest;
    let mut only = None;
    loop {
        let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
        match word {
            "mir" | "bitte" | "alle" | "die" | "den" | "das" | "unsere" | "unseren" | "me"
            | "all" | "the" | "our" | "please" => {}
            "offene" | "offenen" | "open" if only.is_none() => only = Some("open"),
            "überfällige" | "überfälligen" | "overdue" if only.is_none() => {
                only = Some("overdue");
            }
            _ => break,
        }
        rest = after;
    }
    let mut asked = json!({"format": format.unwrap_or("xlsx")});
    if let Some((_, table, english)) = NOUNS.iter().find(|(noun, _, _)| *noun == rest) {
        if let Some(only) = only {
            let known = exportable(table)?;
            known.only.iter().find(|(name, _)| *name == only)?;
            asked["only"] = only.into();
        }
        asked["table"] = (*table).into();
        return Some((asked, *english));
    }
    if only.is_some() {
        return None;
    }
    let (name, table, english) = RECORDS
        .iter()
        .find_map(|(noun, table, english)| Some((rest.strip_prefix(noun)?, *table, *english)))?;
    asked["table"] = table.into();
    let (pieces, name) = match name.split_once(' ') {
        Some((pieces, name)) => (Some(pieces.parse::<u32>().ok()?), name),
        None => (None, name),
    };
    let (name, revision) = name
        .split_once('/')
        .map_or((name, None), |(name, revision)| (name, Some(revision)));
    let plain = |text: &str| {
        (1..=64).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if !plain(name) || !revision.is_none_or(plain) {
        return None;
    }
    let numbered = table == "quotation" || table == "calculation";
    if numbered && (pieces.is_some() || revision.is_some() || !name.starts_with("sq-")) {
        return None;
    }
    asked[if numbered { "number" } else { "sku" }] = name.to_uppercase().into();
    if let Some(revision) = revision {
        asked["revision"] = revision.to_uppercase().into();
    }
    if let Some(pieces) = pieces {
        asked["quantity"] = pieces.into();
    }
    Some((asked, english))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_sentences_name_table_filter_and_format() {
        for (sentence, asked, english) in [
            (
                "exportiere alle offenen aufträge als excel",
                json!({"table": "orders", "only": "open", "format": "xlsx"}),
                false,
            ),
            (
                "gib mir die fehlenden teile für mch-1001 als csv",
                json!({"table": "missing_parts", "sku": "MCH-1001", "format": "csv"}),
                false,
            ),
            (
                "gib mir die fehlenden teile für 3 mch-1001/b als csv",
                json!({"table": "missing_parts", "sku": "MCH-1001", "revision": "B",
                       "quantity": 3, "format": "csv"}),
                false,
            ),
            (
                "bitte exportiere die artikel",
                json!({"table": "articles", "format": "xlsx"}),
                false,
            ),
            (
                "exportiere angebot sq-00000012 als csv",
                json!({"table": "quotation", "number": "SQ-00000012", "format": "csv"}),
                false,
            ),
            (
                "export all overdue purchase orders to excel",
                json!({"table": "purchase_orders", "only": "overdue", "format": "xlsx"}),
                true,
            ),
        ] {
            assert_eq!(recognize(sentence), Some((asked, english)), "{sentence}");
        }
        for sentence in [
            "gib mir die offenen aufträge",
            "exportiere die aufträge von müller als excel",
            "exportiere offene artikel als csv",
            "export für november",
            "exportiere angebot 12",
        ] {
            assert_eq!(recognize(sentence), None, "{sentence}");
        }
    }

    #[test]
    fn the_tool_offers_only_what_the_person_may_read() {
        let owners = Owners::new(
            ([127, 0, 0, 1], 1).into(),
            ([127, 0, 0, 1], 2).into(),
            None,
            Some(([127, 0, 0, 1], 3).into()),
            None,
            None,
        )
        .unwrap();
        let spec = spec(&owners, |permission| permission != "sales.calculation.read").unwrap();
        assert!(spec.valid());
        let tables = &spec.parameters[0].choices;
        assert!(tables.iter().any(|table| table == "quotations"));
        for refused in ["calculations", "calculation", "purchase_orders"] {
            assert!(!tables.iter().any(|table| table == refused), "{refused}");
        }
        assert!(super::spec(&owners, |_| false).is_none());
    }
}
