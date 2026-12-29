//! Is a bill of materials plausible? Its exploded parts are compared with the closest reference
//! revision of its family: parts the reference has and it lacks, quantities far off, extra parts,
//! replaced parts at another price, and the material cost. Deterministic; reading books nothing.
use super::{
    ARTICLE_READ, Api, Reply, costs,
    engine::{ExplodeError, Total, explode, label},
    explosion::{released, revision_or_draft},
    model::{BomDoc, Key, Status, UNIT},
    path_key, recipes, require, store, within, working_recipes,
};
use crate::{App, PLAN_READ};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use nabs_identity::Scope;
use nabs_values::{Decimal, Money, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
};

/// A quantity counts as far off from 1.5 times the reference, or from two thirds of it, on.
const RATIO_UP: (i128, i128) = (3, 2);
const RATIO_DOWN: (i128, i128) = (2, 3);
/// A replacement part is notably dearer or cheaper from this many percent on.
const PRICE_PERCENT: i128 = 20;
/// The material cost is notably off from this many percent on.
const COST_PERCENT: i128 = 10;
const MAX_REFERENCES: usize = 20;

/// One exploded bought part per piece of the product.
#[derive(Clone, Debug)]
pub(crate) struct Part {
    pub(crate) sku: String,
    pub(crate) name: String,
    pub(crate) quantity: Quantity,
    pub(crate) unit_price: Option<UnitPrice>,
    pub(crate) cost: Option<Money>,
    pub(crate) preferred_supplier: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference_quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference_unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unit_price: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference_unit_price: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference_cost: Option<Money>,
    /// Signed whole percent of the candidate against the reference, e.g. `+25`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) percent: Option<String>,
    /// The reference part this one takes the place of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) replaces: Option<PartRef>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct PartRef {
    pub(crate) sku: String,
    pub(crate) name: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Finding {
    pub(crate) severity: Severity,
    pub(crate) code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sku: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) evidence: Evidence,
    pub(crate) suggestion: String,
}

impl Evidence {
    fn ours(&mut self, quantity: &Quantity) {
        self.quantity = Some(quantity.value.to_string());
        self.unit = Some(quantity.unit.to_string());
    }

    fn theirs(&mut self, quantity: &Quantity) {
        self.reference_quantity = Some(quantity.value.to_string());
        self.reference_unit = Some(quantity.unit.to_string());
    }
}

impl Finding {
    fn part(severity: Severity, code: &'static str, part: &Part, suggestion: String) -> Self {
        Self {
            severity,
            code,
            sku: Some(part.sku.clone()),
            name: Some(part.name.clone()),
            evidence: Evidence::default(),
            suggestion,
        }
    }
}

/// The words of a part name before its first figure: "Servo motor 0.4 kW" and "Servo motor
/// 0.75 kW" are the same kind of part.
fn stem(name: &str) -> Option<String> {
    let words: String = name.chars().take_while(|c| !c.is_ascii_digit()).collect();
    let words = words
        .trim()
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    (words.chars().count() >= 3).then_some(words)
}

/// `(candidate - reference) / reference` in signed whole percent, half away from zero.
fn percent(candidate: i128, reference: i128) -> Option<i128> {
    if reference <= 0 {
        return None;
    }
    let scaled = (candidate - reference).checked_mul(200)?;
    let rounded = (scaled.abs() / reference + 1) / 2;
    Some(if scaled < 0 { -rounded } else { rounded })
}

fn signed(value: i128) -> String {
    if value > 0 {
        format!("+{value}")
    } else {
        value.to_string()
    }
}

/// The price of 1000 of its unit in minor units, so prices per piece and per hundred compare
/// exactly enough.
fn thousand(price: &UnitPrice) -> Option<i128> {
    costs::extended("1000", price.per.unit.as_str(), price).map(|money| money.minor_units())
}

