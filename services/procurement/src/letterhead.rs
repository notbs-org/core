//! Take the letterhead from the Master Data company profile when a purchase order is issued.
//!
//! Procurement reads the current profile with the caller's own credentials and keeps one copy
//! per profile revision, as Sales does. The issued order records only the revision, so every
//! print renders the letterhead it was issued with, even after the profile changed.
use crate::{
    Scope,
    db::{DB_TIMEOUT, duplicate_key, majority_collection},
    supplier_invoices::Addressee,
};
use axum::http::{HeaderValue, StatusCode};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, Binary, doc, spec::BinarySubtype},
    options::IndexOptions,
};
use nabs_letter::Letterhead;
use nabs_owner_http::{Method, Request, Scope as OwnerScope, hyper_transport::Peer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROFILE_BYTES: usize = 64 * 1024;
const MAX_LOGO_BYTES: usize = 4 * 1024 * 1024;
const LETTERHEADS: &str = "letterheads";
const MAX_NAMES: i64 = 50;

#[derive(Deserialize)]
struct Profile {
    #[serde(flatten)]
    letterhead: Letterhead,
    #[serde(default)]
    logo: Option<Value>,
}

/// The company's names, without the logos kept beside them.
#[derive(Deserialize)]
struct Named {
    letterhead: Addressee,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    tenant_id: String,
    organization_id: String,
    revision: u32,
    letterhead: Letterhead,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logo: Option<Binary>,
}

/// The letterheads Procurement has printed with: one immutable copy per profile revision.
#[derive(Clone)]
pub(crate) struct Letterheads(Collection<Saved>);

fn filter(scope: Scope, revision: u32) -> bson::Document {
    doc! {
        "tenantId": scope.tenant_id.to_string(),
        "organizationId": scope.organization_id.to_string(),
        "revision": i64::from(revision),
    }
}

impl Letterheads {
    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        let letterheads = db.collection_with_options(LETTERHEADS, majority_collection());
        letterheads
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenantId": 1, "organizationId": 1, "revision": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| io::Error::other("Cannot initialize Procurement letterheads"))?;
        Ok(Self(letterheads))
    }

    /// The letterhead an order was issued with; orders issued without one print none.
    pub(crate) async fn printed(
        &self,
        scope: Scope,
        revision: Option<u32>,
    ) -> Result<Option<Letterhead>, StatusCode> {
        let Some(revision) = revision else {
            return Ok(None);
        };
        let saved = self
            .0
            .find_one(filter(scope, revision))
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            // A recorded revision is always kept before the order is issued.
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(Some(Letterhead {
            logo: saved.logo.map(|logo| logo.bytes),
            ..saved.letterhead
        }))
    }

    /// The names and VAT IDs the company has printed with, the current one first. `bearer` is
    /// who asks; without one, or when they may not read the profile, only what is kept counts.
    pub(crate) async fn addressees(
        &self,
        bearer: Option<&HeaderValue>,
        scope: Scope,
    ) -> Result<Vec<Addressee>, StatusCode> {
        if let Some(bearer) = bearer {
            // Keeps the current one; an invoice is taken in without it as well.
            let _ = self.current(bearer, scope).await;
        }
        let company = doc! {
            "tenantId": scope.tenant_id.to_string(),
            "organizationId": scope.organization_id.to_string(),
        };
        let kept: Vec<Named> = async {
            self.0
                .clone_with_type::<Named>()
                .find(company)
                .projection(doc! { "letterhead.legal_name": 1, "letterhead.vat_id": 1 })
                .sort(doc! { "revision": -1 })
                .limit(MAX_NAMES)
                .max_time(DB_TIMEOUT)
                .await?
                .try_collect()
                .await
        }
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(kept.into_iter().map(|named| named.letterhead).collect())
    }

    async fn has(&self, scope: Scope, revision: u32) -> Result<bool, StatusCode> {
        Ok(self
            .0
            .clone_with_type::<bson::Document>()
            .find_one(filter(scope, revision))
            .projection(doc! { "_id": 1 })
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .is_some())
    }

    /// Keeps the letterhead of its revision unless one is kept already; the first copy wins.
    async fn keep(&self, scope: Scope, letterhead: Letterhead) -> Result<(), StatusCode> {
        let revision = letterhead.revision;
        let saved = Saved {
            tenant_id: scope.tenant_id.to_string(),
            organization_id: scope.organization_id.to_string(),
            revision,
            logo: letterhead.logo.clone().map(|bytes| Binary {
                subtype: BinarySubtype::Generic,
                bytes,
            }),
            letterhead,
        };
        let document = bson::to_document(&saved).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        match self
            .0
            .update_one(filter(scope, revision), doc! { "$setOnInsert": document })
            .upsert(true)
            .await
        {
            Ok(_) => Ok(()),
            // A concurrent first issue with the same revision kept it.
            Err(error) if duplicate_key(&error) => Ok(()),
            Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    /// The current profile revision, kept for printing; `None` when no profile is set up.
    pub(crate) async fn current(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
    ) -> Result<Option<u32>, StatusCode> {
        let peer = Peer::new(
            crate::master_data::authority(),
            crate::master_data::authority(),
            TIMEOUT,
        )
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let owner = OwnerScope {
            tenant_id: scope.tenant_id,
            organization_id: scope.organization_id,
        };
        let get = |path: &str, query| Request {
            method: Method::Get,
            path: path.to_owned(),
            query,
            body: None,
        };
        let reply = peer
            .send(
                bearer,
                owner,
                get("/v1/company-profile", None),
                MAX_PROFILE_BYTES,
                &[200],
            )
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let profile: Profile = match reply.response.status {
            200 => reply
                .decode_no_store_json(MAX_PROFILE_BYTES)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            404 => return Ok(None),
            status => return Err(denied(status)),
        };
        let revision = profile.letterhead.revision;
        if self.has(scope, revision).await? {
            return Ok(Some(revision));
        }
        let mut letterhead = profile.letterhead;
        if profile.logo.is_some_and(|logo| !logo.is_null()) {
            let query = json!({ "revision": revision });
            let reply = peer
                .send(
                    bearer,
                    owner,
                    get("/v1/company-profile/logo", Some(query)),
                    MAX_LOGO_BYTES,
                    &[200],
                )
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            // 409: the profile changed in between; the caller retries the whole command.
            match reply.response.status {
                200 if !reply.response.body.is_empty() => {
                    letterhead.logo = Some(reply.response.body);
                }
                status => return Err(denied(status)),
            }
        }
        self.keep(scope, letterhead).await?;
        Ok(Some(revision))
    }
}

fn denied(status: u16) -> StatusCode {
    match status {
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
