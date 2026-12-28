//! Reverse traversal of released product structures.
//!
//! The graph holds only the parents reachable from the queried article, loaded
//! level by level through the indexed `lines.sku`/`lines.revision` relationship.
//! Every distinct path to a top-level structure is kept; none is merged by SKU.
use super::{
    engine::{MAX_DEPTH, label},
    model::{BomDoc, Key, Status, times},
};
use nabs_values::{Decimal, Quantity};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_PATHS: usize = 5000;
pub(crate) const MAX_DOCUMENTS: usize = 20_000;

#[derive(Clone, Debug)]
pub(crate) struct UpEdge {
    pub(crate) child_revision: Option<String>,
    pub(crate) parent: Key,
    pub(crate) quantity: Quantity,
}

#[derive(Default)]
pub(crate) struct Graph {
    /// Name, and whether the revision is still a draft.
    parents: BTreeMap<Key, (String, bool)>,
    up: BTreeMap<String, Vec<UpEdge>>,
}

impl Graph {
    pub(crate) fn len(&self) -> usize {
        self.parents.len()
    }

    /// Adds one revision once; revisions outside `as_of` do not exist for this query.
    pub(crate) fn add(&mut self, doc: &BomDoc, as_of: Option<&str>) {
        if !doc.applicable(as_of) || self.parents.contains_key(&doc.key()) {
            return;
        }
        let draft = doc.status == Status::Draft;
        self.parents.insert(doc.key(), (doc.name.clone(), draft));
        for line in &doc.lines {
            self.up.entry(line.sku.clone()).or_default().push(UpEdge {
                child_revision: line.revision.clone(),
                parent: doc.key(),
                quantity: line.quantity.clone(),
            });
        }
    }

    pub(crate) fn name(&self, key: &Key) -> Option<&str> {
        self.parents.get(key).map(|(name, _)| name.as_str())
    }

    pub(crate) fn is_draft(&self, key: &Key) -> bool {
        self.parents.get(key).is_some_and(|(_, draft)| *draft)
    }

    /// Edges using `sku`; a revision restricts the match to lines of its major.
    pub(crate) fn using<'a>(
        &'a self,
        sku: &str,
        revision: Option<&'a str>,
    ) -> impl Iterator<Item = &'a UpEdge> {
        self.up.get(sku).into_iter().flatten().filter(move |edge| {
            revision.is_none_or(|wanted| {
                edge.child_revision.as_deref().is_some_and(|pinned| {
                    crate::bom::serves(pinned, wanted) || crate::bom::serves(wanted, pinned)
                })
            })
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub(crate) key: Key,
    pub(crate) name: String,
    pub(crate) draft: bool,
    /// How much of the next element one piece of this assembly takes.
    pub(crate) quantity: Quantity,
}

#[derive(Debug, Clone)]
pub(crate) struct UsePath {
    /// Stable identity of the path: its assemblies from the top down.
    pub(crate) id: String,
    /// Top-level assembly first, direct parent last.
    pub(crate) steps: Vec<Step>,
    /// How much of the component one top-level piece takes.
    pub(crate) quantity: Quantity,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    Paths,
    Depth,
    Cycle,
    Documents,
}

impl Limit {
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::Paths => "path_limit",
            Self::Depth => "depth_limit",
            Self::Cycle => "cycle_detected",
            Self::Documents => "document_limit",
        }
    }
}

pub(crate) struct Paths {
    pub(crate) paths: Vec<UsePath>,
    pub(crate) incomplete: Option<Limit>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Overflow;

/// Every maximal path from a top-level structure to `sku`, sorted by path identity.
pub(crate) fn paths(
    graph: &Graph,
    sku: &str,
    revision: Option<&str>,
    carried: Option<Limit>,
) -> Result<Paths, Overflow> {
    let mut walk = Climb {
        graph,
        target: sku,
        up: Vec::new(),
        found: Vec::new(),
        incomplete: carried,
    };
    for edge in graph.using(sku, revision) {
        walk.climb(&edge.parent, &edge.quantity)?;
    }
    let mut found = walk.found;
    found.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Paths {
        paths: found,
        incomplete: walk.incomplete,
    })
}

struct Climb<'a> {
    graph: &'a Graph,
    target: &'a str,
    up: Vec<(&'a Key, &'a Quantity)>,
    found: Vec<UsePath>,
    incomplete: Option<Limit>,
}

impl<'a> Climb<'a> {
    fn climb(&mut self, parent: &'a Key, quantity: &'a Quantity) -> Result<(), Overflow> {
        if self.found.len() >= MAX_PATHS {
            self.incomplete.get_or_insert(Limit::Paths);
            return Ok(());
        }
        if parent.0 == self.target || self.up.iter().any(|(key, _)| key.0 == parent.0) {
            self.incomplete.get_or_insert(Limit::Cycle);
            return Ok(());
        }
        if self.up.len() >= MAX_DEPTH {
            self.incomplete.get_or_insert(Limit::Depth);
            return Ok(());
        }
        self.up.push((parent, quantity));
        let above: Vec<&'a UpEdge> = self.graph.using(&parent.0, Some(&parent.1)).collect();
        if above.is_empty() {
            self.emit()?;
        }
        for edge in above {
            self.climb(&edge.parent, &edge.quantity)?;
        }
        self.up.pop();
        Ok(())
    }