/// Two amounts of one unit as integers on a common scale.
fn aligned(candidate: &Quantity, reference: &Quantity) -> Option<(i128, i128)> {
    let (c, r) = (&candidate.value, &reference.value);
    let scale = c.scale().max(r.scale());
    let at = |n: &Decimal| {
        n.units()
            .checked_mul(10_i128.pow(u32::from(scale - n.scale())))
    };
    (candidate.unit == reference.unit).then_some((at(c)?, at(r)?))
}

fn ratio_far_off((c, r): (i128, i128)) -> bool {
    c * RATIO_UP.1 >= r * RATIO_UP.0 || c * RATIO_DOWN.1 <= r * RATIO_DOWN.0
}

/// `80 pieces`, `2.35 M`.
fn said(quantity: &Quantity) -> String {
    if quantity.unit.as_str() == UNIT {
        format!("{} pieces", quantity.value)
    } else {
        quantity.to_string()
    }
}

/// Findings that need no reference: parts without a price, as far as the person may see
/// prices, or without a preferred supplier.
pub(crate) fn general(parts: &[Part], sees_prices: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    for part in parts {
        if sees_prices && part.unit_price.is_none() {
            findings.push(Finding::part(
                Severity::Warning,
                "no_price",
                part,
                format!("Record a purchase price for {}.", part.name),
            ));
        }
        if !part.preferred_supplier {
            findings.push(Finding::part(
                Severity::Warning,
                "no_supplier",
                part,
                format!("Choose a preferred supplier for {}.", part.name),
            ));
        }
    }
    findings
}

