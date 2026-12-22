//! Earlier calculations as a memory: what a similar package needed last time. Nothing is
//! computed here; a suggestion repeats one line of one earlier calculation and names it.
use super::calculation::{Calculation, Cost, CostKind};
use nabs_values::{Money, Quantity, UnitPrice};
use serde::Serialize;
use std::collections::HashSet;
use uuid::Uuid;

const MAX_SUGGESTIONS: usize = 12;
/// Earlier calculations a suggestion is taken from at most, the most similar first.
const MAX_SIMILAR: usize = 5;

/// The latest calculation of another quotation.
pub(crate) struct Earlier {
    pub quotation_id: Uuid,
    pub version: u32,
    pub state: Calculation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SuggestionKind {
    /// A line the similar calculation has and this one lacks.
    Missing,
    /// The same work took other hours there.
    Hours,
}

/// A line to add or to compare with, exactly as it is in the earlier calculation.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Suggestion {
    pub kind: SuggestionKind,
    /// The line of this calculation the hours are about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_id: Option<Uuid>,
    /// The package of this calculation; absent for costs of the whole project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_id: Option<Uuid>,
    pub cost_kind: CostKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    /// Rates the line had of its own, where it named no article.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_rate: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_rate: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<Money>,
    pub quotation_id: Uuid,
    pub version: u32,
    /// The package it was part of there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// One line of an earlier calculation that fits some words.
pub(crate) struct Fit<'a> {
    pub earlier: &'a Earlier,
    pub package: Option<&'a str>,
    pub cost: &'a Cost,
}

/// The words of a title that say something: four letters or more, lower case.
fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 4)
        .map(str::to_lowercase)
        .collect()
}

/// German compounds count as related: `Transport` and `Transportkosten`, `Greiferbau` and
/// `Greifer`.
fn related(a: &str, b: &str) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a) || a.ends_with(b) || b.ends_with(a)
}

fn shared(a: &HashSet<String>, b: &HashSet<String>) -> usize {
    a.iter()
        .filter(|word| b.iter().any(|other| related(word, other)))
        .count()
}

/// Lines with the same name: the names' words are all related.
fn same_name(a: &str, b: &str) -> bool {
    let (a, b) = (words(a), words(b));
    !a.is_empty() && !b.is_empty() && shared(&a, &b) == a.len().min(b.len())
}

fn titles(calculation: &Calculation) -> HashSet<String> {
    let packages = calculation.packages.iter();
    packages
        .flat_map(|package| {
            let names = package.costs.iter().map(|cost| cost.name.as_str());
            names.chain([package.title.as_str()])
        })
        .flat_map(words)
        .collect()
}

/// The earlier calculations that share the most words with `about`, the best first; the order
/// they came in decides between equals.
fn ranked<'a>(about: &HashSet<String>, earlier: &'a [Earlier]) -> Vec<&'a Earlier> {
    let mut found: Vec<(usize, &Earlier)> = earlier
        .iter()
        .map(|earlier| (shared(about, &titles(&earlier.state)), earlier))
        .filter(|(score, _)| *score > 0)
        .collect();
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let found = found.into_iter().take(MAX_SIMILAR);
    found.map(|(_, earlier)| earlier).collect()
}

fn suggestion(
    kind: SuggestionKind,
    (cost_id, package_id): (Option<Uuid>, Option<Uuid>),
    earlier: &Earlier,
    package: Option<&str>,
    cost: &Cost,
) -> Suggestion {
    Suggestion {
        kind,
        cost_id,
        package_id,
        cost_kind: cost.input.kind,
        name: cost.name.clone(),
        sku: cost.input.sku.clone(),
        quantity: cost.input.quantity.clone(),
        cost_rate: cost.input.cost_rate.clone(),
        charge_rate: cost.input.charge_rate.clone(),
        amount: cost.input.amount,
        quotation_id: earlier.quotation_id,
        version: earlier.version,
        package: package.map(str::to_owned),
    }
}

/// What earlier calculations had that this one lacks, and hours that differ for the same work.
/// Each name is suggested once, from the most similar calculation.
pub(crate) fn suggestions(calculation: &Calculation, earlier: &[Earlier]) -> Vec<Suggestion> {
    let mut found: Vec<Suggestion> = Vec::new();
    let known = |name: &str| calculation.costs().any(|cost| same_name(&cost.name, name));
    for earlier in ranked(&titles(calculation), earlier) {
        for package in &calculation.packages {
            let about = words(&package.title);
            let Some(like) = earlier
                .state
                .packages
                .iter()
                .find(|other| shared(&about, &words(&other.title)) > 0)
            else {
                continue;
            };
            for cost in &like.costs {
                let labour = cost.input.kind == CostKind::Labour;
                let mine = package.costs.iter().find(|mine| {
                    mine.input.kind == cost.input.kind && same_name(&mine.name, &cost.name)
                });
                if let Some(mine) = mine {
                    let listed = found.iter().any(|s| s.cost_id == Some(mine.input.id));
                    if labour && !listed && mine.input.quantity != cost.input.quantity {
                        found.push(suggestion(
                            SuggestionKind::Hours,
                            (Some(mine.input.id), Some(package.id)),
                            earlier,
                            Some(&like.title),
                            cost,
                        ));
                    }
                // Material belongs to the machine at hand; work and other costs repeat.
                } else if cost.input.kind != CostKind::Material
                    && !known(&cost.name)
                    && !found.iter().any(|s| same_name(&s.name, &cost.name))
                {
                    found.push(suggestion(
                        SuggestionKind::Missing,
                        (None, Some(package.id)),
                        earlier,
                        Some(&like.title),
                        cost,
                    ));
                }
            }
        }
        for cost in &earlier.state.shared {
            if !known(&cost.name) && !found.iter().any(|s| same_name(&s.name, &cost.name)) {
                found.push(suggestion(
                    SuggestionKind::Missing,
                    (None, None),
                    earlier,
                    None,
                    cost,
                ));
            }
        }
    }
    // What is missing altogether matters more than hours that differ.
    found.sort_by_key(|suggestion| suggestion.kind != SuggestionKind::Missing);
    found.truncate(MAX_SUGGESTIONS);
    found
}

