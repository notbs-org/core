//! What a build still needs, net: a subassembly in stock covers its share of the structure, so
//! only what is not covered is resolved into its parts. Free stock is used first, then what is
//! still to come on purchase orders and not promised to waiting orders, issued ones before drafts;
//! the rest is missing.
//! A pure calculation over the gross structure and one level per article; nothing is reserved.
use super::{Amount, Inconsistent, Part, Unit};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// One element of the gross structure as Manufacturing publishes it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Element {
    pub sku: String,
    #[serde(default)]
    pub revision: Option<String>,
    pub name: String,
    pub quantity_per_parent: Amount,
    #[serde(default)]
    pub children: Vec<Element>,
}

impl Element {
    /// The part as stock knows it: an article version is no product revision.
    pub(crate) fn part(&self) -> Part {
        Part {
            offered_version: None,
            sku: self.sku.clone(),
            product_revision: self
                .revision
                .clone()
                .filter(|revision| super::owners::major(revision).is_none()),
        }
    }

    /// Every article below and including this element, with the version it is built as and the
    /// unit it is counted in.
    pub(crate) fn parts(&self, found: &mut BTreeMap<Part, (Option<String>, Unit)>) {
        found.insert(
            self.part(),
            (self.revision.clone(), self.quantity_per_parent.1),
        );
        for child in &self.children {
            child.parts(found);
        }
    }
}

/// What is free of an article now, and what is still to come that no order waits for, in steps
/// of the unit the structure names.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Level {
    pub available: i64,
    pub ordered: i64,
    pub drafted: i64,
}

/// How the need of one article is covered.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Need {
    #[serde(flatten)]
    pub part: Part,
    pub name: String,
    /// The company builds it from its own bill of materials.
    pub built: bool,
    pub needed: Amount,
    pub in_stock: Amount,
    /// On issued purchase orders.
    pub on_order: Amount,
    /// On draft purchase orders: planned, but nobody has ordered them.
    pub drafted: Amount,
    /// Neither in stock nor on any purchase order: to build, or to buy.
    pub missing: Amount,
}

/// One assembly to build, with its direct parts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Build {
    #[serde(skip)]
    pub part: Part,
    pub sku: String,
    pub product_revision: String,
    pub name: String,
    pub quantity: Amount,
    /// Every direct part is in stock: the build can start.
    pub ready: bool,
    pub parts: Vec<Need>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Needs {
    /// What to build, subassemblies before what they go into; the asked assembly is last.
    pub builds: Vec<Build>,
    /// The bought parts of these builds, each article once.
    pub purchases: Vec<Need>,
}

type Key = (String, Option<String>);

struct Row<'a> {
    element: &'a Element,
    /// The longest way down from the root: a part is netted once all of its users are known.
    depth: usize,
    /// What each user needs, in steps, by the user's position.
    wanted: Vec<(usize, i64)>,
}

fn collect<'a>(
    rows: &mut Vec<Row<'a>>,
    known: &mut HashMap<Key, usize>,
    at: &'a Element,
    depth: usize,
) {
    let key = (at.sku.clone(), at.revision.clone());
    let index = *known.entry(key).or_insert_with(|| {
        rows.push(Row {
            element: at,
            depth,
            wanted: Vec::new(),
        });
        rows.len() - 1
    });
    rows[index].depth = rows[index].depth.max(depth);
    for child in &at.children {
        collect(rows, known, child, depth + 1);
    }
}

