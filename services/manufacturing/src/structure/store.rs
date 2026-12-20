//! MongoDB access for BOM revisions. Every query carries the verified tenant and organization.
use super::{
    engine::MAX_DEPTH,
    model::{BomDoc, Key, Source, Status},
};
use crate::Record;
use mongodb::{
    Collection, IndexModel,
    bson::{Bson, Document, doc},
    error::{Error, ErrorKind, Result, WriteFailure},
    options::IndexOptions,
};
use nabs_identity::Scope;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const CHUNK: usize = 100;

pub(crate) async fn ensure_indexes(boms: &Collection<BomDoc>) -> Result<()> {
    let scope = |rest: Document| {
        let mut keys = doc! { "tenant": 1, "organization": 1 };
        keys.extend(rest);
        keys
    };
    for (keys, name, unique) in [
        (scope(doc! { "sku": 1, "revision": 1 }), "bom_pin_v1", true),
        (
            scope(doc! { "status": 1, "sku": 1, "revision": 1 }),
            "bom_directory_v1",
            false,
        ),
        (
            scope(doc! { "status": 1, "lines.sku": 1, "lines.revision": 1 }),
            "bom_where_used_v1",
            false,
        ),
    ] {
        boms.create_index(
            IndexModel::builder()
                .keys(keys)
                .options(
                    IndexOptions::builder()
                        .name(name.to_owned())
                        .unique(unique)
                        .build(),
                )
                .build(),
        )
        .await?;
    }
    Ok(())
}

/// A scoped SKU/revision is claimed once, whichever authoring API creates it first.
/// The unique index on this collection is the atomic exclusion across `catalogs` and `bom_revisions`.
pub(crate) async fn ensure_claim_index(claims: &Collection<Document>) -> Result<()> {
    claims
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant": 1, "organization": 1, "sku": 1, "revision": 1 })
                .options(
                    IndexOptions::builder()
                        .name("bom_pin_claim_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

const TRANSACTION_LIMIT: Duration = Duration::from_secs(10);

fn duplicate(error: &Error) -> bool {
    matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000)
}

/// The record a create writes next to its pin claim.
pub(crate) enum Write<'a> {
    Draft(&'a Collection<BomDoc>, &'a BomDoc),
    /// Appends to the legacy per-scope catalog; a pin already there fails the filter.
    Legacy(&'a Collection<Record>, Document, Document),
}

/// Writes the pin claim and `write` in one transaction. They commit or roll back together, so a
/// failed or uncertain write can never free a claim that a committed write holds, and no claim
/// needs time-based recovery. `false` means the pin is already taken.
pub(crate) async fn create_claimed(
    claims: &Collection<Document>,
    scope: Scope,
    (sku, revision): &Key,
    write: Write<'_>,
) -> Result<bool> {
    let claim = pin(scope, sku, revision);
    let mut session = claims.client().start_session().await?;
    let run = session.start_transaction().and_run(
        (claims, claim, write),
        |session, (claims, claim, write)| {
            Box::pin(async move {
                claims
                    .insert_one(claim.clone())
                    .session(&mut *session)
                    .await?;
                match write {
                    Write::Draft(boms, document) => {
                        boms.insert_one(*document).session(session).await?;
                    }
                    Write::Legacy(catalogs, filter, update) => {
                        catalogs
                            .update_one(filter.clone(), update.clone())
                            .upsert(true)
                            .session(session)
                            .await?;
                    }
                }
                Ok(())
            })
        },
    );
    match tokio::time::timeout(TRANSACTION_LIMIT, run).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) if duplicate(&error) => Ok(false),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(Error::custom("BOM write timed out")),
    }
}

