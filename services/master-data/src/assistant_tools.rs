//! The assistant's typed read tools over Articles: search with filters and sort, and what an
//! Article costs at which supplier. Registry discovers them at `GET /v1/assistant/tools`; each
//! runs with the caller's own credentials and permission.
use crate::{
    article_commercial::{Kind, PriceBreak, price_at},
    article_search::Query,
    classification::{self, CLASSIFICATION_READ, technical_data},
    domain::{Article, Scope},
    http::{PURCHASE_PRICE_READ, problem, unavailable},
    store::Store,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::bson::{Document, doc};
use nabs_assistant_tools::{
    CATALOG_PATH, Catalog, Column, ColumnType, Param, ParamType, Spec, Table,
};
use nabs_identity::{Auth, Denial};
use nabs_values::{Decimal, UnitPrice};
use num_bigint::BigInt;
use serde_json::{Map, Value, json};
use std::{cmp::Ordering, collections::BTreeMap, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

const ARTICLE_READ: &str = "master-data.article.read";
const PARTNER_READ: &str = "master-data.partner.read";
const DEADLINE: Duration = Duration::from_secs(5);
/// Keep only the best rows after each batch, even in a large catalogue.
const SORT_BATCH: usize = 1000;
const KINDS: [&str; 5] = [
    "goods",
    "machine",
    "spare_part",
    "bought_in_part",
    "service",
];

fn article_search() -> Spec {
    Spec {
        name: "article_search".into(),
        description:
            "List articles (Artikel) and services (Leistungen, kind service). Omit filters \
                      to list all, use limit for a count. Most expensive: sort sales_price, \
                      direction desc. attributes holds the technical data (Merkmale)."
                .into(),
        permission: ARTICLE_READ.into(),
        kind: "article".into(),
        parameters: vec![
            Param::new(
                "text",
                ParamType::Text,
                "Words of the name or of the technical data such as EPLAN or 400 V, or the SKU",
            ),
            Param::new(
                "name_contains",
                ParamType::Text,
                "Literal part of the name only, ignoring case",
            ),
            Param::new("skus", ParamType::Texts, "Only these SKUs"),
            Param::new("kind", ParamType::Choice, "Only articles of this kind").choices(&KINDS),
            Param::new(
                "tag",
                ParamType::Text,
                "Only articles carrying this tag (Schlagwort), such as Ersatzteil",
            ),
            Param::new(
                "sort",
                ParamType::Choice,
                "Sort key (default sku); prices by currency, missing prices last",
            )
            .choices(&["sku", "name", "sales_price", "purchase_price"]),
            Param::new(
                "direction",
                ParamType::Choice,
                "Sort direction (default asc)",
            )
            .choices(&["asc", "desc"]),
            Param::new(
                "limit",
                ParamType::Integer,
                "At most this many rows (default 25)",
            )
            .maximum(50),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("kind", "Kind", ColumnType::Text),
            Column::new("sales_price", "Sales price", ColumnType::Money),
            sales_vat(),
            Column::new("purchase_price", "Purchase price", ColumnType::Money),
            Column::new("tags", "Tags", ColumnType::Text),
            Column::new("attributes", "Attributes", ColumnType::Text),
            Column::new("article_id", "Article ID", ColumnType::Id),
        ],
    }
}

/// Whether the sales prices are net or include VAT; purchase prices are always net.
fn sales_vat() -> Column {
    Column::new("sales_price_vat", "Sales price VAT", ColumnType::Text)
}

/// The cell of [`sales_vat`] for an article that has a sales price.
fn vat_word(price: Option<&UnitPrice>, includes_vat: bool) -> Option<&'static str> {
    price.map(|_| if includes_vat { "incl. VAT" } else { "net" })
}

fn article_prices() -> Spec {
    Spec {
        name: "article_prices".into(),
        description: "What an article costs: its sales price and the purchase price, lead time \
                      and article number at its preferred supplier, with quantity breaks \
                      (Staffelpreise). Give quantity for the price that applies to it."
            .into(),
        permission: ARTICLE_READ.into(),
        kind: "article".into(),
        parameters: vec![
            Param::new("sku", ParamType::Text, "The SKU of one article"),
            Param::new("skus", ParamType::Texts, "The SKUs of several articles").maximum(50),
            Param::new(
                "quantity",
                ParamType::Integer,
                "Quantity in the price's unit, for the price its quantity break gives",
            )
            .maximum(1_000_000),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("sales_price", "Sales price", ColumnType::Money),
            sales_vat(),
            Column::new("purchase_price", "Purchase price", ColumnType::Money),
            Column::new(
                "sales_price_breaks",
                "Sales quantity breaks",
                ColumnType::Text,
            ),
            Column::new(
                "purchase_price_breaks",
                "Purchase quantity breaks",
                ColumnType::Text,
            ),
            Column::new("quantity", "Quantity", ColumnType::Number),
            Column::new(
                "sales_price_at_quantity",
                "Sales price at quantity",
                ColumnType::Money,
            ),
            Column::new(
                "purchase_price_at_quantity",
                "Purchase price at quantity",
                ColumnType::Money,
            ),
            Column::new("supplier", "Supplier", ColumnType::Text),
            Column::new(
                "supplier_article_number",
                "Supplier article number",
                ColumnType::Text,
            ),
            Column::new("lead_time_days", "Lead time (days)", ColumnType::Number),
        ],
    }
}

fn article_classes() -> Spec {
    Spec {
        name: "article_classes".into(),
        description: "The article classes (Artikelklassen) of the company, each with its \
                      attributes (Merkmale, Attribute) and what their values look like."
            .into(),
        permission: CLASSIFICATION_READ.into(),
        kind: "article_class".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("class", "Class", ColumnType::Text),
            Column::new("attributes", "Attributes", ColumnType::Text),
        ],
    }
}

