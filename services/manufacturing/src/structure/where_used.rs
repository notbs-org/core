//! Reverse where-used: which released structures contain an article, and through which paths.
use super::{
    Api, Reply,
    engine::{MAX_DEPTH, label},
    graph::{Graph, Limit, MAX_DOCUMENTS, UsePath, next_frontier, paths},
    model::{Key, pieces},
    parse_as_of, query, recipes, require, store, within,
};
use crate::{
    App, PLAN_READ,
    bom::{valid_revision, valid_sku},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Params {
    revision: Option<String>,
    mode: Option<String>,
    as_of: Option<String>,
    limit: Option<usize>,
    after: Option<String>,
    include: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Direct,
    Paths,
    TopLevel,
}

#[derive(Serialize)]
struct Assembly {
    sku: String,
    revision: String,
    identifier: String,
    name: String,
    /// The assembly is not released yet.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    draft: bool,
}

impl Assembly {
    fn new(key: &Key, name: &str, draft: bool) -> Self {
        Self {
            sku: key.0.clone(),
            revision: key.1.clone(),
            identifier: label(key),
            name: name.to_owned(),
            draft,
        }
    }
}

/// An amount, and the number of pieces where it is one.
#[derive(Serialize)]
struct Takes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pieces: Option<u32>,
    quantity: Quantity,
}

impl Takes {
    fn new(quantity: &Quantity) -> Self {
        Self {
            pieces: pieces(quantity),
            quantity: quantity.clone(),
        }
    }
}

#[derive(Serialize)]
struct PathStep {
    #[serde(flatten)]
    assembly: Assembly,
    /// How much of the next element on the path one piece of this assembly takes.
    #[serde(flatten)]
    takes: Takes,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Item {
    Direct {
        cursor: String,
        relation: &'static str,
        parent: Assembly,
        #[serde(flatten)]
        takes: Takes,
    },
    Path {
        cursor: String,
        relation: &'static str,
        top_level: Assembly,
        steps: Vec<PathStep>,
        quantity_per_top_level_piece: String,
        unit: String,
    },
    Top {
        cursor: String,
        top_level: Assembly,
        path_count: usize,
        quantity_per_top_level_piece: String,
        unit: String,
    },
}

#[derive(Serialize)]
pub(super) struct Usage {
    component: String,
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    items: Vec<Item>,
    next_after: Option<String>,
    /// `false` means the search stopped at a limit; `incomplete_reason` says which.
    complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete_reason: Option<&'static str>,
}

pub(super) async fn list(
    State(app): State<App>,
    Path(sku): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<Usage>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let params: Params = query(&uri)?;
    let invalid = |detail: &'static str| Api::new(StatusCode::BAD_REQUEST, "invalid_query", detail);
    if !valid_sku(&sku)
        || params
            .revision
            .as_deref()
            .is_some_and(|revision| !valid_revision(revision))
    {
        return Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_identifier",
            "Invalid SKU or revision",
        ));
    }
    let as_of = parse_as_of(params.as_of.as_deref())?;
    let (mode, mode_name) = match params.mode.as_deref() {
        None | Some("paths") => (Mode::Paths, "paths"),
        Some("direct") => (Mode::Direct, "direct"),
        Some("top-level") => (Mode::TopLevel, "top-level"),
        _ => return Err(invalid("mode must be direct, paths or top-level")),
    };
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid("limit must be between 1 and 100"));
    }
    let wanted = params.revision.as_deref();
    let drafts = match params.include.as_deref() {
        None => false,
        Some("drafts") => {
            require(&app, &headers, super::DRAFT)?;
            true
        }
        Some(_) => return Err(invalid("include must be drafts")),
    };
    within(async {
        let mut graph = Graph::default();
        for document in recipes(&app, scope, Vec::new()).await?.values() {
            graph.add(document, as_of);
        }
        let mut incomplete =
            load_parents(&app, scope, &mut graph, (&sku, wanted), drafts, as_of).await?;
        let mut items = match mode {
            Mode::Direct => direct(&graph, &sku, wanted),
            Mode::Paths | Mode::TopLevel => {
                let found = paths(&graph, &sku, wanted, incomplete.take()).map_err(|_| {
                    Api::invalid("quantity_overflow", "Quantities exceed the supported range")
                })?;
                incomplete = found.incomplete;
                if mode == Mode::Paths {
                    found.paths.iter().map(path_item).collect()
                } else {
                    top_level(&found.paths)?
                }
            }
        };
        let cursor = |item: &Item| match item {
            Item::Direct { cursor, .. } | Item::Path { cursor, .. } | Item::Top { cursor, .. } => {
                cursor.clone()
            }
        };
        if let Some(after) = &params.after {
            items.retain(|item| cursor(item).as_str() > after.as_str());
        }
        let more = items.len() > limit;
        items.truncate(limit);
        let next_after = more.then(|| items.last().map(cursor)).flatten();
        Ok(Json(Usage {
            component: wanted.map_or_else(|| sku.clone(), |revision| format!("{sku}/{revision}")),
            mode: mode_name,
            as_of: params.as_of.clone(),
            items,
            next_after,
            complete: incomplete.is_none(),
            incomplete_reason: incomplete.as_ref().map(Limit::code),
        }))
    })
    .await
}

