//! One non-binding supplier quote with a frozen Article rule and exact net line.
mod exact_net;
pub(super) mod review;
pub(super) mod store;
mod unit_roles;

use self::exact_net::ExactNet;
use crate::{Scope, partners::Supplier, wire::JsonObject, wire::Status, wire::canonical_id};
use nabs_values::{Decimal, Money, UnitPrice, ValueContext, line_net, line_ratio};
use procurement::values::{self, is_multiple_of, times};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub(super) use self::unit_roles::UnitRoles;
pub(super) use nabs_values::{Currency, Quantity};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Terms {
    #[serde(with = "canonical_id")]
    pub article_id: Uuid,
    #[serde(with = "canonical_id")]
    pub supplier_id: Uuid,
    quote_reference: String,
    #[serde(deserialize_with = "object")]
    quantity: Quantity,
    #[serde(deserialize_with = "object")]
    unit_price: QuotePrice,
}

/// A quoted price as the wire carries it. An unsupported currency is a malformed request;
/// a basis that is not positive in the quoted unit is a rule failure of [`Terms::calculate`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QuotePrice {
    amount: Decimal,
    #[serde(deserialize_with = "quote_currency")]
    currency: Currency,
    #[serde(deserialize_with = "object")]
    per: Quantity,
}

impl QuotePrice {
    fn exact(&self) -> Option<UnitPrice> {
        UnitPrice::new(self.amount, self.currency, self.per.clone()).ok()
    }
}

