//! Exports of tables as XLSX or CSV, built once for every service.
//!
//! A list has its export next to it: `{list}/export` takes the filters of the list, reads the
//! list page by page through the service's own route with the caller's credentials, and writes
//! the wanted columns. So an export shows exactly what the caller may read on the list, and
//! what the list withholds (such as purchase prices) is not in the file either. `format=json`
//! answers a question about the same rows: the first ones, their number and their sums.
mod file;
mod rows;

pub use file::{Cell, Format, Label, Language, ROWS_HEADER, Table, label};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{DefaultBodyLimit, Request},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{MethodFilter, on},
};
use nabs_identity::{Auth, Scope};
use nabs_owner_http::problem::Problem;
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

/// More rows are refused with a plain message, so one export never blocks the service.
pub const MAX_ROWS: usize = 10_000;
const MAX_PAGE_BYTES: usize = 32 * 1024 * 1024;
/// Room for the longest list of articles the Article catalog is filtered by.
const MAX_FILTER_BYTES: usize = 256 * 1024;

/// What a cell shows of an item. Text parameters are JSON pointers into it.
#[derive(Clone, Copy)]
pub enum Show {
    Text(&'static str),
    Number(&'static str),
    /// `{"amount", "currency"}`: the amount. Give the currency a column of its own.
    Money(&'static str),
    /// A day, or the UTC day of a timestamp.
    Date(&'static str),
    /// A code with its words.
    Word(&'static str, &'static [(&'static str, Label)]),
    /// A list of texts, separated by commas.
    Texts(&'static str),
    Of(fn(&Value, Language) -> Cell),
}

pub struct Column {
    /// The column of the list this belongs to; several may share one.
    pub id: &'static str,
    pub label: Label,
    pub show: Show,
    /// Needed to find the record again: in every export.
    pub always: bool,
    /// Left out when no row has a value.
    pub sparse: bool,
}

/// The same column, left out when no row has a value, such as a price the caller may not see.
pub const fn sparse(column: Column) -> Column {
    Column {
        sparse: true,
        ..column
    }
}

/// In the extensions of the requests an export sends to its own list, never on one from
/// outside: the list may then add what only the file shows.
#[derive(Clone, Copy)]
pub struct Exporting;

pub const fn column(id: &'static str, en: &'static str, de: &'static str, show: Show) -> Column {
    Column {
        id,
        label: label(en, de),
        show,
        always: false,
        sparse: false,
    }
}

pub const fn key(id: &'static str, en: &'static str, de: &'static str, show: Show) -> Column {
    Column {
        id,
        label: label(en, de),
        show,
        always: true,
        sparse: false,
    }
}

/// How the list hands out its next page: a value of the answer goes back as `after`.
#[derive(Clone, Copy)]
pub enum Paging {
    /// A GET list: the query parameter and the field of the answer.
    Query {
        after: &'static str,
        next: &'static str,
    },
    /// A POST query: `after` and `limit` in the body, `next_after` in the answer.
    Body,
    /// A GET list that counts: `offset` rows are skipped.
    Offset,
    /// The list answers everything at once.
    Whole,
}

/// A filter the export knows and the list does not.
pub type Filter = (&'static str, fn(&Value, &str) -> bool);

/// One record as a file, such as a quotation with its lines: written from the answer of its
/// own read, so it holds nothing that read does not show.
pub struct Record {
    /// The path of the read, with its parameters in braces; the export is at `{path}/export`.
    pub path: &'static str,
    pub permission: &'static str,
    /// The table, or `None` when the answer has none.
    pub table: fn(&Value, Language) -> Option<Table>,
}

pub struct List {
    /// The path of the list; the export is at `{path}/export`.
    pub path: &'static str,
    pub name: Label,
    /// The permission the list needs. The list checks it too; here it names who exports.
    pub permission: &'static str,
    pub paging: Paging,
    /// The field of the answer that holds the rows.
    pub items: &'static str,
    /// The largest page the list gives; `None` when it takes no `limit`.
    pub page: Option<usize>,
    /// Where `q` looks, for a list without a text search of its own. `*` stands for every entry.
    pub search: &'static [&'static str],
    pub filters: &'static [Filter],
    pub columns: &'static [Column],
}

/// How the caller wants the file, taken out of the list's own parameters.
pub struct Wanted {
    pub format: Format,
    /// `format=json`: an answer about the rows instead of a file.
    rows: Option<rows::Asked>,
    pub language: Language,
    /// Only how many rows the file would have; no file.
    count: bool,
    columns: Option<Vec<String>>,
    q: Option<String>,
    filters: Vec<(usize, String)>,
    /// What is left for the list.
    rest: String,
}

fn refused(status: StatusCode, detail: &str) -> Box<Response> {
    Box::new(Problem::new(status).with_detail(detail).into_response())
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' => {
                let hex = text.get(index + 1..index + 3)?;
                decoded.push(u8::from_str_radix(hex, 16).ok()?);
                index += 2;
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8(decoded).ok()
}

impl Wanted {
    /// Reads `format`, `language`, `columns`, `q` (where the list has none) and the filters of
    /// the export from a query string.
    pub fn of(query: &str, list: Option<&List>) -> Result<Self, Box<Response>> {
        let rows = list.is_some() && query.split('&').any(|pair| pair == "format=json");
        let mut wanted = Self {
            format: Format::Xlsx,
            rows: rows.then(rows::Asked::default),
            language: Language::De,
            count: false,
            columns: None,
            q: None,
            filters: Vec::new(),
            rest: String::new(),
        };
        let bad = |name: &str| refused(StatusCode::BAD_REQUEST, &format!("Invalid {name}"));
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode(value).ok_or_else(|| bad("query"))?;
            let filter =
                list.and_then(|list| list.filters.iter().position(|(known, _)| *known == name));
            if let Some(asked) = &mut wanted.rows
                && let Some(right) = asked.take(name, &value)
            {
                if !right {
                    return Err(bad(name));
                }
                continue;
            }
            match name {
                "format" if rows => {}
                "format" => {
                    wanted.format = match value.as_str() {
                        "xlsx" => Format::Xlsx,
                        "csv" => Format::Csv,
                        _ => return Err(bad("format: xlsx or csv")),
                    }
                }
                "language" => {
                    wanted.language = match value.as_str() {
                        "de" => Language::De,
                        "en" => Language::En,
                        _ => return Err(bad("language: de or en")),
                    }
                }
                "count" => {
                    wanted.count = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(bad("count: true or false")),
                    }
                }
                "columns" => {
                    wanted.columns = Some(value.split(',').map(str::to_owned).collect());
                }
                "q" if list.is_some_and(|list| {
                    !list.search.is_empty() || matches!(list.paging, Paging::Body)
                }) =>
                {
                    wanted.q = Some(value.trim().to_lowercase()).filter(|q| !q.is_empty());
                }
                "limit" | "after" | "cursor" | "page" => {
                    return Err(refused(
                        StatusCode::BAD_REQUEST,
                        "An export holds every page of the list",
                    ));
                }
                _ => match filter {
                    Some(index) => wanted.filters.push((index, value)),
                    None => {
                        if !wanted.rest.is_empty() {
                            wanted.rest.push('&');
                        }
                        wanted.rest.push_str(pair);
                    }
                },
            }
        }
        Ok(wanted)
    }

    /// The file, written to the log, or only its number of rows.
    fn answer(&self, scope: Scope, what: &str, table: Table) -> Response {
        let rows = table.rows.len();
        if self.count {
            let headers = [(ROWS_HEADER, rows.to_string())];
            return (StatusCode::NO_CONTENT, headers).into_response();
        }
        exported(scope, what, rows, self.format);
        table.download(self.format, self.language)
    }

    fn columns<'a>(&self, all: &'a [Column]) -> Vec<&'a Column> {
        all.iter()
            .filter(|column| {
                column.always
                    || self
                        .columns
                        .as_ref()
                        .is_none_or(|chosen| chosen.iter().any(|id| id == column.id))
            })
            .collect()
    }
}

/// Every value a pointer with `*` leads to.
fn values<'a>(item: &'a Value, pointer: &str) -> Vec<&'a Value> {
    match pointer.split_once("/*") {
        None => item.pointer(pointer).into_iter().collect(),
        Some((list, rest)) => item
            .pointer(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|entry| values(entry, rest))
            .collect(),
    }
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl Show {
    pub fn cell(self, item: &Value, language: Language) -> Cell {
        let at = |pointer: &str| item.pointer(pointer).and_then(text);
        let of = |cell: fn(String) -> Cell, value: Option<String>| value.map_or(Cell::Empty, cell);
        match self {
            Self::Text(pointer) => of(Cell::text, at(pointer)),
            Self::Number(pointer) => of(Cell::Number, at(pointer)),
            Self::Money(pointer) => of(Cell::Money, at(&format!("{pointer}/amount"))),
            Self::Date(pointer) => of(
                Cell::Date,
                at(pointer).map(|value| value.chars().take(10).collect()),
            ),
            Self::Word(pointer, words) => at(pointer).map_or(Cell::Empty, |code| {
                Cell::text(
                    words
                        .iter()
                        .find(|(known, _)| *known == code)
                        .map_or(code.as_str(), |(_, word)| language.say(*word)),
                )
            }),
            Self::Texts(pointer) => Cell::text(
                values(item, &format!("{pointer}/*"))
                    .into_iter()
                    .filter_map(text)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Self::Of(cell) => cell(item, language),
        }
    }
}

/// The rows of `items` in the wanted columns.
pub fn table(name: Label, columns: &[&Column], items: &[Value], language: Language) -> Table {
    let columns: Vec<&&Column> = columns
        .iter()
        .filter(|column| {
            !column.sparse
                || items
                    .iter()
                    .any(|item| column.show.cell(item, language) != Cell::Empty)
        })
        .collect();
    Table {
        name: language.say(name).to_owned(),
        notes: Vec::new(),
        header: columns
            .iter()
            .map(|column| language.say(column.label).to_owned())
            .collect(),
        rows: items
            .iter()
            .map(|item| {
                columns
                    .iter()
                    .map(|column| column.show.cell(item, language))
                    .collect()
            })
            .collect(),
    }
}

/// Writes down who exported what: the table and its size, never its contents.
fn exported(scope: Scope, what: &str, rows: usize, format: Format) {
    tracing::info!(
        tenant = %scope.tenant,
        organization = %scope.organization,
        actor = %scope.actor,
        table = what,
        rows,
        ?format,
        "table exported"
    );
}

/// Adds the export of each list to a finished router, so that every layer of the service
/// (such as the one that withholds prices) also stands between the list and its export.
pub fn with_exports(
    router: Router,
    auth: &Auth,
    lists: &'static [List],
    records: &'static [Record],
) -> Router {
    let mut exports = Router::new();
    for record in records {
        let (inner, auth) = (router.clone(), Arc::new(auth.clone()));
        exports = exports.route(
            &format!("{}/export", record.path),
            on(MethodFilter::GET, move |request: Request| {
                let (inner, auth) = (inner.clone(), auth.clone());
                async move { export_record(inner, &auth, record, request).await }
            }),
        );
    }
    for list in lists {
        let (inner, auth) = (router.clone(), Arc::new(auth.clone()));
        let method = match list.paging {
            // The filter as a body, or only a text as `q`.
            Paging::Body => MethodFilter::POST.or(MethodFilter::GET),
            _ => MethodFilter::GET,
        };
        exports = exports.route(
            &format!("{}/export", list.path),
            on(method, move |request: Request| {
                let (inner, auth) = (inner.clone(), auth.clone());
                async move { export(inner, &auth, list, request).await }
            })
            .layer(DefaultBodyLimit::max(MAX_FILTER_BYTES)),
        );
    }
    router.merge(exports)
}

async fn export(inner: Router, auth: &Auth, list: &'static List, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let scope = match auth.authorize(&parts.headers, list.permission) {
        Ok(scope) => scope,
        Err(denial) => return denial.scoped_http_status().into_response(),
    };
    let wanted = match Wanted::of(parts.uri.query().unwrap_or_default(), Some(list)) {
        Ok(wanted) => wanted,
        Err(response) => return *response,
    };
    let Ok(body) = to_bytes(body, MAX_FILTER_BYTES).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let items = match read(&inner, list, &parts.headers, &wanted, &body).await {
        Ok(items) => items,
        Err(response) => return *response,
    };
    if let Some(asked) = &wanted.rows {
        let answer = asked.answer(list.columns, &items, wanted.language);
        let headers = [(header::CACHE_CONTROL, "no-store")];
        return (headers, axum::Json(answer)).into_response();
    }
    let columns = wanted.columns(list.columns);
    let table = table(list.name, &columns, &items, wanted.language);
    wanted.answer(scope, list.path, table)
}

async fn export_record(
    inner: Router,
    auth: &Auth,
    record: &'static Record,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    let scope = match auth.authorize(&parts.headers, record.permission) {
        Ok(scope) => scope,
        Err(denial) => return denial.scoped_http_status().into_response(),
    };
    let wanted = match Wanted::of(parts.uri.query().unwrap_or_default(), None) {
        Ok(wanted) => wanted,
        Err(response) => return *response,
    };
    let path = parts.uri.path().trim_end_matches("/export");
    let answer = match ask(
        &inner,
        Method::GET,
        &format!("{path}?{}", wanted.rest),
        &parts.headers,
        None,
    )
    .await
    {
        Ok(answer) => answer,
        Err(response) => return *response,
    };
    let Some(table) = (record.table)(&answer, wanted.language) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    wanted.answer(scope, record.path, table)
}

/// The service's own answer to the caller. What it refuses, the export refuses with the same
/// words.
async fn ask(
    inner: &Router,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    body: Option<String>,
) -> Result<Value, Box<Response>> {
    let unavailable = || Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response());
    let mut request = Request::builder().method(method).uri(path);
    if let Some(target) = request.headers_mut() {
        *target = headers.clone();
        target.remove(header::CONTENT_LENGTH);
        target.remove(header::TRANSFER_ENCODING);
        let json = header::HeaderValue::from_static("application/json");
        target.insert(header::ACCEPT, json.clone());
        if body.is_some() {
            target.insert(header::CONTENT_TYPE, json);
        }
    }
    let request = request
        .extension(Exporting)
        .body(body.map_or_else(Body::empty, Body::from))
        .map_err(|_| unavailable())?;
    let response = match inner.clone().oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if response.status() != StatusCode::OK {
        return Err(Box::new(response));
    }
    let bytes = to_bytes(response.into_body(), MAX_PAGE_BYTES)
        .await
        .map_err(|_| unavailable())?;
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}

impl List {
    fn keeps(&self, item: &Value, wanted: &Wanted) -> bool {
        wanted
            .filters
            .iter()
            .all(|(index, value)| (self.filters[*index].1)(item, value))
            && wanted.q.as_ref().is_none_or(|q| {
                // Without fields to look in, the list searched itself.
                self.search.is_empty()
                    || self
                        .search
                        .iter()
                        .flat_map(|pointer| values(item, pointer))
                        .filter_map(text)
                        .any(|value| value.to_lowercase().contains(q))
            })
    }
}

/// Every matching item of the list, page by page.
async fn read(
    inner: &Router,
    list: &List,
    headers: &HeaderMap,
    wanted: &Wanted,
    body: &Bytes,
) -> Result<Vec<Value>, Box<Response>> {
    let unavailable = || Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response());
    let mut query = match (list.paging, body.is_empty()) {
        (Paging::Body, false) => serde_json::from_slice::<Value>(body)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| refused(StatusCode::BAD_REQUEST, "Invalid JSON request"))?,
        _ => Value::Object(serde_json::Map::new()),
    };
    if let (Paging::Body, Some(q)) = (list.paging, &wanted.q) {
        query["query"] = q.clone().into();
    }
    let mut items = Vec::new();
    let mut after: Option<Value> = None;
    let mut read = 0;
    loop {
        let mut path = format!("{}?{}", list.path, wanted.rest);
        let mut add = |name: &str, value: &str| {
            if !path.ends_with('?') {
                path.push('&');
            }
            path.push_str(name);
            path.push('=');
            for byte in value.bytes() {
                if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                    path.push(char::from(byte));
                } else {
                    path.push_str(&format!("%{byte:02X}"));
                }
            }
        };
        let method = if let Paging::Body = list.paging {
            query["limit"] = list.page.into();
            if let Some(after) = &after {
                query["after"] = after.clone();
            }
            Method::POST
        } else {
            if let Some(limit) = list.page {
                add("limit", &limit.to_string());
            }
            match (list.paging, &after) {
                (Paging::Query { after: name, .. }, Some(after)) => {
                    add(name, &text(after).ok_or_else(unavailable)?);
                }
                (Paging::Offset, _) => add("offset", &read.to_string()),
                _ => {}
            }
            Method::GET
        };
        let body = (method == Method::POST).then(|| query.to_string());
        let mut page = ask(inner, method, &path, headers, body).await?;
        let next = match list.paging {
            Paging::Query { next, .. } => page[next].take(),
            Paging::Body => page["next_after"].take(),
            Paging::Offset | Paging::Whole => Value::Null,
        };
        let Value::Array(found) = page[list.items].take() else {
            return Err(unavailable());
        };
        let full = list.page.is_some_and(|limit| found.len() >= limit);
        read += found.len();
        items.extend(found.into_iter().filter(|item| list.keeps(item, wanted)));
        if items.len() > MAX_ROWS {
            return Err(Box::new(Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
                .with_type("urn:nabs:problem:export-too-large", "Too many rows")
                .with_detail(format!(
                    "An export holds at most {MAX_ROWS} rows. Narrow the list with a search or a filter."
                ))
                .into_response()));
        }
        let more = match list.paging {
            Paging::Offset => full,
            Paging::Whole => false,
            // A cursor that does not move would never end.
            _ => !next.is_null() && after.as_ref() != Some(&next),
        };
        if !more {
            return Ok(items);
        }
        after = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const STATUS: &[(&str, Label)] = &[("open", label("Open", "Offen"))];
    static LIST: List = List {
        path: "/v1/things",
        name: label("Things", "Dinge"),
        permission: "things.read",
        paging: Paging::Query {
            after: "after",
            next: "next_after",
        },
        items: "items",
        page: Some(2),
        search: &["/name", "/lines/*/sku"],
        filters: &[("status", |item, value| item["status"] == value)],
        columns: &[
            key("number", "Number", "Nummer", Show::Text("/number")),
            column("status", "Status", "Status", Show::Word("/status", STATUS)),
            column("total", "Total", "Summe", Show::Money("/total")),
            column("tags", "Tags", "Tags", Show::Texts("/tags")),
        ],
    };

    async fn things(axum::extract::RawQuery(query): axum::extract::RawQuery) -> Response {
        let query = query.unwrap_or_default();
        assert!(query.starts_with("customer=a%20b&limit=2"), "{query}");
        let (items, next) = if query.ends_with("after=2") {
            (
                json!([{"number": "3", "status": "open", "name": "Third", "total": {"amount": "3.5"},
                     "tags": ["x", "y"]}]),
                Value::Null,
            )
        } else {
            (
                json!([{"number": "1", "status": "closed", "name": "First"},
                    {"number": "2", "status": "open", "lines": [{"sku": "THI-RD"}, {"sku": "B"}]}]),
                json!("2"),
            )
        };
        axum::Json(json!({"items": items, "next_after": next})).into_response()
    }

    #[tokio::test]
    async fn reads_every_page_and_keeps_what_was_searched_and_filtered() {
        let inner = Router::new().route("/v1/things", axum::routing::get(things));
        let rows = async |query: &str| {
            let wanted = Wanted::of(query, Some(&LIST)).unwrap();
            let items = read(&inner, &LIST, &HeaderMap::new(), &wanted, &Bytes::new())
                .await
                .unwrap();
            table(
                LIST.name,
                &wanted.columns(LIST.columns),
                &items,
                wanted.language,
            )
        };
        let all = rows("customer=a%20b").await;
        assert_eq!(all.header, ["Nummer", "Status", "Summe", "Tags"]);
        assert_eq!(all.rows.len(), 3);
        assert_eq!(
            all.rows[2][1..],
            [
                Cell::text("Offen"),
                Cell::Money("3.5".into()),
                Cell::text("x, y")
            ]
        );
        let open = rows("status=open&customer=a%20b&columns=total&language=en").await;
        assert_eq!(open.header, ["Number", "Total"]);
        assert_eq!(open.rows.len(), 2);
        assert_eq!(
            rows("customer=a%20b&q=THI-rd").await.rows[0][0],
            Cell::text("2")
        );
    }

    #[test]
    fn unknown_formats_and_pages_are_refused() {
        for query in ["format=pdf", "language=fr", "limit=5", "after=x", "q=%zz"] {
            assert!(Wanted::of(query, Some(&LIST)).is_err(), "{query}");
        }
    }
}