/// The tools; for someone who may not see purchase prices without every column, sort key and
/// word about them, so neither a row nor an order of rows tells one.
fn specs(sees_purchase_prices: bool) -> [Spec; 3] {
    let mut specs = [article_search(), article_prices(), article_classes()];
    if !sees_purchase_prices {
        for spec in &mut specs {
            spec.columns
                .retain(|column| !column.key.starts_with("purchase_price"));
            for param in &mut spec.parameters {
                param.choices.retain(|choice| choice != "purchase_price");
            }
        }
        specs[1].description = "What an article sells for, with quantity breaks (Staffelpreise), \
                                and its preferred supplier with lead time and article number. \
                                The person may not see purchase prices (Einkaufspreise). Give \
                                quantity for the price that applies to it."
            .into();
    }
    specs
}

/// Only the cells the spec has a column for.
fn shown(spec: &Spec, value: Value) -> Map<String, Value> {
    let mut cells = row(value);
    cells.retain(|key, _| spec.columns.iter().any(|column| column.key == *key));
    cells
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let catalog_auth = auth.clone();
    let run_auth = auth.clone();
    Router::new()
        .route(
            CATALOG_PATH,
            get(move |headers: HeaderMap| async move { catalog(&catalog_auth, &headers) }),
        )
        .route(
            "/v1/assistant/tools/{name}",
            post(
                move |State(store): State<Store>,
                      Path(name): Path<String>,
                      headers: HeaderMap,
                      body: Bytes| async move {
                    let mut response = run(&run_auth, &store, &name, &headers, &body).await;
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                },
            ),
        )
}

fn denied(denial: Denial) -> Response {
    match denial {
        Denial::Unauthenticated => (
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            problem(
                StatusCode::UNAUTHORIZED,
                "A valid bearer access token is required",
            ),
        )
            .into_response(),
        Denial::InvalidScope => problem(
            StatusCode::BAD_REQUEST,
            "Valid tenant and organization headers are required",
        ),
        Denial::Forbidden => problem(
            StatusCode::FORBIDDEN,
            "Operation not permitted in the requested scope",
        ),
    }
}

