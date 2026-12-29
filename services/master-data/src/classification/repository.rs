use super::{
    localization::{Locale, Localizations},
    model::{Assignment, Attribute, CatalogFilter, Class, Interval, Predicate},
};
use crate::{
    domain::Scope,
    store::{InsertError, Store},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Decimal128, Document, doc, to_document},
    error::Result,
    options::{Acknowledgment, CollectionOptions, Hint, IndexOptions, ReadConcern, WriteConcern},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
use uuid::Uuid;

pub(super) const ATTRIBUTES: &str = "classification_attributes";
pub(super) const CLASSES: &str = "article_class_revisions";
pub(super) const CURRENT_CLASSES: &str = "article_class_current";
/// The attribute order a person set for a class, instead of the one by relevance.
pub(super) const ATTRIBUTE_ORDERS: &str = "article_class_attribute_orders";
pub(super) const ASSIGNMENTS: &str = "article_classification_revisions";
pub(crate) const CURRENT_ASSIGNMENTS: &str = "article_classification_current";
/// As many as an enum may have choices.
pub(super) const MAX_LISTED_VALUES: i32 = 16;
const DB_TIMEOUT: Duration = Duration::from_secs(2);
const SCHEMA_VERSION: i32 = 1;
const LIST_ID_INDEX: &str = "classification_scope_id_v1";
const LIST_NAME_INDEX: &str = "classification_scope_name_id_v1";
const LOCALIZED_TERM_INDEX: &str = "classification_scope_localized_term_id_v1";
const CLASS_ARTICLES_INDEX: &str = "classification_scope_class_revision_id_v1";
const EXACT_ARTICLES_INDEX: &str = "classification_scope_class_revision_value_id_v1";
const MEMBERSHIP_INDEX: &str = "classification_scope_class_revision_choice_id_v1";
const EXACT_ANCHOR_PROBE_LIMIT: u64 = 256;

#[derive(Serialize, Deserialize)]
pub(super) struct Record<T> {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(super) id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    recorded_by: Uuid,
    recorded_at: DateTime,
    schema_version: i32,
    pub(super) revision: i32,
    pub(super) body: T,
    #[serde(default, skip_serializing_if = "Localizations::is_empty")]
    pub(super) localizations: Localizations,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    localized_terms: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    multi_select_terms: Vec<String>,
}

impl<T> Record<T> {
    pub(super) fn new(scope: Scope, id: Uuid, revision: i32, body: T) -> Self {
        Self {
            id,
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            recorded_by: scope.actor,
            recorded_at: DateTime::now(),
            schema_version: SCHEMA_VERSION,
            revision,
            body,
            localizations: Localizations::default(),
            localized_terms: Vec::new(),
            multi_select_terms: Vec::new(),
        }
    }

    pub(super) fn with_localizations(mut self, localizations: Localizations) -> Self {
        self.localized_terms = localizations.term_keys();
        self.localizations = localizations;
        self
    }

    fn supported(self) -> Result<Self> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(mongodb::error::Error::custom(
                "Unsupported classification schema",
            ));
        }
        Ok(self)
    }
}

impl Record<Assignment> {
    pub(super) fn new_assignment(scope: Scope, id: Uuid, revision: i32, body: Assignment) -> Self {
        let mut record = Self::new(scope, id, revision, body);
        record.multi_select_terms = record
            .body
            .selections()
            .map(|(attribute, choice)| membership_key(attribute, choice))
            .collect();
        record.multi_select_terms.sort_unstable();
        record
    }
}

fn membership_key(attribute: Uuid, choice: &str) -> String {
    // Neither a canonical UUID nor a validated choice ID can contain the separator.
    format!("{attribute}:{choice}")
}

pub(super) fn collection<T: Send + Sync>(database: &Database, name: &str) -> Collection<Record<T>> {
    database.collection_with_options(
        name,
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(majority_write())
            .build(),
    )
}

fn majority_write() -> WriteConcern {
    WriteConcern::builder()
        .w(Acknowledgment::Majority)
        .w_timeout(DB_TIMEOUT)
        .build()
}

