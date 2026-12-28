//! Deterministic gross explosion of a revision-pinned product structure.
//!
//! Assemblies are whole pieces, components whole pieces or exact decimals of their unit; any
//! overflow, unit conflict, missing revision or cycle is an error, never a truncated or
//! approximate result.
use super::model::{BomDoc, Key, UNIT, pieces, times, whole};
use crate::bom::versions::Requirement;
use nabs_values::{Quantity, UnitCode};
use serde::Serialize;
use std::collections::{BTreeMap, btree_map::Entry};

/// The planning limits of every explosion.
pub(crate) const MAX_DEPTH: usize = 16;
pub(crate) const MAX_EDGES: usize = 1024;

pub(crate) type Recipes = BTreeMap<Key, BomDoc>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExplodeError {
    Cycle(String),
    Missing(Key),
    Empty(Key),
    Depth,
    Edges,
    Overflow,
    Unit(String),
}

#[derive(Debug, Serialize)]
pub(crate) struct TreeNode {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requirement: Option<Requirement>,
    pub(crate) sku: String,
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    pub(crate) kind: &'static str,
    pub(crate) level: usize,
    pub(crate) path: String,
    /// Only where the component is counted in pieces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pieces_per_parent: Option<u32>,
    pub(crate) quantity_per_parent: Quantity,
    pub(crate) quantity: String,
    pub(crate) unit: String,
    /// Present when an `as_of` date was supplied: is the pinned revision valid on that date?
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effective: Option<bool>,
    /// With costs: the preferred supplier's purchase price of a bought part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unit_price: Option<nabs_values::UnitPrice>,
    /// With costs: the quantity at that price; for an assembly, the sum of its parts when all are priced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<nabs_values::Money>,
    /// With costs, for a bought part: `preferred` or `missing`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) supplier: Option<&'static str>,
    pub(crate) children: Vec<TreeNode>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Total {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requirement: Option<Requirement>,
    pub(crate) sku: String,
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    pub(crate) quantity: String,
    pub(crate) unit: String,
    /// With costs: the preferred supplier's purchase price of a bought part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unit_price: Option<nabs_values::UnitPrice>,
    /// With costs: the quantity at that price; for an assembly, the sum of its parts when all are priced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<nabs_values::Money>,
    /// With costs, for a bought part: `preferred` or `missing`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) supplier: Option<&'static str>,
}

pub(crate) struct Exploded {
    pub(crate) tree: Vec<TreeNode>,
    pub(crate) materials: Vec<Total>,
    pub(crate) assemblies: Vec<Total>,
    pub(crate) edges: usize,
    pub(crate) depth: usize,
}

struct Walk<'a> {
    recipes: &'a Recipes,
    as_of: Option<&'a str>,
    edges: usize,
    depth: usize,
    path: Vec<Key>,
    materials: BTreeMap<(String, Option<Requirement>), (String, Quantity)>,
    /// The unit each component is used in; one article has one.
    units: BTreeMap<String, UnitCode>,
    assemblies: BTreeMap<(Key, Option<Requirement>), (String, u64)>,
}

/// Explodes `root` for `quantity` pieces. Pinned children are read from `recipes`.
pub(crate) fn explode(
    recipes: &Recipes,
    root: &BomDoc,
    quantity: u64,
    as_of: Option<&str>,
) -> Result<Exploded, ExplodeError> {
    let mut walk = Walk {
        recipes,
        as_of,
        edges: 0,
        depth: 1,
        path: vec![root.key()],
        materials: BTreeMap::new(),
        units: BTreeMap::new(),
        assemblies: BTreeMap::new(),
    };
    let tree = walk.expand(root, quantity, &label(&root.key()))?;
    Ok(Exploded {
        tree,
        materials: walk
            .materials
            .into_iter()
            .map(|((sku, requirement), (name, quantity))| Total {
                requirement,
                sku,
                name,
                revision: None,
                quantity: quantity.value.to_string(),
                unit: quantity.unit.to_string(),
                unit_price: None,
                cost: None,
                supplier: None,
            })
            .collect(),
        assemblies: walk
            .assemblies
            .into_iter()
            .map(|(((sku, revision), requirement), (name, quantity))| Total {
                requirement,
                sku,
                name,
                revision: Some(revision),
                quantity: quantity.to_string(),
                unit: UNIT.into(),
                unit_price: None,
                cost: None,
                supplier: None,
            })
            .collect(),
        edges: walk.edges,
        depth: walk.depth,
    })
}

