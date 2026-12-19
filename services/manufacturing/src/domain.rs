use mongodb::bson::{DateTime, Uuid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DEMAND: u32 = 1000;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Catalog {
    pub(crate) products: Vec<Product>,
    pub(crate) recipes: Vec<Recipe>,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Product {
    pub(crate) sku: String,
    pub(crate) name: String,
    pub(crate) revision: String,
    pub(crate) price_eur: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recipe {
    pub(crate) sku: String,
    pub(crate) revision: String,
    pub(crate) components: Vec<Component>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authored: Option<Authored>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Authored {
    pub(crate) article_id: Uuid,
    pub(crate) name: String,
    pub(crate) created_by: Uuid,
    pub(crate) created_at: DateTime,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Component {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requirement: Option<crate::bom::versions::Requirement>,
    pub(crate) sku: String,
    pub(crate) name: String,
    pub(crate) pieces: u32,
    pub(crate) revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) article_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Demand {
    sku: String,
    revision: String,
    pieces: String,
}

impl Demand {
    pub(crate) fn key(&self) -> (String, String) {
        (self.sku.clone(), self.revision.clone())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlanError {
    InvalidQuantity,
    UnknownProduct,
    InvalidStructure,
    Cycle,
    Overflow,
}

#[derive(Serialize)]
pub(crate) struct Plan {
    sku: String,
    revision: String,
    pieces: String,
    tree: Vec<Node>,
    pub(crate) materials: Vec<Material>,
}

#[derive(Serialize)]
struct Node {
    #[serde(skip_serializing_if = "Option::is_none")]
    requirement: Option<crate::bom::versions::Requirement>,
    sku: String,
    name: String,
    pieces: String,
    revision: Option<String>,
    children: Vec<Node>,
}

#[derive(Serialize)]
pub(crate) struct Material {
    #[serde(skip_serializing_if = "Option::is_none")]
    requirement: Option<crate::bom::versions::Requirement>,
    sku: String,
    name: String,
    pieces: String,
    unit: &'static str,
}

impl Catalog {
    pub(crate) fn has_pin(&self, sku: &str, revision: &str) -> bool {
        self.recipes
            .iter()
            .any(|r| r.sku == sku && r.revision == revision)
            || self
                .products
                .iter()
                .any(|p| p.sku == sku && p.revision == revision)
    }

    /// Pinned subassemblies of an existing definition; `None` when the pin is unknown.
    pub(crate) fn pins_of(&self, sku: &str, revision: &str) -> Option<Vec<(String, String)>> {
        let recipe = self
            .recipes
            .iter()
            .find(|r| r.sku == sku && r.revision == revision);
        match recipe {
            Some(recipe) => Some(
                recipe
                    .components
                    .iter()
                    .filter_map(|c| Some((c.sku.clone(), c.revision.clone()?)))
                    .collect(),
            ),
            None => self
                .products
                .iter()
                .any(|p| p.sku == sku && p.revision == revision)
                .then(Vec::new),
        }
    }

    pub(crate) fn append(&mut self, recipe: Recipe) -> Result<&Recipe, PlanError> {
        let demand = Demand {
            sku: recipe.sku.clone(),
            revision: recipe.revision.clone(),
            pieces: MAX_DEMAND.to_string(),
        };
        self.recipes.push(recipe);
        // Validate the same explosion used by preview, at its largest accepted demand.
        if let Err(error) = self.plan(demand) {
            self.recipes.pop();
            return Err(error);
        }
        self.recipes.last().ok_or(PlanError::InvalidStructure)
    }

    pub(crate) fn plan(&self, demand: Demand) -> Result<Plan, PlanError> {
        if demand.pieces.starts_with('0') || !demand.pieces.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PlanError::InvalidQuantity);
        }
        let quantity: u32 = demand
            .pieces
            .parse()
            .map_err(|_| PlanError::InvalidQuantity)?;
        if !(1..=MAX_DEMAND).contains(&quantity) {
            return Err(PlanError::InvalidQuantity);
        }
        let authored = self.recipes.iter().any(|recipe| {
            recipe.sku == demand.sku
                && recipe.revision == demand.revision
                && recipe.authored.is_some()
        });
        if !authored
            && !self
                .products
                .iter()
                .any(|product| product.sku == demand.sku && product.revision == demand.revision)
        {
            return Err(PlanError::UnknownProduct);
        }
        let mut recipes = BTreeMap::new();
        for recipe in &self.recipes {
            if recipes
                .insert((recipe.sku.as_str(), recipe.revision.as_str()), recipe)
                .is_some()
            {
                return Err(PlanError::InvalidStructure);
            }
        }
        let mut explosion = Explosion {
            recipes,
            path: BTreeSet::new(),
            leaves: BTreeMap::new(),
            edges: 0,
            authored,
        };
        let tree = explosion.expand((&demand.sku, &demand.revision), quantity)?;
        let materials = explosion
            .leaves
            .into_iter()
            .map(|((sku, requirement), (name, pieces))| Material {
                requirement,
                sku: sku.to_owned(),
                name: name.to_owned(),
                pieces: pieces.to_string(),
                unit: "EA",
            })
            .collect();
        Ok(Plan {
            sku: demand.sku,
            revision: demand.revision,
            pieces: demand.pieces,
            tree,
            materials,
        })
    }
}

struct Explosion<'a> {
    recipes: BTreeMap<(&'a str, &'a str), &'a Recipe>,
    path: BTreeSet<(&'a str, &'a str)>,
    leaves: BTreeMap<(&'a str, Option<crate::bom::versions::Requirement>), (&'a str, u32)>,
    edges: usize,
    authored: bool,
}

impl<'a> Explosion<'a> {
    fn expand(&mut self, key: (&'a str, &'a str), quantity: u32) -> Result<Vec<Node>, PlanError> {
        if self.path.len() >= 16 {
            return Err(PlanError::InvalidStructure);
        }
        if !self.path.insert(key) {
            return Err(PlanError::Cycle);
        }
        let recipe = self
            .recipes
            .get(&key)
            .copied()
            .ok_or(PlanError::InvalidStructure)?;
        if recipe.components.is_empty() {
            return Err(PlanError::InvalidStructure);
        }
        let mut children = Vec::new();
        for child in &recipe.components {
            self.edges += 1;
            if self.edges > 1024 || child.pieces == 0 {
                return Err(PlanError::InvalidStructure);
            }
            if self.authored && self.path.iter().any(|(sku, _)| *sku == child.sku) {
                return Err(PlanError::Cycle);
            }
            let total = quantity
                .checked_mul(child.pieces)
                .ok_or(PlanError::Overflow)?;
            let nested = if let Some(revision) = &child.revision {
                self.expand((&child.sku, revision), total)?
            } else {
                let (name, sum) = self
                    .leaves
                    .entry((&child.sku, child.requirement))
                    .or_insert((&child.name, 0));
                if *name != child.name {
                    return Err(PlanError::InvalidStructure);
                }
                *sum = sum.checked_add(total).ok_or(PlanError::Overflow)?;
                Vec::new()
            };
            children.push(Node {
                requirement: child.requirement,
                sku: child.sku.clone(),
                name: child.name.clone(),
                pieces: total.to_string(),
                revision: child.revision.clone(),
                children: nested,
            });
        }
        self.path.remove(&key);
        Ok(children)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Catalog {
        serde_json::from_str(include_str!(
            "../../../fixtures/demo/novamotion/manufacturing.json"
        ))
        .unwrap()
    }
    fn demand(pieces: &str) -> Demand {
        Demand {
            sku: "NM-1000".into(),
            revision: "A".into(),
            pieces: pieces.into(),
        }
    }

    #[test]
    fn explodes_both_subassemblies_for_ten_modules() {
        let plan = fixture().plan(demand("10")).unwrap();
        let needs: BTreeMap<_, _> = plan
            .materials
            .iter()
            .map(|m| (m.sku.as_str(), m.pieces.as_str()))
            .collect();
        assert_eq!(
            needs,
            BTreeMap::from([
                ("NM-PROFILE", "20"),
                ("NM-ENDPLATE", "20"),
                ("NM-SCREW", "120"),
                ("NM-MOTOR", "10"),
                ("NM-COUPLING", "10"),
                ("NM-SPINDLE", "10"),
                ("NM-RAIL", "20"),
                ("NM-SENSOR", "20"),
                ("NM-CABLE", "10"),
                ("NM-PACK", "10"),
            ])
        );
        assert_eq!(plan.tree[0].sku, "NM-1100");
        assert_eq!(plan.tree[1].sku, "NM-1200");
    }

    #[test]
    fn rejects_cycles_unknown_revision_and_unbounded_arithmetic() {
        let mut catalog = fixture();
        catalog.recipes[1].components[0].sku = "NM-1000".into();
        catalog.recipes[1].components[0].revision = Some("A".into());
        assert_eq!(catalog.plan(demand("10")).err(), Some(PlanError::Cycle));
        let mut catalog = fixture();
        catalog.recipes[1].components[0].pieces = u32::MAX;
        assert_eq!(catalog.plan(demand("10")).err(), Some(PlanError::Overflow));
        let mut missing = demand("10");
        missing.revision = "B".into();
        assert_eq!(
            fixture().plan(missing).err(),
            Some(PlanError::UnknownProduct)
        );
        for invalid in ["0", "1.0", "-1", "1001", " 10", "010"] {
            assert_eq!(
                fixture().plan(demand(invalid)).err(),
                Some(PlanError::InvalidQuantity)
            );
        }
    }
}
