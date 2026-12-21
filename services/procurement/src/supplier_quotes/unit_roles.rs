use super::{Failure, object, valid_unit};
use crate::{Scope, wire::canonical_id};
use nabs_values::Decimal;
use procurement::values::{is_multiple_of, times};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Purchasing projection of Master Data's scoped ArticleUnitRoles response.
/// The role revision itself supplies the immutable pack reference and ratio.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct UnitRoles {
    #[serde(with = "canonical_id")]
    article_id: Uuid,
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    revision: i32,
    #[serde(deserialize_with = "object")]
    pub(super) stock: Stock,
    #[serde(deserialize_with = "object")]
    pub(super) purchase: Purchase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purchase_pack_rule: Option<PackReference>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Stock {
    pub(super) unit: String,
    pub(super) increment: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Purchase {
    pub(super) unit: String,
    pub(super) increment: String,
    pub(super) stock_per_unit: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PackReference {
    #[serde(with = "canonical_id")]
    rule_id: Uuid,
    revision: i32,
}

impl UnitRoles {
    pub(crate) fn validate(&self, scope: Scope, article: Uuid) -> Result<(), Failure> {
        let valid_binding = match &self.purchase_pack_rule {
            Some(rule) => rule.revision > 0 && self.stock.unit != self.purchase.unit,
            None => {
                self.stock.unit == self.purchase.unit
                    && self.stock.increment == self.purchase.increment
                    && self.purchase.stock_per_unit == "1"
            }
        };
        if self.article_id != article
            || self.tenant_id != scope.tenant_id
            || self.organization_id != scope.organization_id
            || self.revision < 1
            || !valid_binding
            || !valid_unit(&self.stock.unit)
            || !valid_unit(&self.purchase.unit)
        {
            return Err(Failure::Unavailable);
        }
        Ok(())
    }

    pub(super) fn increments(&self, ratio: &Decimal) -> Result<(Decimal, Decimal), Failure> {
        let owner_value = |text: &str| {
            text.parse::<Decimal>()
                .ok()
                .filter(Decimal::is_positive)
                .ok_or(Failure::Unavailable)
        };
        let purchase = owner_value(&self.purchase.increment)?;
        let stock = owner_value(&self.stock.increment)?;
        let converted_step = times(&purchase, ratio).ok_or(Failure::Unavailable)?;
        if !is_multiple_of(&converted_step, &stock) {
            return Err(Failure::Unavailable);
        }
        Ok((purchase, stock))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn role_evidence_must_match_both_scope_keys_and_the_article() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/master-data/article-unit-roles-v1.json"
        ))
        .unwrap();
        let roles: UnitRoles =
            serde_json::from_value(fixture["case_to_each"]["roles"].clone()).unwrap();
        let scope = Scope {
            tenant_id: roles.tenant_id,
            organization_id: roles.organization_id,
        };
        assert_eq!(roles.validate(scope, roles.article_id), Ok(()));
        for foreign in [
            Scope {
                tenant_id: Uuid::new_v4(),
                ..scope
            },
            Scope {
                organization_id: Uuid::new_v4(),
                ..scope
            },
        ] {
            assert_eq!(
                roles.validate(foreign, roles.article_id),
                Err(Failure::Unavailable)
            );
        }
        assert_eq!(
            roles.validate(scope, Uuid::new_v4()),
            Err(Failure::Unavailable)
        );
    }
}