/// Loads parents, drafts too when `drafts`, one level per indexed query until no new parent appears.
async fn load_parents(
    app: &App,
    scope: nabs_identity::Scope,
    graph: &mut Graph,
    (sku, revision): (&str, Option<&str>),
    drafts: bool,
    as_of: Option<&str>,
) -> Reply<Option<Limit>> {
    let mut frontier = vec![(sku.to_owned(), revision.map(str::to_owned))];
    let mut queried = BTreeSet::new();
    for _ in 0..=MAX_DEPTH {
        queried.extend(frontier.iter().cloned());
        for document in store::using(
            &app.boms,
            scope,
            &frontier,
            drafts,
            (MAX_DOCUMENTS + 1).saturating_sub(graph.len()),
        )
        .await?
        {
            if graph.len() >= MAX_DOCUMENTS {
                return Ok(Some(Limit::Documents));
            }
            graph.add(&document, as_of);
        }
        frontier = next_frontier(graph, &frontier, &queried);
        if frontier.is_empty() {
            return Ok(None);
        }
    }
    Ok(Some(Limit::Depth))
}

fn direct(graph: &Graph, sku: &str, revision: Option<&str>) -> Vec<Item> {
    let mut items: Vec<Item> = graph
        .using(sku, revision)
        .map(|edge| Item::Direct {
            cursor: label(&edge.parent),
            relation: "direct",
            parent: Assembly::new(
                &edge.parent,
                graph.name(&edge.parent).unwrap_or(""),
                graph.is_draft(&edge.parent),
            ),
            takes: Takes::new(&edge.quantity),
        })
        .collect();
    items.sort_by(|a, b| match (a, b) {
        (Item::Direct { cursor: a, .. }, Item::Direct { cursor: b, .. }) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    });
    items.dedup_by(|a, b| matches!((a, b), (Item::Direct { cursor: a, .. }, Item::Direct { cursor: b, .. }) if a == b));
    items
}

fn assembly(step: &super::graph::Step) -> Assembly {
    Assembly::new(&step.key, &step.name, step.draft)
}

fn path_item(path: &UsePath) -> Item {
    let top = &path.steps[0];
    Item::Path {
        cursor: path.id.clone(),
        relation: if path.steps.len() == 1 {
            "direct"
        } else {
            "indirect"
        },
        top_level: assembly(top),
        steps: path
            .steps
            .iter()
            .map(|step| PathStep {
                assembly: assembly(step),
                takes: Takes::new(&step.quantity),
            })
            .collect(),
        quantity_per_top_level_piece: path.quantity.value.to_string(),
        unit: path.quantity.unit.to_string(),
    }
}

fn top_level(found: &[UsePath]) -> Reply<Vec<Item>> {
    let mut groups: BTreeMap<Key, (Assembly, usize, Quantity)> = BTreeMap::new();
    for path in found {
        let top = &path.steps[0];
        match groups.entry(top.key.clone()) {
            Entry::Vacant(slot) => {
                slot.insert((assembly(top), 1, path.quantity.clone()));
            }
            Entry::Occupied(mut slot) => {
                let (_, count, sum) = slot.get_mut();
                if sum.unit != path.quantity.unit {
                    return Err(Api::invalid(
                        "unit_mismatch",
                        "The article is used with different units, so its uses cannot be added up",
                    ));
                }
                *count += 1;
                *sum = sum.checked_add(&path.quantity).map_err(|_| {
                    Api::invalid("quantity_overflow", "Quantities exceed the supported range")
                })?;
            }
        }
    }
    let mut items: Vec<Item> = groups
        .into_iter()
        .map(|(key, (top_level, path_count, quantity))| Item::Top {
            cursor: label(&key),
            top_level,
            path_count,
            quantity_per_top_level_piece: quantity.value.to_string(),
            unit: quantity.unit.to_string(),
        })
        .collect();
    items.sort_by(|a, b| match (a, b) {
        (Item::Top { cursor: a, .. }, Item::Top { cursor: b, .. }) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    });
    Ok(items)
}
