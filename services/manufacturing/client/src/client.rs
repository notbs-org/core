use crate::{
    AsyncScopedTransport, BomDetail, BomStatus, CreateDraft, DetailInclude, DirectoryCursor,
    DirectoryPage, DirectoryQuery, DraftProperties, Error, Explosion, ExplosionQuery,
    ExplosionView, InputError, LineChange, Response, Scope, ScopedTransport, UsageRelation,
    ValidationReport, VersionToken, WhereUsedItem, WhereUsedMode, WhereUsedPage, WhereUsedQuery,
};
use nabs_owner_http::{Method as HttpMethod, Request as HttpRequest, ResponseWithMetadata};
use nabs_values::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use std::{future::Future, num::NonZeroU64};

pub use nabs_owner_http::ScopedMethod as Method;

const BOMS: &str = "/v1/manufacturing/boms";
const EXPLOSIONS: &str = "/v1/manufacturing/explosions";
const WHERE_USED: &str = "/v1/manufacturing/where-used";
const MAX_IDENTIFIER_BYTES: usize = 32;
const MAX_DEPTH: usize = 16;
const MAX_DIRECTORY_KEY_BYTES: usize = 4096;
// At most 16 labels of SKU/revision separated by `>`.
const MAX_WHERE_USED_CURSOR_BYTES: usize = MAX_DEPTH * (2 * MAX_IDENTIFIER_BYTES + 2) - 1;

/// Apply this ceiling while collecting an HTTP response as well as at decode.
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

pub type Request = nabs_owner_http::Request<Method>;

/// The caller configures the trusted Manufacturing endpoint and supplies
/// identity and both scope headers. The adapter sends one bounded exchange,
/// without redirects, caching or automatic write retries.
pub struct Client<T> {
    transport: ScopedTransport<T, Request>,
}

impl Client<()> {
    pub fn with_transport<T, E>(
        transport: &mut ScopedTransport<T, Request>,
    ) -> Client<impl FnMut(Scope, Request) -> Result<Response, E>>
    where
        T: FnMut(Scope, Request) -> Result<Response, E>,
    {
        Client::new(transport.scope(), move |_, request| transport.send(request))
    }
}

impl<T, E> Client<T>
where
    T: FnMut(Scope, Request) -> Result<Response, E>,
{
    pub fn new(scope: Scope, send: T) -> Self {
        Self {
            transport: ScopedTransport::with_requests(scope, send),
        }
    }

    pub fn directory(
        &mut self,
        query: &DirectoryQuery,
        after: Option<&DirectoryCursor>,
    ) -> Result<DirectoryPage, Error<E>> {
        self.read(directory_query(query, after)?)
    }

    pub fn detail(
        &mut self,
        sku: &str,
        revision: &str,
        include: Option<DetailInclude>,
    ) -> Result<BomDetail, Error<E>> {
        self.read(detail_query(sku, revision, include)?)
    }

    pub fn create_draft(&mut self, command: &CreateDraft) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::create(command)?)
    }

    pub fn update_properties(
        &mut self,
        sku: &str,
        revision: &str,
        command: &DraftProperties,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::properties(sku, revision, command)?)
    }

    pub fn set_line(
        &mut self,
        sku: &str,
        revision: &str,
        component: &str,
        command: &LineChange,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::set_line(sku, revision, component, command)?)
    }

    pub fn remove_line(
        &mut self,
        sku: &str,
        revision: &str,
        component: &str,
        version: VersionToken,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::remove_line(sku, revision, component, version)?)
    }

    pub fn discard_draft(
        &mut self,
        sku: &str,
        revision: &str,
        version: VersionToken,
    ) -> Result<(), Error<E>> {
        self.send(discard_request(sku, revision, version)?, 204)?;
        Ok(())
    }

    /// Inspect the draft without mutating it. Use the report's version if
    /// releasing the inspected draft; the owner checks it again at release.
    pub fn validate_draft(
        &mut self,
        sku: &str,
        revision: &str,
    ) -> Result<ValidationReport, Error<E>> {
        decode_read(self.send(validate_request(sku, revision)?, 200)?, |_| true)
    }

    /// Release once at the expected version. After an uncertain reply,
    /// read the revision to reconcile the outcome before issuing a write.
    pub fn release(
        &mut self,
        sku: &str,
        revision: &str,
        version: VersionToken,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::release(sku, revision, version)?)
    }

    pub fn explode(&mut self, query: &ExplosionQuery) -> Result<Explosion, Error<E>> {
        self.read(explosion_query(query)?)
    }

    pub fn where_used(
        &mut self,
        sku: &str,
        query: &WhereUsedQuery,
    ) -> Result<WhereUsedPage, Error<E>> {
        self.read(where_used_query(sku, query)?)
    }

    fn read<R: DeserializeOwned>(
        &mut self,
        read: Read<impl FnOnce(&R) -> bool>,
    ) -> Result<R, Error<E>> {
        check_scope(self.transport.scope())?;
        let response = check_response(
            self.transport.send(read.request.with_method(Method::Get)),
            200,
        )?;
        decode_read(response, read.matches)
    }

    fn write(&mut self, write: DraftDetail<'_>) -> Result<BomDetail, Error<E>> {
        let response = self.send(write.request, write.status)?;
        decode_read(response, |detail| write.matches.matches(detail))
    }

    fn send(&mut self, request: Request, status: u16) -> Result<Response, Error<E>> {
        check_scope(self.transport.scope())?;
        check_response(self.transport.send(request), status)
    }
}

