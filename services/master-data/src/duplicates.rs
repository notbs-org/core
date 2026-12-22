//! Likely duplicate Articles and partners, for a person to compare side by side.
//!
//! Nothing is changed here: the list only reads, and a person's "not a duplicate" is
//! remembered so the pair is not shown again. The heuristic is deliberately plain: two
//! records are a candidate when their names are the same once case, punctuation, word order
//! and legal forms are ignored, when their SKUs differ only in separators, when they carry the
//! same supplier article number, the same attribute values, or (partners) the same company mail
//! domain. Each candidate names the reasons it was found for.
use crate::{
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::{ATTRIBUTE_TEXT, Store, attribute_texts},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    options::IndexOptions,
};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    time::Duration,
};
use uuid::Uuid;

/// Records looked at per list; beyond this the answer says it is incomplete.
const MAX_RECORDS: i64 = 5000;
/// Candidates returned, most reasons first.
const MAX_CANDIDATES: usize = 100;
/// A bucket this large is a common word, not a duplicate.
const MAX_BUCKET: usize = 8;
/// A mail domain more partners than this share is a provider's or a group's, not one company's.
const MAX_DOMAIN: usize = 3;
const DB_TIMEOUT: Duration = Duration::from_secs(5);

/// Mail domains many unrelated people share; the same one says nothing about the company.
const SHARED_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "gmx.de",
    "gmx.net",
    "gmx.at",
    "web.de",
    "t-online.de",
    "outlook.com",
    "outlook.de",
    "hotmail.com",
    "hotmail.de",
    "live.com",
    "yahoo.com",
    "yahoo.de",
    "icloud.com",
    "me.com",
    "posteo.de",
    "mailbox.org",
    "mail.de",
    "freenet.de",
    "aol.com",
    "proton.me",
    "protonmail.com",
];

/// Words of a company name that say nothing about which company it is.
const LEGAL_FORMS: &[&str] = &[
    "gmbh",
    "mbh",
    "ag",
    "kg",
    "co",
    "ohg",
    "ug",
    "ek",
    "ev",
    "se",
    "gbr",
    "ltd",
    "inc",
    "llc",
    "sarl",
    "sa",
    "bv",
    "nv",
    "und",
    "and",
    "haftungsbeschrankt",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    SameName,
    SimilarName,
    SimilarSku,
    SameSupplierArticleNumber,
    SameAttributes,
    SameMailDomain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Article,
    Partner,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Article => "article",
            Self::Partner => "partner",
        }
    }
}

/// One record as a person compares it.
#[derive(Clone, Serialize)]
struct Record {
    id: Uuid,
    /// SKU or partner code.
    code: String,
    name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    facts: Vec<Fact>,
}

#[derive(Clone, Serialize)]
struct Fact {
    key: &'static str,
    value: String,
}

#[derive(Serialize)]
struct Candidate {
    /// Stable for the pair, whichever record comes first.
    id: Uuid,
    kind: &'static str,
    reasons: Vec<Reason>,
    records: [Record; 2],
}

#[derive(Serialize)]
struct Candidates {
    items: Vec<Candidate>,
    /// Records looked at.
    checked: usize,
    /// False when there were more records than were looked at.
    complete: bool,
}

/// What the heuristic compares, per record.
struct Keys {
    record: Record,
    name: String,
    exact: String,
    sku: Option<String>,
    supplier_number: Option<String>,
    attributes: Option<String>,
    domain: Option<String>,
}