/// The tools the caller may run in the requested scope.
fn catalog(auth: &Auth, headers: &HeaderMap) -> Response {
    let mut tools = Vec::new();
    let sees = auth.authorize(headers, PURCHASE_PRICE_READ).is_ok();
    for spec in specs(sees) {
        match auth.authorize(headers, &spec.permission) {
            Ok(_) => tools.push(spec),
            Err(Denial::Forbidden) => {}
            Err(denial) => return denied(denial),
        }
    }
    Json(Catalog { tools }).into_response()
}

async fn run(auth: &Auth, store: &Store, name: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let sees = auth.authorize(headers, PURCHASE_PRICE_READ).is_ok();
    let Some(spec) = specs(sees).into_iter().find(|spec| spec.name == name) else {
        return problem(StatusCode::NOT_FOUND, "Unknown assistant tool");
    };
    let scope = match auth.authorize(headers, &spec.permission) {
        Ok(scope) => scope,
        Err(denial) => return denied(denial),
    };
    let Ok(arguments) = serde_json::from_slice::<Value>(body) else {
        return problem(StatusCode::BAD_REQUEST, "Arguments must be a JSON object");
    };
    let arguments = match spec.arguments(&arguments) {
        Ok(arguments) => arguments,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    let partners = auth.authorize(headers, PARTNER_READ).is_ok();
    let attributes = auth.authorize(headers, CLASSIFICATION_READ).is_ok();
    let result = timeout(DEADLINE, async {
        match spec.name.as_str() {
            "article_search" => {
                let mut arguments = arguments;
                let mut found = search(store, scope, &spec, arguments.clone(), attributes).await?;
                // A word that is in no name may be in the technical data.
                if matches!(&found, Ok(table) if table.total == 0)
                    && !arguments.contains_key("text")
                    && let Some(words) = arguments.remove("name_contains")
                {
                    arguments.insert("text".into(), words);
                    found = search(store, scope, &spec, arguments, attributes).await?;
                }
                Ok(found)
            }
            "article_classes" => {
                let rows: Vec<Map<String, Value>> = classification::overview(store, scope)
                    .await?
                    .into_iter()
                    .map(|(class, attributes)| {
                        Map::from_iter([
                            ("class".to_owned(), class.into()),
                            ("attributes".to_owned(), attributes.into()),
                        ])
                    })
                    .collect();
                let total = rows.len() as u64;
                Ok(Ok(Table::new(&spec, arguments, rows, total)))
            }
            _ => prices(store, scope, &spec, arguments, partners).await,
        }
    })
    .await;
    match result {
        Ok(Ok(Ok(table))) => Json(table).into_response(),
        Ok(Ok(Err(detail))) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
        Ok(Err(error)) => unavailable("assistant_tool", error),
        Err(_) => problem(StatusCode::SERVICE_UNAVAILABLE, "Persistence unavailable"),
    }
}

type Outcome = mongodb::error::Result<Result<Table, &'static str>>;

fn texts(arguments: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    let list = arguments.get(key)?.as_array()?;
    Some(
        list.iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
    )
}

fn price(price: Option<&UnitPrice>) -> Option<Value> {
    price.and_then(|price| serde_json::to_value(price).ok())
}

/// `from 10 EA: 10.50 EUR; from 50 EA: 9.80 EUR`, with the basis when it is not one unit.
fn breaks_text(breaks: &[PriceBreak]) -> Option<String> {
    if breaks.is_empty() {
        return None;
    }
    let text: Vec<String> = breaks
        .iter()
        .map(|step| {
            let per = &step.price.per;
            let basis = if per.value.units() == 1 && per.value.scale() == 0 {
                String::new()
            } else {
                format!(" per {per}")
            };
            format!(
                "from {}: {} {}{basis}",
                step.from, step.price.amount, step.price.currency
            )
        })
        .collect();
    Some(text.join("; "))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Goods => "goods",
        Kind::Machine => "machine",
        Kind::SparePart => "spare_part",
        Kind::BoughtInPart => "bought_in_part",
        Kind::Service => "service",
    }
}