/// The net needs of building `quantity` pieces of `root`. The root itself is built, also when
/// some of it is in stock: that is the question.
pub(crate) fn net(
    root: &Element,
    quantity: i64,
    levels: &HashMap<Part, Level>,
) -> Result<Needs, Inconsistent> {
    let (mut rows, mut known) = (Vec::new(), HashMap::new());
    collect(&mut rows, &mut known, root, 0);
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|index| rows[*index].depth);
    rows[0].wanted.push((0, quantity));
    let mut builds: BTreeMap<usize, Build> = BTreeMap::new();
    let mut purchases: Vec<Need> = Vec::new();
    for (step, index) in order.into_iter().enumerate() {
        let (element, wanted) = (rows[index].element, std::mem::take(&mut rows[index].wanted));
        let part = element.part();
        let mut level = match step {
            0 => Level::default(),
            _ => *levels.get(&part).ok_or(Inconsistent)?,
        };
        let mut total = Figures::default();
        for (user, needed) in wanted {
            let in_stock = level.available.clamp(0, needed);
            level.available -= in_stock;
            let on_order = level.ordered.clamp(0, needed - in_stock);
            level.ordered -= on_order;
            let drafted = level.drafted.clamp(0, needed - in_stock - on_order);
            level.drafted -= drafted;
            total.needed = total.needed.checked_add(needed).ok_or(Inconsistent)?;
            total.in_stock += in_stock;
            total.on_order += on_order;
            total.drafted += drafted;
            if step > 0 {
                let build = builds.get_mut(&user).ok_or(Inconsistent)?;
                build.ready &= in_stock == needed;
                let figures = Figures {
                    needed,
                    in_stock,
                    on_order,
                    drafted,
                };
                build.parts.push(need(element, &part, figures));
            }
        }
        let missing = total.missing();
        if missing == 0 {
            if total.needed > 0 && element.revision.is_none() {
                purchases.push(need(element, &part, total));
            }
            continue;
        }
        let Some(revision) = &element.revision else {
            purchases.push(need(element, &part, total));
            continue;
        };
        builds.insert(
            index,
            Build {
                part,
                sku: element.sku.clone(),
                product_revision: revision.clone(),
                name: element.name.clone(),
                quantity: super::pieces(missing),
                ready: true,
                parts: Vec::new(),
            },
        );
        for child in &element.children {
            let key = (child.sku.clone(), child.revision.clone());
            let pieces = missing
                .checked_mul(child.quantity_per_parent.0)
                .ok_or(Inconsistent)?;
            let used = &mut rows[*known.get(&key).ok_or(Inconsistent)?].wanted;
            match used.iter_mut().find(|(user, _)| *user == index) {
                Some((_, sum)) => *sum = sum.checked_add(pieces).ok_or(Inconsistent)?,
                None => used.push((index, pieces)),
            }
        }
    }
    let mut builds: Vec<(usize, Build)> = builds.into_iter().collect();
    builds.sort_by_key(|(index, _)| std::cmp::Reverse(rows[*index].depth));
    purchases.sort_by(|a, b| a.part.cmp(&b.part));
    Ok(Needs {
        builds: builds.into_iter().map(|(_, build)| build).collect(),
        purchases,
    })
}

#[derive(Clone, Copy, Default)]
struct Figures {
    needed: i64,
    in_stock: i64,
    on_order: i64,
    drafted: i64,
}

impl Figures {
    fn missing(self) -> i64 {
        self.needed - self.in_stock - self.on_order - self.drafted
    }
}

