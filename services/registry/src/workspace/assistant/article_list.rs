//! Several new Articles as one proposal: the list goes through the same check as a spreadsheet the
//! person uploads, and one confirmation applies it. An Article that exists only gets the class,
//! attributes and tags the list names, how it is bought (supplier, purchase price and lead time)
//! and a new name given as such. Everything else stays as it is.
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

/// One Article: its number, its name and what is known about it. Only `rename` changes the name of
/// one that exists; another spelling in `name` does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) sku: String,
    pub(super) name: String,
    pub(super) rename: Option<String>,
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

/// The Article with this number, if there is one.
async fn existing(run: &Run<'_>, sku: &str) -> Result<Option<Value>, StatusCode> {
    let path = format!("/v1/articles:find-by-sku?sku={sku}");
    run.owners
        .get(Owner::MasterData, &path, run.scope, run.bearer)
        .await
}

/// What the person should know about new conditions of an Article that has some already: the
/// steps of its old price stay, and so does a price of the supplier before.
#[derive(Default)]
struct Stays {
    breaks: Vec<String>,
    price: Vec<String>,
}

impl Stays {
    fn note(&mut self, sku: &str, stored: &Value, purchase: &Value) {
        let (price, supplier) = (
            !purchase["price"].is_null(),
            !purchase["supplier"].is_null(),
        );
        if (price || supplier) && stored["purchase_price_breaks"].is_array() {
            self.breaks.push(sku.to_owned());
        }
        if supplier && !price && stored["purchase_price"].is_object() {
            self.price.push(sku.to_owned());
        }
    }

    fn say(&self, run: &mut Run<'_>) {
        if !self.price.is_empty() {
            let list = self.price.join(", ");
            run.say(
                format!("Another supplier, but the purchase price stays: {list}."),
                format!("Anderer Lieferant, aber der Einkaufspreis bleibt: {list}."),
            );
        }
        if !self.breaks.is_empty() {
            let list = self.breaks.join(", ");
            run.say(
                format!("The quantity prices stay as they are, check them on the article: {list}."),
                format!("Die Staffelpreise bleiben stehen, prüf sie am Artikel: {list}."),
            );
        }
    }
}

/// "XY.42 → XY-42" when the number is not written as stated. Small letters are no other spelling.
pub(super) fn other_spelling(stated: &str, sku: &str) -> Option<String> {
    let stated = stated.trim();
    (!stated.eq_ignore_ascii_case(sku)).then(|| format!("{stated} → {sku}"))
}