struct DraftDetail<'a> {
    request: Request,
    status: u16,
    matches: DetailMatch<'a>,
}

struct DetailMatch<'a> {
    sku: &'a str,
    revision: &'a str,
    state: BomStatus,
    version: Option<u64>,
}

impl DetailMatch<'_> {
    fn matches(&self, detail: &BomDetail) -> bool {
        detail.summary.sku == self.sku
            && detail.summary.revision == self.revision
            && detail.summary.status == self.state
            && Some(detail.summary.version) == self.version
    }
}

impl<'a> DraftDetail<'a> {
    fn create<E>(command: &'a CreateDraft) -> Result<Self, Error<E>> {
        check_sku(&command.sku)
            .and_then(|()| check_revision(&command.revision))
            .map_err(Error::InvalidInput)?;
        Ok(Self {
            request: authoring_request(Method::Post, BOMS.into(), Some(command))?,
            status: 201,
            matches: DetailMatch {
                sku: &command.sku,
                revision: &command.revision,
                state: BomStatus::Draft,
                version: Some(1),
            },
        })
    }

    fn properties<E>(
        sku: &'a str,
        revision: &'a str,
        command: &DraftProperties,
    ) -> Result<Self, Error<E>> {
        let request = authoring_request(Method::Patch, bom_path(sku, revision)?, Some(command))?;
        Ok(Self::change(
            request,
            sku,
            revision,
            command.expected_version,
            BomStatus::Draft,
        ))
    }

    fn set_line<E>(
        sku: &'a str,
        revision: &'a str,
        component: &str,
        command: &LineChange,
    ) -> Result<Self, Error<E>> {
        let path = line_path(sku, revision, component)?;
        let request = authoring_request(Method::Put, path, Some(command))?;
        Ok(Self::change(
            request,
            sku,
            revision,
            command.expected_version,
            BomStatus::Draft,
        ))
    }

    fn remove_line<E>(
        sku: &'a str,
        revision: &'a str,
        component: &str,
        version: VersionToken,
    ) -> Result<Self, Error<E>> {
        let path = line_path(sku, revision, component)?;
        let request = authoring_request(Method::Delete, path, Some(&version))?;
        Ok(Self::change(
            request,
            sku,
            revision,
            version.expected_version,
            BomStatus::Draft,
        ))
    }

    fn release<E>(
        sku: &'a str,
        revision: &'a str,
        version: VersionToken,
    ) -> Result<Self, Error<E>> {
        let path = bom_path(sku, revision)?;
        let request = authoring_request(Method::Post, format!("{path}/release"), Some(&version))?;
        Ok(Self::change(
            request,
            sku,
            revision,
            version.expected_version,
            BomStatus::Released,
        ))
    }