/// Deletes the draft at exactly `expected` and its pin claim together; `false` means no match.
pub(crate) async fn discard_claimed(
    boms: &Collection<BomDoc>,
    claims: &Collection<Document>,
    scope: Scope,
    (sku, revision): &Key,
    expected: i64,
) -> Result<bool> {
    let mut filter = pin(scope, sku, revision);
    filter.insert("status", Status::Draft.name());
    filter.insert("version", expected);
    let claim = pin(scope, sku, revision);
    let mut session = claims.client().start_session().await?;
    let run = session.start_transaction().and_run(
        (boms, claims, filter, claim),
        |session, (boms, claims, filter, claim)| {
            Box::pin(async move {
                let deleted = boms
                    .delete_one(filter.clone())
                    .session(&mut *session)
                    .await?
                    .deleted_count;
                if deleted == 1 {
                    claims.delete_one(claim.clone()).session(session).await?;
                }
                Ok(deleted == 1)
            })
        },
    );
    tokio::time::timeout(TRANSACTION_LIMIT, run)
        .await
        .unwrap_or_else(|_| Err(Error::custom("BOM discard timed out")))
}

pub(crate) fn base(scope: Scope) -> Document {
    doc! { "tenant": scope.tenant.to_string(), "organization": scope.organization.to_string() }
}

pub(crate) fn pin(scope: Scope, sku: &str, revision: &str) -> Document {
    let mut filter = base(scope);
    filter.insert("sku", sku);
    filter.insert("revision", revision);
    filter
}

pub(crate) async fn collect(boms: &Collection<BomDoc>, filter: Document) -> Result<Vec<BomDoc>> {
    let mut cursor = boms.find(filter).await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        found.push(cursor.deserialize_current()?);
    }
    Ok(found)
}

/// Reads at most `limit` documents so a caller can detect "more than allowed" without loading everything.
async fn collect_limited(
    boms: &Collection<BomDoc>,
    filter: Document,
    limit: usize,
) -> Result<Vec<BomDoc>> {
    let mut cursor = boms
        .find(filter)
        .limit(i64::try_from(limit).unwrap_or(i64::MAX))
        .await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        found.push(cursor.deserialize_current()?);
    }
    Ok(found)
}

pub(crate) async fn get(
    boms: &Collection<BomDoc>,
    scope: Scope,
    sku: &str,
    revision: &str,
) -> Result<Option<BomDoc>> {
    boms.find_one(pin(scope, sku, revision)).await
}

/// `false` means the pin already exists.
/// Applies `set` only to the draft at exactly `expected`; `false` means it no longer matches.
pub(crate) async fn update_draft(
    boms: &Collection<BomDoc>,
    scope: Scope,
    (sku, revision): &Key,
    expected: i64,
    set: Document,
) -> Result<bool> {
    let mut filter = pin(scope, sku, revision);
    filter.insert("status", Status::Draft.name());
    filter.insert("version", expected);
    let update = doc! { "$set": set, "$inc": { "version": 1_i64 } };
    Ok(boms.update_one(filter, update).await?.matched_count == 1)
}

/// The stored revisions at `pins`; drafts too when `drafts`.
async fn stored_pins(
    boms: &Collection<BomDoc>,
    scope: Scope,
    pins: &[Key],
    drafts: bool,
) -> Result<Vec<BomDoc>> {
    let mut found = Vec::new();
    for chunk in pins.chunks(CHUNK) {
        let any: Vec<Bson> = chunk
            .iter()
            .map(|(sku, revision)| Bson::Document(doc! { "sku": sku, "revision": revision }))
            .collect();
        let mut filter = base(scope);
        if !drafts {
            filter.insert("status", Status::Released.name());
        }
        filter.insert("$or", any);
        found.extend(collect(boms, filter).await?);
    }
    Ok(found)
}

/// Released revisions reachable downward from `roots`, loaded one level per query; with
/// `drafts` also draft revisions, so that a draft can be explored before its parts are released.
/// Pins that `known` already resolves (the legacy catalog) are not requested, but the
/// pins they return are followed, so a path may pass through legacy and new revisions.
pub(crate) async fn closure(
    boms: &Collection<BomDoc>,
    scope: Scope,
    roots: Vec<Key>,
    known: &(dyn Fn(&Key) -> Option<Vec<Key>> + Sync),
    drafts: bool,
) -> Result<BTreeMap<Key, BomDoc>> {
    let mut found = BTreeMap::new();
    let mut requested = BTreeSet::new();
    let mut frontier: Vec<Key> = roots;
    for _ in 0..=MAX_DEPTH + 1 {
        let mut next = Vec::new();
        frontier.retain(|key| {
            if !requested.insert(key.clone()) {
                return false;
            }
            match known(key) {
                Some(pins) => {
                    next.extend(pins);
                    false
                }
                None => true,
            }
        });
        if frontier.is_empty() && next.is_empty() {
            break;
        }
        for document in stored_pins(boms, scope, &frontier, drafts).await? {
            next.extend(document.pinned());
            found.insert(document.key(), document);
        }
        frontier = next;
    }
    Ok(found)
}

