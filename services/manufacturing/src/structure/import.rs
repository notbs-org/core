//! One call that brings a structure from a CAD or PDM system: Articles by SKU through Master
//! Data, draft revisions through the authoring path, and a report with the plausibility check.
//! An import never releases and never overwrites: it fills empty Article facts and reports
//! what differs. The same request again answers the recorded report.
use super::{
    ARTICLE_READ, Api, DRAFT, Issue, Reply, bearer, body,
    drafts::{self, Wanted},
    engine::label,
    model::{self, BomDoc, Key, MAX_LINES, MAX_PIECES, Origin, Status, UNIT},
    plausibility, query, store,
};
use crate::{
    App,
    bom::{
        DRAFT as DRAFT_KEY, article, serves, valid_sku,
        versions::{self, Stock},
    },
};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use mongodb::{
    Collection, IndexModel,
    bson::{Bson, DateTime, Document, Uuid as BsonUuid, doc},
    options::IndexOptions,
};
use nabs_identity::Scope;
use nabs_values::{Decimal, Quantity, UnitCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;

pub(super) const BODY: usize = 256 * 1024;
const MAX_NODES: usize = 1000;
const MAX_DEPTH: usize = 16;
const MAX_TEXT: usize = 64;
const DEADLINE: Duration = Duration::from_secs(60);
const CONCURRENT: usize = 8;
const IDEMPOTENCY_KEY: &str = "idempotency-key";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    sku: String,
    name: String,
    #[serde(default)]
    drawing_number: Option<String>,
    #[serde(default)]
    cad_revision: Option<String>,
    #[serde(default)]
    net_weight_kg: Option<String>,
    components: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    sku: String,
    name: String,
    quantity: String,
    /// Without one the quantity is in the unit the article is counted in.
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    drawing_number: Option<String>,
    #[serde(default)]
    cad_revision: Option<String>,
    #[serde(default)]
    supplier: Option<SupplierHint>,
    #[serde(default)]
    purchase_price: Option<PriceHint>,
    #[serde(default)]
    net_weight_kg: Option<String>,
    #[serde(default)]
    components: Vec<Node>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SupplierHint {
    code: String,
    lead_time_days: u16,
    #[serde(default)]
    article_number: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PriceHint {
    amount: String,
    currency: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    #[serde(default)]
    dry_run: bool,
}

/// An Article the structure needs, with the hints for its empty facts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wish {
    sku: String,
    name: String,
    leaf: bool,
    /// What the structure says it is counted in; after [`Plan::count_in`] always known.
    unit: Option<String>,
    supplier: Option<SupplierHint>,
    price: Option<PriceHint>,
    /// In kilograms, canonical.
    weight: Option<String>,
}

impl Wish {
    fn quantity(&self, value: &Decimal) -> Option<Quantity> {
        Some(Quantity::new(*value, self.unit().parse().ok()?))
    }

    fn unit(&self) -> &str {
        self.unit.as_deref().unwrap_or(UNIT)
    }
}

/// A component, how much of it in the unit of its article, and the version of a subassembly.
type Part = (String, Decimal, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Assembly {
    key: Key,
    name: String,
    /// In the order of the structure.
    lines: Vec<Part>,
    drawing_number: Option<String>,
    cad_revision: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
struct Drawing {
    sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    drawing_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cad_revision: Option<String>,
}

#[derive(Debug, Default)]
struct Plan {
    articles: BTreeMap<String, Wish>,
    /// Subassemblies before the assemblies that use them; the top assembly last.
    assemblies: Vec<Assembly>,
    drawings: Vec<Drawing>,
    nodes: usize,
}

fn printable(text: &str, max: usize) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed == text
        && text.chars().count() <= max
        && !text.chars().any(char::is_control)
}

/// `3`, `3.0` or `2.350`, as far as a line in this unit may name it. Without a unit only the
/// decimals are known to be too many.
fn amount(quantity: &str, unit: Option<&str>) -> Option<Decimal> {
    let (whole, fraction) = quantity.split_once('.').unwrap_or((quantity, "0"));
    if whole.is_empty()
        || fraction.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let value: Decimal = canonical(quantity).parse().ok()?;
    let within = match unit {
        Some(unit) => model::valid_amount(&Quantity::new(value, unit.parse().ok()?)),
        None => value.is_positive() && value.scale() <= 3 && !too_much(&value),
    };
    within.then_some(value)
}

/// More than one line may name.
fn too_much(value: &Decimal) -> bool {
    value.units() > i128::from(MAX_PIECES) * 10_i128.pow(u32::from(value.scale()))
}

fn valid_amount(amount: &str) -> bool {
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, "0"));
    !whole.is_empty()
        && !fraction.is_empty()
        && whole.len() <= 12
        && fraction.len() <= 6
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
}

/// More than 0 and up to 1,000,000 kg, to the gram, as Master Data keeps it.
fn weight(kilograms: &str) -> Option<String> {
    if !valid_amount(kilograms) {
        return None;
    }
    let canonical = canonical(kilograms);
    let value: Decimal = canonical.parse().ok()?;
    (value.is_positive()
        && value.scale() <= 3
        && value.units() <= 1_000_000 * 10_i128.pow(u32::from(value.scale())))
    .then_some(canonical)
}

/// `7.250` and `07.25` are `7.25`, the only way Master Data takes an amount.
fn canonical(amount: &str) -> String {
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    let whole = match whole.trim_start_matches('0') {
        "" => "0",
        digits => digits,
    };
    match fraction.trim_end_matches('0') {
        "" => whole.to_owned(),
        digits => format!("{whole}.{digits}"),
    }
}

fn same_amount(a: &str, b: &str) -> bool {
    canonical(a) == canonical(b)
}

fn refused(issues: Vec<Issue>) -> Api {
    Api::invalid("invalid_import", "The structure cannot be imported").with_issues(issues)
}

impl Plan {
    fn issue(issues: &mut Vec<Issue>, code: &'static str, sku: &str, detail: String) {
        issues.push(Issue::error(code, Some(sku), detail));
    }

    fn quantity(issues: &mut Vec<Issue>, sku: &str, unit: Option<&str>, quantity: &str) {
        let detail = match unit {
            Some(UNIT) => format!("{sku} needs 1 to 1000000 whole pieces, not {quantity}"),
            unit => format!(
                "{sku} needs more than 0 and up to 1000000 {} with at most three decimals, not {quantity}",
                unit.unwrap_or("of its unit")
            ),
        };
        Self::issue(issues, "invalid_quantity", sku, detail);
    }

    fn texts(issues: &mut Vec<Issue>, sku: &str, values: [&Option<String>; 2]) {
        if values
            .iter()
            .any(|value| value.as_deref().is_some_and(|v| !printable(v, MAX_TEXT)))
        {
            Self::issue(
                issues,
                "invalid_drawing",
                sku,
                format!(
                    "Drawing number and CAD revision of {sku} have 1 to 64 printable characters"
                ),
            );
        }
    }

