use crate::article_unit_roles::RegisterUnitsBody;
use crate::{
    article_catalog,
    article_commercial::valid_supplier_article_number,
    article_management::{self, Lifecycle, Management},
    article_pack_rules, article_search, article_unit_roles,
    domain::{Article, RegisterArticle, RenameArticle, Scope, validate_article_name, validate_sku},
    identity_directory, partners, session,
    store::{ArticleFilter, ArticleOrder, InsertError, Store},
    supplier_catalog, supplier_price_preview,
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nabs_identity::{Auth, Denial};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::OffsetDateTime;
use tokio::time::timeout;
use uuid::Uuid;

const ARTICLE_READ: &str = "master-data.article.read";
const ARTICLE_REGISTER: &str = "master-data.article.register";
pub(crate) const ARTICLE_RENAME: &str = "master-data.article.rename";
/// What an Article is bought for: its purchase price with quantity breaks, for a service its
/// internal cost rate. Reading or writing it needs this besides the permission of the request.
pub(crate) const PURCHASE_PRICE_READ: &str = "master-data.purchase-price.read";

/// Whether the caller may see purchase prices, told by [`authorize`] for every request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeesPurchasePrices(pub(crate) bool);

pub(crate) fn router(
    store: Store,
    auth: Auth,
    session: session::Session,
    users: Option<identity_directory::Users>,
) -> Router {
    Router::new()
        .merge(crate::classification::routes(auth.clone()))
        .merge(article_management::routes(&auth))
        .merge(crate::article_commercial::routes(&auth))
        .merge(crate::article_sales_text::routes(&auth))
        .merge(crate::assistant_tools::routes(&auth))
        .merge(crate::company_profile::routes(&auth))
        .merge(crate::imports::routes(&auth))
        .merge(crate::tags::routes(&auth))
        .merge(article_catalog::routes(&auth))
        .merge(identity_directory::routes(&auth, session.clone(), users))
        .merge(crate::article_substitution::routes(&auth))
        .merge(crate::duplicates::routes(&auth))
        .merge(crate::article_gaps::routes(&auth))
        .merge(crate::next_sku::routes(&auth))
        .merge(crate::merge::routes(&auth))
        .merge(crate::article_versions::routes(&auth))
        .merge(crate::article_images::routes(
            &auth,
            store.max_image_bytes(),
        ))
        .route(
            "/v1/articles/{id}/unit-roles",
            get(article_unit_roles::find)
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.article-unit-roles.read"),
                    authorize,
                ))
                .post(
                    post(article_unit_roles::revise).layer(middleware::from_fn_with_state(
                        (auth.clone(), "master-data.article-unit-roles.write"),
                        authorize,
                    )),
                ),
        )
        .route(
            "/v1/articles/{id}/purchase-pack-rule",
            get(article_pack_rules::find)
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.article-pack-rule.read"),
                    authorize,
                ))
                .post(
                    post(article_pack_rules::revise).layer(middleware::from_fn_with_state(
                        (auth.clone(), "master-data.article-pack-rule.write"),
                        authorize,
                    )),
                ),
        )
        .route(
            "/v1/articles:register",
            post({
                let auth = auth.clone();
                move |store, scope, headers, body| {
                    register(store, scope, auth.clone(), headers, body)
                }
            })
            .layer(middleware::from_fn_with_state(
                (auth.clone(), ARTICLE_REGISTER),
                authorize,
            )),
        )
        .route(
            "/v1/articles",
            get(list).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.article.read"),
                authorize,
            )),
        )
        .route(
            "/v1/articles:search",
            post(search).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.article.read"),
                authorize,
            )),
        )
        .route(
            "/v1/articles:search-page",
            post(article_search::page::search)
                .layer(DefaultBodyLimit::max(8192))
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.article.read"),
                    authorize,
                )),
        )
        .route(
            "/v1/articles:find-by-sku",
            get(find_by_sku)
                .head(|| async { StatusCode::NO_CONTENT })
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.article.read"),
                    authorize,
                )),
        )
        .route(
            "/v1/articles:find-by-name",
            get(find_by_name)
                .head(|| async { StatusCode::NO_CONTENT })
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.article.read"),
                    authorize,
                )),
        )
        .route(
            "/v1/articles/{id}",
            get(find).layer(middleware::from_fn_with_state(
                (auth.clone(), ARTICLE_READ),
                authorize,
            )),
        )
        .route(
            "/v1/articles/{id}/document-attach-check",
            get(check_document_attachment)
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), ARTICLE_REGISTER),
                    authorize,
                ))
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), ARTICLE_READ),
                    authorize,
                )),
        )
        .route(
            "/v1/articles/{id}/rename",
            post(rename).layer(middleware::from_fn_with_state(
                (auth.clone(), ARTICLE_RENAME),
                authorize,
            )),
        )
        .route(
            "/v1/units",
            get(crate::units::list).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.unit.read"),
                authorize,
            )),
        )
        .route(
            "/v1/units:register",
            post(crate::units::register).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.unit.register"),
                authorize,
            )),
        )
        .route(
            "/v1/units/{id}",
            get(crate::units::find).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.unit.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners",
            get(partners::list).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners:next-code",
            get(partners::next_code::propose).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners:search",
            post(partners::search).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners:register",
            post(partners::register).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.register"),
                authorize,
            )),
        )
        .route(
            "/v1/supplier-catalog:import",
            post(supplier_catalog::import).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.supplier-catalog.import"),
                authorize,
            )),
        )
        .route(
            "/v1/supplier-catalog",
            get(supplier_catalog::find).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.supplier-catalog.read"),
                authorize,
            )),
        )
        .route(
            "/v1/supplier-catalog:preview-prices",
            post(supplier_price_preview::preview).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.supplier-catalog.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners/{id}",
            get(partners::find).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.read"),
                authorize,
            )),
        )
        .route(
            "/v1/partners/{id}/document-attach-check",
            get(partners::check_document_attachment)
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.partner.details.write"),
                    authorize,
                ))
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.partner.read"),
                    authorize,
                )),
        )
        .route(
            "/v1/partners/{id}/update-details",
            post(partners::update_details).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.details.write"),
                authorize,
            )),
        )
        .route(
            "/v1/partners/{id}/set-addresses",
            post(partners::set_addresses).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.addresses.write"),
                authorize,
            )),
        )
        .route(
            "/v1/partners/{id}/set-contacts",
            post(partners::contacts::set)
                .layer(DefaultBodyLimit::max(16 * 1024))
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), "master-data.partner.details.write"),
                    authorize,
                )),
        )
        .route(
            "/v1/partners/{id}/assign-role",
            post(partners::assign_role).layer(middleware::from_fn_with_state(
                (auth.clone(), "master-data.partner.roles.assign"),
                authorize,
            )),
        )
        .route(
            "/v1/session",
            get(session::read).with_state((session.clone(), store.clone())),
        )
        .route(
            "/v1/session/timing",
            get(session::timing).with_state(session),
        )
        .layer(DefaultBodyLimit::max(4096))
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("master-data"))
        .route("/health/ready", get(ready))
        .with_state(store)
}

