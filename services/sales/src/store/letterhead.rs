//! Letterheads Sales has printed with: one immutable copy per company profile revision, so a
//! re-print of an issued document looks the same after the profile changed.
use super::{Store, scoped};
use crate::domain::{Letterhead, local};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, Binary, doc, spec::BinarySubtype},
    error::Error,
    options::{IndexOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Deserialize, Serialize)]
pub(super) struct SavedLetterhead {
    tenant_id: String,
    organization_id: String,
    revision: u32,
    letterhead: Letterhead,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logo: Option<Binary>,
}

pub(super) async fn open(db: &Database) -> Result<Collection<SavedLetterhead>, Error> {
    let letterheads = db.collection_with_options(
        "letterheads",
        mongodb::options::CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build(),
    );
    letterheads
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "revision": 1 })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(letterheads)
}

fn filter(scope: Scope, revision: u32) -> bson::Document {
    let mut filter = scoped(scope);
    filter.insert("revision", i64::from(revision));
    filter
}

impl Store {
    /// The letterhead of a company profile revision, as first kept.
    pub(crate) async fn letterhead(
        &self,
        scope: Scope,
        revision: u32,
    ) -> Result<Option<Letterhead>, Error> {
        Ok(self
            .letterheads
            .find_one(filter(scope, revision))
            .await?
            .map(|saved| {
                let mut letterhead = saved.letterhead;
                letterhead.logo = saved.logo.map(|logo| logo.bytes);
                letterhead
            }))
    }

    /// The letterhead a document was issued with; documents issued without one print none.
    pub(crate) async fn printed_letterhead(
        &self,
        scope: Scope,
        revision: Option<u32>,
    ) -> Result<Option<Letterhead>, Error> {
        let Some(revision) = revision else {
            return Ok(None);
        };
        match self.letterhead(scope, revision).await? {
            Some(letterhead) => Ok(Some(letterhead)),
            None => Err(Error::custom(
                "Sales letterhead missing for a printed revision",
            )),
        }
    }

    /// The date on the company's clocks: what is overdue or falls into this month goes by the
    /// day its papers carry.
    pub(crate) async fn company_today(&self, scope: Scope) -> Result<time::Date, Error> {
        Ok(self.company_now(scope).await?.date())
    }

    /// This moment on the company's clocks, by the address it last printed with.
    pub(crate) async fn company_now(&self, scope: Scope) -> Result<OffsetDateTime, Error> {
        let last = self
            .letterheads
            .clone_with_type::<bson::Document>()
            .find_one(scoped(scope))
            .projection(doc! { "_id": 0, "letterhead.address.country": 1 })
            .sort(doc! { "revision": -1 })
            .await?;
        let country = last.as_ref().and_then(|saved| {
            let letterhead = saved.get_document("letterhead").ok()?;
            letterhead
                .get_document("address")
                .ok()?
                .get_str("country")
                .ok()
        });
        Ok(local(OffsetDateTime::now_utc(), country))
    }

    pub(crate) async fn has_letterhead(&self, scope: Scope, revision: u32) -> Result<bool, Error> {
        Ok(self
            .letterheads
            .clone_with_type::<bson::Document>()
            .find_one(filter(scope, revision))
            .projection(doc! { "_id": 1 })
            .await?
            .is_some())
    }

    /// Keeps the letterhead of its revision unless one is kept already; the first copy wins.
    pub(crate) async fn keep_letterhead(
        &self,
        scope: Scope,
        letterhead: Letterhead,
    ) -> Result<(), Error> {
        let revision = letterhead.revision;
        let saved = SavedLetterhead {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            revision,
            logo: letterhead.logo.clone().map(|bytes| Binary {
                subtype: BinarySubtype::Generic,
                bytes,
            }),
            letterhead,
        };
        let document = bson::to_document(&saved).map_err(Error::custom)?;
        match self
            .letterheads
            .update_one(filter(scope, revision), doc! { "$setOnInsert": document })
            .upsert(true)
            .await
        {
            Ok(_) => Ok(()),
            // A concurrent first print of the same revision kept it.
            Err(error) if super::duplicate_key(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
}
