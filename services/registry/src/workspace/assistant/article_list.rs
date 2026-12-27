//! Several new Articles as one proposal: the list goes through the same check as a spreadsheet the
//! person uploads, and one confirmation applies it. Articles that exist stay as they are.
use super::{
    Kind, Prepared,
    process::{Run, text},
    register::{ArticleFacts, known_supplier, sku_of},
};
use crate::workspace::{intent, owner::Owner};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, fmt::Write as _};

/// As many as one bill of materials has lines.
pub(super) const MAX_ARTICLES: usize = 100;

/// One new Article: its number, its name and what is known about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) sku: String,
    pub(super) name: String,
    pub(super) facts: ArticleFacts,
}

const COLUMNS: [&str; 10] = [
    "sku",
    "name",
    "kind",
    "unit",
    "currency",
    "sales_price",
    "purchase_price",
    "supplier_code",
    "lead_time_days",
    "supplier_article_number",
];

/// One table with every cell quoted.
fn table(rows: &[BTreeMap<&str, String>]) -> String {
    let mut csv = COLUMNS.join(",");
    for row in rows {
        csv.push('\n');
        for (index, column) in COLUMNS.iter().enumerate() {
            let cell = row.get(column).map_or("", String::as_str);
            let comma = if index == 0 { "" } else { "," };
            let _ = write!(csv, "{comma}\"{}\"", cell.replace('"', "\"\""));
        }
    }
    csv
}

/// Whether Master Data has an Article with this number.
async fn exists(run: &Run<'_>, sku: &str) -> Result<bool, StatusCode> {
    let path = format!("/v1/articles:find-by-sku?sku={sku}");
    let found = run
        .owners
        .get(Owner::MasterData, &path, run.scope, run.bearer)
        .await?;
    Ok(found.is_some())
}

