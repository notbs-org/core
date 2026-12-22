//! Deterministic multi-level explosion of one explicitly chosen released revision.
use super::{
    Api, Issue, Reply, costs,
    engine::{Total, TreeNode, explode, label},
    model::{BomDoc, Source, Status},
    parse_as_of, path_key, query, recipes, require, store, within, working_recipes,
};
use crate::{App, PLAN_READ, bom::valid_sku};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};

const MAX_QUANTITY: u64 = 1_000_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Params {
    sku: String,
    revision: Option<String>,
    quantity: Option<String>,
    view: Option<String>,
    as_of: Option<String>,
    include: Option<String>,
}

#[derive(Serialize)]
struct Root {
    sku: String,
    revision: String,
    identifier: String,
    name: String,
    source: Source,
    /// The revision is not released yet.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    draft: bool,
}

#[derive(Serialize)]
pub(super) struct Explosion {
    /// Gross BOM requirement: no stock, reservation, receipt or purchasing is considered.
    basis: &'static str,
    root: Root,
    quantity: String,
    unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    edges: usize,
    depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<Vec<TreeNode>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    materials: Option<Vec<Total>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assemblies: Option<Vec<Total>>,
    /// With `include=costs`: the material cost of one structure for `quantity` pieces.
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<costs::Summary>,
    /// With `include=costs`: the caller may not see purchase prices, so every price and cost
    /// is left out. Who supplies a part still shows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    costs_withheld: bool,
}

pub(super) async fn explode_revision(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<Explosion>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let params: Params = query(&uri)?;
    let as_of = parse_as_of(params.as_of.as_deref())?;
    let invalid = |detail: &'static str| Api::new(StatusCode::BAD_REQUEST, "invalid_query", detail);
    if !valid_sku(&params.sku) {
        return Err(invalid("Invalid sku"));
    }
    let quantity = match params.quantity.as_deref() {
        None => 1,
        Some(text) => text
            .parse::<u64>()
            .ok()
            .filter(|value| {
                (1..=MAX_QUANTITY).contains(value) && text.bytes().all(|b| b.is_ascii_digit())
            })
            .ok_or_else(|| invalid("quantity must be a whole number from 1 to 1000000"))?,
    };
    let (tree, materials, assemblies) = match params.view.as_deref() {
        None | Some("full") => (true, true, true),
        Some("tree") => (true, false, false),
        Some("summary") => (false, true, true),
        _ => return Err(invalid("view must be full, tree or summary")),
    };
    if let Some(revision) = &params.revision {
        path_key(&params.sku, revision)?;
    }
    let priced = match params.include.as_deref() {
        None => None,
        Some("costs") => {
            require(&app, &headers, super::ARTICLE_READ)?;
            Some(super::bearer(&headers)?)
        }
        Some(_) => return Err(invalid("include must be costs")),
    };
    let drafts = super::may_draft(&app, &headers);
    let withheld = priced.is_some() && !super::sees_purchase_prices(&app, &headers);
    within(async {
        let root = match (&params.revision, drafts) {
            (Some(revision), true) => revision_or_draft(&app, scope, &params.sku, revision).await?,
            _ => released(&app, scope, &params.sku, params.revision.as_deref(), as_of).await?,
        };
        let all = if root.status == Status::Draft {
            working_recipes(&app, scope, root.pinned().collect()).await?
        } else {
            recipes(&app, scope, root.pinned().collect()).await?
        };
        let mut result = explode(&all, &root, quantity, as_of)?;
        let cost = match &priced {
            None => None,
            Some(bearer) => {
                let skus = result.materials.iter().map(|m| m.sku.clone());
                let prices = costs::prices(bearer, scope, skus).await?;
                let total = costs::cost_tree(&mut result.tree, &prices);
                costs::cost_totals(&mut result.materials, &prices);
                (!withheld).then(|| costs::summary(&result.materials, total))
            }
        };
        Ok(Json(Explosion {
            basis: "gross",
            root: Root {
                identifier: label(&root.key()),
                sku: root.sku.clone(),
                revision: root.revision.clone(),
                name: root.name.clone(),
                source: root.source,
                draft: root.status == Status::Draft,
            },
            quantity: quantity.to_string(),
            unit: super::model::UNIT,
            as_of: params.as_of.clone(),
            edges: result.edges,
            depth: result.depth,
            tree: tree.then_some(result.tree),
            materials: materials.then_some(result.materials),
            assemblies: assemblies.then_some(result.assemblies),
            cost,
            costs_withheld: withheld,
        }))
    })
    .await
}