    fn change(
        request: Request,
        sku: &'a str,
        revision: &'a str,
        expected_version: NonZeroU64,
        state: BomStatus,
    ) -> Self {
        Self {
            request,
            status: 200,
            matches: DetailMatch {
                sku,
                revision,
                state,
                version: expected_version.get().checked_add(1),
            },
        }
    }
}

fn authoring_request<E>(
    method: Method,
    path: String,
    payload: Option<&impl Serialize>,
) -> Result<Request, Error<E>> {
    let payload_method = match method {
        Method::Get | Method::Delete => HttpMethod::Get,
        Method::Post | Method::Put | Method::Patch => HttpMethod::Post,
    };
    HttpRequest::encode(payload_method, path, payload)
        .map(|request| request.with_method(method))
        .map_err(|_| Error::Encode)
}

fn discard_request<E>(
    sku: &str,
    revision: &str,
    version: VersionToken,
) -> Result<Request, Error<E>> {
    authoring_request(Method::Delete, bom_path(sku, revision)?, Some(&version))
}

fn validate_request<E>(sku: &str, revision: &str) -> Result<Request, Error<E>> {
    let path = bom_path(sku, revision)?;
    authoring_request(Method::Post, format!("{path}/validate"), None::<&()>)
}

fn line_path<E>(sku: &str, revision: &str, component: &str) -> Result<String, Error<E>> {
    let path = bom_path(sku, revision)?;
    check_sku(component).map_err(Error::InvalidInput)?;
    Ok(format!("{path}/lines/{component}"))
}

/// Scoped BOM and run operations over the awaitable owner HTTP adapter.
/// The adapter owns identity, routing, deadlines, cancellation and body limits.
pub struct AsyncClient<T, M = HttpMethod> {
    pub(crate) transport: AsyncScopedTransport<T, HttpRequest<M>>,
}

impl<T, M, F, E> AsyncClient<T, M>
where
    T: Fn(Scope, HttpRequest<M>, usize) -> F,
    M: From<HttpMethod>,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    pub fn with_transport(transport: AsyncScopedTransport<T, HttpRequest<M>>) -> Self {
        Self { transport }
    }

    pub async fn directory(
        &self,
        query: &DirectoryQuery,
        after: Option<&DirectoryCursor>,
    ) -> Result<DirectoryPage, Error<E>> {
        check_page_limit(query.limit)?;
        if after.is_some_and(|cursor| !valid_directory_cursor(cursor)) {
            return Err(Error::InvalidInput(InputError::Cursor));
        }
        self.read(directory_query(query, after)?).await
    }

    pub async fn detail(
        &self,
        sku: &str,
        revision: &str,
        include: Option<DetailInclude>,
    ) -> Result<BomDetail, Error<E>> {
        self.read(detail_query(sku, revision, include)?).await
    }

    pub async fn explode(&self, query: &ExplosionQuery) -> Result<Explosion, Error<E>> {
        self.read(explosion_query(query)?).await
    }

    pub async fn where_used(
        &self,
        sku: &str,
        query: &WhereUsedQuery,
    ) -> Result<WhereUsedPage, Error<E>> {
        check_page_limit(query.limit)?;
        if query
            .after
            .as_deref()
            .is_some_and(|cursor| !valid_where_used_cursor(cursor))
        {
            return Err(Error::InvalidInput(InputError::Cursor));
        }
        self.read(where_used_query(sku, query)?).await
    }

    async fn read<R: DeserializeOwned>(
        &self,
        read: Read<impl FnOnce(&R) -> bool>,
    ) -> Result<R, Error<E>> {
        let method = read.request.method.into();
        let response = self
            .send(read.request.with_method(method), 200, true)
            .await?;
        decode_read(response, read.matches)
    }

    async fn send(
        &self,
        request: HttpRequest<M>,
        status: u16,
        json: bool,
    ) -> Result<Response, Error<E>> {
        check_scope(self.transport.scope())?;
        let response = self
            .transport
            .send(request, MAX_RESPONSE_BYTES)
            .await
            .map_err(Error::Transport)?;
        let body = check_response(Ok(response.response), status)?;
        if json {
            response
                .metadata
                .require_json()
                .map_err(|_| Error::InvalidResponse)?;
        }
        Ok(body)
    }
}