/// Compare per unit, including prices quoted per 100 pieces. Cross multiplication
/// avoids rounding, even for the largest supported price and quantity basis.
fn unit_order(left: &UnitPrice, right: &UnitPrice) -> Ordering {
    if left.per.value == right.per.value {
        return left.amount.cmp(&right.amount);
    }
    let cross = |a: &UnitPrice, b: &UnitPrice| {
        BigInt::from(a.amount.units())
            * b.per.value.units()
            * 10u64.pow(u32::from(b.amount.scale() + a.per.value.scale()))
    };
    cross(left, right).cmp(&cross(right, left))
}

/// Group by currency and always place articles without a price last.
fn by_price(left: Option<&UnitPrice>, right: Option<&UnitPrice>, descending: bool) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => left
            .currency
            .to_string()
            .cmp(&right.currency.to_string())
            .then_with(|| {
                if descending {
                    unit_order(right, left)
                } else {
                    unit_order(left, right)
                }
            }),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn sort_price(article: &Article, sales: bool) -> Option<&UnitPrice> {
    let facts = &article.commercial.as_ref()?.facts;
    if sales {
        facts.sales_price.as_ref()
    } else {
        facts.purchase_price.as_ref()
    }
}

async fn search(
    store: &Store,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
    attributes: bool,
) -> Outcome {
    // Text matches and listed SKUs narrow the Articles together.
    let mut wanted: Option<Vec<String>> = None;
    if let Some(text) = arguments.get("text").and_then(Value::as_str) {
        let Some(query) = Query::text(text) else {
            return Ok(Err("The search text is not valid"));
        };
        let found = store.search_articles(scope, query, 100).await?;
        wanted = Some(
            found
                .matches
                .into_iter()
                .map(|article| article.sku)
                .collect(),
        );
    }
    if let Some(listed) = texts(&arguments, "skus") {
        let listed: Vec<String> = listed.iter().map(|sku| sku.to_ascii_uppercase()).collect();
        wanted = Some(match wanted {
            Some(found) => found
                .into_iter()
                .filter(|sku| listed.contains(sku))
                .collect(),
            None => listed,
        });
    }
    let mut filter = Store::scope_selector(scope);
    if let Some(skus) = wanted {
        filter.insert("sku", doc! { "$in": skus });
    }
    if let Some(kind) = arguments.get("kind").and_then(Value::as_str) {
        filter.insert("commercial.kind", kind);
    }
    if let Some(tag) = arguments.get("tag").and_then(Value::as_str) {
        let ids = store
            .article_tags()
            .tagged(scope.tenant, scope.organization, tag)
            .await?;
        filter.insert("_id", doc! { "$in": ids });
    }
    let name = arguments
        .get("name_contains")
        .and_then(Value::as_str)
        .map(str::to_lowercase);
    let sort = arguments
        .get("sort")
        .and_then(Value::as_str)
        .unwrap_or("sku");
    let descending = arguments.get("direction").and_then(Value::as_str) == Some("desc");
    let compare = |l: &Article, r: &Article| {
        let (a, b) = if descending { (r, l) } else { (l, r) };
        match sort {
            "name" => a.name.cmp(&b.name),
            "sales_price" | "purchase_price" => {
                let sales = sort == "sales_price";
                by_price(sort_price(l, sales), sort_price(r, sales), descending)
            }
            _ => a.sku.cmp(&b.sku),
        }
        .then_with(|| l.sku.cmp(&r.sku))
    };
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let mut articles = Vec::new();
    let mut total = 0;
    let mut cursor = store.articles().find(filter).max_time(DEADLINE).await?;
    while cursor.advance().await? {
        let article = cursor.deserialize_current()?;
        if name
            .as_ref()
            .is_some_and(|part| !article.name.to_lowercase().contains(part))
        {
            continue;
        }
        total += 1;
        articles.push(article);
        if articles.len() == SORT_BATCH {
            articles.sort_unstable_by(compare);
            articles.truncate(limit);
        }
    }
    articles.sort_unstable_by(compare);
    articles.truncate(limit);
    let tags = store
        .article_tags()
        .of(
            scope.tenant,
            scope.organization,
            articles.iter().map(|article| article.id.to_string()),
        )
        .await?;
    // Only a search asks what the articles are like; a plain list stays short.
    let searched = ["text", "name_contains", "skus"];
    let data = if attributes && searched.iter().any(|key| arguments.contains_key(*key)) {
        technical_data(store, scope, articles.iter().map(|article| article.id)).await?
    } else {
        BTreeMap::new()
    };
    let includes_vat = crate::company_profile::prices_include_vat(store, scope).await?;
    let rows = articles
        .iter()
        .map(|article| {
            let facts = article.commercial.as_ref().map(|c| &c.facts);
            let tags = tags
                .get(&article.id.to_string())
                .filter(|tags| !tags.is_empty())
                .map(|tags| tags.join(", "));
            shown(
                spec,
                json!({
                    "tags": tags,
                    "attributes": data.get(&article.id),
                    "article_id": article.id,
                    "sku": article.sku,
                    "name": article.name,
                    "kind": facts.map(|f| kind_name(f.kind)),
                    "sales_price": price(facts.and_then(|f| f.sales_price.as_ref())),
                    "sales_price_vat":
                        vat_word(facts.and_then(|f| f.sales_price.as_ref()), includes_vat),
                    "purchase_price": price(facts.and_then(|f| f.purchase_price.as_ref())),
                }),
            )
        })
        .collect();
    Ok(Ok(Table::new(spec, arguments, rows, total)))
}