/// Which of these articles have a released BOM revision: they are assembled, not bought. Per
/// article its released revisions that apply on `as_of`, newest release first, so a person
/// picks one when several apply.
pub(crate) async fn assemblable(
    app: &App,
    scope: Scope,
    skus: &[String],
    as_of: &str,
) -> Reply<std::collections::BTreeMap<String, Vec<String>>> {
    let mut released: Vec<BomDoc> = recipes(app, scope, Vec::new())
        .await?
        .into_values()
        .filter(|document| skus.contains(&document.sku))
        .collect();
    let mut filter = store::base(scope);
    filter.insert("sku", mongodb::bson::doc! {"$in": skus});
    filter.insert("status", Status::Released.name());
    released.extend(store::collect(&app.boms, filter).await?);
    newest_first(&mut released);
    let mut found = std::collections::BTreeMap::<String, Vec<String>>::new();
    for document in released {
        let revisions = found.entry(document.sku.clone()).or_default();
        if document.applicable(Some(as_of)) && !revisions.contains(&document.revision) {
            revisions.push(document.revision);
        }
    }
    Ok(found)
}

/// Newest release first; a revision without a release time by its name, the later one first.
fn newest_first(documents: &mut [BomDoc]) {
    documents.sort_by(|a, b| {
        (b.released_at, &b.valid_from, &b.revision).cmp(&(
            a.released_at,
            &a.valid_from,
            &a.revision,
        ))
    });
}

/// The released revision of `sku`: the named one, else the one that applies on `as_of`.
/// Several applicable revisions are a conflict; the caller names one.
pub(crate) async fn released(
    app: &App,
    scope: Scope,
    sku: &str,
    revision: Option<&str>,
    as_of: Option<&str>,
) -> Reply<BomDoc> {
    let mut candidates: Vec<BomDoc> = recipes(app, scope, Vec::new())
        .await?
        .into_values()
        .filter(|document| document.sku == sku)
        .collect();
    let mut filter = store::base(scope);
    filter.insert("sku", sku);
    filter.insert("status", Status::Released.name());
    candidates.extend(store::collect(&app.boms, filter).await?);
    match revision {
        Some(revision) => candidates
            .into_iter()
            .find(|document| document.revision == revision)
            .ok_or_else(|| Api::not_found("No such released BOM revision")),
        None => {
            candidates.retain(|document| document.applicable(as_of));
            match candidates.len() {
                0 => Err(Api::not_found("No applicable released BOM revision")),
                1 => Ok(candidates.remove(0)),
                _ => {
                    let issues = candidates
                        .iter()
                        .map(|document| {
                            let mut issue = Issue::error(
                                "candidate_revision",
                                Some(&document.sku),
                                format!("{} is applicable", label(&document.key())),
                            );
                            issue.revision = Some(document.revision.clone());
                            issue
                        })
                        .collect();
                    Err(Api::conflict(
                        "ambiguous_revision",
                        "Several released revisions apply; choose one with the revision parameter",
                    )
                    .with_issues(issues))
                }
            }
        }
    }
}

/// The named revision, released or, for someone who may draft, still a draft.
pub(crate) async fn revision_or_draft(
    app: &App,
    scope: Scope,
    sku: &str,
    revision: &str,
) -> Reply<BomDoc> {
    match released(app, scope, sku, Some(revision), None).await {
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            store::get(&app.boms, scope, sku, revision)
                .await?
                .filter(|document| document.status == Status::Draft)
                .ok_or(error)
        }
        other => other,
    }
}