pub(super) fn say_respelled(run: &mut Run<'_>, respelled: &[String]) {
    if respelled.is_empty() {
        return;
    }
    let list = respelled.join(", ");
    run.say(
        format!("An article number has only letters, digits and hyphens, so it is written differently: {list}."),
        format!("Eine Artikelnummer hat nur Buchstaben, Ziffern und Bindestriche, deshalb anders geschrieben: {list}."),
    );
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
    let mut respelled = Vec::new();
    // The commercial data of the ones that exist.
    let mut stored: BTreeMap<String, Value> = BTreeMap::new();
    for article in articles {
        let Some(sku) = sku_of(&article.sku) else {
            wrong.push(article.sku);
            continue;
        };
        if let Some(both) = other_spelling(&article.sku, &sku) {
            respelled.push(both);
        }
        match existing(run, &sku).await? {
            // A paper is read for new Articles; what it says about others is not a change.
            Some(found)
                if article.facts.describes()
                    || source.is_none() && (article.facts.buys() || article.rename.is_some()) =>
            {
                let name = text(&found["name"]).unwrap_or_default().to_owned();
                stored.insert(sku.clone(), found["commercial"].clone());
                described.push(Listed {
                    sku,
                    rename: article.rename.filter(|new| *new != name),
                    name,
                    facts: article.facts,
                });
            }
            Some(_) => known.push(sku),
            None => match Some(article.name)
                .filter(|name| !name.is_empty())
                .or(article.rename)
            {
                Some(name) => fresh.push(Listed {
                    sku,
                    name,
                    rename: None,
                    facts: article.facts,
                }),
                None => nameless.push(sku),
            },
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
    say_respelled(run, &respelled);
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
        .chain(described.iter().filter(|_| source.is_none()))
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
    let mut priced_for_sale = Vec::new();
    let created = fresh.len();
    let mut rows = Vec::new();
    let mut shown = Vec::new();
    for (index, article) in fresh.into_iter().chain(described).enumerate() {
        let Listed {
            sku,
            name,
            rename,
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
                if let Some(known) = vocabulary
                    .as_ref()
                    .and_then(|known| tagging::known(known, tag))
                {
                    tag.clone_from(known);
                }
            }
            row.insert("tags", facts.tags.join(","));
        }
        if index >= created {
            seen.insert("existing".into(), json!(true));
            if let Some(new) = rename {
                seen.insert("new_name".into(), json!(new));
                row.insert("name", new);
            }
            if facts.sales_price.is_some() {
                priced_for_sale.push(sku.clone());
            }
            if source.is_none() && facts.buys() {
                if no_purchase_price && facts.price.take().is_some() {
                    left_out = true;
                }
                if let Some(price) = facts.price {
                    row.insert("purchase_price", price);
                    row.insert("currency", "EUR".into());
                    // Without one, the unit the Article is counted in.
                    row.insert("unit", facts.unit.unwrap_or_default().into());
                }
                let supplier = facts.supplier.as_ref();
                if let Some((code, _)) = supplier.and_then(|named| suppliers.get(named)?.clone()) {
                    row.insert("supplier_code", code);
                }
                if let Some(days) = facts.lead_time_days {
                    row.insert("lead_time_days", days.to_string());
                }
                if let Some(number) = facts.number {
                    row.insert("supplier_article_number", number);
                }
                if text(&stored[&sku]["kind"]).is_none() {
                    row.insert("kind", "bought_in_part".into());
                    seen.insert("kind".into(), json!("bought_in_part"));
                }
            }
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
    let mut new_tags: Vec<String> = Vec::new();
    let mut stays = Stays::default();
    shown.retain_mut(|article| {
        let sku = text(&article["sku"]).unwrap_or_default().to_owned();
        let sku = sku.as_str();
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
        // Only the tags it does not have yet.
        let tags = || row["tags"].as_array().into_iter().flatten();
        let names: Vec<&str> = tags().filter_map(|tag| text(&tag["name"])).collect();
        if !names.is_empty() {
            article["tags"] = json!(names);
        }
        for name in tags()
            .filter(|tag| tag["new"] == true)
            .filter_map(|tag| text(&tag["name"]))
        {
            if !new_tags.iter().any(|known| known == name) {
                new_tags.push(name.to_owned());
            }
        }
        if let Some(stored) = stored.get(sku) {
            if row["purchase"].is_object() {
                stays.note(sku, stored, &row["purchase"]);
                article["purchase"] = row["purchase"].clone();
            }
            let classed = row["changes"]
                .as_array()
                .is_some_and(|changes| changes.iter().any(|change| change == "class"));
            if let Some(article) = article.as_object_mut().filter(|_| !classed) {
                // New values belong to the class it has: say which, and that it stays.
                article.remove("class");
                if let Some(class) = text(&row["class"]) {
                    article.insert("class".into(), json!(class));
                    article.insert("class_stays".into(), json!(true));
                }
            }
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
    // First of all what it is about: a list of open proposals shows the beginning.
    let (changed, new): (Vec<&Value>, Vec<&Value>) =
        shown.iter().partition(|a| a["existing"] == true);
    if !new.is_empty() {
        run.say(
            format!(
                "Create {}: {}.",
                counted(&new, "article", "articles"),
                named(&new, "more")
            ),
            format!(
                "{} anlegen: {}.",
                counted(&new, "Artikel", "Artikel"),
                named(&new, "weitere")
            ),
        );
    }
    if !changed.is_empty() {
        run.say(
            format!(
                "Change {}: {}.",
                counted(&changed, "existing article", "existing articles"),
                named(&changed, "more")
            ),
            format!(
                "{} ändern: {}.",
                counted(&changed, "vorhandenen Artikel", "vorhandene Artikel"),
                named(&changed, "weitere")
            ),
        );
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
            format!("New tags nobody has used yet: {list}."),
            format!("Neue Tags, die noch niemand benutzt: {list}."),
        );
    }
    if !priced_for_sale.is_empty() {
        let list = priced_for_sale.join(", ");
        run.say(
            format!("I do not change the sales prices of existing articles: {list}."),
            format!("Verkaufspreise vorhandener Artikel ändere ich nicht: {list}."),
        );
    }
    stays.say(run);
    let renamed: Vec<String> = shown
        .iter()
        .filter(|article| article["new_name"].is_string())
        .filter_map(|article| text(&article["sku"]).map(str::to_owned))
        .collect();
    say_renamed(run, &renamed).await;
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

/// What a new name does to an Article that is in use: its number stays, and so does what was
/// written under the old name. Names the assemblies that contain it, where the person may see them.
async fn say_renamed(run: &mut Run<'_>, skus: &[String]) {
    if skus.is_empty() {
        return;
    }
    run.say(
        "Only the name changes. Papers and bills of materials already written keep the old one. \
         A different part needs its own number."
            .to_owned(),
        "Nur die Bezeichnung ändert sich. Schon geschriebene Belege und Stücklisten behalten die \
         alte. Ein anderes Teil braucht eine eigene Nummer."
            .to_owned(),
    );
    let mut used = Vec::new();
    for sku in skus {
        let path = format!("/v1/manufacturing/where-used/{sku}?mode=direct&limit=100");
        let found = run
            .owners
            .get(Owner::Manufacturing, &path, run.scope, run.bearer)
            .await;
        // Without the right to read them the proposal says nothing about them.
        let Ok(Some(found)) = found else { continue };
        let assemblies = assemblies(&found);
        if !assemblies.is_empty() {
            used.push(format!("{sku} ({assemblies})"));
        }
    }
    if !used.is_empty() {
        let list = used.join("; ");
        run.say(
            format!("Already used in assemblies: {list}."),
            format!("Schon in Baugruppen verwendet: {list}."),
        );
    }
}

/// The first assemblies by number, each once.
fn assemblies(found: &Value) -> String {
    const NAMED: usize = 3;
    let mut skus: Vec<&str> = found["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| text(&item["parent"]["sku"]))
        .collect();
    skus.sort_unstable();
    skus.dedup();
    let more = skus.len().saturating_sub(NAMED);
    skus.truncate(NAMED);
    let mut list = skus.join(", ");
    if more > 0 {
        let _ = write!(list, ", +{more}");
    }
    list
}

fn counted(articles: &[&Value], one: &str, several: &str) -> String {
    let count = articles.len();
    format!("{count} {}", if count == 1 { one } else { several })
}

/// The first articles by number and name, so a person tells two proposals apart.
fn named(articles: &[&Value], more: &str) -> String {
    const NAMED: usize = 3;
    let mut list: Vec<String> = articles
        .iter()
        .take(NAMED)
        .map(|article| {
            let sku = article["sku"].as_str().unwrap_or_default();
            match article["name"].as_str() {
                Some(name) => format!("{sku} ({})", name.chars().take(40).collect::<String>()),
                None => sku.to_owned(),
            }
        })
        .collect();
    if articles.len() > NAMED {
        list.push(format!("{} {more}", articles.len() - NAMED));
    }
    list.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposal_begins_with_the_first_articles() {
        let article = |n: u8| json!({"sku": format!("TEST-{n}"), "name": format!("Halter {n}")});
        let articles: Vec<Value> = (1..=5).map(article).collect();
        let articles: Vec<&Value> = articles.iter().collect();
        assert_eq!(named(&articles[..1], "more"), "TEST-1 (Halter 1)");
        assert_eq!(counted(&articles[..1], "article", "articles"), "1 article");
        assert_eq!(
            named(&articles, "more"),
            "TEST-1 (Halter 1), TEST-2 (Halter 2), TEST-3 (Halter 3), 2 more"
        );
    }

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