pub(crate) async fn ensure_indexes(database: &Database) -> Result<()> {
    for name in [ATTRIBUTES, CLASSES, ASSIGNMENTS] {
        collection::<Attribute>(database, name)
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "id": 1, "revision": -1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await?;
    }
    for name in [
        ATTRIBUTES,
        CURRENT_CLASSES,
        CURRENT_ASSIGNMENTS,
        ATTRIBUTE_ORDERS,
    ] {
        collection::<Attribute>(database, name)
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "id": 1 })
                    .options(
                        IndexOptions::builder()
                            .name(LIST_ID_INDEX.to_owned())
                            .unique(true)
                            .collation(Store::binary_collation())
                            .build(),
                    )
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await?;
    }
    for collection_name in [ATTRIBUTES, CURRENT_CLASSES] {
        for (field, index) in [
            ("body.name", LIST_NAME_INDEX),
            ("localized_terms", LOCALIZED_TERM_INDEX),
        ] {
            collection::<Attribute>(database, collection_name)
                .create_index(
                    IndexModel::builder()
                        .keys(doc! { "tenant_id": 1, "organization_id": 1, (field): 1, "id": 1 })
                        .options(
                            IndexOptions::builder()
                                .name(index.to_owned())
                                .collation(Store::binary_collation())
                                .build(),
                        )
                        .build(),
                )
                .max_time(DB_TIMEOUT)
                .await?;
        }
    }
    let class_key = doc! {
        "tenant_id": 1, "organization_id": 1, "body.class_id": 1, "body.class_revision": 1,
    };
    let mut exact_key = class_key.clone();
    exact_key.extend(doc! {
        "body.values.attribute_id": 1, "body.values.nominal.type": 1, "body.values.nominal.value": 1,
    });
    let mut membership = class_key.clone();
    membership.insert("multi_select_terms", 1);
    for (mut keys, name) in [
        (class_key, CLASS_ARTICLES_INDEX),
        (exact_key, EXACT_ARTICLES_INDEX),
        (membership, MEMBERSHIP_INDEX),
    ] {
        keys.insert("id", 1);
        collection::<Assignment>(database, CURRENT_ASSIGNMENTS)
            .create_index(
                IndexModel::builder()
                    .keys(keys)
                    .options(
                        IndexOptions::builder()
                            .name(name.to_owned())
                            .collation(Store::binary_collation())
                            .build(),
                    )
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await?;
    }
    Ok(())
}

pub(super) async fn append_with_current<T: Serialize + Send + Sync>(
    store: &Store,
    scope: Scope,
    record: Record<T>,
    (history, current): (&str, &str),
) -> std::result::Result<T, InsertError> {
    let history = collection::<T>(store.database(), history);
    let current = collection::<T>(store.database(), current);
    let mut selector = Store::scope_selector(scope);
    selector.insert("id", record.id.to_string());
    let mut session = store
        .database()
        .client()
        .start_session()
        .await
        .map_err(InsertError::Database)?;
    // The unique history key arbitrates competing appends of the next revision.
    session
        .start_transaction()
        .write_concern(majority_write())
        .max_commit_time(DB_TIMEOUT)
        .and_run(
            (history, current, selector, &record),
            |session, (history, current, selector, record)| {
                Box::pin(async move {
                    history.insert_one(*record).session(&mut *session).await?;
                    current
                        .replace_one(selector.clone(), *record)
                        .upsert(true)
                        .session(session)
                        .await?;
                    Ok(())
                })
            },
        )
        .await
        .map_err(Store::classify_insert)?;
    Ok(record.body)
}

/// New attributes and the first revision of the classes that need them: all or nothing.
pub(super) async fn append_together(
    store: &Store,
    attributes: &[Record<Attribute>],
    definitions: &str,
    classes: &[Record<Class>],
    (history, current): (&str, &str),
) -> std::result::Result<(), InsertError> {
    let definitions = collection::<Attribute>(store.database(), definitions);
    let history = collection::<Class>(store.database(), history);
    let current = collection::<Class>(store.database(), current);
    let mut session = store
        .database()
        .client()
        .start_session()
        .await
        .map_err(InsertError::Database)?;
    session
        .start_transaction()
        .write_concern(majority_write())
        .max_commit_time(DB_TIMEOUT)
        .and_run(
            (definitions, history, current, attributes, classes),
            |session, (definitions, history, current, attributes, classes)| {
                Box::pin(async move {
                    if !attributes.is_empty() {
                        definitions
                            .insert_many(*attributes)
                            .session(&mut *session)
                            .await?;
                    }
                    history.insert_many(*classes).session(&mut *session).await?;
                    current.insert_many(*classes).session(session).await?;
                    Ok(())
                })
            },
        )
        .await
        .map_err(Store::classify_insert)
}

pub(super) struct AttributeVisibility {
    pub(super) include_boolean: bool,
    pub(super) include_ranges: bool,
    pub(super) include_multi_select: bool,
}