/// The work and other costs of earlier calculations that fit `text`, the best package first.
pub(crate) fn fitting<'a>(text: &str, earlier: &'a [Earlier], limit: usize) -> Vec<Fit<'a>> {
    let about = words(text);
    let mut fits: Vec<(usize, Fit<'a>)> = Vec::new();
    for earlier in ranked(&about, earlier) {
        let packages = earlier.state.packages.iter();
        let packages = packages.map(|package| (Some(package.title.as_str()), &package.costs));
        for (package, costs) in packages.chain([(None, &earlier.state.shared)]) {
            let title = package.map_or(0, |title| shared(&about, &words(title)));
            for cost in costs {
                let score = 2 * title + shared(&about, &words(&cost.name));
                if cost.input.kind != CostKind::Material && (score > 0 || package.is_none()) {
                    let fit = Fit {
                        earlier,
                        package,
                        cost,
                    };
                    fits.push((score, fit));
                }
            }
        }
    }
    fits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    fits.into_iter().take(limit).map(|(_, fit)| fit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::HashMap;

    fn labour(name: &str, hours: &str) -> Value {
        json!({"id": Uuid::new_v4(), "kind": "labour", "title": name,
               "quantity": {"value": hours, "unit": "H"}})
    }

    fn calculation(packages: &[(&str, Vec<Value>)], shared: Vec<Value>) -> Calculation {
        let packages: Vec<Value> = packages
            .iter()
            .map(|(title, costs)| json!({"id": Uuid::new_v4(), "title": title, "costs": costs}))
            .collect();
        let input = serde_json::from_value(json!({
            "settings": {"material_markup_percent": "0", "reserve_percent": "0",
                         "rounding_step": {"amount": "0.00", "currency": "EUR"}},
            "packages": packages, "shared": shared,
        }))
        .unwrap();
        Calculation::new(&input, &HashMap::new()).unwrap()
    }

    #[test]
    fn repeats_what_similar_work_needed_and_names_where_it_is_from() {
        let transport = json!({"id": Uuid::new_v4(), "kind": "other", "title": "Transport",
                               "amount": {"amount": "890.00", "currency": "EUR"}});
        let earlier = Earlier {
            quotation_id: Uuid::from_u128(7),
            version: 2,
            state: calculation(
                &[(
                    "Greifer und Sauger",
                    vec![labour("Montage", "40"), labour("Teachen", "16")],
                )],
                vec![transport],
            ),
        };
        let other = Earlier {
            quotation_id: Uuid::from_u128(8),
            version: 1,
            state: calculation(
                &[("Schaltschrank", vec![labour("Verdrahtung", "60")])],
                vec![],
            ),
        };
        let mine = calculation(&[("Greiferbau", vec![labour("Montage", "24")])], vec![]);
        let earlier = [earlier, other];
        let found = suggestions(&mine, &earlier);
        let brief: Vec<_> = found
            .iter()
            .map(|s| {
                (
                    s.kind,
                    s.name.as_str(),
                    s.quotation_id.as_u128(),
                    s.package_id.is_some(),
                )
            })
            .collect();
        assert_eq!(
            brief,
            [
                (SuggestionKind::Missing, "Teachen", 7, true),
                (SuggestionKind::Missing, "Transport", 7, false),
                (SuggestionKind::Hours, "Montage", 7, true),
            ]
        );
        assert_eq!(found[2].quantity.as_ref().unwrap().value.to_string(), "40");
        assert_eq!(found[2].cost_id, Some(mine.packages[0].costs[0].input.id));
        assert_eq!(found[1].amount.unwrap().amount(), "890.00");

        let fits = fitting("Neuer Greifer für die Presse", &earlier, 10);
        assert_eq!(fits.len(), 3);
        assert_eq!(fits[0].package, Some("Greifer und Sauger"));
        assert!(fitting("Lackierung", &earlier, 10).is_empty());
        // Nothing similar, nothing said.
        let unlike = calculation(&[("Schulung", vec![])], vec![]);
        assert!(suggestions(&unlike, &earlier).is_empty());
    }
}