fn need(element: &Element, part: &Part, figures: Figures) -> Need {
    let amount = |steps| Amount(steps, element.quantity_per_parent.1);
    Need {
        part: part.clone(),
        name: element.name.clone(),
        built: element.revision.is_some(),
        needed: amount(figures.needed),
        in_stock: amount(figures.in_stock),
        on_order: amount(figures.on_order),
        drafted: amount(figures.drafted),
        missing: amount(figures.missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{pieces as count, tests::metres};
    use super::*;

    fn element(sku: &str, pieces: i64, children: Vec<Element>) -> Element {
        Element {
            sku: sku.into(),
            revision: (!children.is_empty()).then(|| "A".into()),
            name: format!("{sku} name"),
            quantity_per_parent: count(pieces),
            children,
        }
    }

    /// A machine of a control (with a cabinet inside) and two grippers; screws everywhere.
    fn machine() -> Element {
        let screws = |n| element("SCREW", n, vec![]);
        let cabinet = || element("CABINET", 1, vec![element("PC", 1, vec![]), screws(6)]);
        let control = element("CONTROL", 1, vec![cabinet(), element("PANEL", 1, vec![])]);
        let gripper = element("GRIPPER", 2, vec![element("JAW", 2, vec![]), screws(4)]);
        element("MACHINE", 1, vec![control, gripper, screws(2)])
    }

    fn levels(known: &[(&str, i64, i64)]) -> HashMap<Part, Level> {
        let mut parts = BTreeMap::new();
        machine().parts(&mut parts);
        parts
            .into_keys()
            .map(|part| {
                let level = known
                    .iter()
                    .find(|row| row.0 == part.sku)
                    .map(|row| Level {
                        available: row.1,
                        ordered: row.2,
                        drafted: 0,
                    })
                    .unwrap_or_default();
                (part, level)
            })
            .collect()
    }

    fn figures(needs: &[Need]) -> Vec<(&str, i64, i64, i64, i64)> {
        needs
            .iter()
            .map(|n| {
                (
                    n.part.sku.as_str(),
                    n.needed.0,
                    n.in_stock.0,
                    n.on_order.0,
                    n.missing.0,
                )
            })
            .collect()
    }

    #[test]
    fn finished_subassemblies_let_the_final_assembly_start() {
        let stock = levels(&[("CONTROL", 1, 0), ("GRIPPER", 2, 0), ("SCREW", 2, 0)]);
        let needs = net(&machine(), 1, &stock).unwrap();
        let [last] = needs.builds.as_slice() else {
            panic!("only the machine is left to build");
        };
        assert!(last.ready && last.sku == "MACHINE");
        assert_eq!(
            figures(&last.parts),
            [
                ("CONTROL", 1, 1, 0, 0),
                ("GRIPPER", 2, 2, 0, 0),
                ("SCREW", 2, 2, 0, 0)
            ]
        );
        // None of the parts already built in is asked for again.
        assert_eq!(figures(&needs.purchases), [("SCREW", 2, 2, 0, 0)]);
    }

    #[test]
    fn only_what_is_not_covered_is_resolved_further() {
        // One of two grippers is there; screws for the machine come first, the rest is shared.
        let stock = levels(&[
            ("GRIPPER", 1, 0),
            ("CABINET", 1, 0),
            ("SCREW", 3, 2),
            ("JAW", 0, 5),
        ]);
        let needs = net(&machine(), 1, &stock).unwrap();
        let builds: Vec<_> = needs
            .builds
            .iter()
            .map(|build| (build.sku.as_str(), build.quantity.0, build.ready))
            .collect();
        assert_eq!(builds.last(), Some(&("MACHINE", 1, false)));
        assert!(builds.contains(&("GRIPPER", 1, false)) && builds.contains(&("CONTROL", 1, false)));
        assert_eq!(builds.len(), 3);
        assert_eq!(
            figures(&needs.purchases),
            [
                ("JAW", 2, 0, 2, 0),
                ("PANEL", 1, 0, 0, 1),
                ("SCREW", 6, 3, 2, 1)
            ]
        );
    }

    #[test]
    fn a_draft_covers_a_need_but_is_not_on_order() {
        let mut stock = levels(&[("SCREW", 1, 2)]);
        for (part, level) in &mut stock {
            if part.sku == "SCREW" {
                level.drafted = 20;
            }
        }
        let needs = net(&machine(), 1, &stock).unwrap();
        let screws = needs.purchases.last().unwrap();
        assert_eq!(
            (screws.needed.0, screws.in_stock.0, screws.on_order.0),
            (16, 1, 2)
        );
        assert_eq!((screws.drafted.0, screws.missing.0), (13, 0));
    }

    #[test]
    fn an_empty_warehouse_needs_the_gross_list() {
        let needs = net(&machine(), 3, &levels(&[])).unwrap();
        assert_eq!(
            figures(&needs.purchases),
            [
                ("JAW", 12, 0, 0, 12),
                ("PANEL", 3, 0, 0, 3),
                ("PC", 3, 0, 0, 3),
                ("SCREW", 48, 0, 0, 48)
            ]
        );
        let order: Vec<_> = needs
            .builds
            .iter()
            .map(|build| build.sku.as_str())
            .collect();
        assert_eq!(order[0], "CABINET");
        assert_eq!(order[3], "MACHINE");
        assert!(net(&machine(), i64::MAX, &levels(&[])).is_err());
        assert!(net(&machine(), 1, &HashMap::new()).is_err());
    }

    #[test]
    fn a_measured_part_is_needed_to_the_millimetre() {
        let mut cable = element("CABLE", 1, vec![]);
        cable.quantity_per_parent = metres("2.35");
        let root = element("LAMP", 1, vec![cable.clone()]);
        let levels = HashMap::from([(
            cable.part(),
            Level {
                available: metres("5").0,
                ordered: 0,
                drafted: 0,
            },
        )]);
        let needs = net(&root, 3, &levels).unwrap();
        let [need] = &needs.purchases[..] else {
            panic!("one article is bought");
        };
        assert_eq!(need.needed, metres("7.05"));
        assert_eq!(need.in_stock, metres("5"));
        assert_eq!(need.missing.to_string(), "2.05 M");
    }
}