fn quote_currency<'de, D: Deserializer<'de>>(input: D) -> Result<Currency, D::Error> {
    let currency = Currency::deserialize(input)?;
    values::quote_currencies()
        .and_then(|currencies| currencies.check_currency(currency))
        .map(|()| currency)
        .map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    #[serde(deserialize_with = "object")]
    pub terms: Terms,
    #[serde(with = "canonical_id")]
    pub rule_id: Uuid,
    pub rule_revision: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewedCommand {
    #[serde(deserialize_with = "object")]
    pub terms: Terms,
    #[serde(deserialize_with = "review::deserialize_token")]
    pub review_token: review::Token,
}

pub(super) enum SaveCommand {
    Legacy(Command),
    Reviewed(ReviewedCommand),
}

pub(super) fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    JsonObject::deserialize(input).map(|JsonObject(value)| value)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct PackRule {
    #[serde(with = "canonical_id")]
    pub rule_id: Uuid,
    pub revision: i32,
    #[serde(with = "canonical_id")]
    article_id: Uuid,
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    purchase_unit: String,
    purchase_scale: u8,
    #[serde(deserialize_with = "object")]
    stock_per_purchase: Quantity,
    stock_scale: u8,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Calculation {
    terms: Terms,
    supplier: Supplier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pack_rule: Option<PackRule>,
    stock_quantity: Quantity,
    unrounded_net: ExactNet,
    rounded_net: Money,
    rounding: Rounding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit_roles: Option<UnitRoles>,
}

pub(super) enum Evidence {
    PackRule(PackRule),
    UnitRoles(UnitRoles),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Rounding {
    policy: String,
    revision: i32,
    mode: String,
    scale: u8,
}

const POLICY_ID: &str = "supplier-quote-net-line";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Policy {
    HalfEven,
    HalfUp,
}

impl Policy {
    const fn version(self) -> (i32, &'static str) {
        match self {
            Self::HalfEven => (1, "half-even"),
            Self::HalfUp => (2, "half-up"),
        }
    }

    const fn rounding(self) -> nabs_values::Rounding {
        match self {
            Self::HalfEven => nabs_values::Rounding::HalfEven,
            Self::HalfUp => nabs_values::Rounding::HalfUp,
        }
    }

    fn evidence(self, currency: Currency) -> Result<Rounding, Failure> {
        let (revision, mode) = self.version();
        Ok(Rounding {
            policy: POLICY_ID.into(),
            revision,
            mode: mode.into(),
            scale: currency.minor_digits().ok_or(Failure::Invalid)?,
        })
    }
}

impl Calculation {
    fn saved_policy(&self) -> Result<Policy, Failure> {
        let evidence = &self.rounding;
        let currency = self.terms.unit_price.currency;
        if evidence.policy != POLICY_ID
            || Some(evidence.scale) != currency.minor_digits()
            || currency != self.rounded_net.currency()
        {
            return Err(Failure::Unavailable);
        }
        [Policy::HalfEven, Policy::HalfUp]
            .into_iter()
            .find(|policy| policy.version() == (evidence.revision, evidence.mode.as_str()))
            .ok_or(Failure::Unavailable)
    }

    /// Recomputes the saved line from its own terms and stock quantity.
    fn validate_saved_rounding(&self) -> Result<(), Failure> {
        let policy = self.saved_policy()?;
        let price = &self.terms.unit_price.exact().ok_or(Failure::Unavailable)?;
        let priced = if price.per.unit == self.terms.quantity.unit {
            &self.terms.quantity
        } else {
            &self.stock_quantity
        };
        let ratio = line_ratio(priced, price).map_err(|_| Failure::Unavailable)?;
        let rounded =
            line_net(priced, price, policy.rounding()).map_err(|_| Failure::Unavailable)?;
        if ExactNet::from_ratio(&ratio).as_ref() != Some(&self.unrounded_net)
            || rounded != self.rounded_net
        {
            return Err(Failure::Unavailable);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Draft {
    #[serde(with = "canonical_id")]
    draft_id: Uuid,
    status: Status,
    calculation: Calculation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    Invalid,
    NotFound,
    Conflict,
    Unavailable,
}

/// Owner-published unit codes: `nabs-values` unit codes without `_`.
fn valid_unit(unit: &str) -> bool {
    unit.parse::<nabs_values::UnitCode>().is_ok() && !unit.contains('_')
}

impl PackRule {
    pub(super) fn validate(&self, scope: Scope, article: Uuid) -> Result<(), Failure> {
        let ratio_valid = ValueContext::new()
            .with_unit(self.stock_per_purchase.unit.clone(), self.stock_scale)
            .check_positive(&self.stock_per_purchase)
            .is_ok();
        if self.article_id != article
            || self.tenant_id != scope.tenant_id
            || self.organization_id != scope.organization_id
            || self.revision < 1
            || self.purchase_scale > 6
            || self.stock_scale > 6
            || !valid_unit(&self.purchase_unit)
            || !valid_unit(self.stock_per_purchase.unit.as_str())
            || !ratio_valid
            || (self.purchase_unit == self.stock_per_purchase.unit.as_str()
                && (self.stock_per_purchase.value.to_string() != "1"
                    || self.purchase_scale != self.stock_scale))
        {
            return Err(Failure::Unavailable);
        }
        Ok(())
    }
}

struct Conversion<'a> {
    purchase_unit: &'a str,
    stock_unit: &'a str,
    /// The purchase and stock units with their allowed fractional digits.
    values: ValueContext,
    ratio: Decimal,
    increments: Option<(Decimal, Decimal)>,
}

impl Evidence {
    fn conversion(&self) -> Result<Conversion<'_>, Failure> {
        let units = |purchase: &str, purchase_scale, stock: &str, stock_scale| {
            Ok::<_, Failure>(
                ValueContext::new()
                    .with_unit(
                        purchase.parse().map_err(|_| Failure::Invalid)?,
                        purchase_scale,
                    )
                    .with_unit(stock.parse().map_err(|_| Failure::Invalid)?, stock_scale),
            )
        };
        match self {
            Self::PackRule(rule) => {
                let stock = &rule.stock_per_purchase;
                ValueContext::new()
                    .with_unit(stock.unit.clone(), rule.stock_scale)
                    .check_positive(stock)
                    .map_err(|_| Failure::Invalid)?;
                Ok(Conversion {
                    purchase_unit: &rule.purchase_unit,
                    stock_unit: stock.unit.as_str(),
                    values: units(
                        &rule.purchase_unit,
                        rule.purchase_scale,
                        stock.unit.as_str(),
                        rule.stock_scale,
                    )?,
                    ratio: stock.value,
                    increments: None,
                })
            }
            Self::UnitRoles(roles) => {
                let ratio = roles
                    .purchase
                    .stock_per_unit
                    .parse::<Decimal>()
                    .ok()
                    .filter(Decimal::is_positive)
                    .ok_or(Failure::Unavailable)?;
                let increments = roles.increments(&ratio)?;
                Ok(Conversion {
                    purchase_unit: &roles.purchase.unit,
                    stock_unit: &roles.stock.unit,
                    values: units(&roles.purchase.unit, 6, &roles.stock.unit, 6)
                        .map_err(|_| Failure::Unavailable)?,
                    ratio,
                    increments: Some(increments),
                })
            }
        }
    }
}

impl Terms {
    pub(super) fn calculate(
        self,
        evidence: Evidence,
        supplier: Supplier,
        policy: Policy,
    ) -> Result<Calculation, Failure> {
        let conversion = evidence.conversion()?;
        let price = &self.unit_price.exact().ok_or(Failure::Invalid)?;
        if self.quote_reference.trim().is_empty()
            || self.quote_reference.chars().count() > 240
            || self.quote_reference.chars().any(char::is_control)
            || self.quantity.unit.as_str() != conversion.purchase_unit
            || conversion.values.check_positive(&self.quantity).is_err()
            || conversion.values.check_positive(&price.per).is_err()
            || price.amount.is_negative()
        {
            return Err(Failure::Invalid);
        }
        let quantity = &self.quantity.value;
        let stock = times(quantity, &conversion.ratio).ok_or(Failure::Invalid)?;
        let stock_quantity = Quantity::new(
            stock,
            conversion
                .stock_unit
                .parse()
                .map_err(|_| Failure::Invalid)?,
        );
        conversion
            .values
            .check_positive(&stock_quantity)
            .map_err(|_| Failure::Invalid)?;
        let purchase_basis = price.per.unit == self.quantity.unit;
        let priced = if purchase_basis {
            &self.quantity
        } else if price.per.unit == stock_quantity.unit {
            &stock_quantity
        } else {
            return Err(Failure::Invalid);
        };
        if let Some((purchase_step, stock_step)) = &conversion.increments {
            let basis_step = if purchase_basis {
                purchase_step
            } else {
                stock_step
            };
            if !is_multiple_of(quantity, purchase_step)
                || !is_multiple_of(&stock, stock_step)
                || !is_multiple_of(&price.per.value, basis_step)
            {
                return Err(Failure::Invalid);
            }
        }
        let ratio = line_ratio(priced, price).map_err(|_| Failure::Invalid)?;
        let rounded_net =
            line_net(priced, price, policy.rounding()).map_err(|_| Failure::Invalid)?;
        let unrounded_net = ExactNet::from_ratio(&ratio).ok_or(Failure::Invalid)?;
        let rounding = policy.evidence(price.currency)?;
        let (pack_rule, unit_roles) = match evidence {
            Evidence::PackRule(rule) => (Some(rule), None),
            Evidence::UnitRoles(roles) => (None, Some(roles)),
        };
        Ok(Calculation {
            terms: self,
            supplier,
            stock_quantity,
            pack_rule,
            unrounded_net,
            rounded_net,
            rounding,
            unit_roles,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn example() -> Value {
        let draft: Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/procurement/supplier-quote-configured-units.json"
        ))
        .unwrap();
        draft["calculation"].clone()
    }

    fn calculate(snapshot: &Value) -> Result<Value, Failure> {
        let terms: Terms = serde_json::from_value(snapshot["terms"].clone()).unwrap();
        let supplier = serde_json::from_value(snapshot["supplier"].clone()).unwrap();
        let roles = serde_json::from_value(snapshot["unit_roles"].clone()).unwrap();
        let calculated = terms.calculate(Evidence::UnitRoles(roles), supplier, Policy::HalfUp)?;
        Ok(serde_json::to_value(calculated).unwrap())
    }

    #[test]
    fn configured_pack_matches_wire_example_and_checks_terms() {
        let calculation = example();
        assert_eq!(calculate(&calculation).unwrap(), calculation);
        for (field, invalid) in [
            ("/terms/quantity/value", "0.5"),
            ("/terms/quantity/value", "999999999999999999"),
            ("/terms/unit_price/per/value", "0.5"),
            ("/terms/unit_price/per/value", "0"),
            ("/terms/quantity/value", "0"),
        ] {
            let mut change = calculation.clone();
            *change.pointer_mut(field).unwrap() = json!(invalid);
            assert_eq!(calculate(&change), Err(Failure::Invalid), "{field}");
        }
        let mut unsupported = calculation.clone();
        unsupported["terms"]["unit_price"]["currency"] = json!("JPY");
        assert!(serde_json::from_value::<Terms>(unsupported["terms"].clone()).is_err());
        let mut overflow = calculation;
        overflow["terms"]["unit_price"]["amount"] = json!("999999999999999999");
        overflow["terms"]["unit_price"]["per"]["value"] = json!("1");
        assert_eq!(calculate(&overflow), Err(Failure::Invalid));
    }

    /// Drafts stored before Procurement used `nabs-values` still read and still pass the
    /// saved-rounding check, with half-even and half-up evidence.
    #[test]
    fn stored_drafts_still_read_and_recompute() {
        let examples: Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/procurement/supplier-quote-policy-versioned.json"
        ))
        .unwrap();
        let v1: Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/procurement/supplier-quote-draft-v1.json"
        ))
        .unwrap();
        for stored in [
            &examples["historical_half_even_draft"],
            &examples["half_up_reader_example"],
            &v1["saved_draft"],
        ] {
            let draft: Draft = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(draft.calculation.validate_saved_rounding(), Ok(()));
            assert_eq!(&serde_json::to_value(&draft).unwrap(), stored);
            let mut tampered = draft.calculation.clone();
            tampered.rounded_net = Money::parse("999.99", "EUR").unwrap();
            assert_eq!(
                tampered.validate_saved_rounding(),
                Err(Failure::Unavailable)
            );
        }
    }

    #[test]
    fn validates_actual_quantities_for_inherited_purchase_units() {
        let mut calculation = example();
        calculation["unit_roles"]["stock"] = json!({"unit": "KG", "increment": "0.005"});
        calculation["unit_roles"]["purchase"] =
            json!({"unit": "KG", "increment": "0.005", "stock_per_unit": "1"});
        calculation["unit_roles"]
            .as_object_mut()
            .unwrap()
            .remove("purchase_pack_rule");
        calculation["terms"]["quantity"] = json!({"value": "0.125", "unit": "KG"});
        calculation["terms"]["unit_price"]["per"] = json!({"value": "0.005", "unit": "KG"});
        assert_eq!(
            calculate(&calculation).unwrap()["stock_quantity"],
            json!({"value": "0.125", "unit": "KG"})
        );
        calculation["terms"]["quantity"]["value"] = json!("0.127");
        assert_eq!(calculate(&calculation), Err(Failure::Invalid));
        calculation["unit_roles"]["stock"] = json!({"unit": "EA", "increment": "1"});
        calculation["unit_roles"]["purchase"] =
            json!({"unit": "EA", "increment": "1", "stock_per_unit": "1"});
        calculation["terms"]["quantity"] = json!({"value": "0.5", "unit": "EA"});
        calculation["terms"]["unit_price"]["per"] = json!({"value": "1", "unit": "EA"});
        assert_eq!(calculate(&calculation), Err(Failure::Invalid));
    }
}