/// Compares the candidate's parts with the reference's, both per piece of the product.
pub(crate) fn compare(candidate: &[Part], reference: &[Part], against: &str) -> Vec<Finding> {
    let ours: BTreeMap<&str, &Part> = candidate.iter().map(|p| (p.sku.as_str(), p)).collect();
    let theirs: BTreeMap<&str, &Part> = reference.iter().map(|p| (p.sku.as_str(), p)).collect();
    let mut findings = Vec::new();
    for (sku, part) in &ours {
        let Some(model) = theirs.get(sku) else {
            continue;
        };
        let Some(amounts) = aligned(&part.quantity, &model.quantity) else {
            continue;
        };
        if ratio_far_off(amounts) {
            let there = if part.quantity.unit.as_str() == UNIT {
                model.quantity.value.to_string()
            } else {
                model.quantity.to_string()
            };
            let mut finding = Finding::part(
                Severity::Warning,
                "quantity_deviation",
                part,
                format!(
                    "Check the quantity of {}: {} here, {there} in {against}.",
                    part.name,
                    said(&part.quantity)
                ),
            );
            finding.evidence.ours(&part.quantity);
            finding.evidence.theirs(&model.quantity);
            finding.evidence.percent = percent(amounts.0, amounts.1).map(signed);
            findings.push(finding);
        }
    }
    // Parts only one side has; the same kind of part by name counts as a replacement.
    let mut extra: Vec<&Part> = ours
        .iter()
        .filter(|(sku, _)| !theirs.contains_key(*sku))
        .map(|(_, part)| *part)
        .collect();
    for (sku, model) in &theirs {
        if ours.contains_key(sku) {
            continue;
        }
        let kind = stem(&model.name);
        let replacement = extra
            .iter()
            .position(|part| kind.is_some() && stem(&part.name) == kind);
        match replacement {
            Some(index) => {
                let part = extra.remove(index);
                let change = match (&part.unit_price, &model.unit_price) {
                    (Some(ours), Some(theirs)) if ours.per.unit == theirs.per.unit => {
                        thousand(ours)
                            .zip(thousand(theirs))
                            .and_then(|(c, r)| percent(c, r))
                    }
                    _ => None,
                };
                let notable = change.is_some_and(|value| value.abs() >= PRICE_PERCENT);
                let mut finding = Finding::part(
                    if notable {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    "replaced_part",
                    part,
                    match change {
                        Some(value) if notable => format!(
                            "{} replaces {} at a {} % different price; check whether the change is intended.",
                            part.name,
                            model.name,
                            signed(value)
                        ),
                        _ => format!("{} replaces {} of {against}.", part.name, model.name),
                    },
                );
                finding.evidence = Evidence {
                    unit_price: part.unit_price.clone(),
                    reference_unit_price: model.unit_price.clone(),
                    cost: part.cost,
                    reference_cost: model.cost,
                    percent: change.map(signed),
                    replaces: Some(PartRef {
                        sku: model.sku.clone(),
                        name: model.name.clone(),
                    }),
                    ..Evidence::default()
                };
                finding.evidence.ours(&part.quantity);
                finding.evidence.theirs(&model.quantity);
                findings.push(finding);
            }
            None => {
                let mut finding = Finding::part(
                    Severity::Error,
                    "missing_part",
                    model,
                    format!(
                        "Check whether {} is missing: {against} needs {}.",
                        model.name,
                        said(&model.quantity)
                    ),
                );
                finding.evidence.theirs(&model.quantity);
                finding.evidence.reference_unit_price = model.unit_price.clone();
                finding.evidence.reference_cost = model.cost;
                findings.push(finding);
            }
        }
    }
    for part in extra {
        let mut finding = Finding::part(
            Severity::Info,
            "extra_part",
            part,
            format!(
                "{} is not in {against}; check that it belongs here.",
                part.name
            ),
        );
        finding.evidence.ours(&part.quantity);
        finding.evidence.unit_price = part.unit_price.clone();
        finding.evidence.cost = part.cost;
        findings.push(finding);
    }
    if let (Some(ours), Some(theirs)) = (total(candidate), total(reference))
        && ours.currency() == theirs.currency()
        && let Some(change) = percent(ours.minor_units(), theirs.minor_units())
        && change.abs() >= COST_PERCENT
    {
        findings.push(Finding {
            severity: Severity::Warning,
            code: "cost_deviation",
            sku: None,
            name: None,
            evidence: Evidence {
                cost: Some(ours),
                reference_cost: Some(theirs),
                percent: Some(signed(change)),
                ..Evidence::default()
            },
            suggestion: format!(
                "The material cost is {} % off {against}; check the parts above.",
                signed(change)
            ),
        });
    }
    findings
}

/// The material cost when every part is priced in one currency.
fn total(parts: &[Part]) -> Option<Money> {
    costs::sum(parts.iter().map(|part| part.cost.as_ref()))
}

/// How many parts two structures share; the closest reference shares the most.
fn shared(a: &[Part], b: &[Part]) -> usize {
    let skus: BTreeSet<&str> = a.iter().map(|p| p.sku.as_str()).collect();
    b.iter().filter(|p| skus.contains(p.sku.as_str())).count()
}

fn sorted(mut findings: Vec<Finding>) -> Vec<Finding> {
    // What is missing counts by its worth: the dearest first.
    let worth = |finding: &Finding| {
        let cost = finding.evidence.reference_cost.as_ref();
        Reverse(cost.map(|cost| cost.minor_units()))
    };
    findings.sort_by(|a, b| {
        (a.severity, a.code, worth(a), &a.sku).cmp(&(b.severity, b.code, worth(b), &b.sku))
    });
    findings
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    family: Option<String>,
}

#[derive(Serialize)]
pub(super) struct RevisionRef {
    sku: String,
    revision: String,
    identifier: String,
    name: String,
}

impl RevisionRef {
    fn of(document: &BomDoc) -> Self {
        Self {
            sku: document.sku.clone(),
            revision: document.revision.clone(),
            identifier: label(&document.key()),
            name: document.name.clone(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    /// Deterministic: the same structure, prices and references give the same findings.
    basis: &'static str,
    subject: RevisionRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    /// The closest reference of the family, which the findings compare with.
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<RevisionRef>,
    /// Every other reference of the family.
    references: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference_cost: Option<Money>,
    /// The caller may not see purchase prices: costs, and findings about them, are left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    costs_withheld: bool,
    pub(super) findings: Vec<Finding>,
}

/// The materials by article: the same part with different version requirements counts once.
fn parts(materials: &[Total]) -> Reply<Vec<Part>> {
    let mut found = BTreeMap::<&str, Part>::new();
    for total in materials {
        let quantity =
            Quantity::parse(&total.quantity, &total.unit).map_err(|_| ExplodeError::Overflow)?;
        match found.entry(total.sku.as_str()) {
            Entry::Occupied(mut slot) => {
                let part = slot.get_mut();
                part.quantity = part
                    .quantity
                    .checked_add(&quantity)
                    .map_err(|_| ExplodeError::Overflow)?;
                part.cost = costs::sum([part.cost.as_ref(), total.cost.as_ref()]);
            }
            Entry::Vacant(slot) => {
                slot.insert(Part {
                    sku: total.sku.clone(),
                    name: total.name.clone(),
                    quantity,
                    unit_price: total.unit_price.clone(),
                    cost: total.cost,
                    preferred_supplier: total.supplier == Some("preferred"),
                });
            }
        }
    }
    Ok(found.into_values().collect())
}

pub(crate) fn valid_family(family: &str) -> bool {
    family.trim() == family
        && (1..=64).contains(&family.chars().count())
        && !family.chars().any(char::is_control)
}

/// The references of `family`, or of the family a reference revision of the same article has.
async fn references(
    app: &App,
    scope: Scope,
    subject: &BomDoc,
    family: Option<String>,
) -> Reply<(Option<String>, Vec<BomDoc>)> {
    let family = match family.or_else(|| subject.reference.as_ref().map(|r| r.family.clone())) {
        Some(family) => Some(family),
        None => {
            let mut filter = store::base(scope);
            filter.insert("sku", &subject.sku);
            filter.insert("reference", mongodb::bson::doc! { "$exists": true });
            store::collect(&app.boms, filter)
                .await?
                .into_iter()
                .filter_map(|document| document.reference.map(|r| r.family))
                .min()
        }
    };
    let Some(family) = family else {
        return Ok((None, Vec::new()));
    };
    let mut filter = store::base(scope);
    filter.insert("reference.family", &family);
    let mut found: Vec<BomDoc> = store::collect(&app.boms, filter)
        .await?
        .into_iter()
        .filter(|document| document.key() != subject.key())
        .collect();
    found.sort_by_key(BomDoc::key);
    found.truncate(MAX_REFERENCES);
    Ok((Some(family), found))
}

pub(super) async fn check(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<Json<Report>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    require(&app, &headers, ARTICLE_READ)?;
    let bearer = super::bearer(&headers)?;
    let key = path_key(&sku, &revision)?;
    let command: Command = if body.is_empty() {
        Command::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| {
            Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "Invalid request body",
            )
        })?
    };
    if command.family.as_deref().is_some_and(|f| !valid_family(f)) {
        return Err(Api::invalid(
            "invalid_family",
            "family has 1 to 64 printable characters",
        ));
    }
    let drafts = super::may_draft(&app, &headers);
    let sees = super::sees_purchase_prices(&app, &headers);
    within(async {
        let subject = if drafts {
            revision_or_draft(&app, scope, &key.0, &key.1).await?
        } else {
            released(&app, scope, &key.0, Some(&key.1), None).await?
        };
        evaluate(&app, scope, (&bearer, sees), &subject, command.family, &[])
            .await
            .map(Json)
    })
    .await
}

/// The findings for `subject`. A draft is explored with its draft subassemblies; `pending`
/// adds revisions that are not stored yet, for an import's dry run. The caller is their
/// credentials and whether they may see purchase prices.
pub(super) async fn evaluate(
    app: &App,
    scope: Scope,
    (bearer, sees): (&axum::http::HeaderValue, bool),
    subject: &BomDoc,
    family: Option<String>,
    pending: &[BomDoc],
) -> Reply<Report> {
    let (family, candidates) = references(app, scope, subject, family).await?;
    let mut roots: Vec<Key> = subject.pinned().collect();
    roots.extend(pending.iter().flat_map(BomDoc::pinned));
    roots.extend(candidates.iter().flat_map(BomDoc::pinned));
    let mut all = if subject.status == Status::Draft {
        working_recipes(app, scope, roots).await?
    } else {
        recipes(app, scope, roots).await?
    };
    all.extend(
        pending
            .iter()
            .map(|document| (document.key(), document.clone())),
    );
    let mut exploded = vec![explode(&all, subject, 1, None)?];
    for candidate in &candidates {
        exploded.push(explode(&all, candidate, 1, None)?);
    }
    let skus = exploded
        .iter()
        .flat_map(|result| result.materials.iter().map(|m| m.sku.clone()));
    let prices = costs::prices(bearer, scope, skus.collect::<Vec<_>>()).await?;
    let mut structures: Vec<Vec<Part>> = exploded
        .into_iter()
        .map(|mut result| {
            costs::cost_totals(&mut result.materials, &prices);
            parts(&result.materials)
        })
        .collect::<Reply<_>>()?;
    let ours = structures.remove(0);
    let closest = structures
        .iter()
        .enumerate()
        .max_by_key(|(index, parts)| (shared(&ours, parts), std::cmp::Reverse(*index)))
        .map(|(index, _)| index);
    let mut findings = general(&ours, sees);
    let reference = match closest {
        Some(index) => {
            let against = label(&candidates[index].key());
            findings.extend(compare(&ours, &structures[index], &against));
            Some((
                RevisionRef::of(&candidates[index]),
                total(&structures[index]),
            ))
        }
        None => {
            findings.push(Finding {
                severity: Severity::Info,
                code: "no_reference",
                sku: None,
                name: None,
                evidence: Evidence::default(),
                suggestion: "Mark a released revision of a similar product as reference.".into(),
            });
            None
        }
    };
    let (reference, reference_cost) = match reference {
        Some((reference, cost)) => (Some(reference), cost),
        None => (None, None),
    };
    Ok(Report {
        basis: "deterministic",
        subject: RevisionRef::of(subject),
        family,
        references: candidates.iter().map(|c| label(&c.key())).collect(),
        cost: total(&ours),
        reference_cost,
        reference,
        costs_withheld: !sees,
        findings: sorted(findings),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eur(amount: &str) -> UnitPrice {
        serde_json::from_value(serde_json::json!({
            "amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "EA"}
        }))
        .unwrap()
    }

    fn pieces(count: u64) -> Quantity {
        super::super::model::whole(count).unwrap()
    }

    fn part(sku: &str, name: &str, quantity: u64, price: &str) -> Part {
        let unit_price = eur(price);
        Part {
            sku: sku.into(),
            name: name.into(),
            quantity: pieces(quantity),
            cost: costs::extended(&quantity.to_string(), "EA", &unit_price),
            unit_price: Some(unit_price),
            preferred_supplier: true,
        }
    }

    fn reference() -> Vec<Part> {
        vec![
            part("CABLE", "Control cable 7G1 25 m", 1, "120"),
            part("MOTOR-1", "Servo motor 0.4 kW", 2, "300"),
            part("SCREW", "Socket head screw M6x20", 40, "0.1"),
            part("SENSOR", "Inductive sensor M12", 3, "25"),
        ]
    }

    fn codes(findings: &[Finding]) -> Vec<(&str, &str)> {
        findings
            .iter()
            .map(|f| (f.code, f.sku.as_deref().unwrap_or("")))
            .collect()
    }

    #[test]
    fn the_reference_itself_is_plausible() {
        assert!(compare(&reference(), &reference(), "REF/A").is_empty());
    }

    #[test]
    fn finds_a_forgotten_cable_doubled_screws_and_a_dearer_motor() {
        let candidate = vec![
            part("MOTOR-2", "Servo motor 0.75 kW", 2, "390"),
            part("SCREW", "Socket head screw M6x20", 80, "0.1"),
            part("SENSOR", "Inductive sensor M12", 3, "25"),
            part("LAMP", "Signal lamp", 1, "15"),
        ];
        let findings = sorted(compare(&candidate, &reference(), "REF/A"));
        assert_eq!(
            codes(&findings),
            [
                ("missing_part", "CABLE"),
                ("cost_deviation", ""),
                ("quantity_deviation", "SCREW"),
                ("replaced_part", "MOTOR-2"),
                ("extra_part", "LAMP"),
            ]
        );
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(
            findings[0].evidence.reference_quantity.as_deref(),
            Some("1")
        );
        assert_eq!(findings[2].evidence.percent.as_deref(), Some("+100"));
        let replaced = &findings[3];
        assert_eq!(replaced.severity, Severity::Warning);
        assert_eq!(replaced.evidence.percent.as_deref(), Some("+30"));
        assert_eq!(replaced.evidence.replaces.as_ref().unwrap().sku, "MOTOR-1");
        // 780 + 8 + 75 + 15 = 878 against 120 + 600 + 4 + 75 = 799.
        assert_eq!(findings[1].evidence.percent.as_deref(), Some("+10"));
    }

    #[test]
    fn small_differences_are_no_finding() {
        let mut candidate = reference();
        candidate[2].quantity = pieces(50);
        candidate[2].cost = costs::extended("50", "EA", &eur("0.1"));
        assert!(compare(&candidate, &reference(), "REF/A").is_empty());
        candidate[2].quantity = pieces(26);
        candidate[2].cost = costs::extended("26", "EA", &eur("0.1"));
        assert_eq!(
            codes(&compare(&candidate, &reference(), "REF/A")),
            [("quantity_deviation", "SCREW")]
        );
    }

    #[test]
    fn measures_are_compared_exactly_and_named_with_their_unit() {
        let mut candidate = reference();
        candidate[0].quantity = Quantity::parse("2.35", "M").unwrap();
        let mut model = reference();
        model[0].quantity = Quantity::parse("2", "M").unwrap();
        assert!(compare(&candidate, &model, "REF/A").is_empty());
        model[0].quantity = Quantity::parse("1.5", "M").unwrap();
        let findings = compare(&candidate, &model, "REF/A");
        assert_eq!(codes(&findings), [("quantity_deviation", "CABLE")]);
        assert_eq!(
            findings[0].suggestion,
            "Check the quantity of Control cable 7G1 25 m: 2.35 M here, 1.5 M in REF/A."
        );
        assert_eq!(findings[0].evidence.percent.as_deref(), Some("+57"));
        assert_eq!(findings[0].evidence.unit.as_deref(), Some("M"));

        let total = |quantity: &str| Total {
            requirement: None,
            sku: "CABLE".into(),
            name: "Cable".into(),
            revision: None,
            quantity: quantity.into(),
            unit: "M".into(),
            unit_price: None,
            cost: None,
            supplier: None,
        };
        let found = parts(&[total("2.35"), total("0.65")]).unwrap();
        assert_eq!(found[0].quantity.to_string(), "3 M");
    }

    #[test]
    fn parts_without_price_or_supplier_are_named() {
        let mut lonely = part("X", "Bracket", 1, "1");
        lonely.unit_price = None;
        lonely.preferred_supplier = false;
        assert_eq!(
            codes(&general(std::slice::from_ref(&lonely), false)),
            [("no_supplier", "X")],
            "someone who may not see prices is not told that one is missing"
        );
        assert_eq!(
            codes(&general(&[lonely], true)),
            [("no_price", "X"), ("no_supplier", "X")]
        );
    }

    #[test]
    fn percent_rounds_half_away_from_zero() {
        assert_eq!(percent(125, 100), Some(25));
        assert_eq!(percent(1, 3), Some(-67));
        assert_eq!(percent(1005, 1000), Some(1));
        assert_eq!(percent(995, 1000), Some(-1));
        assert_eq!(percent(1, 0), None);
        assert_eq!(stem("Servo motor 0.4 kW").as_deref(), Some("servo motor"));
        assert_eq!(stem("M8"), None);
    }
}
