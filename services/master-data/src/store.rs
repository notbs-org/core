use crate::article_search::{self, Query, Results};
use crate::domain::{Article, ArticleNameMatches, ArticlePage, ArticleSummary, Scope};
use crate::{object_storage::ObjectStorage, units::Unit};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Document, doc, to_document},
    error::{Error, ErrorKind, WriteFailure},
    options::{Collation, Hint, IndexOptions, ReturnDocument},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

const ARTICLE_NAME_INDEX: &str = "article_scope_name_sku_v1";
pub(crate) const ARTICLE_SKU_INDEX: &str = "article_scope_sku_v1";
pub(crate) const SEARCH_KEYS: &str = "search_keys_v1";
/// The text attribute values of the Article's current classification, searched like its name.
pub(crate) const ATTRIBUTE_TEXT: &str = "attribute_text_v1";
pub(crate) const SEARCH_INDEX: &str = "article_search_keys_scope_sku_v1";
pub(crate) const SEARCH_NAME_INDEX: &str = "article_search_keys_scope_name_sku_v1";
const SEARCH_LANE_LIMIT: usize = 64;
const ARTICLE_NAME_MATCH_LIMIT: usize = 5;
const ARTICLE_LOOKUP_MAX_TIME: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct Store {
    database: Database,
    articles: Collection<Article>,
    outbox: Collection<Document>,
    images: Option<Arc<ObjectStorage>>,
    documents: Option<Arc<crate::company_profile::Documents>>,
    article_tags: nabs_record_tags::RecordTags,
    partner_tags: nabs_record_tags::RecordTags,
}

pub(crate) enum InsertError {
    Conflict,
    Database(Error),
}

pub(crate) struct ArticleFilter<'a> {
    pub(crate) prefix: Option<&'a str>,
    pub(crate) name: Option<&'a str>,
    pub(crate) with_minimum_stock: bool,
    pub(crate) preferred_supplier: Option<Uuid>,
    pub(crate) supplier_article_number: Option<&'a str>,
}

pub(crate) enum ArticleOrder<'a> {
    Sku(Option<&'a str>),
    Name(Option<(&'a str, &'a str)>),
}

impl Store {
    pub(crate) fn database(&self) -> &Database {
        &self.database
    }

    pub(crate) fn articles(&self) -> &Collection<Article> {
        &self.articles
    }

    pub(crate) fn article_tags(&self) -> &nabs_record_tags::RecordTags {
        &self.article_tags
    }

    pub(crate) fn partner_tags(&self) -> &nabs_record_tags::RecordTags {
        &self.partner_tags
    }