impl AttributeVisibility {
    pub(super) const ALL: Self = Self {
        include_boolean: true,
        include_ranges: true,
        include_multi_select: true,
    };

    fn apply(&self, selector: &mut Document) {
        let excluded: Vec<_> = [
            (!self.include_boolean, "boolean"),
            (!self.include_multi_select, "multi_select"),
        ]
        .into_iter()
        .filter_map(|(exclude, kind)| exclude.then_some(kind))
        .collect();
        if !excluded.is_empty() {
            selector.insert("body.constraint.type", doc! { "$nin": excluded });
        }
        if !self.include_ranges {
            selector.insert("body.constraint.range", doc! { "$exists": false });
        }
    }
}

pub(super) async fn list<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    scope: Scope,
    name: Option<&str>,
    after: Option<Uuid>,
    limit: u8,
    visibility: AttributeVisibility,
) -> Result<(Vec<Record<T>>, Option<Uuid>)> {
    let mut selector = Store::scope_selector(scope);
    visibility.apply(&mut selector);
    let index = match name {
        Some(name) => {
            selector.insert("body.name", name);
            LIST_NAME_INDEX
        }
        None => LIST_ID_INDEX,
    };
    page(target, selector, index, after, limit.into()).await
}

pub(super) async fn resolve<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    scope: Scope,
    locale: Locale,
    term: &str,
    visibility: AttributeVisibility,
) -> Result<Vec<Record<T>>> {
    let mut selector = Store::scope_selector(scope);
    visibility.apply(&mut selector);
    // A single query deduplicates entries matching both branches and observes
    // each current class head in the same read.
    selector.insert(
        "$or",
        vec![
            doc! { "body.name": term },
            doc! { "localized_terms": locale.term_key(term) },
        ],
    );
    let mut cursor = target
        .find(selector)
        .sort(doc! { "id": 1 })
        .collation(Store::binary_collation())
        .max_time(DB_TIMEOUT)
        .limit(2)
        .await?;
    let mut rows = Vec::with_capacity(2);
    while cursor.advance().await? {
        rows.push(cursor.deserialize_current()?.supported()?);
    }
    Ok(rows)
}

pub(super) async fn list_assigned(
    store: &Store,
    scope: Scope,
    class: (Uuid, i32),
    filters: &CatalogFilter,
    after: Option<Uuid>,
    limit: u16,
) -> Result<(Vec<Record<Assignment>>, Option<Uuid>)> {
    let target = collection(store.database(), CURRENT_ASSIGNMENTS);
    let mut selector = assignment_selector(scope, class);
    let criteria = match filters {
        CatalogFilter::Contains { attribute, choice } => {
            selector.insert("multi_select_terms", membership_key(*attribute, choice));
            return page(&target, selector, MEMBERSHIP_INDEX, after, limit).await;
        }
        CatalogFilter::Criteria(criteria) => criteria,
    };
    let mut predicates = catalog_predicates(criteria)?;
    if criteria
        .iter()
        .any(|(_, predicate)| matches!(predicate, Predicate::Interval(_)))
    {
        // Walk only the scoped class revision in cursor order. Interval scans
        // can stop after limit + 1 matches without a blocking sort.
        selector.insert("$and", predicates);
        return page(&target, selector, CLASS_ARTICLES_INDEX, after, limit).await;
    }
    let index = match predicates.as_slice() {
        [] => CLASS_ARTICLES_INDEX,
        [criterion] => {
            selector.extend(criterion.clone());
            EXACT_ARTICLES_INDEX
        }
        _ => {
            // MongoDB can bound this multikey index by one exact slot. Probe
            // the remaining cursor range with capped counts to prefer a rare
            // or absent slot over a common one. Counts only guide the plan.
            let mut anchor = 0;
            let mut smallest = EXACT_ANCHOR_PROBE_LIMIT;
            for (position, predicate) in predicates.iter().enumerate() {
                let mut probe = selector.clone();
                probe.extend(predicate.clone());
                if let Some(after) = after {
                    probe.insert("id", doc! { "$gt": after.to_string() });
                }
                let count = target
                    .count_documents(probe)
                    .hint(Hint::Name(EXACT_ARTICLES_INDEX.to_owned()))
                    .collation(Store::binary_collation())
                    .limit(EXACT_ANCHOR_PROBE_LIMIT)
                    .max_time(DB_TIMEOUT)
                    .await?;
                if count < smallest {
                    smallest = count;
                    anchor = position;
                }
                if smallest == 0 {
                    break;
                }
            }
            predicates.swap(0, anchor);
            selector.insert("$and", predicates);
            EXACT_ARTICLES_INDEX
        }
    };
    page(&target, selector, index, after, limit).await
}

