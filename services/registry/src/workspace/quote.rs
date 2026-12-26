//! Bounded extraction and review handoff for one non-binding supplier quote line.
use super::intent::Clarification;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(super) const PERMISSIONS: &[&str] = &[
    "procurement.supplier-quote-draft.write",
    "master-data.article-pack-rule.read",
    "master-data.partner.read",
];
pub(super) const MODEL_INSTRUCTION: &str = concat!(
    r#"Supplier quote review: {"intent":"supplier_quote","quantity":{"value":"2","unit":"CASE"},"#,
    r#""reported_pack_size":"12","price_amount":"0.45","currency":"EUR","price_basis_value":"100","price_basis_unit":null}. "#,
    "Use null for absent fields, including quantity when absent. Copy explicit units; ",
    "case/cases means CASE, piece/pieces means EA. Normalize unsigned decimal strings ",
    "(.45 becomes 0.45; remove trailing fractional zeros). Never infer a price basis unit."
);

pub(super) fn quote_text(question: &str) -> Option<&str> {
    let (prefix, text) = question.split_once(':')?;
    matches!(
        prefix.to_lowercase().as_str(),
        "review supplier quote" | "lieferantenangebot prüfen"
    )
    .then_some(text.trim())
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quantity {
    value: String,
    unit: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Commercial {
    pub quantity: Option<Quantity>,
    pub reported_pack_size: Option<String>,
    pub price_amount: Option<String>,
    pub currency: Option<String>,
    pub price_basis_value: Option<String>,
    pub price_basis_unit: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    article_id: Option<String>,
    supplier_id: Option<String>,
    quote_reference: Option<String>,
}

impl Selection {
    pub(super) fn valid(&self) -> bool {
        [&self.article_id, &self.supplier_id].into_iter().all(|id| {
            id.as_ref().is_none_or(|value| {
                Uuid::try_parse(value).is_ok_and(|id| !id.is_nil() && id.to_string() == *value)
            })
        }) && self.quote_reference.as_ref().is_none_or(|reference| {
            !reference.trim().is_empty()
                && reference.chars().count() <= 240
                && !reference.chars().any(char::is_control)
        })
    }
}

#[derive(Serialize)]
pub(super) struct Terms {
    #[serde(flatten)]
    selection: Selection,
    quantity: Option<Quantity>,
    unit_price: Price,
}

#[derive(Serialize)]
struct Price {
    amount: Option<String>,
    currency: Option<String>,
    per: Basis,
}

#[derive(Serialize)]
struct Basis {
    value: Option<String>,
    unit: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Handoff {
    pub terms: Terms,
    pub reported_pack_size: Option<String>,
    pub missing: Vec<&'static str>,
    pub preview: Option<Value>,
}

impl Handoff {
    pub(super) fn new(commercial: Commercial, selection: Selection) -> Self {
        let missing = [
            ("article_id", selection.article_id.is_none()),
            ("supplier_id", selection.supplier_id.is_none()),
            ("quote_reference", selection.quote_reference.is_none()),
            ("quantity", commercial.quantity.is_none()),
            ("price_amount", commercial.price_amount.is_none()),
            ("currency", commercial.currency.is_none()),
            ("price_basis_value", commercial.price_basis_value.is_none()),
            ("price_basis_unit", commercial.price_basis_unit.is_none()),
        ]
        .into_iter()
        .filter_map(|(name, absent)| absent.then_some(name))
        .collect();
        Self {
            terms: Terms {
                selection,
                quantity: commercial.quantity,
                unit_price: Price {
                    amount: commercial.price_amount,
                    currency: commercial.currency,
                    per: Basis {
                        value: commercial.price_basis_value,
                        unit: commercial.price_basis_unit,
                    },
                },
            },
            reported_pack_size: commercial.reported_pack_size,
            missing,
            preview: None,
        }
    }
}

fn decimal(value: &str, positive: bool) -> Option<String> {
    let (whole, fraction) = match value.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (value, ""),
    };
    if value.is_empty()
        || whole.len() > 18
        || fraction.len() > 6
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    if !fraction.is_empty() {
        return Some(format!("{whole}.{fraction}"));
    }
    (!positive || whole != "0").then(|| whole.into())
}

fn unit(value: &str) -> Option<String> {
    match value {
        "case" | "cases" => Some("CASE".into()),
        "piece" | "pieces" => Some("EA".into()),
        _ if value.starts_with(|c: char| c.is_ascii_uppercase())
            && value.len() <= 16
            && value
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b"_-".contains(&b)) =>
        {
            Some(value.into())
        }
        _ => None,
    }
}

fn grounded(text: &str) -> Option<Commercial> {
    let mut commercial = Commercial::default();
    if text.is_empty() {
        return Some(commercial);
    }
    for clause in text.split(',') {
        let tokens: Vec<_> = clause.split_whitespace().collect();
        match tokens.as_slice() {
            [value, code] | [value, code, "of", _] if commercial.quantity.is_none() => {
                commercial.quantity = Some(Quantity {
                    value: decimal(value, true)?,
                    unit: unit(code)?,
                });
                if let [_, _, _, size] = tokens.as_slice() {
                    commercial.reported_pack_size = Some(decimal(size, true)?);
                }
            }
            [
                currency @ ("EUR" | "USD" | "CHF" | "GBP" | "CNY"),
                amount,
                basis @ ..,
            ] if commercial.currency.is_none() => {
                commercial.currency = Some((*currency).into());
                commercial.price_amount = Some(decimal(amount, false)?);
                match basis {
                    [] => {}
                    ["per", value] | ["per", value, _] => {
                        commercial.price_basis_value = Some(decimal(value, true)?);
                        if let ["per", _, code] = basis {
                            commercial.price_basis_unit = Some(unit(code)?);
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    Some(commercial)
}

pub(super) fn grounded_question(question: &str) -> Result<Commercial, Clarification> {
    quote_text(question)
        .and_then(grounded)
        .ok_or(Clarification::QuoteTerms)
}

pub(super) fn validate(proposed: Commercial, question: &str) -> Result<Commercial, Clarification> {
    (proposed == grounded_question(question)?)
        .then_some(proposed)
        .ok_or(Clarification::ModelInvalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn literal_terms_are_exact_and_unknowns_are_explicit() {
        let commercial = grounded("2 cases of 12, EUR .4500 per 100").unwrap();
        let handoff = Handoff::new(commercial, Selection::default());
        assert_eq!(
            serde_json::to_value(handoff).unwrap(),
            json!({
                "terms": {
                    "article_id": null, "supplier_id": null, "quote_reference": null,
                    "quantity": {"value":"2", "unit":"CASE"},
                    "unit_price": {"amount":"0.45", "currency":"EUR", "per":{"value":"100", "unit":null}}
                },
                "missing": ["article_id", "supplier_id", "quote_reference", "price_basis_unit"],
                "reported_pack_size": "12",
                "preview": null
            })
        );
        for ambiguous_or_invalid in [
            "2 cases of 12 or 24, EUR .45 per 100",
            "2 cases, 4 cases",
            "EUR .45 per 100 EA, EUR .50 per 100 EA",
            "EUR 0,45 per 100 EA",
            "EUR .45 per 0 EA",
            "2. cases",
            "2 cases, EUR -0.45 per 100 EA",
        ] {
            assert!(
                grounded(ambiguous_or_invalid).is_none(),
                "{ambiguous_or_invalid}"
            );
        }
    }
}
