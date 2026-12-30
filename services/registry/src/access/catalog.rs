//! The permissions this release knows, in business wording, and its predefined roles.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::OnceLock};

const CATALOG: &str = include_str!("catalog.json");

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Area {
    pub(crate) id: String,
    pub(crate) label: String,
    /// The German label.
    pub(crate) de: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Permission {
    pub(crate) id: String,
    pub(crate) area: String,
    pub(crate) label: String,
    /// The German label.
    pub(crate) de: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Grants {
    /// Every permission of the catalog, including the ones a later release adds.
    All(AllMarker),
    Listed(Vec<String>),
}

#[derive(Deserialize)]
enum AllMarker {
    #[serde(rename = "all")]
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRole {
    id: String,
    name: String,
    de: String,
    permissions: Grants,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    areas: Vec<Area>,
    permissions: Vec<Permission>,
    roles: Vec<RawRole>,
}

/// A role that ships with the release.
pub(crate) struct Predefined {
    pub(crate) id: String,
    pub(crate) name: String,
    /// The German name.
    pub(crate) de: String,
    pub(crate) permissions: BTreeSet<String>,
}

pub(crate) struct Catalog {
    pub(crate) areas: Vec<Area>,
    pub(crate) permissions: Vec<Permission>,
    pub(crate) roles: Vec<Predefined>,
    ids: BTreeSet<String>,
}

impl Catalog {
    fn parse(text: &str) -> Option<Self> {
        let raw: Raw = serde_json::from_str(text).ok()?;
        let ids: BTreeSet<String> = raw.permissions.iter().map(|p| p.id.clone()).collect();
        let areas: BTreeSet<&str> = raw.areas.iter().map(|a| a.id.as_str()).collect();
        if ids.len() != raw.permissions.len()
            || raw.permissions.iter().any(|p| {
                !areas.contains(p.area.as_str())
                    || p.label.trim().is_empty()
                    || p.de.trim().is_empty()
            })
        {
            return None;
        }
        let mut roles = Vec::new();
        for role in raw.roles {
            let permissions = match role.permissions {
                Grants::All(AllMarker::All) => ids.clone(),
                Grants::Listed(listed) => {
                    let set: BTreeSet<String> = listed.into_iter().collect();
                    if !set.is_subset(&ids) {
                        return None;
                    }
                    set
                }
            };
            if roles.iter().any(|r: &Predefined| r.id == role.id) {
                return None;
            }
            roles.push(Predefined {
                id: role.id,
                name: role.name,
                de: role.de,
                permissions,
            });
        }
        Some(Self {
            areas: raw.areas,
            permissions: raw.permissions,
            roles,
            ids,
        })
    }

    /// The release catalog. It is checked by the tests, so it always parses.
    pub(crate) fn release() -> &'static Self {
        static RELEASE: OnceLock<Catalog> = OnceLock::new();
        RELEASE.get_or_init(|| {
            Self::parse(CATALOG).unwrap_or(Self {
                areas: Vec::new(),
                permissions: Vec::new(),
                roles: Vec::new(),
                ids: BTreeSet::new(),
            })
        })
    }

    pub(crate) fn ids(&self) -> &BTreeSet<String> {
        &self.ids
    }

    pub(crate) fn predefined(&self, id: &str) -> Option<&Predefined> {
        self.roles.iter().find(|role| role.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_catalog_is_complete_and_consistent() {
        let catalog = Catalog::parse(CATALOG).expect("catalog parses");
        assert!(catalog.ids().contains(super::super::MANAGE));
        let names: Vec<&str> = catalog.roles.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            names,
            [
                "administrator",
                "sales",
                "calculation",
                "engineering",
                "purchasing",
                "warehouse",
                "workshop"
            ]
        );
        assert_eq!(
            &catalog.predefined("administrator").unwrap().permissions,
            catalog.ids()
        );
        for role in [
            "sales",
            "engineering",
            "purchasing",
            "warehouse",
            "workshop",
        ] {
            let permissions = &catalog.predefined(role).unwrap().permissions;
            assert!(!permissions.contains(super::super::MANAGE), "{role}");
            assert!(
                !permissions.iter().any(|p| p.starts_with("platform.")),
                "{role}"
            );
        }
        // Purchasing reads an order's availability and the reorder proposal on its own.
        let purchasing = &catalog.predefined("purchasing").unwrap().permissions;
        for needed in [
            "procurement.purchase-order.read",
            "inventory.reservation.read",
            "master-data.article.read",
            "master-data.partner.read",
        ] {
            assert!(purchasing.contains(needed), "{needed}");
        }
        // Sales sees what a machine is made of, but neither drafts nor changes it.
        let sales = &catalog.predefined("sales").unwrap().permissions;
        assert!(sales.contains("manufacturing.plan.read"));
        assert!(
            !sales
                .iter()
                .any(|p| p.starts_with("manufacturing.bom-revision."))
        );
        // Engineering, a person or a connected program, drafts bills of materials; releasing
        // them stays with someone else.
        let engineering = &catalog.predefined("engineering").unwrap().permissions;
        // A CAD program with this role alone fills in the attributes of its articles.
        assert!(engineering.contains("master-data.classification.assign"));
        assert!(engineering.contains("manufacturing.bom-revision.draft"));
        assert!(!engineering.iter().any(|p| p.contains("release")));
        // Whoever stands at the machine reports what happens there and does not change the plan.
        let workshop = &catalog.predefined("workshop").unwrap().permissions;
        assert!(workshop.contains("manufacturing.workload.report"));
        assert!(!workshop.iter().any(|p| p.ends_with(".write")));
        // What articles are bought for is not for everyone who sees the article.
        for role in [
            "administrator",
            "purchasing",
            "calculation",
            "engineering",
            "sales",
            "warehouse",
            "workshop",
        ] {
            assert_eq!(
                catalog
                    .predefined(role)
                    .unwrap()
                    .permissions
                    .contains("master-data.purchase-price.read"),
                !["sales", "warehouse", "workshop"].contains(&role),
                "{role}"
            );
        }
        // Business wording, not permission IDs.
        assert!(
            catalog
                .permissions
                .iter()
                .all(|p| !p.label.contains('.') && p.label.chars().next().unwrap().is_uppercase())
        );
    }

    #[test]
    fn catalog_rejects_unknown_areas_permissions_and_duplicates() {
        let base = |permissions: &str, roles: &str| {
            format!(
                r#"{{"areas":[{{"id":"a","label":"A","de":"A"}}],"permissions":[{permissions}],"roles":[{roles}]}}"#
            )
        };
        let one = r#"{"id":"a.x","area":"a","label":"X","de":"X"}"#;
        assert!(
            Catalog::parse(&base(
                one,
                r#"{"id":"r","name":"R","de":"R","permissions":"all"}"#
            ))
            .is_some()
        );
        assert!(
            Catalog::parse(&base(
                one,
                r#"{"id":"r","name":"R","de":"R","permissions":["a.y"]}"#
            ))
            .is_none()
        );
        assert!(Catalog::parse(&base(&format!("{one},{one}"), "")).is_none());
        assert!(
            Catalog::parse(&base(r#"{"id":"a.x","area":"b","label":"X","de":"X"}"#, "")).is_none()
        );
        assert!(
            Catalog::parse(&base(r#"{"id":"a.x","area":"a","label":"X","de":" "}"#, "")).is_none()
        );
        assert!(
            Catalog::parse(&base(
                one,
                r#"{"id":"r","name":"R","de":"R","permissions":"some"}"#
            ))
            .is_none()
        );
    }
}