#[derive(Deserialize)]
pub(crate) struct AssignedRevision {
    revision: i32,
    schema_version: i32,
}

impl AssignedRevision {
    pub(super) fn supported_revision(self) -> Result<i32> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(mongodb::error::Error::custom(
                "Unsupported classification schema",
            ));
        }
        Ok(self.revision)
    }
}

fn filtered_selector(
    scope: Scope,
    class: (Uuid, i32),
    filters: &CatalogFilter,
) -> Result<Document> {
    let mut selector = assignment_selector(scope, class);
    match filters {
        CatalogFilter::Criteria(criteria) if !criteria.is_empty() => {
            selector.insert("$and", catalog_predicates(criteria)?);
        }
        CatalogFilter::Contains { attribute, choice } => {
            selector.insert("multi_select_terms", membership_key(*attribute, choice));
        }
        _ => {}
    }
    Ok(selector)
}

pub(super) fn assignment_lookup(
    scope: Scope,
    class: (Uuid, i32),
    filters: &CatalogFilter,
) -> Result<Document> {
    let selector = filtered_selector(scope, class, filters)?;
    // At most one head from the unique (scope, id) index. Apply all
    // facets to that same head before returning it to the search cursor.
    Ok(doc! { "$lookup": {
        "from": CURRENT_ASSIGNMENTS,
        "localField": "_id",
        "foreignField": "id",
        "pipeline": [
            doc! { "$match": selector },
            doc! { "$project": { "_id": 0, "revision": 1, "schema_version": 1 } },
        ],
        "as": "assignment",
    }})
}

fn assignment_selector(scope: Scope, class: (Uuid, i32)) -> Document {
    let mut selector = Store::scope_selector(scope);
    selector.extend(doc! { "body.class_id": class.0.to_string(), "body.class_revision": class.1 });
    selector
}

fn catalog_predicates(criteria: &[(Uuid, Predicate)]) -> Result<Vec<Document>> {
    criteria
        .iter()
        .map(|(attribute, predicate)| catalog_predicate(*attribute, predicate))
        .collect()
}

fn catalog_predicate(attribute: Uuid, predicate: &Predicate) -> Result<Document> {
    let mut slot = doc! { "attribute_id": attribute.to_string() };
    match predicate {
        Predicate::Exact(nominal) => {
            // Use the stored BSON representation and match every field in one slot.
            for (field, value) in to_document(nominal)? {
                slot.insert(format!("nominal.{field}"), value);
            }
        }
        Predicate::Interval(Interval::Integer { min, max }) => {
            let mut range = Document::new();
            if let Some(min) = min {
                range.insert("$gte", min);
            }
            if let Some(max) = max {
                range.insert("$lte", max);
            }
            slot.extend(doc! { "nominal.type": "integer", "nominal.value": range });
        }
        Predicate::Interval(Interval::Decimal { min, max, unit }) => {
            return decimal_interval_predicate(attribute, min.as_deref(), max.as_deref(), unit);
        }
    }
    Ok(doc! { "body.values": { "$elemMatch": slot } })
}

fn decimal_interval_predicate(
    attribute: Uuid,
    min: Option<&str>,
    max: Option<&str>,
    unit: &str,
) -> Result<Document> {
    // At most 18 whole and 6 fractional digits fit exactly in Decimal128.
    // Convert only the matching slot; the stored strings and equality index stay intact.
    let bound = |value: &str| {
        value
            .parse::<Decimal128>()
            .map_err(|_| mongodb::error::Error::custom("Invalid catalog interval bound"))
    };
    let mut within = vec![doc! { "$ne": ["$$value", null] }];
    if let Some(min) = min {
        within.push(doc! { "$gte": ["$$value", bound(min)?] });
    }
    if let Some(max) = max {
        within.push(doc! { "$lte": ["$$value", bound(max)?] });
    }
    Ok(doc! { "$expr": { "$anyElementTrue": [{ "$map": {
        "input": "$body.values",
        "as": "slot",
        "in": { "$cond": [
            { "$and": [
                { "$eq": ["$$slot.attribute_id", attribute.to_string()] },
                { "$eq": ["$$slot.nominal.type", "decimal"] },
                { "$eq": ["$$slot.nominal.unit", { "$literal": unit }] },
            ] },
            { "$let": {
                "vars": { "value": { "$convert": {
                    "input": "$$slot.nominal.value",
                    "to": "decimal",
                    "onError": null,
                    "onNull": null,
                } } },
                "in": { "$and": within },
            } },
            false,
        ] },
    } }] } })
}