    fn wish(&mut self, issues: &mut Vec<Issue>, wish: Wish) {
        match self.articles.get(&wish.sku) {
            Some(known) if known.name != wish.name => Self::issue(
                issues,
                "inconsistent_article",
                &wish.sku,
                format!("{} has two names in this structure", wish.sku),
            ),
            Some(known)
                if (wish.price.is_some() && known.price.is_some() && known.price != wish.price)
                    || (wish.supplier.is_some()
                        && known.supplier.is_some()
                        && known.supplier != wish.supplier)
                    || (wish.weight.is_some()
                        && known.weight.is_some()
                        && known.weight != wish.weight) =>
            {
                Self::issue(
                    issues,
                    "inconsistent_article",
                    &wish.sku,
                    format!(
                        "{} has two different price, supplier or weight hints",
                        wish.sku
                    ),
                );
            }
            Some(known)
                if wish.unit.is_some() && known.unit.is_some() && known.unit != wish.unit =>
            {
                Self::issue(
                    issues,
                    "inconsistent_article",
                    &wish.sku,
                    format!("{} is used with two different units", wish.sku),
                );
            }
            Some(known) => {
                let merged = Wish {
                    unit: known.unit.clone().or(wish.unit),
                    leaf: known.leaf && wish.leaf,
                    supplier: known.supplier.clone().or(wish.supplier),
                    price: known.price.clone().or(wish.price),
                    weight: known.weight.clone().or(wish.weight),
                    ..known.clone()
                };
                self.articles.insert(merged.sku.clone(), merged);
            }
            None => {
                self.articles.insert(wish.sku.clone(), wish);
            }
        }
    }

    /// Checks one node and everything below it; returns the line its parent gets.
    fn node(
        &mut self,
        issues: &mut Vec<Issue>,
        node: &Node,
        depth: usize,
        above: &mut Vec<String>,
    ) -> Option<Part> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return None;
        }
        if depth > MAX_DEPTH {
            if !issues.iter().any(|issue| issue.code == "too_deep") {
                Self::issue(
                    issues,
                    "too_deep",
                    &node.sku,
                    "The structure is nested deeper than 16 levels".into(),
                );
            }
            return None;
        }
        let sku = node.sku.as_str();
        if !valid_sku(sku) {
            Self::issue(
                issues,
                "invalid_sku",
                sku,
                format!("{sku:?} is not a valid SKU (A-Z, 0-9 and -, at most 32 characters)"),
            );
            return None;
        }
        if !printable(&node.name, 120) {
            Self::issue(
                issues,
                "invalid_name",
                sku,
                format!("The name of {sku} has 1 to 120 printable characters"),
            );
        }
        let assembled = !node.components.is_empty();
        let unit = match &node.unit {
            Some(unit) => Some(unit.to_uppercase()),
            None => assembled.then(|| UNIT.to_owned()),
        };
        let count = if unit
            .as_ref()
            .is_some_and(|unit| unit.parse::<UnitCode>().is_err())
        {
            Self::issue(
                issues,
                "unsupported_unit",
                sku,
                format!("The unit of {sku} is not a unit code such as EA, M or KG"),
            );
            None
        } else if assembled && unit.as_deref() != Some(UNIT) {
            Self::issue(
                issues,
                "unsupported_unit",
                sku,
                format!("{sku} is an assembly and counted in whole pieces (EA)"),
            );
            None
        } else {
            let count = amount(&node.quantity, unit.as_deref());
            if count.is_none() {
                Self::quantity(issues, sku, unit.as_deref(), &node.quantity);
            }
            count
        };
        Self::texts(issues, sku, [&node.drawing_number, &node.cad_revision]);
        if node.drawing_number.is_some() || node.cad_revision.is_some() {
            self.drawings.push(Drawing {
                sku: sku.to_owned(),
                drawing_number: node.drawing_number.clone(),
                cad_revision: node.cad_revision.clone(),
            });
        }
        if let Some(price) = &node.purchase_price
            && (!valid_amount(&price.amount)
                || price.currency.len() != 3
                || !price.currency.bytes().all(|b| b.is_ascii_uppercase()))
        {
            Self::issue(
                issues,
                "invalid_price",
                sku,
                format!(
                    "The purchase price of {sku} needs a decimal amount and a currency such as EUR"
                ),
            );
        }
        if let Some(supplier) = &node.supplier
            && (!printable(&supplier.code, 32)
                || supplier.lead_time_days > 365
                || supplier
                    .article_number
                    .as_deref()
                    .is_some_and(|number| !printable(number, 64)))
        {
            Self::issue(
                issues,
                "invalid_supplier",
                sku,
                format!(
                    "The supplier hint of {sku} needs a code, 0 to 365 lead time days and an optional article number"
                ),
            );
        }
        let weighed = node.net_weight_kg.as_deref().map(weight);
        if weighed == Some(None) {
            Self::issue(
                issues,
                "invalid_weight",
                sku,
                format!(
                    "The net weight of {sku} needs more than 0 and up to 1000000 kg with at most three decimals"
                ),
            );
        }
        self.wish(
            issues,
            Wish {
                sku: sku.to_owned(),
                name: node.name.clone(),
                leaf: !assembled,
                unit,
                supplier: node.supplier.clone(),
                price: node.purchase_price.clone(),
                weight: weighed.flatten(),
            },
        );
        if node.components.is_empty() {
            return Some((sku.to_owned(), count?, None));
        }
        if above.iter().any(|known| known == sku) {
            Self::issue(issues, "cycle", sku, format!("{sku} contains itself"));
            return None;
        }
        above.push(sku.to_owned());
        let mut lines: Vec<Part> = Vec::new();
        let mut beyond = false;
        for child in &node.components {
            let Some(line) = self.node(issues, child, depth + 1, above) else {
                continue;
            };
            match lines.iter_mut().find(|known| known.0 == line.0) {
                Some(known) => {
                    match known.1.checked_add(&line.1) {
                        Ok(sum) => known.1 = sum,
                        Err(_) => beyond = true,
                    }
                    known.2 = known.2.take().or(line.2);
                }
                None => lines.push(line),
            }
        }
        above.pop();
        if beyond || lines.len() > MAX_LINES || lines.iter().any(|line| too_much(&line.1)) {
            Self::issue(
                issues,
                "structure_limit_exceeded",
                sku,
                format!("{sku} may have at most 100 lines of at most 1000000 pieces or units"),
            );
        }
        let assembly = Assembly {
            key: (sku.to_owned(), DRAFT_KEY.to_owned()),
            name: node.name.clone(),
            lines,
            drawing_number: node.drawing_number.clone(),
            cad_revision: node.cad_revision.clone(),
        };
        match self
            .assemblies
            .iter()
            .find(|known| known.key == assembly.key)
        {
            Some(known) if known.lines != assembly.lines => Self::issue(
                issues,
                "inconsistent_assembly",
                sku,
                format!("{sku} appears twice with different components"),
            ),
            Some(_) => {}
            None => self.assemblies.push(assembly),
        }
        Some((sku.to_owned(), count?, Some(DRAFT_KEY.to_owned())))
    }

    fn of(command: &Command) -> Reply<Self> {
        let top = Node {
            sku: command.sku.clone(),
            name: command.name.clone(),
            quantity: "1".into(),
            unit: None,
            drawing_number: command.drawing_number.clone(),
            cad_revision: command.cad_revision.clone(),
            supplier: None,
            purchase_price: None,
            net_weight_kg: command.net_weight_kg.clone(),
            components: command.components.iter().map(Node::clone_shallow).collect(),
        };
        let mut plan = Self::default();
        let mut issues = Vec::new();
        if command.components.is_empty() {
            issues.push(Issue::error(
                "no_lines",
                Some(&command.sku),
                "The structure needs at least one component",
            ));
        }
        plan.node(&mut issues, &top, 0, &mut Vec::new());
        if plan.nodes > MAX_NODES {
            issues.push(Issue::error(
                "structure_limit_exceeded",
                None,
                "An import has at most 1000 parts",
            ));
        }
        if !issues.is_empty() {
            return Err(refused(issues));
        }
        Ok(plan)
    }

    /// Counts every component in the unit its article has: `stock` holds the articles Master
    /// Data knows; a new one takes the unit the structure gives, else pieces.
    fn count_in(&mut self, stock: &BTreeMap<String, Stock>) -> Vec<Issue> {
        let mut issues = Vec::new();
        for wish in self.articles.values_mut().filter(|wish| wish.leaf) {
            match (stock.get(&wish.sku), &wish.unit) {
                (Some(known), None) => wish.unit = Some(known.unit().to_owned()),
                (None, None) => wish.unit = Some(UNIT.to_owned()),
                _ => {}
            }
        }
        let mut told = BTreeSet::new();
        for (sku, value, _) in self.assemblies.iter().flat_map(|a| &a.lines) {
            let Some(wish) = self.articles.get(sku) else {
                continue;
            };
            let Some(quantity) = wish.quantity(value) else {
                continue;
            };
            let refused = stock
                .get(sku)
                .and_then(|stock| stock.refuses(sku, &quantity));
            if let Some(refused) = refused {
                if told.insert(sku) {
                    Self::issue(&mut issues, "unsupported_unit", sku, refused);
                }
            } else if !model::valid_amount(&quantity) && told.insert(sku) {
                Self::quantity(&mut issues, sku, Some(wish.unit()), &value.to_string());
            }
        }
        issues
    }

    /// The parts of an assembly with their exact quantities.
    fn wanted(&self, assembly: &Assembly) -> Option<Vec<Wanted>> {
        assembly
            .lines
            .iter()
            .map(|(sku, value, revision)| {
                Some(Wanted {
                    sku: sku.clone(),
                    quantity: self.articles.get(sku)?.quantity(value)?,
                    revision: revision.clone(),
                })
            })
            .collect()
    }

    /// The top assembly comes last.
    fn top(&self) -> Option<&Assembly> {
        self.assemblies.last()
    }
}