/// Lowercase letters and digits of each word, umlauts folded, legal forms left out for
/// partners, sorted, so "Muster GmbH & Co. KG" and "muster kg" meet. Numbers keep their
/// decimals, order and repeats: "5 kW" is not "1,5 kW", and "20 x 2" is not "2 x 20".
fn name_key(name: &str, partner: bool) -> String {
    let characters: Vec<char> = name.to_lowercase().chars().collect();
    let digit = |index: Option<usize>| {
        index
            .and_then(|index| characters.get(index))
            .is_some_and(char::is_ascii_digit)
    };
    let folded: String = characters
        .iter()
        .enumerate()
        .map(|(index, c)| match c {
            'ä' => 'a',
            'ö' => 'o',
            'ü' => 'u',
            'ß' => 's',
            ',' | '.' if digit(index.checked_sub(1)) && digit(Some(index + 1)) => '.',
            c if c.is_alphanumeric() => *c,
            _ => ' ',
        })
        .collect();
    let (numbers, mut words): (Vec<&str>, Vec<&str>) = folded
        .split_whitespace()
        .filter(|word| !partner || !LEGAL_FORMS.contains(word))
        .partition(|word| word.chars().all(|c| c.is_ascii_digit() || c == '.'));
    words.sort_unstable();
    words.dedup();
    words.extend(numbers);
    words.join(" ")
}

/// Letters and digits only: `NM-1000` and `NM1000` are the same SKU to a person.
fn compact(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The company domain of a mail address in a contact text, unless many share it.
fn mail_domain(contact: &str) -> Option<String> {
    let word = contact
        .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';' | '(' | ')'))
        .find(|word| word.contains('@'))?;
    let domain = word
        .rsplit_once('@')?
        .1
        .trim_end_matches('.')
        .to_lowercase();
    (domain.contains('.') && !SHARED_DOMAINS.contains(&domain.as_str())).then_some(domain)
}

fn pair_id(left: Uuid, right: Uuid) -> Uuid {
    Uuid::from_u128(left.as_u128() ^ right.as_u128())
}

fn pair_key(left: Uuid, right: Uuid) -> String {
    let (a, b) = if left < right {
        (left, right)
    } else {
        (right, left)
    };
    format!("{a}|{b}")
}

/// The candidate pairs of a set of records, by the keys they share.
fn candidates(kind: Kind, records: &[Keys], dismissed: &HashSet<String>) -> Vec<Candidate> {
    let mut reasons: BTreeMap<(usize, usize), BTreeSet<Reason>> = BTreeMap::new();
    let mut bucket = |reason: Reason, key: fn(&Keys) -> Option<&str>| {
        let most = match reason {
            Reason::SameMailDomain => MAX_DOMAIN,
            _ => MAX_BUCKET,
        };
        let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (index, record) in records.iter().enumerate() {
            if let Some(value) = key(record).filter(|value| !value.is_empty()) {
                groups.entry(value).or_default().push(index);
            }
        }
        for members in groups.values().filter(|members| members.len() <= most) {
            for (position, left) in members.iter().enumerate() {
                for right in &members[position + 1..] {
                    reasons.entry((*left, *right)).or_default().insert(reason);
                }
            }
        }
    };
    bucket(Reason::SameName, |keys| Some(keys.exact.as_str()));
    bucket(Reason::SimilarName, |keys| Some(keys.name.as_str()));
    bucket(Reason::SimilarSku, |keys| keys.sku.as_deref());
    bucket(Reason::SameSupplierArticleNumber, |keys| {
        keys.supplier_number.as_deref()
    });
    bucket(Reason::SameAttributes, |keys| keys.attributes.as_deref());
    bucket(Reason::SameMailDomain, |keys| keys.domain.as_deref());
    let mut found: Vec<Candidate> = reasons
        .into_iter()
        .filter_map(|((left, right), reasons)| {
            let (left, right) = (&records[left].record, &records[right].record);
            if dismissed.contains(&pair_key(left.id, right.id)) {
                return None;
            }
            let mut reasons: Vec<Reason> = reasons.into_iter().collect();
            // The same name is also a similar one; say the stronger.
            if reasons.contains(&Reason::SameName) {
                reasons.retain(|reason| *reason != Reason::SimilarName);
            }
            Some(Candidate {
                id: pair_id(left.id, right.id),
                kind: kind.as_str(),
                reasons,
                records: [left.clone(), right.clone()],
            })
        })
        .collect();
    found.sort_by(|a, b| {
        b.reasons
            .len()
            .cmp(&a.reasons.len())
            .then_with(|| a.records[0].name.cmp(&b.records[0].name))
            .then_with(|| a.id.cmp(&b.id))
    });
    found.truncate(MAX_CANDIDATES);
    found
}