/// `source` is the file the Articles were read from. What it says about a supplier nobody knows is
/// left out; whoever states a supplier is told.
pub(super) async fn prepare(
    run: &mut Run<'_>,
    articles: Vec<Listed>,
    source: Option<Value>,
) -> Result<(), StatusCode> {
    let mut known = Vec::new();
    let mut wrong = Vec::new();
    let mut fresh = Vec::new();
    for article in articles {
        match sku_of(&article.sku) {
            None => wrong.push(article.sku),
            Some(sku) if exists(run, &sku).await? => known.push(sku),
            Some(sku) => fresh.push(Listed { sku, ..article }),
        }
    }
    if !wrong.is_empty() {
        let list = wrong.join(", ");
        run.say(
            format!("An article number has 1 to 32 letters, digits and hyphens: {list}."),
            format!(
                "Eine Artikelnummer hat 1 bis 32 Buchstaben, Ziffern und Bindestriche: {list}."
            ),
        );
        return Ok(());
    }
    if !known.is_empty() {
        let list = known.join(", ");
        run.say(
            format!("Already registered and left as they are: {list}."),
            format!("Schon angelegt und unverändert: {list}."),
        );
    }
    if fresh.is_empty() {
        return Ok(());
    }
    let mut suppliers: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
    for named in fresh
        .iter()
        .filter_map(|article| article.facts.supplier.as_ref())
    {
        if !suppliers.contains_key(named) {
            let found = known_supplier(run, named).await?;
            suppliers.insert(named.clone(), found.map(|(_, code, name)| (code, name)));
        }
    }
    let unknown: Vec<&str> = suppliers
        .iter()
        .filter_map(|(named, found)| found.is_none().then_some(named.as_str()))
        .collect();
    if source.is_none() && !unknown.is_empty() {
        let list = unknown.join(", ");
        run.say(
            format!("I found no single supplier for: {list}. Create them first or name their codes."),
            format!("Keinen eindeutigen Lieferanten gefunden für: {list}. Leg sie zuerst an oder nenn ihre Nummern."),
        );
        return Ok(());
    }
    let no_purchase_price = run.denied.contains(&intent::PURCHASE_PRICE_READ);
    let mut left_out = false;
    let mut without_days = Vec::new();
    let mut rows = Vec::new();
    let mut shown = Vec::new();
    for Listed {
        sku,
        name,
        mut facts,
    } in fresh
    {
        if no_purchase_price && facts.price.take().is_some() {
            left_out = true;
        }
        let supplier = facts
            .supplier
            .as_ref()
            .and_then(|named| suppliers.get(named).cloned().flatten());
        let mut row = BTreeMap::from([("sku", sku.clone()), ("name", name.clone())]);
        let mut seen = Map::new();
        seen.insert("sku".into(), json!(sku));
        seen.insert("name".into(), json!(name));
        let unit = facts.unit.unwrap_or("EA");
        for (column, price) in [
            ("sales_price", &facts.sales_price),
            ("purchase_price", &facts.price),
        ] {
            if let Some(price) = price {
                row.insert(column, price.clone());
                row.insert("currency", "EUR".into());
                row.insert("unit", unit.into());
                seen.insert(
                    column.into(),
                    json!({"amount": price, "currency": "EUR", "per": {"value": "1", "unit": unit}}),
                );
            }
        }
        match (supplier, facts.lead_time_days) {
            (Some((code, supplier)), Some(days)) => {
                seen.insert("supplier".into(), json!(format!("{code} ({supplier})")));
                row.insert("supplier_code", code);
                row.insert("lead_time_days", days.to_string());
                if let Some(number) = facts.number.filter(|number| number.chars().count() <= 64) {
                    row.insert("supplier_article_number", number);
                }
            }
            (Some(_), None) => without_days.push(sku),
            (None, _) => {}
        }
        if let Some(kind) = facts.kind.or((row.len() > 2).then_some("bought_in_part")) {
            row.insert("kind", kind.into());
            seen.insert("kind".into(), json!(kind));
        }
        rows.push(row);
        shown.push(Value::Object(seen));
    }
    let import = run
        .owners
        .check_table(table(&rows), run.scope, run.bearer)
        .await?;
    let id = text(&import["id"])
        .and_then(|id| uuid::Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let check = &import["check"];
    let faulty: Vec<Value> = check["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"] == "error")
        .cloned()
        .collect();
    let new = rows.len() - faulty.len();
    if !faulty.is_empty() {
        let list = super::actions::error_rows(&json!(faulty), run.language);
        if source.is_none() || new == 0 {
            run.say(
                format!("Not prepared, please correct first: {list}."),
                format!("Nicht vorbereitet, bitte erst berichtigen: {list}."),
            );
            return Ok(());
        }
        run.say(
            format!("Left out: {list}."),
            format!("Ausgelassen: {list}."),
        );
        shown.retain(|article| !faulty.iter().any(|row| row["key"] == article["sku"]));
    }
    if left_out {
        run.say(
            "I leave out the purchase prices: you may not see or set them.".to_owned(),
            "Die Einkaufspreise übernehme ich nicht: Du darfst sie nicht sehen oder setzen."
                .to_owned(),
        );
    }
    if !without_days.is_empty() {
        let list = without_days.join(", ");
        run.say(
            format!("Without a lead time the supplier is left out: {list}."),
            format!("Ohne Lieferzeit bleibt der Lieferant weg: {list}."),
        );
    }
    run.say(
        format!("Create {new} articles with one confirmation."),
        format!("{new} Artikel mit einer Bestätigung anlegen."),
    );
    let mut details = json!({
        "import": {"id": id, "kind": import["kind"]},
        "counts": check["counts"],
        "articles": shown,
    });
    if let Some(source) = source {
        details["source"] = source;
    }
    run.prepared = Some(Prepared {
        kind: Kind::MasterDataImport,
        path: format!("/v1/imports/{id}/apply"),
        body: json!({}),
        summary: String::new(),
        details,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_with_quotes_and_line_ends_stays_one_cell() {
        let row = BTreeMap::from([
            ("sku", "A-1".to_owned()),
            ("name", "Rohr 1/2\", blank".to_owned()),
        ]);
        let csv = table(&[row]);
        let (header, line) = csv.split_once('\n').unwrap();
        assert_eq!(header.split(',').count(), COLUMNS.len());
        assert!(
            line.starts_with("\"A-1\",\"Rohr 1/2\"\", blank\",\"\""),
            "{line}"
        );
    }
}