    fn emit(&mut self) -> Result<(), Overflow> {
        let mut total = Decimal::new(1, 0).map_err(|_| Overflow)?;
        let mut steps = Vec::with_capacity(self.up.len());
        for (key, quantity) in self.up.iter().rev() {
            total = times(&total, &quantity.value).ok_or(Overflow)?;
            let name = self
                .graph
                .name(key)
                .map_or_else(|| key.0.clone(), str::to_owned);
            steps.push(Step {
                key: (*key).clone(),
                name,
                draft: self.graph.is_draft(key),
                quantity: (*quantity).clone(),
            });
        }
        let id = steps
            .iter()
            .map(|step| label(&step.key))
            .collect::<Vec<_>>()
            .join(">");
        // Every step above the component is a whole assembly, so its own unit is the answer's.
        let Some((_, last)) = self.up.first() else {
            return Ok(());
        };
        self.found.push(UsePath {
            id,
            steps,
            quantity: Quantity::new(total, last.unit.clone()),
        });
        Ok(())
    }
}

/// The distinct conditions still needed after a level: parents not yet queried.
pub(crate) fn next_frontier(
    graph: &Graph,
    frontier: &[(String, Option<String>)],
    queried: &BTreeSet<(String, Option<String>)>,
) -> Vec<(String, Option<String>)> {
    let mut next = BTreeSet::new();
    for (sku, revision) in frontier {
        for edge in graph.using(sku, revision.as_deref()) {
            let condition = (edge.parent.0.clone(), Some(edge.parent.1.clone()));
            if !queried.contains(&condition) {
                next.insert(condition);
            }
        }
    }
    next.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::super::engine::fixtures::{bom, machines};
    use super::*;

    fn graph(as_of: Option<&str>) -> Graph {
        let mut graph = Graph::default();
        for doc in machines().values() {
            graph.add(doc, as_of);
        }
        graph
    }

    #[test]
    fn m8_screw_is_found_on_every_distinct_path() {
        let found = paths(&graph(None), "M8", None, None).unwrap();
        let ids: Vec<_> = found
            .paths
            .iter()
            .map(|p| (p.id.as_str(), p.quantity.value.units()))
            .collect();
        assert_eq!(
            ids,
            [
                ("MACHINE-A/A>DRIVE/A", 16),
                ("MACHINE-A/A>FRAME/A", 16),
                ("MACHINE-A/A>GRIPPER/A", 4),
                ("MACHINE-B/A>DRIVE/A", 8),
                ("MACHINE-B/A>FRAME/A", 16),
            ]
        );
        assert!(found.incomplete.is_none());
        let motor = paths(&graph(None), "MOTOR", None, None).unwrap();
        assert_eq!(motor.paths.len(), 2);
        assert_eq!(motor.paths[0].steps[1].quantity.to_string(), "1 EA");
    }

    #[test]
    fn a_measured_component_is_used_in_its_unit() {
        let mut machines = machines();
        let drive = machines.get_mut(&("DRIVE".into(), "A".into())).unwrap();
        drive.lines[1].sku = "CABLE".into();
        drive.lines[1].quantity = Quantity::parse("2.35", "M").unwrap();
        let mut graph = Graph::default();
        for doc in machines.values() {
            graph.add(doc, None);
        }
        let found = paths(&graph, "CABLE", None, None).unwrap().paths;
        let uses: Vec<_> = found.iter().map(|p| p.quantity.to_string()).collect();
        assert_eq!(uses, ["4.7 M", "2.35 M"]);
        assert_eq!(found[0].steps[0].quantity.to_string(), "2 EA");
    }

    #[test]
    fn revision_and_effectivity_narrow_the_result() {
        let mut machines = machines();
        let mut drive_b = bom("DRIVE", "B", &[("MOTOR", None, 2)]);
        drive_b.valid_from = Some("2026-06-01".into());
        let mut machine_c = bom("MACHINE-C", "A", &[("DRIVE", Some("B"), 3)]);
        machine_c.valid_from = Some("2026-01-01".into());
        machines.insert(drive_b.key(), drive_b);
        machines.insert(machine_c.key(), machine_c);
        let mut graph = Graph::default();
        for doc in machines.values() {
            graph.add(doc, None);
        }
        let all = paths(&graph, "MOTOR", None, None).unwrap();
        assert_eq!(all.paths.len(), 3);
        let only_b = paths(&graph, "DRIVE", Some("B"), None).unwrap();
        assert_eq!(only_b.paths.len(), 1);
        assert_eq!(only_b.paths[0].id, "MACHINE-C/A");
        assert_eq!(only_b.paths[0].quantity.to_string(), "3 EA");
        let mut early = Graph::default();
        for doc in machines.values() {
            early.add(doc, Some("2026-03-01"));
        }
        assert_eq!(paths(&early, "MOTOR", None, None).unwrap().paths.len(), 2);
        let mut twice = Graph::default();
        twice.add(&machines[&("DRIVE".to_owned(), "A".to_owned())], None);
        twice.add(&machines[&("DRIVE".to_owned(), "A".to_owned())], None);
        assert_eq!(twice.len(), 1);
        assert_eq!(twice.using("M8", None).count(), 1);
    }

    #[test]
    fn cycles_and_overflow_are_reported() {
        let mut graph = Graph::default();
        graph.add(
            &bom("X", "A", &[("Y", Some("A"), 1), ("LEAF", None, 1)]),
            None,
        );
        graph.add(&bom("Y", "A", &[("X", Some("A"), 1)]), None);
        let result = paths(&graph, "LEAF", None, None).unwrap();
        assert_eq!(result.incomplete, Some(Limit::Cycle));
        let mut graph = Graph::default();
        for level in 0..4 {
            let child = if level == 0 {
                "LEAF".to_owned()
            } else {
                format!("N{}", level - 1)
            };
            let revision = (level > 0).then_some("A");
            graph.add(
                &bom(&format!("N{level}"), "A", &[(&child, revision, 1_000_000)]),
                None,
            );
        }
        assert_eq!(paths(&graph, "LEAF", None, None).err(), Some(Overflow));
    }
}