/// BOM authoring uses an adapter accepting [`Request`], including PATCH,
/// DELETE and bodyless POST. Use `AsyncScopedTransport::with_requests` and
/// the shared Hyper peer's `send_scoped` when using that adapter.
///
/// Every call sends at most one request. After a timeout, server failure or
/// unusable write response, read the exact pin with [`Self::detail`] before
/// deciding whether to write again. Cancellation can also leave a write
/// uncertain; a readback may race an outstanding owner commit.
impl<T, F, E> AsyncClient<T, Method>
where
    T: Fn(Scope, Request, usize) -> F,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    /// Create an empty, populated or copied draft with the caller's exact pin.
    pub async fn create_draft(&self, command: &CreateDraft) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::create(command)?).await
    }

    pub async fn update_properties(
        &self,
        sku: &str,
        revision: &str,
        command: &DraftProperties,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::properties(sku, revision, command)?)
            .await
    }

    pub async fn set_line(
        &self,
        sku: &str,
        revision: &str,
        component: &str,
        command: &LineChange,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::set_line(sku, revision, component, command)?)
            .await
    }

    pub async fn remove_line(
        &self,
        sku: &str,
        revision: &str,
        component: &str,
        version: VersionToken,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::remove_line(sku, revision, component, version)?)
            .await
    }

    pub async fn discard_draft(
        &self,
        sku: &str,
        revision: &str,
        version: VersionToken,
    ) -> Result<(), Error<E>> {
        let response = self
            .send(discard_request(sku, revision, version)?, 204, false)
            .await?;
        if !response.body.is_empty() {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    /// Inspect without changing the draft. Pass the inspected version to
    /// `release` if releasing; the owner checks it again.
    pub async fn validate_draft(
        &self,
        sku: &str,
        revision: &str,
    ) -> Result<ValidationReport, Error<E>> {
        let response = self
            .send(validate_request(sku, revision)?, 200, true)
            .await?;
        decode_read(response, |_| true)
    }

    pub async fn release(
        &self,
        sku: &str,
        revision: &str,
        version: VersionToken,
    ) -> Result<BomDetail, Error<E>> {
        self.write(DraftDetail::release(sku, revision, version)?)
            .await
    }

    async fn write(&self, write: DraftDetail<'_>) -> Result<BomDetail, Error<E>> {
        let response = self.send(write.request, write.status, true).await?;
        decode_read(response, |detail| write.matches.matches(detail))
    }
}

struct Read<V> {
    request: HttpRequest,
    matches: V,
}

impl<V> Read<V> {
    fn new<E>(path: String, query: Option<&impl Serialize>, matches: V) -> Result<Self, Error<E>> {
        Ok(Self {
            request: HttpRequest::encode(HttpMethod::Get, path, query)
                .map_err(|_| Error::Encode)?,
            matches,
        })
    }
}

fn directory_query<'a, E>(
    query: &'a DirectoryQuery,
    after: Option<&'a DirectoryCursor>,
) -> Result<Read<impl FnOnce(&DirectoryPage) -> bool + 'a>, Error<E>> {
    #[derive(Serialize)]
    struct Parameters<'a> {
        #[serde(flatten)]
        query: &'a DirectoryQuery,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_key: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_sku: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_revision: Option<&'a str>,
    }
    let params = Parameters {
        query,
        after_key: after.map(|cursor| cursor.key.as_str()),
        after_sku: after.map(|cursor| cursor.sku.as_str()),
        after_revision: after.map(|cursor| cursor.revision.as_str()),
    };
    Read::new(BOMS.into(), Some(&params), move |page: &DirectoryPage| {
        page.items.len() <= query.limit.unwrap_or(25) as usize
            && page.next_after.as_ref().is_none_or(|next| {
                after != Some(next)
                    && valid_directory_cursor(next)
                    && page.items.last().is_some_and(|last| {
                        next.sku == last.summary.sku && next.revision == last.summary.revision
                    })
            })
    })
}

