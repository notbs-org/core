//! Authoring: drafts are editable under optimistic concurrency; release makes a revision immutable.
use super::{
    ARTICLE_READ, Api, DRAFT, Detail, Issue, RELEASE, Reply, bearer, body,
    engine::{ExplodeError, Recipes, Total, explode},
    model::{BomDoc, Key, Line, MAX_LINES, Source, Status, UNIT, valid_amount, valid_date, whole},
    path_key, query, recipes, require, store, valid_note, within, working_recipes,
};
use crate::{
    App,
    bom::{
        ArticleVersion, DRAFT as DRAFT_KEY,
        article::{self, Facts},
        valid_revision, valid_sku,
        versions::{self, Requirement, Versions},
    },
};
use axum::{
    Json,
    extract::{Path, Request, State},
    http::{StatusCode, Uri},
};
use mongodb::bson::{Bson, DateTime, Document, Uuid as BsonUuid, doc};
use nabs_article_catalog::{Lifecycle, NewDocumentUse};
use nabs_values::Quantity;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;

/// The demand a structure must explode at before it is saved or released.
const CHECK_QUANTITY: u64 = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Candidate {
    requirement: Option<Requirement>,
    sku: String,
    /// Whole pieces, or `quantity` with its unit.
    pieces: Option<u32>,
    quantity: Option<Quantity>,
    revision: Option<String>,
    unit: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    sku: String,
    based_on: Option<String>,
    lines: Option<Vec<Candidate>>,
    valid_from: Option<String>,
    valid_to: Option<String>,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LineChange {
    requirement: Option<Requirement>,
    expected_version: i64,
    pieces: Option<u32>,
    quantity: Option<Quantity>,
    revision: Option<String>,
    unit: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Properties {
    expected_version: i64,
    #[serde(default, deserialize_with = "present")]
    valid_from: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    valid_to: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    note: Option<Option<String>>,
}

/// Distinguishes an absent field (keep) from an explicit `null` (clear).
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectedQuery {
    expected_version: i64,
}

fn window(from: Option<&str>, to: Option<&str>) -> Reply<()> {
    if from.is_some_and(|date| !valid_date(date))
        || to.is_some_and(|date| !valid_date(date))
        || matches!((from, to), (Some(from), Some(to)) if from > to)
    {
        return Err(Api::invalid(
            "invalid_effectivity",
            "valid_from and valid_to must be YYYY-MM-DD dates with valid_from <= valid_to",
        ));
    }
    Ok(())
}

impl Candidate {
    /// How much of the component one piece takes: `pieces`, or `quantity` in its unit.
    fn amount(&self) -> Reply<Quantity> {
        let invalid = || {
            Api::invalid(
                "invalid_line",
                "A line needs a valid component SKU, an optional pinned revision and either 1 to 1000000 whole pieces or a quantity up to 1000000 with at most three decimals and its unit",
            )
        };
        let amount = match (self.pieces, &self.quantity) {
            (Some(pieces), None) => whole(pieces.into()).ok_or_else(invalid)?,
            (None, Some(quantity)) => quantity.clone(),
            _ => return Err(invalid()),
        };
        if !valid_amount(&amount) {
            return Err(invalid());
        }
        // The unit of `quantity` is its own; beside `pieces` it can only be EA.
        if self
            .unit
            .as_deref()
            .is_some_and(|unit| unit != amount.unit.as_str())
        {
            return Err(Api::invalid(
                "unsupported_unit",
                "Pieces are counted in EA; for another unit give quantity with a value and that unit",
            ));
        }
        if self.revision.is_some() && amount.unit.as_str() != UNIT {
            return Err(Api::invalid(
                "unsupported_unit",
                format!(
                    "{} is an assembly and counted in whole pieces (EA)",
                    self.sku
                ),
            ));
        }
        Ok(amount)
    }
}

fn check_candidate(root: &str, candidate: &Candidate) -> Reply<()> {
    candidate.amount()?;
    if !valid_sku(&candidate.sku) || !candidate.revision.as_deref().is_none_or(valid_revision) {
        return Err(Api::invalid(
            "invalid_line",
            "A line needs a valid component SKU and an optional pinned revision",
        ));
    }
    if candidate.sku == root {
        return Err(Api::invalid(
            "self_reference",
            "A structure cannot contain its own article",
        ));
    }
    Ok(())
}

pub(super) fn describe(error: &ExplodeError) -> (&'static str, Option<String>, String) {
    match error {
        ExplodeError::Cycle(path) => (
            "cycle",
            None,
            format!("The structure contains itself: {path}"),
        ),
        ExplodeError::Missing((sku, revision)) => (
            "missing_assembly",
            Some(sku.clone()),
            format!("Subassembly {sku}/{revision} is not a released revision"),
        ),
        ExplodeError::Empty((sku, revision)) => (
            "empty_assembly",
            Some(sku.clone()),
            format!("Subassembly {sku}/{revision} has no components"),
        ),
        ExplodeError::Depth => (
            "structure_limit_exceeded",
            None,
            "The structure is nested deeper than 16 levels".into(),
        ),
        ExplodeError::Edges => (
            "structure_limit_exceeded",
            None,
            "The structure has more than 1024 component relationships".into(),
        ),
        ExplodeError::Overflow => (
            "quantity_overflow",
            None,
            "Quantities exceed the supported range".into(),
        ),
        ExplodeError::Unit(sku) => (
            "unit_mismatch",
            Some(sku.clone()),
            format!("Component {sku} is used with incompatible units"),
        ),
    }
}

impl From<ExplodeError> for Api {
    fn from(error: ExplodeError) -> Self {
        let (code, _, detail) = describe(&error);
        Api::invalid(code, detail)
    }
}

fn usable(facts: Option<&Facts>, sku: &str) -> Reply<Facts> {
    let facts = facts.ok_or_else(|| {
        Api::invalid(
            "article_missing",
            format!("Article {sku} does not exist in this scope"),
        )
    })?;
    // A new machine and its parts are drafted together; the release asks for active Articles.
    if facts.lifecycle != Lifecycle::Draft
        && !matches!(
            facts.new_document_use,
            NewDocumentUse::Allowed | NewDocumentUse::Discouraged
        )
    {
        return Err(Api::invalid(
            "article_not_usable",
            format!(
                "Article {sku} is {:?} and cannot be used in new structures",
                facts.lifecycle
            ),
        ));
    }
    Ok(facts.clone())
}

fn unavailable_version(sku: &str) -> Api {
    Api::invalid(
        "version_not_usable",
        format!("Choose a released version of {sku} for this line"),
    )
}

/// The version a line asks for: the one chosen, else that of the subassembly it names.
fn chosen(versions: &Versions, candidate: &Candidate) -> Option<Requirement> {
    candidate
        .requirement
        .or_else(|| versions.pinned(candidate.revision.as_deref()?))
}

fn line(
    position: usize,
    candidate: &Candidate,
    facts: &Facts,
    versions: &Versions,
    requirement: Requirement,
) -> Reply<Line> {
    let quantity = candidate.amount()?;
    if let Some(refused) = versions.stock.refuses(&candidate.sku, &quantity) {
        return Err(Api::invalid("unsupported_unit", refused));
    }
    Ok(Line {
        accepts: versions.lowest(requirement),
        requirement: Some(requirement),
        position: u32::try_from(position).unwrap_or(u32::MAX),
        sku: candidate.sku.clone(),
        name: facts.name.clone(),
        quantity,
        revision: candidate.revision.clone(),
        article_id: Some(BsonUuid::from_bytes(*facts.id.as_bytes())),
    })
}

fn renumber(lines: &mut [Line]) {
    for (index, line) in lines.iter_mut().enumerate() {
        line.position = u32::try_from(index + 1).unwrap_or(u32::MAX);
    }
}

fn lines_bson(lines: &[Line]) -> Reply<Bson> {
    mongodb::bson::to_bson(lines).map_err(|_| {
        Api::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "Manufacturing storage is unavailable",
        )
    })
}

async fn load_draft(app: &App, scope: nabs_identity::Scope, key: &Key) -> Reply<BomDoc> {
    match store::get(&app.boms, scope, &key.0, &key.1).await? {
        None => Err(Api::not_found("No such BOM revision")),
        Some(document) if document.status == Status::Released => Err(Api::conflict(
            "revision_released",
            "A released revision is immutable; create a new revision instead",
        )),
        Some(document) => Ok(document),
    }
}

fn check_version(document: &BomDoc, expected: i64) -> Reply<()> {
    if document.version == expected {
        return Ok(());
    }
    Err(Api::conflict(
        "stale_revision",
        format!(
            "The draft changed; its current version is {}",
            document.version
        ),
    ))
}

/// After a conditional update matched nothing, say why.
async fn why_not_updated(app: &App, scope: nabs_identity::Scope, key: &Key) -> Api {
    match store::get(&app.boms, scope, &key.0, &key.1).await {
        Ok(None) => Api::not_found("No such BOM revision"),
        Ok(Some(document)) if document.status == Status::Released => Api::conflict(
            "revision_released",
            "A released revision is immutable; create a new revision instead",
        ),
        Ok(Some(document)) => Api::conflict(
            "stale_revision",
            format!(
                "The draft changed; its current version is {}",
                document.version
            ),
        ),
        Err(error) => error.into(),
    }
}

/// Resolves facts for `skus` and the released pins; checks pins and cycles of the result.
async fn admit(
    app: &App,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
    root: &BomDoc,
    candidates: &[Candidate],
) -> Reply<Vec<Line>> {
    let skus: Vec<String> = candidates
        .iter()
        .map(|candidate| candidate.sku.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found = article::facts_many(bearer, scope, &skus).await?;
    let versions = versions::batch(bearer, scope, found.values().flatten().map(|f| f.id)).await?;
    let mut lines = Vec::with_capacity(candidates.len());
    for (index, candidate) in candidates.iter().enumerate() {
        let facts = usable(
            found.get(&candidate.sku).and_then(Option::as_ref),
            &candidate.sku,
        )?;
        let versions = versions
            .get(&facts.id)
            .ok_or_else(|| unavailable_version(&candidate.sku))?;
        let requirement = versions
            .select(chosen(versions, candidate))
            .ok_or_else(|| unavailable_version(&candidate.sku))?;
        lines.push(line(index + 1, candidate, &facts, versions, requirement)?);
    }
    let mut candidate = root.clone();
    candidate.lines = lines;
    structure_check(app, scope, &candidate).await?;
    Ok(candidate.lines)
}

async fn structure_check(
    app: &App,
    scope: nabs_identity::Scope,
    document: &BomDoc,
) -> Reply<Recipes> {
    let recipes = working_recipes(app, scope, document.pinned().collect()).await?;
    if !document.lines.is_empty() {
        explode(&recipes, document, CHECK_QUANTITY, None)?;
    }
    Ok(recipes)
}

fn new_document(scope: nabs_identity::Scope, key: Key, name: String, facts: &Facts) -> BomDoc {
    let now = DateTime::now();
    BomDoc {
        id: None,
        tenant: scope.tenant.to_string(),
        organization: scope.organization.to_string(),
        sku: key.0,
        revision: key.1,
        name,
        article_id: Some(BsonUuid::from_bytes(*facts.id.as_bytes())),
        version_id: None,
        status: Status::Draft,
        source: Source::Authored,
        version: 1,
        line_count: 0,
        lines: Vec::new(),
        valid_from: None,
        valid_to: None,
        note: None,
        based_on_revision: None,
        created_by: Some(BsonUuid::from_bytes(*scope.actor.as_bytes())),
        created_at: Some(now),
        updated_at: Some(now),
        released_by: None,
        released_at: None,
        reference: None,
        origin: None,
    }
}

pub(super) async fn create(
    State(app): State<App>,
    request: Request,
) -> Reply<(StatusCode, Json<Detail>)> {
    let headers = request.headers().clone();
    let scope = require(&app, &headers, DRAFT)?;
    require(&app, &headers, ARTICLE_READ)?;
    let bearer = bearer(&headers)?;
    let command: Create = body(request).await?;
    if !valid_sku(&command.sku)
        || command
            .based_on
            .as_deref()
            .is_some_and(|revision| !valid_revision(revision))
        || command
            .note
            .as_deref()
            .is_some_and(|note| !valid_note(note))
    {
        return Err(Api::invalid(
            "invalid_identifier",
            "Invalid SKU, version or note",
        ));
    }
    window(command.valid_from.as_deref(), command.valid_to.as_deref())?;
    if command.based_on.is_some() && command.lines.is_some() {
        return Err(Api::invalid(
            "ambiguous_source",
            "Give either based_on or lines, not both",
        ));
    }
    let candidates = command.lines.unwrap_or_default();
    if candidates.len() > MAX_LINES {
        return Err(Api::invalid(
            "too_many_lines",
            "A revision has at most 100 lines",
        ));
    }
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        check_candidate(&command.sku, candidate)?;
        if !seen.insert(&candidate.sku) {
            return Err(Api::invalid(
                "duplicate_line",
                "A component appears at most once per revision",
            ));
        }
    }
    let key = (command.sku.clone(), DRAFT_KEY.to_owned());
    within(async {
        let facts = article::facts(&bearer, scope, &key.0).await?;
        let facts = usable(facts.as_ref(), &key.0)?;
        let mut document = new_document(scope, key.clone(), facts.name.clone(), &facts);
        document.valid_from = command.valid_from.clone();
        document.valid_to = command.valid_to.clone();
        document.note = command.note.clone();
        if let Some(basis) = &command.based_on {
            let source = existing(&app, scope, &(key.0.clone(), basis.clone())).await?;
            document.lines = source.lines;
            let versions = versions::batch(
                &bearer,
                scope,
                document
                    .lines
                    .iter()
                    .filter_map(|l| l.article_id.map(|id| uuid::Uuid::from_bytes(id.bytes()))),
            )
            .await?;
            for line in &mut document.lines {
                if let Some(id) = line.article_id {
                    let versions = versions.get(&uuid::Uuid::from_bytes(id.bytes()));
                    let requirement = versions
                        .and_then(|v| v.select(Some(v.existing(line.requirement)?)))
                        .ok_or_else(|| unavailable_version(&line.sku))?;
                    line.requirement = Some(requirement);
                    line.accepts = versions.and_then(|v| v.lowest(requirement));
                }
            }
            document.based_on_revision = Some(basis.clone());
        } else if !candidates.is_empty() {
            document.lines = admit(&app, scope, &bearer, &document, &candidates).await?;
        }
        document.line_count = u32::try_from(document.lines.len()).unwrap_or(u32::MAX);
        if document.based_on_revision.is_some() {
            structure_check(&app, scope, &document).await?;
        }
        insert(&app, scope, &key, &document).await?;
        Ok((StatusCode::CREATED, Json(Detail::plain(&document))))
    })
    .await
}

fn draft_exists() -> Api {
    Api::conflict(
        "draft_exists",
        "This article already has a draft bill of materials; change or release that one",
    )
}

/// Stores a new draft unless the article has one.
async fn insert(app: &App, scope: nabs_identity::Scope, key: &Key, document: &BomDoc) -> Reply<()> {
    if !store::create_claimed(&app.claims, scope, key, &app.boms, document).await? {
        return Err(draft_exists());
    }
    Ok(())
}

/// One line of an imported draft: a component, or a subassembly at its revision.
pub(super) struct Wanted {
    pub(super) sku: String,
    pub(super) quantity: Quantity,
    pub(super) revision: Option<String>,
}

/// Creates an imported draft through the same checks as `POST /boms` with lines. An earlier
/// import nobody has worked on since is `replaced`.
pub(super) async fn create_imported(
    app: &App,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
    key: &Key,
    wanted: Vec<Wanted>,
    origin: super::model::Origin,
    replaced: Option<&BomDoc>,
) -> Reply<BomDoc> {
    let candidates: Vec<Candidate> = wanted
        .into_iter()
        .map(|line| Candidate {
            requirement: None,
            sku: line.sku,
            pieces: None,
            quantity: Some(line.quantity),
            revision: line.revision,
            unit: None,
        })
        .collect();
    if candidates.len() > MAX_LINES {
        return Err(Api::invalid(
            "too_many_lines",
            "A revision has at most 100 lines",
        ));
    }
    for candidate in &candidates {
        check_candidate(&key.0, candidate)?;
    }
    let facts = article::facts(bearer, scope, &key.0).await?;
    let facts = usable(facts.as_ref(), &key.0)?;
    let mut document = new_document(scope, key.clone(), facts.name.clone(), &facts);
    // Equal until somebody edits the draft.
    document.updated_at = Some(origin.imported_at);
    document.origin = Some(origin);
    document.lines = admit(app, scope, bearer, &document, &candidates).await?;
    document.line_count = u32::try_from(document.lines.len()).unwrap_or(u32::MAX);
    let Some(replaced) = replaced else {
        insert(app, scope, key, &document).await?;
        return Ok(document);
    };
    let unusable = |_| Api::from(StatusCode::SERVICE_UNAVAILABLE);
    let set = doc! {
        "lines": lines_bson(&document.lines)?,
        "line_count": i64::from(document.line_count),
        "origin": mongodb::bson::to_bson(&document.origin).map_err(unusable)?,
        "updated_at": document.updated_at,
    };
    if !store::update_draft(&app.boms, scope, key, replaced.version, set).await? {
        return Err(why_not_updated(app, scope, key).await);
    }
    document.version = replaced.version + 1;
    Ok(document)
}

async fn existing(app: &App, scope: nabs_identity::Scope, key: &Key) -> Reply<BomDoc> {
    store::get(&app.boms, scope, &key.0, &key.1)
        .await?
        .ok_or_else(|| Api::not_found("The based_on revision does not exist"))
}

pub(super) async fn set_line(
    State(app): State<App>,
    Path((sku, revision, component)): Path<(String, String, String)>,
    request: Request,
) -> Reply<Json<Detail>> {
    let headers = request.headers().clone();
    let scope = require(&app, &headers, DRAFT)?;
    require(&app, &headers, ARTICLE_READ)?;
    let bearer = bearer(&headers)?;
    let key = path_key(&sku, &revision)?;
    let change: LineChange = body(request).await?;
    let candidate = Candidate {
        requirement: change.requirement,
        sku: component,
        pieces: change.pieces,
        quantity: change.quantity,
        revision: change.revision,
        unit: change.unit,
    };
    check_candidate(&key.0, &candidate)?;
    within(async {
        let mut draft = load_draft(&app, scope, &key).await?;
        check_version(&draft, change.expected_version)?;
        let prior = draft.lines.iter().find(|line| line.sku == candidate.sku);
        if prior.is_none() && draft.lines.len() >= MAX_LINES {
            return Err(Api::invalid(
                "too_many_lines",
                "A revision has at most 100 lines",
            ));
        }
        // Only the changed line is looked up again; the others keep their snapshots.
        let facts = article::facts(&bearer, scope, &candidate.sku).await?;
        let facts = usable(facts.as_ref(), &candidate.sku)?;
        let versions = versions::read(&bearer, scope, facts.id).await?;
        let choice = match (chosen(&versions, &candidate), prior) {
            (None, Some(old)) => Some(
                versions
                    .existing(old.requirement)
                    .ok_or_else(|| unavailable_version(&candidate.sku))?,
            ),
            (choice, _) => choice,
        };
        let requirement = versions
            .select(choice)
            .ok_or_else(|| unavailable_version(&candidate.sku))?;
        let changed = line(0, &candidate, &facts, &versions, requirement)?;
        match draft
            .lines
            .iter_mut()
            .find(|line| line.sku == candidate.sku)
        {
            Some(slot) => {
                *slot = Line {
                    position: slot.position,
                    ..changed
                }
            }
            None => draft.lines.push(changed),
        }
        renumber(&mut draft.lines);
        structure_check(&app, scope, &draft).await?;
        save_lines(&app, scope, &key, &mut draft).await
    })
    .await
}

async fn save_lines(
    app: &App,
    scope: nabs_identity::Scope,
    key: &Key,
    draft: &mut BomDoc,
) -> Reply<Json<Detail>> {
    let count = i64::try_from(draft.lines.len()).unwrap_or(i64::MAX);
    let now = DateTime::now();
    let set = doc! { "lines": lines_bson(&draft.lines)?, "line_count": count, "updated_at": now };
    if !store::update_draft(&app.boms, scope, key, draft.version, set).await? {
        return Err(why_not_updated(app, scope, key).await);
    }
    draft.version += 1;
    draft.line_count = u32::try_from(draft.lines.len()).unwrap_or(u32::MAX);
    draft.updated_at = Some(now);
    Ok(Json(Detail::plain(draft)))
}

pub(super) async fn remove_line(
    State(app): State<App>,
    Path((sku, revision, component)): Path<(String, String, String)>,
    uri: Uri,
    request: Request,
) -> Reply<Json<Detail>> {
    let scope = require(&app, request.headers(), DRAFT)?;
    let key = path_key(&sku, &revision)?;
    let expected: ExpectedQuery = query(&uri)?;
    within(async {
        let mut draft = load_draft(&app, scope, &key).await?;
        check_version(&draft, expected.expected_version)?;
        let before = draft.lines.len();
        draft.lines.retain(|line| line.sku != component);
        if draft.lines.len() == before {
            return Err(Api::not_found("The draft has no such component line"));
        }
        renumber(&mut draft.lines);
        save_lines(&app, scope, &key, &mut draft).await
    })
    .await
}

pub(super) async fn properties(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    request: Request,
) -> Reply<Json<Detail>> {
    let scope = require(&app, request.headers(), DRAFT)?;
    let key = path_key(&sku, &revision)?;
    let change: Properties = body(request).await?;
    within(async {
        let mut draft = load_draft(&app, scope, &key).await?;
        check_version(&draft, change.expected_version)?;
        if let Some(value) = change.valid_from {
            draft.valid_from = value;
        }
        if let Some(value) = change.valid_to {
            draft.valid_to = value;
        }
        if let Some(value) = change.note {
            draft.note = value;
        }
        if draft.note.as_deref().is_some_and(|note| !valid_note(note)) {
            return Err(Api::invalid(
                "invalid_note",
                "A note has 1 to 500 characters without control characters",
            ));
        }
        window(draft.valid_from.as_deref(), draft.valid_to.as_deref())?;
        let now = DateTime::now();
        let text = |value: &Option<String>| value.clone().map_or(Bson::Null, Bson::String);
        let set = doc! {
            "valid_from": text(&draft.valid_from), "valid_to": text(&draft.valid_to),
            "note": text(&draft.note), "updated_at": now,
        };
        if !store::update_draft(&app.boms, scope, &key, draft.version, set).await? {
            return Err(why_not_updated(&app, scope, &key).await);
        }
        draft.version += 1;
        draft.updated_at = Some(now);
        Ok(Json(Detail::plain(&draft)))
    })
    .await
}

pub(super) async fn discard(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    uri: Uri,
    request: Request,
) -> Reply<StatusCode> {
    let scope = require(&app, request.headers(), DRAFT)?;
    let key = path_key(&sku, &revision)?;
    let expected: ExpectedQuery = query(&uri)?;
    if !store::discard_claimed(
        &app.boms,
        &app.claims,
        scope,
        &key,
        expected.expected_version,
    )
    .await?
    {
        return Err(why_not_updated(&app, scope, &key).await);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub(super) struct Report {
    valid: bool,
    version: i64,
    issues: Vec<Issue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gross_requirement_for_1000: Option<Gross>,
}

#[derive(Serialize)]
struct Gross {
    materials: Vec<Total>,
    assemblies: Vec<Total>,
}

struct Assessment {
    issues: Vec<Issue>,
    refreshed: BomDoc,
    gross: Option<Gross>,
}

impl Assessment {
    fn failed(&self) -> bool {
        self.issues.iter().any(|issue| issue.severity == "error")
    }
}

/// Checks a draft against the Article owner and the released structures it depends on.
async fn assess(
    app: &App,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
    draft: &BomDoc,
) -> Reply<Assessment> {
    let mut issues = Vec::new();
    let mut refreshed = draft.clone();
    if draft.lines.is_empty() {
        issues.push(Issue::error(
            "no_lines",
            None,
            "A released revision needs at least one component line",
        ));
    }
    let skus: Vec<String> = std::iter::once(draft.sku.clone())
        .chain(draft.lines.iter().map(|line| line.sku.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found = article::facts_many(bearer, scope, &skus).await?;
    for sku in &skus {
        match found.get(sku).and_then(Option::as_ref) {
            None => issues.push(Issue::error(
                "article_missing",
                Some(sku),
                format!("Article {sku} does not exist in this scope"),
            )),
            Some(facts) => article_issues(&mut issues, sku, facts),
        }
    }
    let versions = versions::batch(
        bearer,
        scope,
        draft
            .lines
            .iter()
            .filter_map(|l| found.get(&l.sku)?.as_ref().map(|f| f.id)),
    )
    .await?;
    for line in &mut refreshed.lines {
        if let Some(Some(facts)) = found.get(&line.sku) {
            let versions = versions.get(&facts.id);
            let requirement = versions.and_then(|v| v.select(Some(v.existing(line.requirement)?)));
            if requirement.is_none()
                || line
                    .article_id
                    .is_some_and(|id| id.bytes() != *facts.id.as_bytes())
            {
                issues.push(Issue::error(
                    "version_not_usable",
                    Some(&line.sku),
                    format!("Choose a released version of {} for this line", line.sku),
                ));
                continue;
            }
            // The article may have got another unit since the line was written.
            if let Some(refused) = versions.and_then(|v| v.stock.refuses(&line.sku, &line.quantity))
            {
                issues.push(Issue::error("unsupported_unit", Some(&line.sku), refused));
            }
            line.requirement = requirement;
            line.accepts = requirement.and_then(|r| versions?.lowest(r));
            line.name.clone_from(&facts.name);
            line.article_id = Some(BsonUuid::from_bytes(*facts.id.as_bytes()));
        }
    }
    if let Some(Some(facts)) = found.get(&draft.sku) {
        refreshed.name.clone_from(&facts.name);
        refreshed.article_id = Some(BsonUuid::from_bytes(*facts.id.as_bytes()));
    }
    let recipes = recipes(app, scope, draft.pinned().collect()).await?;
    let mut gross = None;
    if !draft.lines.is_empty() {
        match explode(&recipes, &refreshed, CHECK_QUANTITY, None) {
            Ok(result) => {
                gross = Some(Gross {
                    materials: result.materials,
                    assemblies: result.assemblies,
                });
            }
            Err(error @ ExplodeError::Missing(_)) => {
                // Name every subassembly below that is still a draft, so all outstanding
                // releases show at once; a revision that does not exist at all is said so.
                let working = working_recipes(app, scope, draft.pinned().collect()).await?;
                let mut waiting: Vec<&Key> = working
                    .keys()
                    .filter(|key| !recipes.contains_key(*key))
                    .collect();
                waiting.sort();
                for (sku, revision) in &waiting {
                    issues.push(Issue::error(
                        "missing_assembly",
                        Some(sku.as_str()),
                        format!("Subassembly {sku}/{revision} is still a draft; release it first"),
                    ));
                }
                if let ExplodeError::Missing(key) = &error
                    && !working.contains_key(key)
                {
                    let (code, sku, detail) = describe(&error);
                    issues.push(Issue::error(code, sku.as_deref(), detail));
                }
            }
            Err(error) => {
                let (code, sku, detail) = describe(&error);
                issues.push(Issue::error(code, sku.as_deref(), detail));
            }
        }
    }
    let unpinned: Vec<String> = draft
        .lines
        .iter()
        .filter(|line| line.revision.is_none())
        .map(|line| line.sku.clone())
        .collect();
    if !unpinned.is_empty() {
        let with_bom = store::skus_with_boms(&app.boms, scope, &unpinned).await?;
        for sku in unpinned.iter().filter(|sku| with_bom.contains(*sku)) {
            issues.push(Issue::warning(
                "component_has_bom_without_pin",
                Some(sku),
                format!("{sku} has a BOM but this line is not pinned to a revision, so it is treated as a purchased component"),
            ));
        }
    }
    Ok(Assessment {
        issues,
        refreshed,
        gross,
    })
}

fn article_issues(issues: &mut Vec<Issue>, sku: &str, facts: &Facts) {
    match facts.new_document_use {
        NewDocumentUse::Allowed => {}
        NewDocumentUse::Discouraged => issues.push(Issue::warning(
            "article_discouraged",
            Some(sku),
            format!("Article {sku} is being phased out; avoid new use"),
        )),
        _ => issues.push(Issue::error(
            "article_not_usable",
            Some(sku),
            format!(
                "Article {sku} is {} and cannot be used in a released structure",
                ArticleLifecycle(facts.lifecycle)
            ),
        )),
    }
    if facts.new_document_use != NewDocumentUse::Allowed && facts.replacement_count > 0 {
        issues.push(Issue::warning(
            "replacement_available",
            Some(sku),
            format!(
                "{} approved replacement(s) exist for {sku}",
                facts.replacement_count
            ),
        ));
    }
}

struct ArticleLifecycle(Lifecycle);

impl std::fmt::Display for ArticleLifecycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.0 {
            Lifecycle::Draft => "a draft Article",
            Lifecycle::Active => "active",
            Lifecycle::PhaseOut => "phasing out",
            Lifecycle::Obsolete => "obsolete",
            Lifecycle::Blocked => "blocked",
            _ => "in an unsupported lifecycle",
        })
    }
}

pub(super) async fn validate(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    request: Request,
) -> Reply<Json<Report>> {
    let headers = request.headers();
    let scope = require(&app, headers, DRAFT)?;
    require(&app, headers, ARTICLE_READ)?;
    let bearer = bearer(headers)?;
    let key = path_key(&sku, &revision)?;
    within(async {
        let draft = load_draft(&app, scope, &key).await?;
        let assessment = assess(&app, scope, &bearer, &draft).await?;
        Ok(Json(Report {
            valid: !assessment.failed(),
            version: draft.version,
            issues: assessment.issues,
            gross_requirement_for_1000: assessment.gross,
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReleaseBody {
    expected_version: i64,
    /// Can the new version replace the previous one everywhere? Yes gives the next minor
    /// (v1.1), no the next major (v2.0). Only the first bill of materials needs no answer.
    replaces_previous: Option<bool>,
}

/// The article version the draft becomes the bill of materials of. The first one belongs to the
/// article's current version; every later one is a new version of the article.
async fn release_version(
    app: &App,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
    draft: &mut BomDoc,
    replaces_previous: Option<bool>,
) -> Reply<ArticleVersion> {
    let article = draft
        .article_id
        .map(|id| uuid::Uuid::from_bytes(id.bytes()))
        .ok_or_else(|| Api::from(StatusCode::SERVICE_UNAVAILABLE))?;
    let versions = versions::read(bearer, scope, article).await?;
    // An earlier attempt released the version already: only the bill of materials is left.
    if let Some(version) = draft
        .version_id
        .and_then(|id| versions.labelled(uuid::Uuid::from_bytes(id.bytes())))
    {
        return Ok(version);
    }
    let first = store::skus_with_boms(&app.boms, scope, std::slice::from_ref(&draft.sku))
        .await?
        .is_empty();
    if first {
        return versions
            .current()
            .ok_or_else(|| unavailable_version(&draft.sku));
    }
    let replaces_previous = replaces_previous.ok_or_else(|| {
        Api::invalid(
            "replaces_previous_missing",
            "Say whether the new version can replace the previous one everywhere",
        )
    })?;
    let refused = |status| match status {
        StatusCode::CONFLICT => Api::conflict(
            "stale_revision",
            "The article version changed meanwhile; try again",
        ),
        StatusCode::FORBIDDEN => Api::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "A new version of the article needs master-data.article-lifecycle.write and master-data.article-version.confirm",
        ),
        status => Api::from(status),
    };
    let reason = draft.note.as_deref().unwrap_or("Bill of materials changed");
    let pending = article::draft_version(bearer, scope, article, reason)
        .await
        .map_err(refused)?;
    // Noted before the release, so that a repeated call never releases a second version.
    let id = BsonUuid::from_bytes(*pending.0.as_bytes());
    if draft.version_id != Some(id) {
        let key = draft.key();
        if !store::update_draft(
            &app.boms,
            scope,
            &key,
            draft.version,
            doc! {"version_id": id},
        )
        .await?
        {
            return Err(why_not_updated(app, scope, &key).await);
        }
        draft.version += 1;
    }
    let label = article::release_version(bearer, scope, article, pending, replaces_previous)
        .await
        .map_err(refused)?;
    Ok(ArticleVersion {
        version_id: pending.0,
        label,
    })
}

pub(super) async fn release(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    request: Request,
) -> Reply<Json<Detail>> {
    let headers = request.headers().clone();
    let scope = require(&app, &headers, RELEASE)?;
    require(&app, &headers, ARTICLE_READ)?;
    let bearer = bearer(&headers)?;
    let key = path_key(&sku, &revision)?;
    let command: ReleaseBody = body(request).await?;
    within(async {
        let mut draft = load_draft(&app, scope, &key).await?;
        // A failed attempt may have noted the version it was about to release.
        if draft.version_id.is_none() || draft.version != command.expected_version + 1 {
            check_version(&draft, command.expected_version)?;
        }
        let assessment = assess(&app, scope, &bearer, &draft).await?;
        if assessment.failed() {
            return Err(
                Api::invalid("release_blocked", "The draft has blocking issues")
                    .with_issues(assessment.issues),
            );
        }
        let version =
            release_version(&app, scope, &bearer, &mut draft, command.replaces_previous).await?;
        let mut released = assessment.refreshed;
        let now = DateTime::now();
        let actor = BsonUuid::from_bytes(*scope.actor.as_bytes());
        let version_id = BsonUuid::from_bytes(*version.version_id.as_bytes());
        let set: Document = doc! {
            "status": Status::Released.name(), "name": &released.name,
            "revision": &version.label, "version_id": version_id,
            "article_id": released.article_id, "lines": lines_bson(&released.lines)?,
            "released_by": actor, "released_at": now, "updated_at": now,
        };
        let release = store::Release {
            sku: &key.0,
            expected: draft.version,
            version: &version,
            set,
        };
        if !store::release_claimed(&app.boms, &app.claims, scope, release).await? {
            return Err(why_not_updated(&app, scope, &key).await);
        }
        released.status = Status::Released;
        released.revision = version.label;
        released.version_id = Some(version_id);
        released.version = draft.version + 1;
        released.released_at = Some(now);
        released.updated_at = Some(now);
        let mut detail = Detail::plain(&released);
        detail.set_warnings(assessment.issues);
        Ok(Json(detail))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(line: serde_json::Value) -> Result<String, StatusCode> {
        let mut line = line;
        line["sku"] = "PRT-1".into();
        let candidate: Candidate = serde_json::from_value(line).unwrap();
        candidate
            .amount()
            .map(|amount| amount.to_string())
            .map_err(|error| error.status())
    }

    #[test]
    fn a_line_names_pieces_or_a_quantity_with_its_unit() {
        let cable = serde_json::json!({"value": "2.35", "unit": "M"});
        let good = [
            (serde_json::json!({"pieces": 4}), "4 EA"),
            (serde_json::json!({"pieces": 4, "unit": "EA"}), "4 EA"),
            (serde_json::json!({"quantity": cable}), "2.35 M"),
            (
                serde_json::json!({"quantity": {"value": "2", "unit": "EA"}, "revision": "v1.0"}),
                "2 EA",
            ),
        ];
        for (line, said) in good {
            assert_eq!(amount(line).unwrap(), said);
        }
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"pieces": 0}),
            serde_json::json!({"pieces": 2, "unit": "KG"}),
            serde_json::json!({"pieces": 2, "quantity": cable}),
            serde_json::json!({"quantity": cable, "revision": "v1.0"}),
            serde_json::json!({"quantity": {"value": "1.5", "unit": "EA"}}),
            serde_json::json!({"quantity": {"value": "0.0001", "unit": "M"}}),
        ] {
            assert_eq!(
                amount(bad.clone()),
                Err(StatusCode::UNPROCESSABLE_ENTITY),
                "{bad}"
            );
        }
    }
}