/// Released revisions with a line matching any `(sku, pinned revision)` condition;
/// at most `limit` documents are read.
pub(crate) async fn using(
    boms: &Collection<BomDoc>,
    scope: Scope,
    conditions: &[(String, Option<String>)],
    limit: usize,
) -> Result<Vec<BomDoc>> {
    let mut found = Vec::new();
    for chunk in conditions.chunks(CHUNK) {
        let remaining = limit.saturating_sub(found.len());
        if remaining == 0 {
            break;
        }
        let any: Vec<Bson> = chunk
            .iter()
            .map(|(sku, revision)| {
                let mut line = doc! { "sku": sku };
                if let Some(revision) = revision {
                    line.insert("revision", revision);
                }
                Bson::Document(doc! { "lines": { "$elemMatch": line } })
            })
            .collect();
        let mut filter = base(scope);
        filter.insert("status", Status::Released.name());
        filter.insert("$or", any);
        found.extend(collect_limited(boms, filter, remaining).await?);
    }
    Ok(found)
}

/// SKUs among `skus` that some released revision pins as a subassembly.
pub(crate) async fn pinned_skus(
    boms: &Collection<BomDoc>,
    scope: Scope,
    skus: &[String],
) -> Result<BTreeSet<String>> {
    let mut first = base(scope);
    first.insert("status", Status::Released.name());
    first.insert("lines.sku", doc! { "$in": skus });
    let pipeline = [
        doc! { "$match": first },
        doc! { "$unwind": "$lines" },
        doc! { "$match": {
            "lines.sku": { "$in": skus },
            "lines.revision": { "$type": "string" },
        }},
        doc! { "$group": { "_id": "$lines.sku" } },
    ];
    let mut cursor = boms
        .clone_with_type::<Document>()
        .aggregate(pipeline)
        .await?;
    let mut found = BTreeSet::new();
    while cursor.advance().await? {
        if let Ok(sku) = cursor.current().get_str("_id") {
            found.insert(sku.to_owned());
        }
    }
    Ok(found)
}

/// SKUs among `skus` that have at least one released BOM revision of their own.
pub(crate) async fn skus_with_boms(
    boms: &Collection<BomDoc>,
    scope: Scope,
    skus: &[String],
) -> Result<BTreeSet<String>> {
    let mut filter = base(scope);
    filter.insert("status", Status::Released.name());
    filter.insert("sku", doc! { "$in": skus });
    Ok(boms
        .distinct("sku", filter)
        .await?
        .into_iter()
        .filter_map(|value| match value {
            Bson::String(sku) => Some(sku),
            _ => None,
        })
        .collect())
}

/// The legacy per-scope catalog document as read-only released revisions.
pub(crate) fn legacy_revisions(record: &Record, scope: Scope) -> Vec<BomDoc> {
    let (tenant, organization) = (scope.tenant.to_string(), scope.organization.to_string());
    let recipes = || {
        record
            .catalog
            .recipes
            .iter()
            .chain(&record.authored_recipes)
    };
    recipes()
        .map(|recipe| {
            let name = recipe
                .authored
                .as_ref()
                .map(|authored| authored.name.clone())
                .or_else(|| {
                    record
                        .catalog
                        .products
                        .iter()
                        .find(|product| product.sku == recipe.sku)
                        .map(|product| product.name.clone())
                })
                .or_else(|| {
                    recipes()
                        .flat_map(|other| &other.components)
                        .find(|component| component.sku == recipe.sku)
                        .map(|component| component.name.clone())
                })
                .unwrap_or_else(|| recipe.sku.clone());
            let mut document = BomDoc::from_recipe(recipe, name, &tenant, &organization);
            if recipe.authored.is_none() {
                document.source = Source::Seeded;
            }
            document
        })
        .collect()
}