async fn page<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    mut selector: Document,
    index: &str,
    after: Option<Uuid>,
    limit: u16,
) -> Result<(Vec<Record<T>>, Option<Uuid>)> {
    if let Some(after) = after {
        selector.insert("id", doc! { "$gt": after.to_string() });
    }
    let mut cursor = target
        .find(selector)
        .sort(doc! { "id": 1 })
        .collation(Store::binary_collation())
        .hint(Hint::Name(index.to_owned()))
        .max_time(DB_TIMEOUT)
        .limit(i64::from(limit) + 1)
        .await?;
    let limit = usize::from(limit);
    let mut rows = Vec::with_capacity(limit);
    while rows.len() < limit && cursor.advance().await? {
        rows.push(cursor.deserialize_current()?.supported()?);
    }
    let next_after = if rows.len() == limit && cursor.advance().await? {
        rows.last().map(|row| row.id)
    } else {
        None
    };
    Ok((rows, next_after))
}

pub(super) async fn read<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    scope: Scope,
    id: Uuid,
    revision: Option<i32>,
) -> Result<Option<Record<T>>> {
    let mut selector = Store::scope_selector(scope);
    selector.insert("id", id.to_string());
    if let Some(revision) = revision {
        selector.insert("revision", revision);
    }
    target
        .find_one(selector)
        .sort(doc! { "revision": -1 })
        .max_time(DB_TIMEOUT)
        .await?
        .map(Record::supported)
        .transpose()
}