impl Node {
    fn clone_shallow(&self) -> Self {
        Self {
            sku: self.sku.clone(),
            name: self.name.clone(),
            quantity: self.quantity.clone(),
            unit: self.unit.clone(),
            drawing_number: self.drawing_number.clone(),
            cad_revision: self.cad_revision.clone(),
            supplier: self.supplier.clone(),
            purchase_price: self.purchase_price.clone(),
            net_weight_kg: self.net_weight_kg.clone(),
            components: self.components.iter().map(Self::clone_shallow).collect(),
        }
    }
}

// --- Report -----------------------------------------------------------------------------

#[derive(Serialize)]
struct ArticleRef {
    sku: String,
    name: String,
    /// The hints applied to the new Article.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    filled: Vec<&'static str>,
}

#[derive(Serialize)]
struct Filled {
    sku: String,
    name: String,
    filled: Vec<&'static str>,
}

#[derive(Serialize, Default)]
struct Articles {
    created: Vec<ArticleRef>,
    updated: Vec<Filled>,
    unchanged: Vec<String>,
}

#[derive(Serialize, Clone)]
struct Conflict {
    sku: String,
    field: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imported: Option<String>,
    detail: String,
}

#[derive(Serialize, Clone)]
struct RevisionOutcome {
    sku: String,
    revision: String,
    identifier: String,
    /// created, unchanged (the same structure already exists) or conflict.
    outcome: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<i64>,
}

#[derive(Serialize)]
struct Source {
    sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cad_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drawing_number: Option<String>,
}

#[derive(Serialize)]
struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    import_id: Option<String>,
    key: String,
    dry_run: bool,
    imported_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    source: Source,
    articles: Articles,
    revisions: Vec<RevisionOutcome>,
    draft: RevisionOutcome,
    conflicts: Vec<Conflict>,
    drawings: Vec<Drawing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plausibility: Option<plausibility::Report>,
}

// --- Stored imports -----------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(rename = "_id")]
    id: String,
    tenant: String,
    organization: String,
    key: String,
    /// The request body, to tell a repeated request from a different one with the same key.
    body: String,
    report: Document,
    created_at: DateTime,
}