pub(crate) async fn authorize(
    State((auth, permission)): State<(Auth, &'static str)>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut response = match auth.authorize(request.headers(), permission) {
        Ok(scope) => {
            let sees = auth
                .authorize(request.headers(), PURCHASE_PRICE_READ)
                .is_ok();
            request.extensions_mut().insert(SeesPurchasePrices(sees));
            request.extensions_mut().insert(scope);
            next.run(request).await
        }
        Err(Denial::Unauthenticated) => (
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            problem(
                StatusCode::UNAUTHORIZED,
                "A valid bearer access token is required",
            ),
        )
            .into_response(),
        Err(Denial::InvalidScope) => problem(
            StatusCode::BAD_REQUEST,
            "Valid tenant and organization headers are required",
        ),
        Err(Denial::Forbidden) => problem(
            StatusCode::FORBIDDEN,
            "Operation not permitted in the requested scope",
        ),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn ready(State(store): State<Store>) -> StatusCode {
    match store.ping().await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Serialize)]
pub(crate) struct ArticleView {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    created_by: Uuid,
    schema_version: u32,
    revision: u32,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    sku: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    commercial: Option<CommercialView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_version: Option<crate::domain::CurrentVersion>,
    /// Present on reads; command responses leave it out.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    tags: Option<Vec<String>>,
}

/// The commercial facts as one caller may see them.
#[derive(Serialize)]
pub(crate) struct CommercialView {
    #[serde(flatten)]
    commercial: crate::article_commercial::Commercial,
    /// The caller may not see purchase prices: whether there is one is left out as well.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    purchase_price_withheld: bool,
    /// The sales price and its breaks include VAT, as the company profile says.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sales_price_includes_vat: bool,
}

impl CommercialView {
    pub(crate) fn new(
        mut commercial: crate::article_commercial::Commercial,
        SeesPurchasePrices(sees): SeesPurchasePrices,
        includes_vat: bool,
    ) -> Self {
        if !sees {
            commercial.facts.purchase_price = None;
            commercial.facts.purchase_price_breaks = Vec::new();
            for supplier in &mut commercial.facts.further_suppliers {
                supplier.purchase_price = None;
                supplier.purchase_price_breaks = Vec::new();
            }
        }
        Self {
            sales_price_includes_vat: includes_vat && commercial.facts.sales_price.is_some(),
            commercial,
            purchase_price_withheld: !sees,
        }
    }
}

impl ArticleView {
    /// The article as the caller may see it; its sales price says whether it includes VAT.
    pub(crate) async fn read(
        store: &Store,
        article: Article,
        sees: SeesPurchasePrices,
    ) -> mongodb::error::Result<Self> {
        let scope = Scope {
            tenant: article.tenant_id,
            organization: article.organization_id,
            actor: article.created_by,
        };
        let includes_vat = article.commercial.is_some()
            && crate::company_profile::prices_include_vat(store, scope).await?;
        Ok(Self::new(article, sees, includes_vat))
    }

    pub(crate) fn new(article: Article, sees: SeesPurchasePrices, includes_vat: bool) -> Self {
        Self {
            id: article.id,
            tenant_id: article.tenant_id,
            organization_id: article.organization_id,
            created_by: article.created_by,
            schema_version: article.schema_version,
            revision: article.revision,
            created_at: article.created_at,
            sku: article.sku,
            name: article.name,
            commercial: article
                .commercial
                .map(|commercial| CommercialView::new(commercial, sees, includes_vat)),
            current_version: article.current_version,
            tags: None,
        }
    }
}

async fn register(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    auth: Auth,
    headers: HeaderMap,
    body: Result<Json<RegisterRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    // Units written with the registration need the same permissions as writing them later.
    if let Some(RegisterUnitsBody(units)) = &request.units {
        let mut needed = vec!["master-data.article-unit-roles.write"];
        if units.has_purchase() {
            needed.push("master-data.article-pack-rule.write");
        }
        if needed
            .into_iter()
            .any(|permission| auth.authorize(&headers, permission).is_err())
        {
            return problem(
                StatusCode::FORBIDDEN,
                "Operation not permitted in the requested scope",
            );
        }
        for code in units.codes() {
            match store.unit_code_exists(scope, code).await {
                Ok(true) => {}
                Ok(false) => {
                    return problem(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Unit not registered in scope",
                    );
                }
                Err(error) => return unavailable("resolve_article_units", error),
            }
        }
    }
    let mut article = match Article::register(
        scope,
        RegisterArticle {
            sku: request.sku,
            name: request.name,
        },
    ) {
        Ok(article) => article,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    match request.lifecycle {
        None | Some(Lifecycle::Active) => {}
        Some(Lifecycle::Draft) => {
            article.management = Some(Management::initial(
                Lifecycle::Draft,
                &article_management::now(),
                &scope.actor.to_string(),
            ));
        }
        Some(_) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "A new Article starts as draft or active",
            );
        }
    }
    let units = match request
        .units
        .map(|RegisterUnitsBody(units)| units.resolve(scope, article.id))
    {
        None => None,
        Some(Ok(units)) => Some(units),
        Some(Err(detail)) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    let span_id = Uuid::new_v4().simple().to_string();
    let traceparent = format!("00-{}-{}-00", Uuid::new_v4().simple(), &span_id[..16]);
    match store.insert(&article, &traceparent, units.as_ref()).await {
        Ok(()) => {
            tracing::info!(%traceparent, "Article registration committed");
            (
                StatusCode::CREATED,
                [(header::LOCATION, format!("/v1/articles/{}", article.id))],
                [("traceparent", traceparent)],
                // A new Article has no commercial facts yet.
                Json(ArticleView::new(article, SeesPurchasePrices(false), false)),
            )
                .into_response()
        }
        Err(InsertError::Conflict) => {
            coded(StatusCode::CONFLICT, "sku_exists", "SKU already registered")
        }
        Err(InsertError::Database(error)) => unavailable("register_article", error),
    }
}

async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(sees): Extension<SeesPurchasePrices>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid article ID");
    };
    let article = match store.get(scope, id).await {
        Ok(Some(article)) => article,
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => return unavailable("find_article", error),
    };
    let mut view = match ArticleView::read(&store, article, sees).await {
        Ok(view) => view,
        Err(error) => return unavailable("find_article", error),
    };
    match store
        .article_tags()
        .one(scope.tenant, scope.organization, &id.to_string())
        .await
    {
        Ok(tags) => view.tags = Some(tags),
        Err(error) => return unavailable("find_article", error),
    }
    Json(view).into_response()
}