    /// The ids among `ids` of Articles in the scope.
    pub(crate) async fn existing_articles(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> mongodb::error::Result<Vec<String>> {
        let mut selector = Self::scope_selector(scope);
        selector.insert("_id", doc! { "$in": ids });
        let mut cursor = self
            .articles
            .clone_with_type::<Document>()
            .find(selector)
            .projection(doc! { "_id": 1 })
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            if let Ok(id) = cursor.deserialize_current()?.get_str("_id") {
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }

    pub(crate) fn outbox(&self) -> &Collection<Document> {
        &self.outbox
    }

    /// Articles saved before a text was found inside a word get those keys.
    async fn complete_search_keys(articles: &Collection<Article>) -> mongodb::error::Result<()> {
        let articles = articles.clone_with_type::<Document>();
        let mut cursor = articles
            .find(doc! { SEARCH_KEYS: { "$not": { "$regex": "^s:" } } })
            .projection(doc! { "sku": 1, "name": 1, ATTRIBUTE_TEXT: 1, SEARCH_KEYS: 1 })
            .await?;
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            let (Some(id), Ok(sku), Ok(name)) =
                (row.get("_id"), row.get_str("sku"), row.get_str("name"))
            else {
                continue;
            };
            let keys = article_search::index_keys_with(sku, name, &attribute_texts(&row));
            let saved = row.get_array(SEARCH_KEYS).map_or(0, Vec::len);
            if saved != keys.len() {
                articles
                    .update_one(
                        doc! { "_id": id, "name": name },
                        doc! { "$set": { SEARCH_KEYS: keys } },
                    )
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn open(database: Database) -> mongodb::error::Result<Self> {
        crate::partners::ensure_index(&database).await?;
        crate::duplicates::ensure_index(&database).await?;
        crate::company_profile::ensure_index(&database).await?;
        crate::imports::ensure_index(&database).await?;
        crate::article_pack_rules::ensure_index(&database).await?;
        crate::article_unit_roles::ensure_index(&database).await?;
        crate::classification::ensure_indexes(&database).await?;
        crate::article_management::ensure_indexes(&database).await?;
        crate::article_substitution::ensure_indexes(&database).await?;
        crate::article_images::ensure_indexes(&database).await?;
        crate::article_versions::ensure_indexes(&database).await?;
        let articles = database.collection("articles");
        let outbox = database.collection("outbox");
        database
            .collection::<Unit>("units")
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "code": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await?;
        outbox
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "messageId": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await?;
        articles
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "sku": 1 })
                    .options(
                        IndexOptions::builder()
                            .name(ARTICLE_SKU_INDEX.to_owned())
                            .unique(true)
                            .build(),
                    )
                    .build(),
            )
            .await?;
        articles
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "name": 1, "sku": 1 })
                    .options(
                        IndexOptions::builder()
                            .name(ARTICLE_NAME_INDEX.to_owned())
                            .collation(Self::binary_collation())
                            .build(),
                    )
                    .build(),
            )
            .await?;
        for (index, sort) in [
            (SEARCH_INDEX, doc! { "sku": 1 }),
            (SEARCH_NAME_INDEX, doc! { "name": 1, "sku": 1 }),
        ] {
            let mut keys = doc! { SEARCH_KEYS: 1, "tenant_id": 1, "organization_id": 1 };
            keys.extend(sort);
            articles
                .create_index(
                    IndexModel::builder()
                        .keys(keys)
                        .options(
                            IndexOptions::builder()
                                .name(index.to_owned())
                                .collation(Self::binary_collation())
                                .build(),
                        )
                        .build(),
                )
                .await?;
        }
        articles
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "current_version.id": 1 })
                    .options(
                        IndexOptions::builder()
                            .name("article_current_version_v1".to_owned())
                            .build(),
                    )
                    .build(),
            )
            .await?;
        // Thousands of older articles take a while; until then they are found as before.
        let older = articles.clone();
        tokio::spawn(async move {
            if let Err(error) = Self::complete_search_keys(&older).await {
                tracing::error!(%error, "Article search keys were not completed");
            }
        });
        crate::article_catalog::ensure_indexes(&articles).await?;
        crate::tags::ensure_index(&database).await?;
        let article_tags = nabs_record_tags::RecordTags::open(&database, "article").await?;
        let partner_tags = nabs_record_tags::RecordTags::open(&database, "partner").await?;
        let store = Self {
            database,
            articles,
            outbox,
            images: None,
            documents: None,
            article_tags,
            partner_tags,
        };
        Ok(store)
    }

    /// Enables article image content. Without it, images stay listable but
    /// uploads and content reads report that storage is not configured.
    pub(crate) fn with_image_storage(mut self, storage: Option<ObjectStorage>) -> Self {
        self.images = storage.map(Arc::new);
        self
    }

    /// Enables reading company logos from Documents.
    pub(crate) fn with_documents(
        mut self,
        documents: Option<Arc<crate::company_profile::Documents>>,
    ) -> Self {
        self.documents = documents;
        self
    }

    pub(crate) fn documents(&self) -> Option<&crate::company_profile::Documents> {
        self.documents.as_deref()
    }

    pub(crate) fn image_storage(&self) -> Option<&ObjectStorage> {
        self.images.as_deref()
    }

    pub(crate) fn max_image_bytes(&self) -> usize {
        self.images
            .as_ref()
            .map_or(crate::object_storage::DEFAULT_MAX_IMAGE_BYTES, |storage| {
                storage.max_object_bytes()
            })
    }

    pub(crate) async fn article_exists_in(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> mongodb::error::Result<bool> {
        Ok(self
            .articles
            .clone_with_type::<Document>()
            .find_one(Self::scoped_id(scope, id))
            .projection(doc! { "_id": 1 })
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .await?
            .is_some())
    }

    // Readiness retains the driver's configured timing, including during HTTP drain.
    pub(crate) async fn ping(&self) -> mongodb::error::Result<()> {
        self.database.run_command(doc! { "ping": 1 }).await?;
        Ok(())
    }

    pub(crate) async fn insert(
        &self,
        article: &Article,
        traceparent: &str,
        units: Option<&crate::article_unit_roles::InitialUnits>,
    ) -> Result<(), InsertError> {
        let event = Self::article_registered(article, traceparent)?;
        let mut document =
            to_document(article).map_err(|error| InsertError::Database(Error::custom(error)))?;
        document.insert(
            SEARCH_KEYS,
            article_search::index_keys(&article.sku, &article.name),
        );
        let mut session = self
            .database
            .client()
            .start_session()
            .await
            .map_err(InsertError::Database)?;
        session
            .start_transaction()
            .await
            .map_err(InsertError::Database)?;
        if let Err(error) = self
            .articles
            .clone_with_type::<Document>()
            .insert_one(document)
            .session(&mut session)
            .await
        {
            let _ = session.abort_transaction().await;
            return Err(Self::classify_insert(error));
        }
        if let Err(error) = self.outbox.insert_one(event).session(&mut session).await {
            let _ = session.abort_transaction().await;
            return Err(InsertError::Database(error));
        }
        if let Some(first) = &article.current_version {
            let scope = Scope {
                tenant: article.tenant_id,
                organization: article.organization_id,
                actor: article.created_by,
            };
            let at = article
                .created_at
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|error| InsertError::Database(Error::custom(error)))?;
            let record = crate::article_versions::Record::first(scope, article.id, first, &at);
            if let Err(error) = crate::article_versions::collection(&self.database)
                .insert_one(record)
                .session(&mut session)
                .await
            {
                let _ = session.abort_transaction().await;
                return Err(InsertError::Database(error));
            }
        }
        if let Some(units) = units
            && let Err(error) =
                crate::article_unit_roles::insert_in(&self.database, units, &mut session).await
        {
            let _ = session.abort_transaction().await;
            return Err(InsertError::Database(error));
        }
        session
            .commit_transaction()
            .await
            .map_err(InsertError::Database)
    }

    fn article_registered(article: &Article, traceparent: &str) -> Result<Document, InsertError> {
        let timestamp = article
            .created_at
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|error| InsertError::Database(Error::custom(error)))?;
        let message_id = Uuid::new_v4().to_string();
        use nabs_messaging::{Kind, Layer, Route, Scope};
        let subject = Route {
            layer: Layer::Business,
            domain: "master-data",
            kind: Kind::Event,
            resource: "article",
            action: "registered",
        }
        .subject(1, Scope::Tenant(article.tenant_id), 1)
        .map_err(|error| InsertError::Database(Error::custom(error)))?;
        Ok(doc! {
            "messageId": &message_id,
            "messageType": subject,
            "protocolVersion": "1.0.0",
            "schemaVersion": "1.0.0",
            "serviceVersion": env!("CARGO_PKG_VERSION"),
            "timestamp": timestamp,
            "tenantId": article.tenant_id.to_string(),
            "organizationId": article.organization_id.to_string(),
            "actor": { "kind": "user", "id": article.created_by.to_string() },
            "correlationId": message_id,
            "traceparent": traceparent,
            "sourceService": "nabs.master-data",
            "payload": { "articleId": article.id.to_string(), "revision": article.revision },
        })
    }

    pub(crate) async fn insert_unit(&self, unit: &Unit) -> Result<(), InsertError> {
        self.database
            .collection::<Unit>("units")
            .insert_one(unit)
            .await
            .map(|_| ())
            .map_err(Self::classify_insert)
    }

    pub(crate) async fn get_unit(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> mongodb::error::Result<Option<Unit>> {
        self.database
            .collection::<Unit>("units")
            .find_one(Self::scoped_id(scope, id))
            .await
    }

    /// Codes of the units registered in scope, sorted, at most `limit`.
    pub(crate) async fn registered_unit_codes(
        &self,
        scope: Scope,
        limit: i64,
    ) -> mongodb::error::Result<Vec<String>> {
        use futures_util::TryStreamExt;
        let rows: Vec<Document> = self
            .database
            .collection::<Document>("units")
            .find(Self::scope_selector(scope))
            .projection(doc! { "_id": 0, "code": 1 })
            .sort(doc! { "code": 1 })
            .limit(limit)
            .max_time(Duration::from_secs(2))
            .await?
            .try_collect()
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.get_str("code").ok().map(str::to_owned))
            .collect())
    }

    pub(crate) async fn unit_code_exists(
        &self,
        scope: Scope,
        code: &str,
    ) -> mongodb::error::Result<bool> {
        if nabs_values::StandardUnit::find(code).is_some() {
            return Ok(true);
        }
        let mut selector = Self::scope_selector(scope);
        selector.insert("code", code);
        Ok(self
            .database
            .collection::<Unit>("units")
            .find_one(selector)
            .max_time(Duration::from_secs(2))
            .await?
            .is_some())
    }

    pub(crate) async fn get(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> mongodb::error::Result<Option<Article>> {
        self.articles.find_one(Self::scoped_id(scope, id)).await
    }

    pub(crate) async fn find_by_sku(
        &self,
        scope: Scope,
        sku: &str,
    ) -> mongodb::error::Result<Option<Article>> {
        let mut selector = Self::scope_selector(scope);
        selector.insert("sku", sku);
        self.articles
            .find_one(selector)
            .collation(Self::binary_collation())
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .await
    }

    /// The first row a pipeline over the Articles gives.
    pub(crate) async fn first_article(
        &self,
        pipeline: Vec<Document>,
        max_time: Duration,
    ) -> mongodb::error::Result<Option<Document>> {
        let mut rows = self.articles.aggregate(pipeline).max_time(max_time).await?;
        if rows.advance().await? {
            return rows.deserialize_current().map(Some);
        }
        Ok(None)
    }

    pub(crate) async fn find_by_name(
        &self,
        scope: Scope,
        name: &str,
    ) -> mongodb::error::Result<ArticleNameMatches> {
        let mut selector = Self::scope_selector(scope);
        selector.insert("name", name);
        let mut cursor = self
            .articles
            .clone_with_type::<ArticleSummary>()
            .find(selector)
            .projection(Self::article_summary_projection())
            .sort(doc! { "sku": 1 })
            .collation(Self::binary_collation())
            .hint(Hint::Name(ARTICLE_NAME_INDEX.to_owned()))
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .limit((ARTICLE_NAME_MATCH_LIMIT + 1) as i64)
            .await?;
        let mut matches = Vec::with_capacity(ARTICLE_NAME_MATCH_LIMIT);
        while matches.len() < ARTICLE_NAME_MATCH_LIMIT && cursor.advance().await? {
            matches.push(cursor.deserialize_current()?);
        }
        let has_more = matches.len() == ARTICLE_NAME_MATCH_LIMIT && cursor.advance().await?;
        Ok(ArticleNameMatches { matches, has_more })
    }

    pub(crate) async fn list_articles(
        &self,
        scope: Scope,
        filter: ArticleFilter<'_>,
        order: ArticleOrder<'_>,
        limit: u8,
    ) -> mongodb::error::Result<ArticlePage> {
        let ArticleFilter { prefix, name, .. } = filter;
        let mut selector = Self::scope_selector(scope);
        if let Some(name) = name {
            selector.insert("name", name);
        }
        if filter.with_minimum_stock {
            selector.insert("commercial.minimum_stock", doc! { "$exists": true });
        }
        if let Some(supplier) = filter.preferred_supplier {
            selector.insert(
                "commercial.preferred_supplier.partner_id",
                supplier.to_string(),
            );
        }
        if let Some(number) = filter.supplier_article_number {
            selector.insert(
                "commercial.preferred_supplier.supplier_article_number",
                number,
            );
        }
        let mut sku_range = Document::new();
        if let Some(prefix) = prefix {
            // Every allowed SKU byte sorts before DEL in the simple collation.
            sku_range.insert("$gte", prefix);
            sku_range.insert("$lt", format!("{prefix}\x7f"));
        }
        let sort = match order {
            ArticleOrder::Sku(after) => {
                if let Some(after) = after {
                    sku_range.remove("$gte");
                    sku_range.insert("$gt", after);
                }
                doc! { "sku": 1 }
            }
            ArticleOrder::Name(after) => {
                if let Some((after_name, after_sku)) = after {
                    if name.is_some() {
                        sku_range.remove("$gte");
                        sku_range.insert("$gt", after_sku);
                    } else {
                        selector.insert(
                            "$or",
                            vec![
                                doc! { "name": after_name, "sku": { "$gt": after_sku } },
                                doc! { "name": { "$gt": after_name } },
                            ],
                        );
                    }
                }
                doc! { "name": 1, "sku": 1 }
            }
        };
        if !sku_range.is_empty() {
            selector.insert("sku", sku_range);
        }
        let index = if matches!(order, ArticleOrder::Name(_)) || name.is_some() {
            ARTICLE_NAME_INDEX
        } else {
            ARTICLE_SKU_INDEX
        };
        let mut cursor = self
            .articles
            .clone_with_type::<ArticleSummary>()
            .find(selector)
            .projection(Self::article_summary_projection())
            .sort(sort)
            .collation(Self::binary_collation())
            .hint(Hint::Name(index.to_owned()))
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .limit(i64::from(limit) + 1)
            .await?;
        let limit = usize::from(limit);
        let mut items = Vec::with_capacity(limit);
        while items.len() < limit && cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        let next_after = if items.len() == limit && cursor.advance().await? {
            items.last().map(|item: &ArticleSummary| item.sku.clone())
        } else {
            None
        };
        Ok(ArticlePage { items, next_after })
    }

    pub(crate) async fn search_articles(
        &self,
        scope: Scope,
        query: Query,
        limit: usize,
    ) -> mongodb::error::Result<Results> {
        let mut candidates = BTreeMap::new();
        if let Some(sku) = query.exact_sku()
            && let Some(article) = self.find_by_sku(scope, &sku).await?
        {
            // Whole-name collisions can fill every bounded search lane.
            candidates.insert(sku, ArticleSummary::from(article));
        }
        let mut truncated = false;
        let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for lane in query.lanes() {
            let mut filter = Self::scope_selector(scope);
            filter.insert(SEARCH_KEYS, doc! { "$in": lane });
            let mut projection = Self::article_summary_projection();
            projection.insert(ATTRIBUTE_TEXT, 1);
            let mut cursor = self
                .articles
                .clone_with_type::<Document>()
                .find(filter)
                .projection(projection)
                .sort(doc! { "sku": 1 })
                .collation(Self::binary_collation())
                .hint(Hint::Name(SEARCH_INDEX.to_owned()))
                .max_time(ARTICLE_LOOKUP_MAX_TIME)
                .limit((SEARCH_LANE_LIMIT + 1) as i64)
                .await?;
            for position in 0..=SEARCH_LANE_LIMIT {
                if !cursor.advance().await? {
                    break;
                }
                if position == SEARCH_LANE_LIMIT {
                    truncated = true;
                    break;
                }
                let row = cursor.deserialize_current()?;
                let article: ArticleSummary = mongodb::bson::from_document(row.clone())
                    .map_err(|error| Error::custom(error.to_string()))?;
                texts.insert(article.sku.clone(), attribute_texts(&row));
                candidates.entry(article.sku.clone()).or_insert(article);
            }
        }
        let none = Vec::new();
        let mut ranked: Vec<_> = candidates
            .into_values()
            .filter_map(|article| {
                let texts = texts.get(&article.sku).unwrap_or(&none);
                query
                    .rank_with(&article.sku, &article.name, texts)
                    .map(|rank| (rank, article))
            })
            .collect();
        ranked.sort_unstable_by(|(left_rank, left), (right_rank, right)| {
            left_rank
                .cmp(right_rank)
                .then_with(|| left.sku.cmp(&right.sku))
        });
        truncated |= ranked.len() > limit;
        Ok(Results {
            matches: ranked
                .into_iter()
                .take(limit)
                .map(|(_, article)| article)
                .collect(),
            truncated,
        })
    }

    fn article_summary_projection() -> Document {
        doc! { "_id": 1, "sku": 1, "name": 1, "revision": 1, "kind": "$commercial.kind" }
    }

    pub(crate) async fn article_summaries(
        &self,
        scope: Scope,
        ids: impl Iterator<Item = Uuid>,
    ) -> mongodb::error::Result<BTreeMap<Uuid, ArticleSummary>> {
        let ids: Vec<_> = ids.map(|id| id.to_string()).collect();
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut selector = Self::scope_selector(scope);
        selector.insert("_id", doc! { "$in": ids });
        let mut cursor = self
            .articles
            .clone_with_type::<ArticleSummary>()
            .find(selector)
            .projection(Self::article_summary_projection())
            .hint(Hint::Name("_id_".into()))
            .max_time(ARTICLE_LOOKUP_MAX_TIME)
            .await?;
        let mut articles = BTreeMap::new();
        while cursor.advance().await? {
            let article = cursor.deserialize_current()?;
            articles.insert(article.id, article);
        }
        Ok(articles)
    }

    pub(crate) fn binary_collation() -> Collation {
        Collation::builder().locale("simple").build()
    }

    pub(crate) async fn rename(
        &self,
        scope: Scope,
        id: Uuid,
        expected_revision: u32,
        name: &str,
    ) -> mongodb::error::Result<Option<Article>> {
        let mut filter = Self::scoped_id(scope, id);
        filter.insert("revision", i64::from(expected_revision));
        let Some(current) = self
            .articles
            .clone_with_type::<ArticleSummary>()
            .find_one(filter.clone())
            .projection(Self::article_summary_projection())
            .await?
        else {
            return Ok(None);
        };
        let texts = self
            .articles
            .clone_with_type::<Document>()
            .find_one(filter.clone())
            .projection(doc! { ATTRIBUTE_TEXT: 1 })
            .await?
            .map(|row| attribute_texts(&row))
            .unwrap_or_default();
        let keys = article_search::index_keys_with(&current.sku, name, &texts);
        self.articles
            .find_one_and_update(
                filter,
                doc! { "$set": { "name": name, SEARCH_KEYS: keys }, "$inc": { "revision": 1 } },
            )
            .return_document(ReturnDocument::After)
            .await
    }

    /// Keeps the Article's searchable text attribute values in step with its classification.
    pub(crate) async fn set_attribute_texts(
        &self,
        scope: Scope,
        id: Uuid,
        texts: Vec<String>,
    ) -> mongodb::error::Result<()> {
        let filter = Self::scoped_id(scope, id);
        let Some(current) = self
            .articles
            .clone_with_type::<ArticleSummary>()
            .find_one(filter.clone())
            .projection(Self::article_summary_projection())
            .await?
        else {
            return Ok(());
        };
        let keys = article_search::index_keys_with(&current.sku, &current.name, &texts);
        // The name may change meanwhile; only the row with the name the keys were built from.
        let mut guarded = filter;
        guarded.insert("name", &current.name);
        self.articles
            .update_one(
                guarded,
                doc! { "$set": { ATTRIBUTE_TEXT: texts, SEARCH_KEYS: keys } },
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn article_exists(
        &self,
        scope: Scope,
        id: Uuid,
        session: &mut ClientSession,
    ) -> mongodb::error::Result<bool> {
        Ok(self
            .articles
            .find_one(Self::scoped_id(scope, id))
            .session(session)
            .await?
            .is_some())
    }

    pub(crate) fn scoped_id(scope: Scope, id: Uuid) -> Document {
        let mut selector = Self::scope_selector(scope);
        selector.insert("_id", id.to_string());
        selector
    }

    pub(crate) fn scope_selector(scope: Scope) -> Document {
        doc! {
            "tenant_id": scope.tenant.to_string(),
            "organization_id": scope.organization.to_string(),
        }
    }

    pub(crate) fn classify_insert(error: Error) -> InsertError {
        match error.kind.as_ref() {
            ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000 => {
                InsertError::Conflict
            }
            _ => InsertError::Database(error),
        }
    }
}

/// The stored text attribute values of an Article row; none when absent.
pub(crate) fn attribute_texts(row: &Document) -> Vec<String> {
    row.get_array(ATTRIBUTE_TEXT)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}