pub(crate) async fn ensure_index(imports: &Collection<Record>) -> mongodb::error::Result<()> {
    imports
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant": 1, "organization": 1, "key": 1 })
                .options(
                    IndexOptions::builder()
                        .name("bom_import_key_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

fn company(scope: Scope) -> Document {
    store::base(scope)
}

/// The report of the import that created a draft, for the BOM detail.
pub(super) async fn report_of(app: &App, scope: Scope, id: &str) -> Reply<Option<Value>> {
    let mut filter = company(scope);
    filter.insert("_id", id);
    Ok(app
        .imports
        .find_one(filter)
        .await?
        .map(|record| Bson::Document(record.report).into_relaxed_extjson()))
}

/// A stored report as this caller may see it: without the right to purchase prices the article
/// prices it compared and its plausibility check, which works with them, are left out.
pub(super) fn shown(mut report: Value, sees_prices: bool) -> Value {
    if sees_prices {
        return report;
    }
    for conflict in report["conflicts"].as_array_mut().into_iter().flatten() {
        if conflict["field"] == "purchase_price"
            && let Some(conflict) = conflict.as_object_mut()
        {
            conflict.remove("stored");
            conflict.remove("imported");
        }
    }
    if let Some(report) = report.as_object_mut() {
        report.remove("plausibility");
    }
    report
}

fn idempotency_key(headers: &HeaderMap) -> Reply<Option<String>> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return if headers.contains_key(IDEMPOTENCY_KEY) {
            Err(invalid_key())
        } else {
            Ok(None)
        };
    };
    value
        .to_str()
        .ok()
        .filter(|key| (1..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic()))
        .map(|key| Some(key.to_owned()))
        .ok_or_else(invalid_key)
}

fn invalid_key() -> Api {
    Api::new(
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "Idempotency-Key has 1 to 128 visible ASCII characters",
    )
}

// --- The import ---------------------------------------------------------------------------

/// What an import does with one assembly.
struct Found {
    outcome: RevisionOutcome,
    /// The draft to write, over an earlier import nobody has worked on since.
    write: bool,
    replaced: Option<BomDoc>,
}

/// Whether a stored bill of materials has exactly these parts. A subassembly may name a later
/// version that replaces the stored one.
fn same_parts(parts: &[Wanted], document: &BomDoc) -> bool {
    parts.len() == document.lines.len()
        && parts.iter().all(|part| {
            document.lines.iter().any(|line| {
                line.sku == part.sku
                    && line.quantity == part.quantity
                    && match (&line.revision, &part.revision) {
                        (Some(stored), Some(version)) => {
                            version == DRAFT_KEY || serves(stored, version)
                        }
                        (stored, version) => stored == version,
                    }
            })
        })
}

/// Compares each assembly with what the article has: the parts of its newest bill of materials
/// or of its draft change nothing; other parts become its draft. The lines of `plan` then name
/// the versions of the subassemblies.
async fn compare(app: &App, scope: Scope, plan: &mut Plan) -> Reply<Vec<Found>> {
    let mut all = Vec::new();
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    for index in 0..plan.assemblies.len() {
        for (sku, _, version) in &mut plan.assemblies[index].lines {
            if let Some(known) = versions.get(sku) {
                *version = Some(known.clone());
            }
        }
        let assembly = &plan.assemblies[index];
        let parts = plan.wanted(assembly).ok_or_else(uncounted)?;
        let sku = &assembly.key.0;
        let draft = store::get(&app.boms, scope, sku, DRAFT_KEY).await?;
        let released = super::explosion::newest(app, scope, sku).await?;
        let mut replaced = None;
        let (outcome, stored) = match (draft, released) {
            (Some(draft), _) if same_parts(&parts, &draft) => ("unchanged", Some(draft)),
            (None, Some(newest)) if same_parts(&parts, &newest) => ("unchanged", Some(newest)),
            (Some(draft), _) if draft.untouched() => {
                replaced = Some(draft);
                ("created", None)
            }
            (Some(draft), _) => ("conflict", Some(draft)),
            (None, _) => ("created", None),
        };
        let revision = stored
            .as_ref()
            .map_or(DRAFT_KEY, |document| &document.revision)
            .to_owned();
        versions.insert(sku.clone(), revision.clone());
        all.push(Found {
            outcome: RevisionOutcome {
                sku: sku.clone(),
                identifier: label(&(sku.clone(), revision.clone())),
                revision,
                outcome,
                status: stored
                    .as_ref()
                    .map_or(Status::Draft, |document| document.status)
                    .name(),
                version: stored.as_ref().map(|document| document.version),
            },
            write: outcome == "created",
            replaced,
        });
    }
    Ok(all)
}

fn uncounted() -> Api {
    Api::from(StatusCode::SERVICE_UNAVAILABLE)
}

/// What Master Data counts the bought parts of the structure in; new ones are left out.
async fn stock_units(
    bearer: &HeaderValue,
    scope: Scope,
    plan: &Plan,
) -> Reply<BTreeMap<String, Stock>> {
    async fn stock(
        bearer: &HeaderValue,
        scope: Scope,
        sku: &str,
    ) -> Result<Option<Stock>, StatusCode> {
        let Some(article) = article::find_by_sku(bearer, scope, sku).await? else {
            return Ok(None);
        };
        let id = article["id"]
            .as_str()
            .and_then(|id| Uuid::try_parse(id).ok());
        let id = id.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(Some(versions::read(bearer, scope, id).await?.stock))
    }
    let mut found = BTreeMap::new();
    let leaves: Vec<&String> = plan
        .articles
        .values()
        .filter(|wish| wish.leaf)
        .map(|wish| &wish.sku)
        .collect();
    for chunk in leaves.chunks(CONCURRENT) {
        let mut tasks = tokio::task::JoinSet::new();
        for &sku in chunk {
            let (bearer, sku) = (bearer.clone(), sku.clone());
            tasks.spawn(async move {
                let stock = stock(&bearer, scope, &sku).await;
                (sku, stock)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let (sku, stock) = joined.map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
            if let Some(stock) = stock.map_err(owner_failure)? {
                found.insert(sku, stock);
            }
        }
    }
    Ok(found)
}

enum Settled {
    Created(ArticleRef),
    Kept(String, String, Vec<&'static str>),
}

/// The commercial facts to send so that empty ones are filled, and what differs.
fn fill(
    stored: Option<&Value>,
    wish: &Wish,
    supplier: Option<Result<Option<Uuid>, StatusCode>>,
    sees_prices: bool,
) -> (Option<Value>, Vec<&'static str>, Vec<Conflict>) {
    let mut filled = Vec::new();
    let mut conflicts = Vec::new();
    if wish.price.is_none() && wish.supplier.is_none() && wish.weight.is_none() {
        return (None, filled, conflicts);
    }
    let conflict =
        |field, stored: Option<String>, imported: Option<String>, detail: String| Conflict {
            sku: wish.sku.clone(),
            field,
            stored,
            imported,
            detail,
        };
    // A price or a supplier says what kind of article it is, a weight does not.
    if stored.is_none() && wish.price.is_none() && wish.supplier.is_none() {
        conflicts.push(conflict(
            "net_weight_kg",
            None,
            wish.weight.clone(),
            format!(
                "{} has no kind yet; its weight is filled by an import after somebody chose one",
                wish.sku
            ),
        ));
        return (None, filled, conflicts);
    }
    let mut facts = stored.cloned().unwrap_or_else(|| {
        filled.push("kind");
        json!({ "kind": if wish.leaf { "bought_in_part" } else { "goods" } })
    });
    if facts["kind"] == "service" {
        conflicts.push(conflict(
            "kind",
            Some("service".into()),
            None,
            format!(
                "{} is a service; price, supplier and weight hints are not applied",
                wish.sku
            ),
        ));
        return (None, Vec::new(), conflicts);
    }
    if let Some(facts) = facts.as_object_mut() {
        facts.remove("updated_at");
        facts.remove("updated_by");
        facts.remove("purchase_price_withheld");
    }
    if wish.price.is_some() && !sees_prices {
        conflicts.push(conflict(
            "purchase_price",
            None,
            None,
            format!(
                "The purchase price of {} was not applied; that needs master-data.purchase-price.read",
                wish.sku
            ),
        ));
    } else if let Some(price) = &wish.price {
        let stored = &facts["purchase_price"];
        if stored.is_null() {
            facts["purchase_price"] = json!({
                "amount": canonical(&price.amount), "currency": price.currency,
                "per": { "value": "1", "unit": wish.unit() },
            });
            filled.push("purchase_price");
        } else {
            let per_unit = stored["per"]["unit"] == wish.unit()
                && stored["per"]["value"]
                    .as_str()
                    .is_some_and(|v| same_amount(v, "1"));
            let same = per_unit
                && stored["currency"] == price.currency.as_str()
                && stored["amount"]
                    .as_str()
                    .is_some_and(|a| same_amount(a, &price.amount));
            if !same {
                conflicts.push(conflict(
                    "purchase_price",
                    Some(format!(
                        "{} {} / {} {}",
                        stored["amount"].as_str().unwrap_or("?"),
                        stored["currency"].as_str().unwrap_or("?"),
                        stored["per"]["value"].as_str().unwrap_or("?"),
                        stored["per"]["unit"].as_str().unwrap_or("?"),
                    )),
                    Some(format!(
                        "{} {} / 1 {}",
                        price.amount,
                        price.currency,
                        wish.unit()
                    )),
                    format!("{} keeps its purchase price", wish.sku),
                ));
            }
        }
    }
    if let Some(hint) = &wish.supplier {
        match supplier {
            Some(Ok(Some(partner))) => {
                let stored = &facts["preferred_supplier"];
                if stored.is_null() {
                    let mut preferred = json!({
                        "partner_id": partner, "lead_time_days": hint.lead_time_days,
                    });
                    if let Some(number) = &hint.article_number {
                        preferred["supplier_article_number"] = json!(number);
                    }
                    facts["preferred_supplier"] = preferred;
                    filled.push("preferred_supplier");
                } else if stored["partner_id"].as_str() != Some(partner.to_string().as_str()) {
                    conflicts.push(conflict(
                        "preferred_supplier",
                        stored["partner_id"].as_str().map(str::to_owned),
                        Some(hint.code.clone()),
                        format!("{} keeps its preferred supplier", wish.sku),
                    ));
                }
            }
            Some(Ok(None)) => conflicts.push(conflict(
                "preferred_supplier",
                None,
                Some(hint.code.clone()),
                format!("There is no supplier with the code {}", hint.code),
            )),
            _ => conflicts.push(conflict(
                "preferred_supplier",
                None,
                Some(hint.code.clone()),
                "Suppliers cannot be read with this access (master-data.partner.read)".into(),
            )),
        }
    }
    if let Some(weight) = &wish.weight {
        match facts["net_weight_kg"].as_str() {
            None => {
                facts["net_weight_kg"] = json!(weight);
                filled.push("net_weight_kg");
            }
            Some(stored) if !same_amount(stored, weight) => conflicts.push(conflict(
                "net_weight_kg",
                Some(stored.to_owned()),
                Some(weight.clone()),
                format!("{} keeps its net weight", wish.sku),
            )),
            Some(_) => {}
        }
    }
    // Price breaks need their price; a filled price has none.
    if filled.is_empty() {
        return (None, filled, conflicts);
    }
    (Some(facts), filled, conflicts)
}

fn owner_failure(status: StatusCode) -> Api {
    match status {
        StatusCode::FORBIDDEN => Api::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Importing needs master-data.article.read and, for new Articles, master-data.article.register, with a unit other than EA also master-data.article-unit-roles.write",
        ),
        StatusCode::UNPROCESSABLE_ENTITY => Api::invalid(
            "article_refused",
            "Master Data refused an Article of the structure",
        ),
        status => Api::from(status),
    }
}

async fn settle(
    bearer: HeaderValue,
    scope: Scope,
    wish: Wish,
    supplier: Option<Result<Option<Uuid>, StatusCode>>,
    sees_prices: bool,
    dry_run: bool,
) -> Result<(Settled, Vec<Conflict>), Api> {
    let mut found = article::find_by_sku(&bearer, scope, &wish.sku)
        .await
        .map_err(owner_failure)?;
    let mut created = false;
    if found.is_none() && !dry_run {
        found = match article::register(&bearer, scope, &wish.sku, &wish.name, wish.unit())
            .await
            .map_err(owner_failure)?
        {
            Some(article) => {
                created = true;
                Some(article)
            }
            // Registered meanwhile by someone else: use it like any existing Article.
            None => article::find_by_sku(&bearer, scope, &wish.sku)
                .await
                .map_err(owner_failure)?,
        };
    }
    let mut conflicts = Vec::new();
    let Some(article) = found else {
        // A dry run: the Article would be registered with the hints.
        let (_, filled, conflicts) = fill(None, &wish, supplier, sees_prices);
        return Ok((
            Settled::Created(ArticleRef {
                sku: wish.sku,
                name: wish.name,
                filled,
            }),
            conflicts,
        ));
    };
    let name = article["name"].as_str().unwrap_or_default().to_owned();
    if !created && name != wish.name {
        conflicts.push(Conflict {
            sku: wish.sku.clone(),
            field: "name",
            stored: Some(name.clone()),
            imported: Some(wish.name.clone()),
            detail: format!("{} keeps its name", wish.sku),
        });
    }
    let commercial = article.get("commercial").filter(|facts| !facts.is_null());
    let (facts, mut filled, more) = fill(commercial, &wish, supplier, sees_prices);
    conflicts.extend(more);
    if let (Some(mut facts), false) = (facts, dry_run) {
        let id = article["id"]
            .as_str()
            .and_then(|id| Uuid::try_parse(id).ok())
            .ok_or_else(|| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
        facts["expected_revision"] = article["revision"].clone();
        let refused = match article::set_commercial(&bearer, scope, id, &facts).await {
            Ok(Ok(())) => None,
            Ok(Err(409)) => Some("The Article changed meanwhile; import again".to_owned()),
            Ok(Err(_)) => Some("Master Data refused the price, supplier or weight".to_owned()),
            Err(StatusCode::FORBIDDEN) => Some(
                "Filling price, supplier or weight needs master-data.article-commercial.write"
                    .to_owned(),
            ),
            Err(status) => return Err(Api::from(status)),
        };
        if let Some(detail) = refused {
            conflicts.push(Conflict {
                sku: wish.sku.clone(),
                field: "commercial",
                stored: None,
                imported: Some(filled.join(", ")),
                detail,
            });
            filled.clear();
        }
    }
    let settled = if created {
        Settled::Created(ArticleRef {
            sku: wish.sku,
            name,
            filled,
        })
    } else {
        Settled::Kept(wish.sku, name, filled)
    };
    Ok((settled, conflicts))
}

async fn articles(
    (bearer, sees_prices): (&HeaderValue, bool),
    scope: Scope,
    plan: &Plan,
    dry_run: bool,
) -> Reply<(Articles, Vec<Conflict>)> {
    let mut suppliers: BTreeMap<String, Result<Option<Uuid>, StatusCode>> = BTreeMap::new();
    for wish in plan.articles.values() {
        if let Some(hint) = &wish.supplier
            && !suppliers.contains_key(&hint.code)
        {
            let found = match article::supplier(bearer, scope, &hint.code).await {
                Err(StatusCode::FORBIDDEN) => Err(StatusCode::FORBIDDEN),
                Err(status) => return Err(Api::from(status)),
                found => found,
            };
            suppliers.insert(hint.code.clone(), found);
        }
    }
    let mut report = Articles::default();
    let mut conflicts = Vec::new();
    let wishes: Vec<&Wish> = plan.articles.values().collect();
    for chunk in wishes.chunks(CONCURRENT) {
        let mut tasks = tokio::task::JoinSet::new();
        for (index, wish) in chunk.iter().enumerate() {
            let supplier = wish
                .supplier
                .as_ref()
                .and_then(|hint| suppliers.get(&hint.code).copied());
            let (bearer, wish) = (bearer.clone(), (*wish).clone());
            tasks.spawn(async move {
                let done = settle(bearer, scope, wish, supplier, sees_prices, dry_run).await;
                (index, done)
            });
        }
        let mut done = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            done.push(joined.map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))?);
        }
        done.sort_by_key(|(index, _)| *index);
        for (_, result) in done {
            let (settled, more) = result?;
            conflicts.extend(more);
            match settled {
                Settled::Created(article) => report.created.push(article),
                Settled::Kept(sku, name, filled) if !filled.is_empty() => {
                    report.updated.push(Filled { sku, name, filled });
                }
                Settled::Kept(sku, _, _) => report.unchanged.push(sku),
            }
        }
    }
    Ok((report, conflicts))
}

/// The revision as an import would create it, for the dry run's plausibility check.
fn pending(
    scope: Scope,
    assembly: &Assembly,
    parts: Vec<Wanted>,
    articles: &BTreeMap<String, Wish>,
) -> BomDoc {
    let mut document = BomDoc {
        id: None,
        tenant: scope.tenant.to_string(),
        organization: scope.organization.to_string(),
        sku: assembly.key.0.clone(),
        revision: assembly.key.1.clone(),
        name: assembly.name.clone(),
        article_id: None,
        version_id: None,
        status: Status::Draft,
        source: model::Source::Authored,
        version: 1,
        line_count: 0,
        lines: Vec::new(),
        valid_from: None,
        valid_to: None,
        note: None,
        based_on_revision: None,
        created_by: None,
        created_at: None,
        updated_at: None,
        released_by: None,
        released_at: None,
        reference: None,
        origin: None,
    };
    document.lines = parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| model::Line {
            accepts: None,
            requirement: None,
            position: u32::try_from(index + 1).unwrap_or(u32::MAX),
            name: articles
                .get(&part.sku)
                .map_or_else(|| part.sku.clone(), |wish| wish.name.clone()),
            sku: part.sku,
            quantity: part.quantity,
            revision: part.revision,
            article_id: None,
        })
        .collect();
    document.line_count = u32::try_from(document.lines.len()).unwrap_or(u32::MAX);
    document
}