pub(crate) fn label((sku, revision): &Key) -> String {
    format!("{sku}/{revision}")
}

impl Walk<'_> {
    fn expand(
        &mut self,
        doc: &BomDoc,
        quantity: u64,
        path: &str,
    ) -> Result<Vec<TreeNode>, ExplodeError> {
        if doc.lines.is_empty() {
            return Err(ExplodeError::Empty(doc.key()));
        }
        let mut children = Vec::with_capacity(doc.lines.len());
        for line in &doc.lines {
            self.edges += 1;
            if self.edges > MAX_EDGES {
                return Err(ExplodeError::Edges);
            }
            let unit = &line.quantity.unit;
            if self.units.entry(line.sku.clone()).or_insert(unit.clone()) != unit {
                return Err(ExplodeError::Unit(line.sku.clone()));
            }
            let total = whole(quantity)
                .and_then(|parents| times(&line.quantity.value, &parents.value))
                .ok_or(ExplodeError::Overflow)?;
            let total = Quantity::new(total, unit.clone());
            // An article may not contain itself at any revision or level.
            let child_path = match &line.revision {
                Some(revision) => format!("{path}>{}/{revision}", line.sku),
                None => format!("{path}>{}", line.sku),
            };
            if self.path.iter().any(|(sku, _)| *sku == line.sku) {
                return Err(ExplodeError::Cycle(child_path));
            }
            let child = match &line.revision {
                Some(revision) => {
                    let key = (line.sku.clone(), revision.clone());
                    Some(self.recipes.get(&key).ok_or(ExplodeError::Missing(key))?)
                }
                None => None,
            };
            let child_path = match child {
                Some(child) => format!("{path}>{}", label(&child.key())),
                None => child_path,
            };
            let mut node = TreeNode {
                requirement: line.requirement,
                sku: line.sku.clone(),
                name: line.name.clone(),
                revision: child.map(|child| child.revision.clone()),
                kind: if line.revision.is_some() {
                    "assembly"
                } else {
                    "component"
                },
                level: self.path.len(),
                path: child_path.clone(),
                pieces_per_parent: pieces(&line.quantity),
                quantity_per_parent: line.quantity.clone(),
                quantity: total.value.to_string(),
                unit: unit.to_string(),
                effective: None,
                unit_price: None,
                cost: None,
                supplier: None,
                children: Vec::new(),
            };
            match child {
                Some(child) => {
                    if self.path.len() >= MAX_DEPTH {
                        return Err(ExplodeError::Depth);
                    }
                    // Only whole assemblies can be built and pinned to a revision.
                    let built = pieces(&line.quantity)
                        .ok_or_else(|| ExplodeError::Unit(line.sku.clone()))?;
                    let total = quantity
                        .checked_mul(built.into())
                        .ok_or(ExplodeError::Overflow)?;
                    let key = child.key();
                    node.effective = self.as_of.map(|date| child.applicable(Some(date)));
                    self.path.push(key.clone());
                    self.depth = self.depth.max(self.path.len());
                    node.children = self.expand(child, total, &child_path)?;
                    self.path.pop();
                    let entry = self
                        .assemblies
                        .entry((key, line.requirement))
                        .or_insert_with(|| (child.name.clone(), 0));
                    entry.1 = entry.1.checked_add(total).ok_or(ExplodeError::Overflow)?;
                }
                None => {
                    let key = (line.sku.clone(), line.requirement);
                    match self.materials.entry(key) {
                        Entry::Vacant(slot) => {
                            slot.insert((line.name.clone(), total));
                        }
                        Entry::Occupied(mut slot) => {
                            let sum = &mut slot.get_mut().1;
                            *sum = sum
                                .checked_add(&total)
                                .map_err(|_| ExplodeError::Overflow)?;
                        }
                    }
                }
            }
            children.push(node);
        }
        Ok(children)
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::super::model::{Line, Source, Status};
    use super::*;

    pub(crate) fn bom(sku: &str, revision: &str, lines: &[(&str, Option<&str>, u32)]) -> BomDoc {
        BomDoc {
            id: None,
            tenant: "t".into(),
            organization: "o".into(),
            sku: sku.into(),
            revision: revision.into(),
            name: format!("{sku} name"),
            article_id: None,
            version_id: None,
            status: Status::Released,
            source: Source::Authored,
            version: 1,
            line_count: u32::try_from(lines.len()).unwrap(),
            lines: lines
                .iter()
                .enumerate()
                .map(|(index, (sku, revision, pieces))| Line {
                    accepts: None,
                    requirement: None,
                    position: u32::try_from(index + 1).unwrap(),
                    sku: (*sku).into(),
                    name: format!("{sku} name"),
                    quantity: whole((*pieces).into()).unwrap(),
                    revision: revision.map(Into::into),
                    article_id: None,
                })
                .collect(),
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
        }
    }

    /// Machine A and B sharing drive modules and M8 screws.
    pub(crate) fn machines() -> Recipes {
        [
            bom("DRIVE", "A", &[("MOTOR", None, 1), ("M8", None, 8)]),
            bom("GRIPPER", "A", &[("M8", None, 4)]),
            bom("FRAME", "A", &[("M8", None, 16)]),
            bom(
                "MACHINE-A",
                "A",
                &[
                    ("DRIVE", Some("A"), 2),
                    ("GRIPPER", Some("A"), 1),
                    ("FRAME", Some("A"), 1),
                ],
            ),
            bom(
                "MACHINE-B",
                "A",
                &[("DRIVE", Some("A"), 1), ("FRAME", Some("A"), 1)],
            ),
        ]
        .into_iter()
        .map(|doc| (doc.key(), doc))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{bom, machines};
    use super::*;

    fn totals(list: &[Total]) -> Vec<(&str, &str)> {
        list.iter()
            .map(|t| (t.sku.as_str(), t.quantity.as_str()))
            .collect()
    }

    #[test]
    fn a_repeated_part_has_separate_totals_for_different_requirements() {
        let mut recipes = machines();
        let requirement = serde_json::from_value(serde_json::json!({
            "kind": "exact", "version_id": uuid::Uuid::from_u128(17)
        }))
        .unwrap();
        recipes
            .get_mut(&("FRAME".into(), "A".into()))
            .unwrap()
            .lines[0]
            .requirement = Some(requirement);
        let root = &recipes[&("MACHINE-A".into(), "A".into())];
        let result = explode(&recipes, root, 1, None).unwrap();
        assert_eq!(
            totals(&result.materials),
            [("M8", "20"), ("M8", "16"), ("MOTOR", "2")]
        );
        assert_eq!(result.materials[1].requirement, Some(requirement));
        assert_eq!(result.tree[2].children[0].requirement, Some(requirement));
    }

    #[test]
    fn machine_a_needs_two_motors_and_thirty_six_screws() {
        let recipes = machines();
        let root = &recipes[&("MACHINE-A".to_owned(), "A".to_owned())];
        let one = explode(&recipes, root, 1, None).unwrap();
        assert_eq!(totals(&one.materials), [("M8", "36"), ("MOTOR", "2")]);
        assert_eq!(
            totals(&one.assemblies),
            [("DRIVE", "2"), ("FRAME", "1"), ("GRIPPER", "1")]
        );
        let ten = explode(&recipes, root, 10, None).unwrap();
        assert_eq!(totals(&ten.materials), [("M8", "360"), ("MOTOR", "20")]);
        assert_eq!(ten.tree[0].children[1].path, "MACHINE-A/A>DRIVE/A>M8");
        assert_eq!(ten.tree[0].children[1].quantity, "160");
        assert_eq!(ten.tree[0].kind, "assembly");
        assert_eq!(ten.tree[0].children[0].kind, "component");
        assert_eq!((ten.edges, ten.depth), (7, 2));
    }

    #[test]
    fn three_pieces_take_three_times_the_measure() {
        let mut recipes = machines();
        let cable = Quantity::parse("2.35", "M").unwrap();
        let drive = recipes.get_mut(&("DRIVE".into(), "A".into())).unwrap();
        drive.lines[1].sku = "CABLE".into();
        drive.lines[1].quantity = cable.clone();
        let result = explode(&recipes, &recipes[&("DRIVE".into(), "A".into())], 3, None).unwrap();
        let node = serde_json::to_value(&result.tree[1]).unwrap();
        assert_eq!(
            (&node["quantity"], &node["unit"]),
            (&"7.05".into(), &"M".into())
        );
        assert_eq!(
            node["quantity_per_parent"],
            serde_json::json!({"value": "2.35", "unit": "M"})
        );
        assert!(node.get("pieces_per_parent").is_none());
        assert_eq!(
            totals(&result.materials),
            [("CABLE", "7.05"), ("MOTOR", "3")]
        );
        // Two drives in each of three machines.
        let machine = recipes[&("MACHINE-A".into(), "A".into())].clone();
        let result = explode(&recipes, &machine, 3, None).unwrap();
        assert_eq!(totals(&result.materials)[0], ("CABLE", "14.1"));
        // An assembly is built whole.
        let mut machine = machine;
        machine.lines[0].quantity = cable;
        assert_eq!(
            explode(&recipes, &machine, 1, None).err(),
            Some(ExplodeError::Unit("DRIVE".into()))
        );
    }

    #[test]
    fn reports_structure_errors_instead_of_partial_results() {
        let mut recipes = machines();
        let root = recipes[&("MACHINE-A".to_owned(), "A".to_owned())].clone();
        recipes.remove(&("FRAME".to_owned(), "A".to_owned()));
        assert_eq!(
            explode(&recipes, &root, 1, None).err(),
            Some(ExplodeError::Missing(("FRAME".into(), "A".into())))
        );
        let mut recipes = machines();
        recipes.insert(
            ("FRAME".into(), "A".into()),
            bom("FRAME", "A", &[("MACHINE-A", Some("A"), 1)]),
        );
        let root = recipes[&("MACHINE-A".to_owned(), "A".to_owned())].clone();
        assert!(matches!(
            explode(&recipes, &root, 1, None),
            Err(ExplodeError::Cycle(_))
        ));
        let big = bom("BIG", "A", &[("M8", None, 1_000_000)]);
        assert_eq!(
            explode(&Recipes::new(), &big, u64::MAX / 10, None).err(),
            Some(ExplodeError::Overflow)
        );
        let mut mixed = bom("MIX", "A", &[("M8", None, 1), ("M8", None, 1)]);
        mixed.lines[0].quantity = Quantity::parse("0.4", "KG").unwrap();
        assert_eq!(
            explode(&Recipes::new(), &mixed, 1, None).err(),
            Some(ExplodeError::Unit("M8".into()))
        );
        assert_eq!(
            explode(&Recipes::new(), &bom("E", "A", &[]), 1, None).err(),
            Some(ExplodeError::Empty(("E".into(), "A".into())))
        );
    }

    #[test]
    fn bounds_depth_and_marks_effectivity() {
        let mut recipes = Recipes::new();
        for level in 0..MAX_DEPTH {
            let next = format!("L{}", level + 1);
            let lines = [(next.as_str(), Some("A"), 1)];
            let doc = bom(&format!("L{level}"), "A", &lines);
            recipes.insert(doc.key(), doc);
        }
        let leaf = bom(&format!("L{MAX_DEPTH}"), "A", &[("M8", None, 1)]);
        recipes.insert(leaf.key(), leaf);
        let root = recipes[&("L0".to_owned(), "A".to_owned())].clone();
        assert_eq!(
            explode(&recipes, &root, 1, None).err(),
            Some(ExplodeError::Depth)
        );

        let mut recipes = machines();
        let key = ("DRIVE".to_owned(), "A".to_owned());
        recipes.get_mut(&key).unwrap().valid_to = Some("2025-12-31".into());
        let root = recipes[&("MACHINE-B".to_owned(), "A".to_owned())].clone();
        let result = explode(&recipes, &root, 1, Some("2026-01-01")).unwrap();
        assert_eq!(result.tree[0].effective, Some(false));
        assert_eq!(result.tree[1].effective, Some(true));
        assert_eq!(
            explode(&recipes, &root, 1, None).unwrap().tree[0].effective,
            None
        );
    }
}
