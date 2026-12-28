//! Several new Articles as one proposal: the list goes through the same check as a spreadsheet the
//! person uploads, and one confirmation applies it. An Article that exists only gets the class,
//! attributes and tags the list names; everything else stays as it is.
use super::{
    Kind, Prepared,
    process::{Run, text},
    register::{ArticleFacts, known_supplier, sku_of},
    tagging,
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

const COLUMNS: [&str; 14] = [
    "sku",
    "name",
    "kind",
    "unit",
    "stock_unit",
    "currency",
    "sales_price",
    "purchase_price",
    "supplier_code",
    "lead_time_days",
    "supplier_article_number",
    "class",
    "attributes",
    "tags",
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

/// The name of the Article with this number, if there is one.
async fn existing(run: &Run<'_>, sku: &str) -> Result<Option<String>, StatusCode> {
    let path = format!("/v1/articles:find-by-sku?sku={sku}");
    let found = run
        .owners
        .get(Owner::MasterData, &path, run.scope, run.bearer)
        .await?;
    Ok(found.map(|article| text(&article["name"]).unwrap_or_default().to_owned()))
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
    let mut nameless = Vec::new();
    let mut fresh = Vec::new();
    let mut described = Vec::new();
    for article in articles {
        let Some(sku) = sku_of(&article.sku) else {
            wrong.push(article.sku);
            continue;
        };
        match existing(run, &sku).await? {
            Some(name) if article.facts.describes() => described.push(Listed {
                sku,
                name,
                facts: article.facts,
            }),
            Some(_) => known.push(sku),
            None if article.name.is_empty() => nameless.push(sku),
            None => fresh.push(Listed { sku, ..article }),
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
    if !nameless.is_empty() {
        let list = nameless.join(", ");
        run.say(
            format!("These articles do not exist yet and need a name: {list}."),
            format!("Diese Artikel gibt es noch nicht, sie brauchen einen Namen: {list}."),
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
    if fresh.is_empty() && described.is_empty() {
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
    let vocabulary = if fresh
        .iter()
        .chain(&described)
        .any(|a| !a.facts.tags.is_empty())
    {
        tagging::vocabulary(run).await
    } else {
        None
    };
    let mut new_tags: Vec<String> = Vec::new();
    let created = fresh.len();
    let mut rows = Vec::new();
    let mut shown = Vec::new();
    for (index, article) in fresh.into_iter().chain(described).enumerate() {
        let Listed {
            sku,
            name,
            mut facts,
        } = article;
        let mut row = BTreeMap::from([("sku", sku.clone())]);
        let mut seen = Map::new();
        seen.insert("sku".into(), json!(sku));
        seen.insert("name".into(), json!(name));
        if let Some(class) = &facts.class {
            row.insert("class", class.clone());
            seen.insert("class".into(), json!(class));
        }
        if !facts.attributes.is_empty() {
            let lines = facts.attributes.iter();
            let lines = lines.map(|(name, value)| format!("{name}: {value}"));
            row.insert("attributes", lines.collect::<Vec<_>>().join("\n"));
        }
        if !facts.tags.is_empty() {
            for tag in &mut facts.tags {
                match vocabulary.as_ref().map(|known| tagging::known(known, tag)) {
                    Some(Some(known)) => tag.clone_from(known),
                    Some(None) if !new_tags.contains(tag) => new_tags.push(tag.clone()),
                    _ => {}
                }
            }
            row.insert("tags", facts.tags.join(","));
            seen.insert("tags".into(), json!(facts.tags));
        }
        if index >= created {
            seen.insert("existing".into(), json!(true));
            rows.push(row);
            shown.push(Value::Object(seen));
            continue;
        }
        row.insert("name", name);
        if no_purchase_price && facts.price.take().is_some() {
            left_out = true;
        }
        let supplier = facts
            .supplier
            .as_ref()
            .and_then(|named| suppliers.get(named).cloned().flatten());
        let unit = facts.unit.unwrap_or("EA");
        if let Some(unit) = facts.measured() {
            row.insert("stock_unit", unit.into());
            seen.insert("stock_unit".into(), json!(unit));
        }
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
        let priced = row.contains_key("currency") || row.contains_key("supplier_code");
        if let Some(kind) = facts.kind.or(priced.then_some("bought_in_part")) {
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
    if !faulty.is_empty() {
        let list = super::actions::error_rows(&json!(faulty), run.language);
        if source.is_none() || faulty.len() == rows.len() {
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
    // What a value was and becomes, as Master Data reads it.
    let checked: BTreeMap<&str, &Value> = check["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((text(&row["key"])?, row)))
        .collect();
    let mut as_it_is = Vec::new();
    shown.retain_mut(|article| {
        let sku = text(&article["sku"]).unwrap_or_default();
        let Some(row) = checked.get(sku) else {
            return true;
        };
        if row["status"] == "unchanged" {
            as_it_is.push(sku.to_owned());
            return false;
        }
        if row["attributes"].is_array() {
            article["attributes"] = row["attributes"].clone();
        }
        true
    });
    if !as_it_is.is_empty() {
        let list = as_it_is.join(", ");
        run.say(
            format!("Nothing new for: {list}."),
            format!("Nichts Neues für: {list}."),
        );
    }
    if shown.is_empty() {
        return Ok(());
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
    if !new_tags.is_empty() {
        let list = new_tags.join(", ");
        run.say(
            format!("New tags that are not in the company's list yet: {list}."),
            format!("Neue Tags, die noch nicht in der Liste der Firma stehen: {list}."),
        );
    }
    let changed = shown.iter().filter(|a| a["existing"] == true).count();
    let new = shown.len() - changed;
    if new > 0 {
        run.say(
            format!("Create {new} articles with one confirmation."),
            format!("{new} Artikel mit einer Bestätigung anlegen."),
        );
    }
    if changed > 0 {
        run.say(
            format!("Set class, attributes or tags of {changed} existing articles."),
            format!("Klasse, Merkmale oder Tags an {changed} vorhandenen Artikeln setzen."),
        );
    }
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