pub(super) async fn attributes(
    store: &Store,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, Attribute>> {
    let definitions = definitions(store, scope, ids).await?;
    Ok(definitions
        .into_iter()
        .map(|(id, record)| (id, record.body))
        .collect())
}

/// Attribute definitions with their labels; a definition never gets a second revision.
pub(super) async fn definitions(
    store: &Store,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, Record<Attribute>>> {
    records(&collection(store.database(), ATTRIBUTES), scope, ids).await
}

/// The records with these IDs, from a collection with one row per ID.
pub(super) async fn records<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, Record<T>>> {
    let ids: Vec<_> = ids.map(|id| id.to_string()).collect();
    let mut selector = Store::scope_selector(scope);
    selector.insert("id", doc! { "$in": ids });
    let mut cursor = target.find(selector).max_time(DB_TIMEOUT).await?;
    let mut found = BTreeMap::new();
    while cursor.advance().await? {
        let record = cursor.deserialize_current()?.supported()?;
        found.insert(record.id, record);
    }
    Ok(found)
}

/// The technical data of these Articles on one line each: `Voltage: 400 V; Software: EPLAN`.
pub(crate) async fn technical_data(
    store: &Store,
    scope: Scope,
    articles: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, String>> {
    let current = collection::<Assignment>(store.database(), CURRENT_ASSIGNMENTS);
    let assigned = records(&current, scope, articles).await?;
    let known = attributes(
        store,
        scope,
        assigned
            .values()
            .flat_map(|record| record.body.written().map(|(id, _)| id)),
    )
    .await?;
    Ok(assigned
        .into_values()
        .map(|record| {
            let line: Vec<String> = record
                .body
                .written()
                .filter_map(|(id, value)| Some(format!("{}: {value}", known.get(&id)?.name)))
                .collect();
            (record.id, line.join("; "))
        })
        .filter(|(_, line)| !line.is_empty())
        .collect())
}

/// Counts the current assignments of one class revision that meet `filters`,
/// and summarizes their recorded values per attribute. One bounded read of the
/// scoped class index; nothing is cached or sampled.
/// How many Articles each class revision holds, keyed by class ID text and revision.
pub(super) async fn class_sizes(
    store: &Store,
    scope: Scope,
    classes: Vec<Uuid>,
) -> Result<HashMap<(String, i32), i64>> {
    let mut selector = Store::scope_selector(scope);
    let ids: Vec<String> = classes.iter().map(Uuid::to_string).collect();
    selector.insert("body.class_id", doc! { "$in": ids });
    let mut cursor = store
        .database()
        .collection::<Document>(CURRENT_ASSIGNMENTS)
        .aggregate(vec![
            doc! { "$match": selector },
            doc! { "$group": {
                "_id": { "class": "$body.class_id", "revision": "$body.class_revision" },
                "n": { "$sum": 1_i64 },
            } },
        ])
        .collation(Store::binary_collation())
        .hint(Hint::Name(CLASS_ARTICLES_INDEX.to_owned()))
        .max_time(DB_TIMEOUT)
        .await?;
    let mut sizes = HashMap::new();
    while cursor.advance().await? {
        let row = cursor.deserialize_current()?;
        let key = row
            .get_document("_id")
            .map_err(mongodb::error::Error::custom)?;
        if let (Ok(class), Ok(revision), Ok(n)) = (
            key.get_str("class"),
            key.get_i32("revision"),
            row.get_i64("n"),
        ) {
            sizes.insert((class.to_owned(), revision), n);
        }
    }
    Ok(sizes)
}

/// Keeps the order a person set for a class; the last one wins.
pub(super) async fn set_attribute_order<T: Serialize + Send + Sync>(
    store: &Store,
    scope: Scope,
    class: Uuid,
    order: T,
) -> Result<()> {
    let mut selector = Store::scope_selector(scope);
    selector.insert("id", class.to_string());
    collection::<T>(store.database(), ATTRIBUTE_ORDERS)
        .replace_one(selector, Record::new(scope, class, 1, order))
        .upsert(true)
        .await?;
    Ok(())
}

pub(super) async fn facet_counts(
    store: &Store,
    scope: Scope,
    class: (Uuid, i32),
    filters: &CatalogFilter,
) -> Result<Document> {
    let slot = || doc! { "$unwind": "$body.values" };
    let of_type =
        |types: Vec<&str>| doc! { "$match": { "body.values.nominal.type": { "$in": types } } };
    let attribute = "$body.values.attribute_id";
    let numeric = doc! { "$toDecimal": "$body.values.nominal.value" };
    let pipeline = vec![
        doc! { "$match": filtered_selector(scope, class, filters)? },
        doc! { "$facet": {
            "total": [ { "$count": "n" } ],
            "recorded": [
                slot(),
                { "$group": { "_id": attribute, "n": { "$sum": 1 } } },
            ],
            // How evenly the values spread: the sum of squared counts per attribute.
            "spread": [
                slot(),
                { "$group": {
                    "_id": { "a": attribute, "v": { "$ifNull": [
                        "$body.values.nominal.values", "$body.values.nominal.value",
                    ] } },
                    "n": { "$sum": 1 },
                } },
                { "$group": {
                    "_id": "$_id.a",
                    "n": { "$sum": { "$toLong": { "$multiply": ["$n", "$n"] } } },
                } },
            ],
            // The values themselves while there are few enough to choose from.
            "few": [
                slot(),
                of_type(vec!["text", "integer", "decimal"]),
                { "$group": {
                    "_id": { "a": attribute, "v": "$body.values.nominal.value" },
                    "n": { "$sum": 1 },
                } },
                { "$group": {
                    "_id": "$_id.a",
                    "values": { "$firstN": {
                        "input": { "v": "$_id.v", "n": "$n" }, "n": MAX_LISTED_VALUES + 1,
                    } },
                } },
            ],
            "scalar": [
                slot(),
                of_type(vec!["enum", "boolean"]),
                { "$group": {
                    "_id": { "a": attribute, "v": "$body.values.nominal.value" },
                    "n": { "$sum": 1 },
                } },
            ],
            "choices": [
                slot(),
                of_type(vec!["multi_select"]),
                { "$unwind": "$body.values.nominal.values" },
                { "$group": {
                    "_id": { "a": attribute, "v": "$body.values.nominal.values" },
                    "n": { "$sum": 1 },
                } },
            ],
            "numeric": [
                slot(),
                of_type(vec!["integer", "decimal"]),
                { "$group": {
                    "_id": attribute,
                    "min": { "$min": numeric.clone() },
                    "max": { "$max": numeric },
                } },
                { "$project": {
                    "min": { "$toString": "$min" },
                    "max": { "$toString": "$max" },
                } },
            ],
        } },
    ];
    let mut cursor = store
        .database()
        .collection::<Document>(CURRENT_ASSIGNMENTS)
        .aggregate(pipeline)
        .collation(Store::binary_collation())
        .hint(Hint::Name(CLASS_ARTICLES_INDEX.to_owned()))
        .allow_disk_use(false)
        .max_time(DB_TIMEOUT)
        .await?;
    if cursor.advance().await? {
        return cursor.deserialize_current();
    }
    Err(mongodb::error::Error::custom("Missing facet result"))
}