async fn prices(
    store: &Store,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
    partners: bool,
) -> Outcome {
    let mut skus = texts(&arguments, "skus").unwrap_or_default();
    if let Some(sku) = arguments.get("sku").and_then(Value::as_str) {
        skus.insert(0, sku.to_owned());
    }
    if skus.is_empty() {
        return Ok(Err("Name an article by its SKU"));
    }
    // A person may write the SKU in lower case; SKUs are stored in upper case.
    let skus: Vec<String> = skus.iter().map(|sku| sku.to_ascii_uppercase()).collect();
    let mut filter = Store::scope_selector(scope);
    filter.insert("sku", doc! { "$in": &skus });
    let mut articles = read(store, filter).await?;
    articles.sort_by_key(|article| skus.iter().position(|sku| *sku == article.sku));
    let suppliers: Vec<Uuid> = articles
        .iter()
        .filter_map(|article| {
            Some(
                article
                    .commercial
                    .as_ref()?
                    .facts
                    .preferred_supplier
                    .as_ref()?
                    .partner_id,
            )
        })
        .collect();
    let names = if partners {
        partner_names(store, scope, &suppliers).await?
    } else {
        BTreeMap::new()
    };
    let quantity = arguments
        .get("quantity")
        .and_then(Value::as_u64)
        .and_then(|n| Decimal::new(i128::from(n), 0).ok());
    let includes_vat = crate::company_profile::prices_include_vat(store, scope).await?;
    let rows: Vec<_> = articles
        .iter()
        .map(|article| {
            let facts = article.commercial.as_ref().map(|c| &c.facts);
            let supplier = facts.and_then(|f| f.preferred_supplier.as_ref());
            let at = |base: Option<&UnitPrice>, steps: &[PriceBreak]| {
                let quantity = quantity.as_ref()?;
                price(Some(price_at(base?, steps, quantity)))
            };
            let sales_breaks = facts.map_or(&[][..], |f| &f.sales_price_breaks);
            let purchase_breaks = facts.map_or(&[][..], |f| &f.purchase_price_breaks);
            let sales_price = facts.and_then(|f| f.sales_price.as_ref());
            let purchase_price = facts.and_then(|f| f.purchase_price.as_ref());
            shown(spec, json!({
                "sku": article.sku,
                "name": article.name,
                "sales_price": price(sales_price),
                "sales_price_vat": vat_word(sales_price, includes_vat),
                "purchase_price": price(purchase_price),
                "sales_price_breaks": breaks_text(sales_breaks),
                "purchase_price_breaks": breaks_text(purchase_breaks),
                "quantity": arguments.get("quantity"),
                "sales_price_at_quantity": at(sales_price, sales_breaks),
                "purchase_price_at_quantity": at(purchase_price, purchase_breaks),
                "supplier": supplier.and_then(|s| names.get(&s.partner_id)),
                "supplier_article_number": supplier.and_then(|s| s.supplier_article_number.as_ref()),
                "lead_time_days": supplier.map(|s| s.lead_time_days),
            }))
        })
        .collect();
    let total = rows.len() as u64;
    Ok(Ok(Table::new(spec, arguments, rows, total)))
}