fn dismissals(database: &Database) -> Collection<Document> {
    database.collection("duplicate_dismissals")
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    dismissals(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id": 1, "organization_id": 1, "kind": 1, "pair": 1})
                .options(
                    IndexOptions::builder()
                        .name("duplicate_dismissal_scope_pair_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

async fn dismissed(
    store: &Store,
    scope: Scope,
    kind: Kind,
) -> mongodb::error::Result<HashSet<String>> {
    let mut cursor = dismissals(store.database())
        .find(doc! {
            "tenant_id": scope.tenant.to_string(),
            "organization_id": scope.organization.to_string(),
            "kind": kind.as_str(),
        })
        .projection(doc! {"pair": 1})
        .max_time(DB_TIMEOUT)
        .await?;
    let mut pairs = HashSet::new();
    while cursor.advance().await? {
        if let Ok(pair) = cursor.current().get_str("pair") {
            pairs.insert(pair.to_owned());
        }
    }
    Ok(pairs)
}

fn uuid_of(row: &Document, key: &str) -> Option<Uuid> {
    row.get_str(key)
        .ok()
        .and_then(|id| Uuid::try_parse(id).ok())
}

fn text_at(row: &Document, path: &[&str]) -> Option<String> {
    let (last, parents) = path.split_last()?;
    let mut current = row;
    for key in parents {
        current = current.get_document(key).ok()?;
    }
    current.get_str(last).ok().map(str::to_owned)
}

fn article_keys(row: &Document) -> Option<Keys> {
    let id = uuid_of(row, "_id")?;
    let sku = row.get_str("sku").ok()?.to_owned();
    let name = row.get_str("name").ok()?.to_owned();
    let supplier = text_at(
        row,
        &[
            "commercial",
            "preferred_supplier",
            "supplier_article_number",
        ],
    );
    let mut attributes = attribute_texts(row);
    attributes.sort();
    attributes.dedup();
    let mut facts = Vec::new();
    if let Some(number) = &supplier {
        facts.push(Fact {
            key: "supplier_article_number",
            value: number.clone(),
        });
    }
    if !attributes.is_empty() {
        facts.push(Fact {
            key: "attributes",
            value: attributes.join(", "),
        });
    }
    Some(Keys {
        name: name_key(&name, false),
        exact: name.trim().to_lowercase(),
        sku: Some(compact(&sku)),
        supplier_number: supplier.as_deref().map(compact),
        // Two values or more: a single shared value (a colour) is common.
        attributes: (attributes.len() >= 2).then(|| attributes.join("\u{1f}").to_lowercase()),
        domain: None,
        record: Record {
            id,
            code: sku,
            name,
            facts,
        },
    })
}

fn partner_keys(row: &Document) -> Option<Keys> {
    let id = uuid_of(row, "_id")?;
    let code = row.get_str("code").ok()?.to_owned();
    let name = row.get_str("name").ok()?.to_owned();
    let contact = text_at(row, &["profile", "contact"]);
    let city = text_at(row, &["profile", "address", "city"]);
    let roles: Vec<String> = row
        .get_array("roles")
        .map(|roles| {
            roles
                .iter()
                .filter_map(|role| role.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut facts = Vec::new();
    if !roles.is_empty() {
        facts.push(Fact {
            key: "roles",
            value: roles.join(", "),
        });
    }
    if let Some(contact) = &contact {
        facts.push(Fact {
            key: "contact",
            value: contact.clone(),
        });
    }
    if let Some(city) = city {
        facts.push(Fact {
            key: "city",
            value: city,
        });
    }
    Some(Keys {
        name: name_key(&name, true),
        exact: name.trim().to_lowercase(),
        sku: None,
        supplier_number: None,
        attributes: None,
        domain: contact.as_deref().and_then(mail_domain),
        record: Record {
            id,
            code,
            name,
            facts,
        },
    })
}

async fn load(
    store: &Store,
    scope: Scope,
    kind: Kind,
) -> mongodb::error::Result<(Vec<Keys>, bool)> {
    let (collection, projection) = match kind {
        Kind::Article => (
            store.articles().clone_with_type::<Document>(),
            doc! {"sku": 1, "name": 1, "commercial.preferred_supplier": 1, ATTRIBUTE_TEXT: 1, "management.lifecycle": 1},
        ),
        Kind::Partner => (
            store.database().collection::<Document>("partners"),
            doc! {"code": 1, "name": 1, "roles": 1, "profile.contact": 1, "profile.address.city": 1},
        ),
    };
    // A merged duplicate (an obsolete Article, a merged partner) is no candidate any more.
    let mut selector = Store::scope_selector(scope);
    match kind {
        Kind::Article => selector.insert("management.lifecycle", doc! {"$ne": "obsolete"}),
        Kind::Partner => selector.insert("merged_into", doc! {"$exists": false}),
    };
    let mut cursor = collection
        .find(selector)
        .projection(projection)
        .limit(MAX_RECORDS + 1)
        .max_time(DB_TIMEOUT)
        .await?;
    let mut records = Vec::new();
    let mut complete = true;
    while cursor.advance().await? {
        if records.len() as i64 == MAX_RECORDS {
            complete = false;
            break;
        }
        let row: Document = cursor.deserialize_current()?;
        let keys = match kind {
            Kind::Article => article_keys(&row),
            Kind::Partner => partner_keys(&row),
        };
        records.extend(keys);
    }
    Ok((records, complete))
}

async fn list(store: &Store, scope: Scope, kind: Kind) -> Response {
    let (records, ignored) = tokio::join!(load(store, scope, kind), dismissed(store, scope, kind));
    let ((records, complete), ignored) = match (records, ignored) {
        (Ok(records), Ok(ignored)) => (records, ignored),
        (Err(error), _) | (_, Err(error)) => return unavailable("list_duplicates", error),
    };
    Json(Candidates {
        items: candidates(kind, &records, &ignored),
        checked: records.len(),
        complete,
    })
    .into_response()
}

async fn articles(State(store): State<Store>, Extension(scope): Extension<Scope>) -> Response {
    list(&store, scope, Kind::Article).await
}

async fn partners(State(store): State<Store>, Extension(scope): Extension<Scope>) -> Response {
    list(&store, scope, Kind::Partner).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dismissal {
    left_id: Uuid,
    right_id: Uuid,
}

async fn dismiss(
    store: &Store,
    scope: Scope,
    kind: Kind,
    body: Result<Json<Dismissal>, JsonRejection>,
) -> Response {
    let Json(dismissal) = match body {
        Ok(body) => body,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    if dismissal.left_id == dismissal.right_id
        || dismissal.left_id.is_nil()
        || dismissal.right_id.is_nil()
    {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Name two different records",
        );
    }
    let pair = pair_key(dismissal.left_id, dismissal.right_id);
    let selector = doc! {
        "tenant_id": scope.tenant.to_string(),
        "organization_id": scope.organization.to_string(),
        "kind": kind.as_str(),
        "pair": &pair,
    };
    let result = dismissals(store.database())
        .update_one(
            selector,
            doc! {"$setOnInsert": {
                "recorded_by": scope.actor.to_string(),
                "recorded_at": DateTime::now(),
            }},
        )
        .upsert(true)
        .await;
    match result {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable("dismiss_duplicate", error),
    }
}

async fn dismiss_articles(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Dismissal>, JsonRejection>,
) -> Response {
    dismiss(&store, scope, Kind::Article, body).await
}

async fn dismiss_partners(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Dismissal>, JsonRejection>,
) -> Response {
    dismiss(&store, scope, Kind::Partner, body).await
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/articles:duplicates",
            get(articles).layer(permit("master-data.article.read")),
        )
        .route(
            "/v1/articles:dismiss-duplicate",
            post(dismiss_articles)
                .layer(DefaultBodyLimit::max(1024))
                .layer(permit("master-data.article.register")),
        )
        .route(
            "/v1/partners:duplicates",
            get(partners).layer(permit("master-data.partner.read")),
        )
        .route(
            "/v1/partners:dismiss-duplicate",
            post(dismiss_partners)
                .layer(DefaultBodyLimit::max(1024))
                .layer(permit("master-data.partner.register")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn article(id: u128, sku: &str, name: &str, supplier: Option<&str>) -> Keys {
        let mut row = doc! {"_id": Uuid::from_u128(id).to_string(), "sku": sku, "name": name};
        if let Some(number) = supplier {
            row.insert(
                "commercial",
                doc! {"preferred_supplier": {"supplier_article_number": number}},
            );
        }
        article_keys(&row).unwrap()
    }

    fn partner(id: u128, name: &str, contact: &str) -> Keys {
        partner_keys(&doc! {
            "_id": Uuid::from_u128(id).to_string(), "code": format!("K-{id}"), "name": name,
            "roles": ["customer"], "profile": {"contact": contact},
        })
        .unwrap()
    }

    #[test]
    fn articles_meet_by_name_sku_and_supplier_number() {
        let records = vec![
            article(1, "NM-1000", "Normmotor 1 kW", Some("LG-20/7")),
            article(2, "NM1000", "normmotor  1 KW", None),
            article(3, "PRT-1", "Ventil", Some("LG 20 7")),
            article(4, "PRT-2", "Schlauch", None),
        ];
        let found = candidates(Kind::Article, &records, &HashSet::new());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].reasons, [Reason::SimilarName, Reason::SimilarSku]);
        assert_eq!(found[1].reasons, [Reason::SameSupplierArticleNumber]);
        let ignored = HashSet::from([pair_key(Uuid::from_u128(2), Uuid::from_u128(1))]);
        assert_eq!(candidates(Kind::Article, &records, &ignored).len(), 1);
    }

    #[test]
    fn numbers_in_a_name_tell_articles_apart() {
        let key = |name| name_key(name, false);
        for (left, right) in [
            (
                "Servoantrieb 5 kW 3000 1/min",
                "Servoantrieb 1,5 kW 3000 1/min",
            ),
            ("Rohr 20 x 2", "Rohr 2 x 20"),
            ("Blech 10 x 10 x 5", "Blech 10 x 5 x 5"),
        ] {
            assert_ne!(key(left), key(right), "{left}");
        }
        assert_eq!(key("Servoantrieb 1,5 kW"), key("servoantrieb 1.5 KW"));
    }

    #[test]
    fn partners_meet_by_name_without_legal_form_and_company_domain() {
        let records = vec![
            partner(1, "Muster GmbH & Co. KG", "Eva Muster <eva@muster.example>"),
            partner(2, "Muster KG", "einkauf@other.example"),
            partner(3, "Anders AG", "ben@muster.example"),
            partner(4, "Privat A", "a@gmail.com"),
            partner(5, "Privat B", "b@gmail.com"),
        ];
        let found = candidates(Kind::Partner, &records, &HashSet::new());
        let reasons: Vec<_> = found.iter().map(|c| c.reasons.clone()).collect();
        assert_eq!(
            reasons,
            [vec![Reason::SameMailDomain], vec![Reason::SimilarName]]
        );
        assert_eq!(found[1].id, pair_id(Uuid::from_u128(2), Uuid::from_u128(1)));
    }

    #[test]
    fn a_domain_many_partners_share_is_no_reason() {
        let mut records: Vec<_> = ["Buchvertrieb", "Kartenverlag", "Papierhof"]
            .iter()
            .zip(1..)
            .map(|(name, id)| partner(id, name, "post@sammel.example"))
            .collect();
        let pairs = |records: &[Keys]| candidates(Kind::Partner, records, &HashSet::new()).len();
        assert_eq!(pairs(&records), 3);
        records.push(partner(4, "Papierhof GmbH", "post@sammel.example"));
        assert_eq!(pairs(&records), 1);
    }
}