async fn check_document_attachment(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid article ID");
    };
    match store.get(scope, id).await {
        Ok(Some(_)) => StatusCode::NO_CONTENT.into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("check_article_document_attachment", error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterRequest {
    sku: String,
    name: String,
    lifecycle: Option<Lifecycle>,
    /// Stock unit and optional purchase and sales units, written as the first unit roles.
    units: Option<crate::article_unit_roles::RegisterUnitsBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArticleListQuery {
    sku_prefix: Option<String>,
    name: Option<String>,
    after: Option<String>,
    after_name: Option<String>,
    sort: Option<ArticleSort>,
    limit: Option<u8>,
    /// `true`: only Articles with a minimum stock.
    minimum_stock: Option<bool>,
    /// `true`: only Articles with a preferred supplier, `false`: only those without.
    with_preferred_supplier: Option<bool>,
    /// Only Articles with this preferred supplier, and with its own number for them.
    preferred_supplier: Option<Uuid>,
    /// Only Articles this supplier sells, preferred or not.
    supplier: Option<Uuid>,
    supplier_article_number: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArticleSort {
    Sku,
    Name,
}

async fn list(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    query: Result<Query<ArticleListQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article list parameters");
    };
    let limit = query.limit.unwrap_or(25);
    if !(1..=50).contains(&limit) {
        return problem(StatusCode::BAD_REQUEST, "Limit must be between 1 and 50");
    }
    let prefix = query.sku_prefix.as_deref();
    let after = query.after.as_deref();
    if prefix.is_some_and(|sku| validate_sku(sku).is_err()) {
        return problem(StatusCode::BAD_REQUEST, "Invalid SKU prefix");
    }
    if after.is_some_and(|sku| {
        validate_sku(sku).is_err() || prefix.is_some_and(|prefix| !sku.starts_with(prefix))
    }) {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article page position");
    }
    let name = query.name.as_deref();
    if name.is_some_and(|name| validate_article_name(name).is_err()) {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article name");
    }
    let supplier_article_number = query.supplier_article_number.as_deref();
    if supplier_article_number.is_some_and(|number| {
        (query.preferred_supplier.is_none() && query.supplier.is_none())
            || !valid_supplier_article_number(number)
    }) {
        return problem(StatusCode::BAD_REQUEST, "Invalid supplier article number");
    }
    let order = match (query.sort, after, query.after_name.as_deref()) {
        (None | Some(ArticleSort::Sku), after, None) => ArticleOrder::Sku(after),
        (Some(ArticleSort::Name), None, None) => ArticleOrder::Name(None),
        (Some(ArticleSort::Name), Some(sku), Some(after_name))
            if validate_article_name(after_name).is_ok()
                && name.is_none_or(|name| name == after_name) =>
        {
            ArticleOrder::Name(Some((after_name, sku)))
        }
        _ => {
            return problem(
                StatusCode::BAD_REQUEST,
                "Invalid Article page position for sort",
            );
        }
    };
    let result = timeout(
        Duration::from_secs(5),
        store.list_articles(
            scope,
            ArticleFilter {
                prefix,
                name,
                with_minimum_stock: query.minimum_stock == Some(true),
                with_preferred_supplier: query.with_preferred_supplier,
                preferred_supplier: query.preferred_supplier,
                supplier: query.supplier,
                supplier_article_number,
            },
            order,
            limit,
        ),
    )
    .await
    .map_err(mongodb::error::Error::custom)
    .flatten();
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => unavailable("list_articles", error),
    }
}

async fn search(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<article_search::Request>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => {
            let status = match error.status() {
                StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                    error.status()
                }
                _ => StatusCode::BAD_REQUEST,
            };
            return problem(status, "Invalid Article search request");
        }
    };
    let Some((query, limit)) = article_search::Query::from_request(body) else {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid Article search query or limit",
        );
    };
    match timeout(
        Duration::from_secs(5),
        store.search_articles(scope, query, limit),
    )
    .await
    {
        Ok(Ok(results)) => Json(results).into_response(),
        Ok(Err(error)) => unavailable("search_articles", error),
        Err(error) => unavailable("search_articles", mongodb::error::Error::custom(error)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkuQuery {
    sku: String,
}

async fn find_by_sku(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(sees): Extension<SeesPurchasePrices>,
    query: Result<Query<SkuQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(SkuQuery { sku })) = query else {
        return problem(StatusCode::BAD_REQUEST, "Provide exactly one SKU parameter");
    };
    if validate_sku(&sku).is_err() {
        return problem(StatusCode::BAD_REQUEST, "Invalid SKU");
    }
    match store.find_by_sku(scope, &sku).await {
        Ok(Some(article)) => match ArticleView::read(&store, article, sees).await {
            Ok(view) => Json(view).into_response(),
            Err(error) => unavailable("find_article_by_sku", error),
        },
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("find_article_by_sku", error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameQuery {
    name: String,
}

async fn find_by_name(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    query: Result<Query<NameQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(NameQuery { name })) = query else {
        return problem(
            StatusCode::BAD_REQUEST,
            "Provide exactly one Article name parameter",
        );
    };
    if validate_article_name(&name).is_err() {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article name");
    }
    match store.find_by_name(scope, &name).await {
        Ok(matches) => Json(matches).into_response(),
        Err(error) => unavailable("find_articles_by_name", error),
    }
}

async fn rename(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(sees): Extension<SeesPurchasePrices>,
    Path(id): Path<String>,
    body: Result<Json<RenameArticle>, JsonRejection>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid article ID");
    };
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    if command.expected_revision == 0 || command.expected_revision == u32::MAX {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        );
    }
    if let Err(detail) = validate_article_name(&command.name) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }
    match store
        .rename(scope, id, command.expected_revision, &command.name)
        .await
    {
        Ok(Some(article)) => match ArticleView::read(&store, article, sees).await {
            Ok(view) => Json(view).into_response(),
            Err(error) => unavailable("rename_article", error),
        },
        Ok(None) => match store.get(scope, id).await {
            Ok(Some(_)) => problem(StatusCode::CONFLICT, "Article revision no longer matches"),
            Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
            Err(error) => unavailable("rename_article", error),
        },
        Err(error) => unavailable("rename_article", error),
    }
}

pub(crate) fn unavailable(operation: &str, _error: mongodb::error::Error) -> Response {
    tracing::error!(operation, "MongoDB operation failed");
    problem(StatusCode::SERVICE_UNAVAILABLE, "Persistence unavailable")
}

/// A problem that programs tell apart by its `code`, not by its words.
fn coded(status: StatusCode, code: &'static str, detail: &'static str) -> Response {
    let problem = nabs_owner_http::problem::Problem::new(status).with_detail(detail);
    let mut body = serde_json::to_value(problem).unwrap_or_default();
    body["code"] = code.into();
    (
        status,
        [(header::CONTENT_TYPE, nabs_owner_http::problem::CONTENT_TYPE)],
        body.to_string(),
    )
        .into_response()
}

pub(crate) fn problem(status: StatusCode, detail: &'static str) -> Response {
    nabs_owner_http::problem::Problem::new(status)
        .with_detail(detail)
        .into_response()
}