fn detail_query<'a, E>(
    sku: &'a str,
    revision: &'a str,
    include: Option<DetailInclude>,
) -> Result<Read<impl FnOnce(&BomDetail) -> bool + 'a>, Error<E>> {
    #[derive(Serialize)]
    struct Parameters {
        include: DetailInclude,
    }
    Read::new(
        bom_path(sku, revision)?,
        include.map(|include| Parameters { include }).as_ref(),
        move |detail: &BomDetail| {
            detail.summary.sku == sku
                && detail.summary.revision == revision
                && label_matches(sku, revision, &detail.summary.identifier)
                && detail.revisions.as_ref().is_some_and(|history| {
                    history.iter().all(|entry| {
                        entry.sku == sku && label_matches(sku, &entry.revision, &entry.identifier)
                    })
                })
        },
    )
}

fn explosion_query<E>(
    query: &ExplosionQuery,
) -> Result<Read<impl FnOnce(&Explosion) -> bool + '_>, Error<E>> {
    check_sku(&query.sku).map_err(Error::InvalidInput)?;
    if let Some(revision) = &query.revision {
        check_revision(revision).map_err(Error::InvalidInput)?;
    }
    if query
        .quantity
        .is_some_and(|quantity| quantity.get() > 1_000_000)
    {
        return Err(Error::InvalidInput(InputError::Quantity));
    }
    let expected = match query.view.unwrap_or(ExplosionView::Full) {
        ExplosionView::Full => (true, true, true),
        ExplosionView::Tree => (true, false, false),
        ExplosionView::Summary => (false, true, true),
    };
    Read::new(EXPLOSIONS.into(), Some(query), move |result: &Explosion| {
        result.root.assembly.sku == query.sku
            && label_matches(
                &query.sku,
                &result.root.assembly.revision,
                &result.root.assembly.identifier,
            )
            && query
                .revision
                .as_ref()
                .is_none_or(|revision| *revision == result.root.assembly.revision)
            && result.quantity.get() == query.quantity.map_or(1, crate::WholeEa::get)
            && result.as_of == query.as_of
            && (
                result.tree.is_some(),
                result.materials.is_some(),
                result.assemblies.is_some(),
            ) == expected
            && result.depth as usize <= MAX_DEPTH
            && result.edges <= 1024
    })
}

fn where_used_query<'a, E>(
    sku: &'a str,
    query: &'a WhereUsedQuery,
) -> Result<Read<impl FnOnce(&WhereUsedPage) -> bool + 'a>, Error<E>> {
    check_sku(sku).map_err(Error::InvalidInput)?;
    let component = if let Some(revision) = &query.revision {
        check_revision(revision).map_err(Error::InvalidInput)?;
        format!("{sku}/{revision}")
    } else {
        sku.to_owned()
    };
    Read::new(
        format!("{WHERE_USED}/{sku}"),
        Some(query),
        move |page: &WhereUsedPage| {
            page.component == component
                && page.mode == query.mode.unwrap_or_default()
                && page.as_of == query.as_of
                && page.complete == page.incomplete_reason.is_none()
                && page
                    .incomplete_reason
                    .as_ref()
                    .is_none_or(|reason| !reason.is_empty())
                && page.items.len() <= query.limit.unwrap_or(25) as usize
                && page
                    .items
                    .windows(2)
                    .all(|items| items[0].cursor() < items[1].cursor())
                && page.items.first().is_none_or(|item| {
                    query
                        .after
                        .as_deref()
                        .is_none_or(|after| item.cursor() > after)
                })
                && page
                    .next_after
                    .as_deref()
                    .is_none_or(|next| page.items.last().map(WhereUsedItem::cursor) == Some(next))
                && page.items.iter().all(|item| {
                    valid_where_used_cursor(item.cursor()) && valid_usage_item(page.mode, item)
                })
        },
    )
}