fn conflict_issues(outcomes: &[Found]) -> Vec<Issue> {
    outcomes
        .iter()
        .map(|found| &found.outcome)
        .filter(|outcome| outcome.outcome == "conflict")
        .map(|outcome| {
            let mut issue = Issue::error(
                "draft_exists",
                Some(&outcome.sku),
                format!(
                    "{} has a draft with other components that somebody works on; release or discard it first",
                    outcome.sku
                ),
            );
            issue.revision = Some(outcome.revision.clone());
            issue
        })
        .collect()
}

pub(super) async fn import(State(app): State<App>, uri: Uri, request: Request) -> Reply<Response> {
    let headers = request.headers().clone();
    let named = super::require_named(&app, &headers, DRAFT)?;
    let scope = named.scope;
    super::require(&app, &headers, ARTICLE_READ)?;
    let bearer = bearer(&headers)?;
    let sees_prices = super::sees_purchase_prices(&app, &headers);
    let options: Options = query(&uri)?;
    let explicit = idempotency_key(&headers)?;
    let raw: Value = body(request).await?;
    let command: Command = serde_json::from_value(raw.clone())
        .map_err(|_| Api::invalid("invalid_body", "The body does not match the import"))?;
    let mut plan = Plan::of(&command)?;
    let top = plan
        .top()
        .cloned()
        .ok_or_else(|| Api::invalid("invalid_import", "The structure cannot be imported"))?;
    let import_id = Uuid::new_v4().to_string();
    // Without a key of its own the same structure again simply changes nothing.
    let key = explicit.unwrap_or_else(|| import_id.clone());
    let text = raw.to_string();
    tokio::time::timeout(DEADLINE, async {
        let mut filter = company(scope);
        filter.insert("key", &key);
        let earlier = app.imports.find_one(filter.clone()).await?;
        if let Some(record) = &earlier
            && !options.dry_run
        {
            let same = serde_json::from_str::<Value>(&record.body).is_ok_and(|body| body == raw);
            if same {
                let report = Bson::Document(record.report.clone()).into_relaxed_extjson();
                return Ok((StatusCode::OK, Json(shown(report, sees_prices))).into_response());
            }
            return Err(Api::conflict(
                "idempotency_conflict",
                "This key was used for another structure; use a new Idempotency-Key",
            ));
        }
        let stock = stock_units(&bearer, scope, &plan).await?;
        let issues = plan.count_in(&stock);
        if !issues.is_empty() {
            return Err(refused(issues));
        }
        let outcomes = compare(&app, scope, &mut plan).await?;
        let issues = conflict_issues(&outcomes);
        if !issues.is_empty() && !options.dry_run {
            return Err(Api::conflict(
                "draft_exists",
                "A part of the structure has a draft with other components that somebody works on",
            )
            .with_issues(issues));
        }
        let (articles, mut conflicts) =
            articles((&bearer, sees_prices), scope, &plan, options.dry_run).await?;
        conflicts.extend(
            outcomes
                .iter()
                .map(|f| &f.outcome)
                .filter(|o| o.outcome == "conflict")
                .map(|o| Conflict {
                    sku: o.sku.clone(),
                    field: "structure",
                    stored: Some(o.identifier.clone()),
                    imported: None,
                    detail: format!("{} already has a draft with other components", o.sku),
                }),
        );
        let now = DateTime::now();
        let mut revisions: Vec<RevisionOutcome> = Vec::new();
        let mut created = Vec::new();
        for (
            assembly,
            Found {
                mut outcome,
                write,
                replaced,
            },
        ) in plan.assemblies.iter().zip(outcomes)
        {
            if write && !options.dry_run {
                let wanted = plan.wanted(assembly).ok_or_else(uncounted)?;
                let origin = Origin {
                    import_id: import_id.clone(),
                    actor: BsonUuid::from_bytes(*scope.actor.as_bytes()),
                    actor_name: named.actor_name.clone(),
                    cad_revision: assembly.cad_revision.clone(),
                    drawing_number: assembly.drawing_number.clone(),
                    imported_at: now,
                };
                let document = drafts::create_imported(
                    &app,
                    scope,
                    &bearer,
                    &assembly.key,
                    wanted,
                    origin,
                    replaced.as_ref(),
                )
                .await?;
                outcome.version = Some(document.version);
                created.push(document);
            } else if write {
                let parts = plan.wanted(assembly).ok_or_else(uncounted)?;
                created.push(pending(scope, assembly, parts, &plan.articles));
            }
            revisions.push(outcome);
        }
        let draft = revisions
            .last()
            .cloned()
            .ok_or_else(|| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
        let subject = match created.iter().find(|document| document.key() == top.key) {
            Some(document) => Some(document.clone()),
            None => store::get(&app.boms, scope, &draft.sku, &draft.revision).await?,
        };
        let pending: Vec<BomDoc> = if options.dry_run { created } else { Vec::new() };
        let plausibility = match subject {
            Some(subject) => plausibility::evaluate(
                &app,
                scope,
                (&bearer, sees_prices),
                &subject,
                None,
                &pending,
            )
            .await
            .ok(),
            None => None,
        };
        let report = Report {
            import_id: (!options.dry_run).then(|| import_id.clone()),
            key: key.clone(),
            dry_run: options.dry_run,
            imported_at: super::iso(Some(now)).unwrap_or_default(),
            actor_name: named.actor_name.clone(),
            source: Source {
                sku: top.key.0.clone(),
                cad_revision: top.cad_revision.clone(),
                drawing_number: top.drawing_number.clone(),
            },
            articles,
            revisions,
            draft,
            conflicts,
            drawings: plan.drawings.clone(),
            plausibility,
        };
        let report = serde_json::to_value(&report)
            .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
        if options.dry_run {
            return Ok((StatusCode::OK, Json(report)).into_response());
        }
        let stored = mongodb::bson::to_document(&report)
            .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
        app.imports
            .insert_one(Record {
                id: import_id.clone(),
                tenant: scope.tenant.to_string(),
                organization: scope.organization.to_string(),
                key,
                body: text,
                report: stored,
                created_at: now,
            })
            .await?;
        tracing::info!(
            event = "bom_imported",
            tenant = %scope.tenant,
            organization = %scope.organization,
            actor = %scope.actor,
            actor_name = named.actor_name.as_deref().unwrap_or(""),
            import_id = %import_id,
            sku = %top.key.0,
            "BOM imported as draft"
        );
        Ok((StatusCode::CREATED, Json(report)).into_response())
    })
    .await
    .map_err(|_| {
        Api::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timeout",
            "A dependency did not answer in time",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(sku: &str, quantity: &str, components: Vec<Node>) -> Node {
        Node {
            sku: sku.into(),
            name: format!("Part {sku}"),
            quantity: quantity.into(),
            unit: Some(UNIT.into()),
            drawing_number: None,
            cad_revision: (!components.is_empty()).then(|| "A".into()),
            supplier: None,
            purchase_price: None,
            net_weight_kg: None,
            components,
        }
    }

    fn command(components: Vec<Node>) -> Command {
        Command {
            sku: "PACKER".into(),
            name: "Packer".into(),
            drawing_number: Some("DRW-100".into()),
            cad_revision: Some("C.2".into()),
            net_weight_kg: None,
            components,
        }
    }

    fn codes(error: Api) -> Vec<&'static str> {
        error.issue_codes()
    }

    #[test]
    fn quantities_are_whole_pieces_or_exact_measures() {
        let read = |text, unit| amount(text, unit).map(|value| value.to_string());
        assert_eq!(read("3", Some("EA")).as_deref(), Some("3"));
        assert_eq!(read("3.00", Some("EA")).as_deref(), Some("3"));
        assert_eq!(read("2.350", Some("M")).as_deref(), Some("2.35"));
        assert_eq!(read("2.35", None).as_deref(), Some("2.35"));
        for bad in ["0", "1.5", "", ".5", "3.", "-1", "1000001", "1e3"] {
            assert_eq!(read(bad, Some("EA")), None, "{bad}");
        }
        for bad in ["0", "2.3505", "1000001", "2,35"] {
            assert_eq!(read(bad, Some("M")), None, "{bad}");
            assert_eq!(read(bad, None), None, "{bad}");
        }
        assert!(same_amount("7.250", "7.25") && same_amount("07", "7.0"));
        assert!(!same_amount("7.25", "7.26"));
        assert_eq!(canonical("012.50"), "12.5");
        assert_eq!(canonical("0.00"), "0");
    }

    fn whole(value: &str) -> Decimal {
        value.parse().unwrap()
    }

    #[test]
    fn a_line_takes_the_unit_of_its_article() {
        let stock = |unit: &str| -> Stock {
            serde_json::from_value(json!({"unit": unit, "increment": "0.01"})).unwrap()
        };
        let known = BTreeMap::from([("CABLE".to_owned(), stock("M"))]);
        let part = |sku: &str, quantity: &str, unit: Option<&str>| Node {
            unit: unit.map(str::to_owned),
            ..node(sku, quantity, vec![])
        };
        let counted = |parts: Vec<Node>| {
            let mut plan = Plan::of(&command(parts)).unwrap();
            let issues = plan.count_in(&known);
            (plan, issues)
        };
        let (plan, issues) = counted(vec![
            part("CABLE", "2.35", None),
            part("GRAIN", "0.4", Some("kg")),
            part("NUT", "3", None),
        ]);
        assert!(issues.is_empty());
        let wanted = plan.wanted(plan.top().unwrap()).unwrap();
        let said: Vec<_> = wanted.iter().map(|w| w.quantity.to_string()).collect();
        assert_eq!(said, ["2.35 M", "0.4 KG", "3 EA"]);

        let details = |parts| -> Vec<String> {
            let (_, issues) = counted(parts);
            issues.into_iter().map(|issue| issue.detail).collect()
        };
        assert_eq!(
            details(vec![part("CABLE", "2", Some("EA"))]),
            ["CABLE is counted in M. Give its quantity in M."]
        );
        assert_eq!(
            details(vec![part("CABLE", "2.355", None)]),
            ["CABLE is counted in steps of 0.01 M."]
        );
        assert_eq!(
            details(vec![part("NUT", "0.5", None)]),
            ["NUT needs 1 to 1000000 whole pieces, not 0.5"]
        );
    }

    #[test]
    fn a_nested_structure_becomes_subassemblies_first() {
        let plan = Plan::of(&command(vec![
            node(
                "FRAME",
                "1",
                vec![node("BOLT", "4", vec![]), node("BOLT", "2", vec![])],
            ),
            node("MOTOR", "2", vec![]),
        ]))
        .unwrap();
        let keys: Vec<&Key> = plan.assemblies.iter().map(|a| &a.key).collect();
        assert_eq!(
            keys,
            [
                &("FRAME".into(), DRAFT_KEY.into()),
                &("PACKER".into(), DRAFT_KEY.into())
            ]
        );
        assert_eq!(
            plan.assemblies[0].lines,
            [("BOLT".into(), whole("6"), None)]
        );
        assert_eq!(
            plan.top().unwrap().lines,
            [
                ("FRAME".into(), whole("1"), Some(DRAFT_KEY.into())),
                ("MOTOR".into(), whole("2"), None)
            ]
        );
        assert_eq!(plan.articles.len(), 4);
        assert!(plan.articles["BOLT"].leaf && !plan.articles["FRAME"].leaf);
    }

    #[test]
    fn bad_structures_are_reported_together() {
        let mut kilo = node("WIRE", "2", vec![]);
        kilo.unit = Some("a coil".into());
        let error = Plan::of(&command(vec![kilo, node("NUT", "0.5", vec![])])).unwrap_err();
        assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let found = codes(error);
        for code in ["unsupported_unit", "invalid_quantity"] {
            assert!(found.contains(&code), "{code} in {found:?}");
        }
        let error = Plan::of(&command(vec![node(
            "A",
            "1",
            vec![node("PACKER", "1", vec![node("X", "1", vec![])])],
        )]))
        .unwrap_err();
        assert!(codes(error).contains(&"cycle"));
    }

    #[test]
    fn hints_fill_only_empty_facts() {
        let wish = Wish {
            sku: "BOLT".into(),
            name: "Bolt".into(),
            leaf: true,
            unit: None,
            supplier: Some(SupplierHint {
                code: "S-1".into(),
                lead_time_days: 5,
                article_number: None,
            }),
            price: Some(PriceHint {
                amount: "0.40".into(),
                currency: "EUR".into(),
            }),
            weight: None,
        };
        let partner = Uuid::from_u128(7);
        let (facts, filled, conflicts) = fill(None, &wish, Some(Ok(Some(partner))), true);
        let facts = facts.unwrap();
        assert_eq!(filled, ["kind", "purchase_price", "preferred_supplier"]);
        assert!(conflicts.is_empty());
        assert_eq!(facts["kind"], "bought_in_part");
        // Master Data refuses an amount with trailing zeros.
        assert_eq!(facts["purchase_price"]["amount"], "0.4");
        let stored = json!({
            "kind": "bought_in_part",
            "purchase_price": {"amount": "0.5", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
            "preferred_supplier": {"partner_id": partner, "lead_time_days": 3},
            "updated_at": "2026-01-01T00:00:00Z",
        });
        let (facts, filled, conflicts) = fill(Some(&stored), &wish, Some(Ok(Some(partner))), true);
        assert!(facts.is_none() && filled.is_empty());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].field, "purchase_price");
        let (_, _, conflicts) = fill(Some(&stored), &wish, Some(Ok(None)), true);
        assert!(conflicts.iter().any(|c| c.field == "preferred_supplier"));
    }

    #[test]
    fn a_weight_is_filled_once_and_never_decides_the_kind() {
        assert_eq!(weight("2.350").as_deref(), Some("2.35"));
        for wrong in ["0", "0.000", "1.2345", "-1", "1000001", "2,5"] {
            assert_eq!(weight(wrong), None, "{wrong}");
        }
        let wish = Wish {
            sku: "PLATE".into(),
            name: "Plate".into(),
            leaf: true,
            unit: None,
            supplier: None,
            price: None,
            weight: Some("2.35".into()),
        };
        let (facts, filled, conflicts) = fill(None, &wish, None, true);
        assert!(facts.is_none() && filled.is_empty());
        assert_eq!(conflicts[0].field, "net_weight_kg");
        let (facts, filled, conflicts) = fill(Some(&json!({"kind": "goods"})), &wish, None, false);
        assert_eq!(facts.unwrap()["net_weight_kg"], "2.35");
        assert!(filled == ["net_weight_kg"] && conflicts.is_empty());
        let stored = json!({"kind": "goods", "net_weight_kg": "2.4"});
        let (facts, _, conflicts) = fill(Some(&stored), &wish, None, true);
        assert!(facts.is_none());
        assert_eq!(conflicts[0].stored.as_deref(), Some("2.4"));
        let stored = json!({"kind": "goods", "net_weight_kg": "2.35"});
        assert!(fill(Some(&stored), &wish, None, true).2.is_empty());
    }

    #[test]
    fn without_the_right_to_purchase_prices_none_is_compared_applied_or_shown() {
        let wish = Wish {
            sku: "NM-1".into(),
            name: "Bolt".into(),
            leaf: true,
            unit: None,
            supplier: None,
            price: Some(PriceHint {
                amount: "0.40".into(),
                currency: "EUR".into(),
            }),
            weight: None,
        };
        let stored = json!({"kind": "goods", "purchase_price_withheld": true});
        let (facts, filled, conflicts) = fill(Some(&stored), &wish, None, false);
        assert!(facts.is_none() && filled.is_empty());
        assert_eq!(conflicts[0].field, "purchase_price");
        assert!(conflicts[0].stored.is_none());

        let report = json!({
            "conflicts": [
                {"field": "purchase_price", "stored": "0.50 EUR / 1 EA", "imported": "0.40 EUR / 1 EA", "detail": "d"},
                {"field": "name", "stored": "Bolt"},
            ],
            "plausibility": {"cost": {"amount": "1.00", "currency": "EUR"}},
        });
        assert_eq!(shown(report.clone(), true), report);
        assert_eq!(
            shown(report, false),
            json!({"conflicts": [
                {"field": "purchase_price", "detail": "d"},
                {"field": "name", "stored": "Bolt"},
            ]})
        );
    }
}
