//! MongoDB access for BOM revisions. Every query carries the verified tenant and organization.
use super::{
    engine::MAX_DEPTH,
    model::{BomDoc, Key, Status},
};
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

/// Writes the pin claim and the draft in one transaction. They commit or roll back together, so a
/// failed or uncertain write can never free a claim that a committed write holds, and no claim
/// needs time-based recovery. `false` means the pin is already taken.
pub(crate) async fn create_claimed(
    claims: &Collection<Document>,
    scope: Scope,
    (sku, revision): &Key,
    boms: &Collection<BomDoc>,
    document: &BomDoc,
) -> Result<bool> {
    let claim = pin(scope, sku, revision);
    let mut session = claims.client().start_session().await?;
    let run = session.start_transaction().and_run(
        (claims, claim, boms, document),
        |session, (claims, claim, boms, document)| {
            Box::pin(async move {
                claims
                    .insert_one(claim.clone())
                    .session(&mut *session)
                    .await?;
                boms.insert_one(*document).session(session).await?;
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

/// A draft that becomes the bill of materials of an article version.
pub(crate) struct Release<'a> {
    pub(crate) sku: &'a str,
    /// The draft's state the release was checked at.
    pub(crate) expected: i64,
    pub(crate) version: &'a crate::bom::ArticleVersion,
    pub(crate) set: Document,
}

/// Releases a draft under its version; drafts that contain it name that version from then on.
/// `false` means the draft no longer matches.
pub(crate) async fn release_claimed(
    boms: &Collection<BomDoc>,
    claims: &Collection<Document>,
    scope: Scope,
    release: Release<'_>,
) -> Result<bool> {
    let draft = pin(scope, release.sku, crate::bom::DRAFT);
    let mut filter = draft.clone();
    filter.insert("status", Status::Draft.name());
    filter.insert("version", release.expected);
    let released = pin(scope, release.sku, &release.version.label);
    let requirement = mongodb::bson::to_bson(&crate::bom::versions::Requirement::from(
        release.version.version_id,
    ))
    .map_err(Error::custom)?;
    let accepts = mongodb::bson::to_bson(release.version).map_err(Error::custom)?;
    let mut parents = base(scope);
    parents.insert("status", Status::Draft.name());
    parents.insert(
        "lines",
        doc! { "$elemMatch": { "sku": release.sku, "revision": crate::bom::DRAFT } },
    );
    let named = doc! {
        "$set": {
            "lines.$[line].revision": &release.version.label,
            "lines.$[line].requirement": requirement,
            "lines.$[line].accepts": accepts,
        },
        "$inc": { "version": 1_i64 },
    };
    let lines = doc! { "line.sku": release.sku, "line.revision": crate::bom::DRAFT };
    let update = doc! { "$set": release.set, "$inc": { "version": 1_i64 } };
    let mut session = claims.client().start_session().await?;
    let run = session.start_transaction().and_run(
        (
            boms, claims, draft, filter, released, parents, named, lines, update,
        ),
        |session, (boms, claims, draft, filter, released, parents, named, lines, update)| {
            Box::pin(async move {
                let matched = boms
                    .update_one(filter.clone(), update.clone())
                    .session(&mut *session)
                    .await?
                    .matched_count;
                if matched != 1 {
                    return Ok(false);
                }
                claims
                    .delete_one(draft.clone())
                    .session(&mut *session)
                    .await?;
                claims
                    .insert_one(released.clone())
                    .session(&mut *session)
                    .await?;
                boms.update_many(parents.clone(), named.clone())
                    .array_filters([lines.clone()])
                    .session(session)
                    .await?;
                Ok(true)
            })
        },
    );
    tokio::time::timeout(TRANSACTION_LIMIT, run)
        .await
        .unwrap_or_else(|_| Err(Error::custom("BOM release timed out")))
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

/// The versions of one major: `v1.` as an anchored pattern.
fn major(revision: &str) -> Option<Bson> {
    let (line, _) = crate::bom::numbers(revision)?;
    Some(Bson::Document(
        doc! { "$regex": format!("^v{line}\\.[0-9]+$") },
    ))
}

fn same_major(revision: &str) -> Bson {
    major(revision).unwrap_or_else(|| Bson::String(revision.to_owned()))
}

/// What serves a pin: the newest version of its major that applies today, since that one
/// replaces it everywhere; the named one while no later version applies.
fn serving<'a>(revision: &str, sku: &str, found: &'a [BomDoc]) -> Option<&'a BomDoc> {
    let today = super::today();
    let named = found
        .iter()
        .find(|bom| bom.sku == sku && bom.revision == revision);
    found
        .iter()
        .filter(|bom| {
            bom.sku == sku
                && crate::bom::serves(revision, &bom.revision)
                && bom.applicable(Some(&today))
        })
        .max_by_key(|bom| crate::bom::numbers(&bom.revision))
        .or(named)
}

/// The stored revisions of the majors at `pins`; drafts too when `drafts`.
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
            .map(|(sku, revision)| {
                Bson::Document(doc! { "sku": sku, "revision": same_major(revision) })
            })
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

/// Released revisions reachable downward from `roots`, by the pin they serve, loaded one level per query; with
/// `drafts` also draft revisions, so that a draft can be explored before its parts are released.
pub(crate) async fn closure(
    boms: &Collection<BomDoc>,
    scope: Scope,
    roots: Vec<Key>,
    drafts: bool,
) -> Result<BTreeMap<Key, BomDoc>> {
    let mut found = BTreeMap::new();
    let mut requested = BTreeSet::new();
    let mut frontier: Vec<Key> = roots;
    for _ in 0..=MAX_DEPTH + 1 {
        let mut next = Vec::new();
        frontier.retain(|key| requested.insert(key.clone()));
        if frontier.is_empty() {
            break;
        }
        let stored = stored_pins(boms, scope, &frontier, drafts).await?;
        for key in &frontier {
            if let Some(document) = serving(&key.1, &key.0, &stored) {
                next.extend(document.pinned());
                found.insert(key.clone(), document.clone());
            }
        }
        frontier = next;
    }
    Ok(found)
}

/// Released revisions with a line matching any `(sku, pinned revision)` condition, drafts too
/// when `drafts`; at most `limit` documents are read.
pub(crate) async fn using(
    boms: &Collection<BomDoc>,
    scope: Scope,
    conditions: &[(String, Option<String>)],
    drafts: bool,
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
                    line.insert("revision", same_major(revision));
                }
                Bson::Document(doc! { "lines": { "$elemMatch": line } })
            })
            .collect();
        let mut filter = base(scope);
        if !drafts {
            filter.insert("status", Status::Released.name());
        }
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

/// The revisions of these articles, without their lines; drafts too when `drafts`.
pub(crate) async fn revisions(
    boms: &Collection<BomDoc>,
    scope: Scope,
    skus: &[&str],
    drafts: bool,
) -> Result<Vec<BomDoc>> {
    let mut filter = base(scope);
    if !drafts {
        filter.insert("status", Status::Released.name());
    }
    filter.insert("sku", doc! { "$in": skus });
    let mut cursor = boms
        .find(filter)
        .projection(doc! { "lines": 0, "origin": 0 })
        .await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        found.push(cursor.deserialize_current()?);
    }
    Ok(found)
}

/// Every SKU with a BOM revision, in order.
pub(crate) async fn assembly_skus(
    boms: &Collection<BomDoc>,
    scope: Scope,
    drafts: bool,
) -> Result<Vec<String>> {
    let mut filter = base(scope);
    if !drafts {
        filter.insert("status", Status::Released.name());
    }
    let mut skus: Vec<String> = boms
        .distinct("sku", filter)
        .await?
        .iter()
        .filter_map(|sku| sku.as_str().map(str::to_owned))
        .collect();
    skus.sort_unstable();
    Ok(skus)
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