/// A row without its empty cells.
fn row(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(cells) => cells.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        _ => Map::new(),
    }
}

async fn read(store: &Store, filter: Document) -> mongodb::error::Result<Vec<Article>> {
    let mut cursor = store
        .articles()
        .find(filter)
        .sort(doc! { "sku": 1 })
        .collation(Store::binary_collation())
        .await?;
    let mut articles = Vec::new();
    while cursor.advance().await? {
        articles.push(cursor.deserialize_current()?);
    }
    Ok(articles)
}

async fn partner_names(
    store: &Store,
    scope: Scope,
    ids: &[Uuid],
) -> mongodb::error::Result<BTreeMap<Uuid, String>> {
    let mut filter = Store::scope_selector(scope);
    filter.insert(
        "_id",
        doc! { "$in": ids.iter().map(ToString::to_string).collect::<Vec<_>>() },
    );
    let mut cursor = store
        .database()
        .collection::<Document>("partners")
        .find(filter)
        .projection(doc! { "_id": 1, "name": 1 })
        .await?;
    let mut names = BTreeMap::new();
    while cursor.advance().await? {
        let partner = cursor.deserialize_current()?;
        if let (Some(id), Ok(name)) = (
            partner
                .get_str("_id")
                .ok()
                .and_then(|id| Uuid::try_parse(id).ok()),
            partner.get_str("name"),
        ) {
            names.insert(id, name.to_owned());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_valid() {
        for spec in specs(true).into_iter().chain(specs(false)) {
            assert!(spec.valid(), "{}", spec.name);
        }
    }

    #[test]
    fn without_the_permission_no_tool_shows_or_sorts_by_a_purchase_price() {
        let [search, prices, _] = specs(false);
        for spec in [&search, &prices] {
            let text = serde_json::to_string(spec).unwrap();
            assert!(!text.contains("purchase_price"), "{text}");
            assert!(
                shown(
                    spec,
                    json!({"sku": "A", "purchase_price": 1, "purchase_price_breaks": "x",
                    "purchase_price_at_quantity": 1})
                )
                .keys()
                .eq(["sku"])
            );
        }
        assert!(
            search
                .arguments(&json!({"sort": "purchase_price"}))
                .is_err()
        );
        assert!(search.arguments(&json!({"sort": "sales_price"})).is_ok());
        assert!(
            specs(true)[0]
                .arguments(&json!({"sort": "purchase_price"}))
                .is_ok()
        );
    }

    #[test]
    fn most_expensive_first_compares_unit_prices_and_keeps_unpriced_articles_last() {
        let price = |amount: &str, per: &str| {
            serde_json::from_value::<UnitPrice>(
                json!({"amount":amount,"currency":"EUR","per":{"value":per,"unit":"EA"}}),
            )
            .unwrap()
        };
        let single = price("1.52", "1");
        let bulk = price("151.999999", "100");
        assert_eq!(by_price(Some(&single), Some(&bulk), true), Ordering::Less);
        assert_eq!(
            by_price(Some(&single), Some(&bulk), false),
            Ordering::Greater
        );
        assert_eq!(by_price(None, Some(&bulk), true), Ordering::Greater);
    }
}