fn valid_usage_item(mode: WhereUsedMode, item: &WhereUsedItem) -> bool {
    match (mode, item) {
        (
            WhereUsedMode::Direct,
            WhereUsedItem::Direct {
                relation, parent, ..
            },
        ) => {
            *relation == UsageRelation::Direct
                && label_matches(&parent.sku, &parent.revision, &parent.identifier)
        }
        (
            WhereUsedMode::Paths,
            WhereUsedItem::Path {
                relation,
                top_level,
                steps,
                quantity_per_top_level_piece,
                unit,
                ..
            },
        ) => {
            (1..=MAX_DEPTH).contains(&steps.len())
                && (*relation == UsageRelation::Direct) == (steps.len() == 1)
                && steps.first().is_some_and(|step| {
                    step.assembly.sku == top_level.sku
                        && step.assembly.revision == top_level.revision
                        && step.assembly.identifier == top_level.identifier
                })
                && steps.iter().all(|step| {
                    let assembly = &step.assembly;
                    label_matches(&assembly.sku, &assembly.revision, &assembly.identifier)
                })
                && steps.last().is_some_and(|step| step.quantity.unit == *unit)
                && steps
                    .iter()
                    .try_fold((1_i128, 0_u8), |(units, scale), step| {
                        let next = &step.quantity.value;
                        Some((
                            units.checked_mul(next.units())?,
                            scale.checked_add(next.scale())?,
                        ))
                    })
                    .and_then(|(units, scale)| Decimal::new(units, scale).ok())
                    == Some(*quantity_per_top_level_piece)
        }
        (
            WhereUsedMode::TopLevel,
            WhereUsedItem::TopLevel {
                top_level,
                path_count,
                ..
            },
        ) => {
            *path_count > 0
                && label_matches(&top_level.sku, &top_level.revision, &top_level.identifier)
        }
        _ => false,
    }
}

fn label_matches(sku: &str, revision: &str, label: &str) -> bool {
    check_sku(sku).is_ok()
        && check_revision(revision).is_ok()
        && label.split_once('/') == Some((sku, revision))
}

fn valid_directory_cursor(cursor: &DirectoryCursor) -> bool {
    cursor.key.len() <= MAX_DIRECTORY_KEY_BYTES
        && check_sku(&cursor.sku).is_ok()
        && check_revision(&cursor.revision).is_ok()
}

fn valid_where_used_cursor(cursor: &str) -> bool {
    !cursor.is_empty() && cursor.len() <= MAX_WHERE_USED_CURSOR_BYTES
}

fn check_page_limit<E>(limit: Option<u32>) -> Result<(), Error<E>> {
    if limit.is_some_and(|limit| !(1..=100).contains(&limit)) {
        return Err(Error::InvalidInput(InputError::PageLimit));
    }
    Ok(())
}

pub(crate) fn decode_read<R: DeserializeOwned, E>(
    response: Response,
    matches: impl FnOnce(&R) -> bool,
) -> Result<R, Error<E>> {
    let value = response.decode().map_err(|_| Error::InvalidResponse)?;
    if !matches(&value) {
        return Err(Error::InvalidResponse);
    }
    Ok(value)
}

fn check_response<E>(response: Result<Response, E>, status: u16) -> Result<Response, Error<E>> {
    let response = response.map_err(Error::Transport)?;
    if response.body.len() > MAX_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    if response.status != status {
        return Err(Error::from_response(&response));
    }
    Ok(response)
}

pub(crate) fn check_scope<E>(scope: Scope) -> Result<(), Error<E>> {
    if scope.tenant_id.is_nil() || scope.organization_id.is_nil() {
        return Err(Error::InvalidInput(InputError::Scope));
    }
    Ok(())
}

fn bom_path<E>(sku: &str, revision: &str) -> Result<String, Error<E>> {
    check_sku(sku)
        .and_then(|()| check_revision(revision))
        .map_err(Error::InvalidInput)?;
    Ok(format!("{BOMS}/{sku}/{revision}"))
}

pub(crate) fn check_sku(sku: &str) -> Result<(), InputError> {
    if (1..=MAX_IDENTIFIER_BYTES).contains(&sku.len())
        && sku
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'-')
    {
        Ok(())
    } else {
        Err(InputError::Sku)
    }
}

pub(crate) fn check_revision(revision: &str) -> Result<(), InputError> {
    if (1..=MAX_IDENTIFIER_BYTES).contains(&revision.len())
        && !matches!(revision, "." | "..")
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        Ok(())
    } else {
        Err(InputError::Revision)
    }
}
