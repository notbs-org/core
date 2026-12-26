use super::{
    SavedOrder, Sequence, Store, duplicate_key, issued::Paper, older, order_filter, scoped,
    scoped_ids,
};
use crate::{
    domain::{
        Draft, OfferInput, Prospect, QuotationSource, QuotedOffer, Replaced, end_of,
        valid_delivery_date, whole_day,
    },
    quotation::{
        Change, Conversion, ConversionView, ConvertQuotation, CustomerDecision, Decision,
        DraftVersion, Issuance, Quotation, Status, UsedText, VersionStatus, VersionSummary,
    },
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::Error,
    options::{CollectionOptions, IndexOptions, ReadConcern, ReturnDocument, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// How long a new quotation is valid, as the command says it.
pub(crate) enum Validity {
    /// Through this day, `YYYY-MM-DD`.
    Day(String),
    /// At least until this moment; the quotation is valid through the day it falls on.
    Until(OffsetDateTime),
}

/// Which issued quotations a list selects by number.
pub(crate) enum NumberFilter {
    /// The one quotation with this canonical number.
    Exact(String),
    /// Quotations whose canonical number starts with this (validated: `S`, `Q`, `-`, digits).
    Prefix(String),
    /// Quotations waiting for a step, not a number filter.
    Pending(Pending),
}

/// A step a quotation waits for.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Pending {
    /// A draft to issue.
    Issue,
    /// Issued, the customer has not decided yet: to follow up.
    Answer,
    /// Accepted by the customer, not turned into an order yet.
    Convert,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedQuotation {
    schema_version: u32,
    tenant_id: String,
    organization_id: String,
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    created_by: String,
    created_at: String,
    updated_at: String,
    revision: u32,
    /// Started as a calculation and no offer was written from it yet: only who may calculate
    /// knows of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    calculation_only: bool,
    original_input: OfferInput,
    original_offer: QuotedOffer,
    /// The offer of `version`: the draft before the first issue, then the version issued last.
    offer: QuotedOffer,
    #[serde(default = "first_version")]
    version: u32,
    /// The next version while it is written; the version issued last stays the valid offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft: Option<DraftVersion>,
    /// The versions that were issued before and replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<ReplacedVersion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issuance: Option<Issuance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<CustomerDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversion: Option<SavedConversion>,
}

fn first_version() -> u32 {
    1
}

/// An issued version another one replaced, for the list of versions and the timeline.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ReplacedVersion {
    version: u32,
    total: nabs_values::Money,
    issuance: Issuance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision: Option<CustomerDecision>,
}

/// A replaced version with its frozen offer, as it was issued.
#[derive(Deserialize, Serialize)]
pub(crate) struct ArchivedVersion {
    tenant_id: String,
    organization_id: String,
    #[serde(with = "uuid::serde::hyphenated")]
    quotation_id: Uuid,
    pub version: u32,
    pub offer: QuotedOffer,
    pub issuance: Issuance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<CustomerDecision>,
}

impl ArchivedVersion {
    pub(super) fn owner(&self) -> Option<Scope> {
        scoped_ids(&self.tenant_id, &self.organization_id)
    }

    pub(crate) fn paper(&self) -> Paper<'_> {
        Paper::Quotation {
            id: self.quotation_id,
            version: self.version,
            issuance: &self.issuance,
            offer: &self.offer,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct SavedConversion {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    expected_revision: u32,
    converted_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converted_by_name: Option<String>,
    converted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
}

impl SavedQuotation {
    pub(crate) fn can_edit(&self, revision: u32) -> bool {
        self.working().is_some() && self.revision == revision
    }

    /// The version that is written now and its offer: the first draft, or the next version.
    pub(crate) fn working(&self) -> Option<(u32, &QuotedOffer)> {
        match (&self.draft, &self.issuance) {
            (Some(draft), _) => Some((draft.version, &draft.offer)),
            (None, None) => Some((self.version, &self.offer)),
            (None, Some(_)) => None,
        }
    }

    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn calculation_only(&self) -> bool {
        self.calculation_only
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }

    /// A later version keeps the customer the first was issued to.
    pub(crate) fn may_address(&self, customer: Option<Uuid>) -> bool {
        self.draft.is_none() || self.offer.customer().map(Prospect::id) == customer
    }

    pub(crate) fn offer(&self) -> &QuotedOffer {
        &self.offer
    }

    pub(crate) fn number(&self) -> Option<&str> {
        Some(self.issuance.as_ref()?.quotation_number.as_str())
    }

    /// Whether a version of the quotation has this number: a replaced, the current or the next.
    pub(crate) fn has_version(&self, version: u32) -> bool {
        version > 0
            && (version <= self.version
                || self
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.version == version))
    }

    /// Every version, the newest first.
    pub(crate) fn versions(&self, now: OffsetDateTime) -> Result<Vec<VersionSummary>, Error> {
        let mut versions = Vec::with_capacity(self.history.len() + 2);
        if let Some(draft) = &self.draft {
            versions.push(VersionSummary {
                version: draft.version,
                status: VersionStatus::Draft,
                total: *draft.offer.total_amount(),
                issuance: None,
                decision: None,
            });
        }
        versions.push(VersionSummary {
            version: self.version,
            status: self.status(now)?.into(),
            total: *self.offer.total_amount(),
            issuance: self.issuance.clone(),
            decision: self.decision.clone(),
        });
        versions.extend(self.history.iter().rev().map(|old| VersionSummary {
            version: old.version,
            status: VersionStatus::Replaced,
            total: old.total,
            issuance: Some(old.issuance.clone()),
            decision: old.decision.clone(),
        }));
        Ok(versions)
    }

    fn status(&self, now: OffsetDateTime) -> Result<Status, Error> {
        if let Some(decision) = &self.decision {
            return Ok(match decision.outcome {
                Decision::Accepted => Status::Accepted,
                Decision::Declined => Status::Declined,
            });
        }
        let Some(issuance) = &self.issuance else {
            return Ok(Status::Draft);
        };
        let deadline =
            OffsetDateTime::parse(&issuance.valid_until, &Rfc3339).map_err(Error::custom)?;
        Ok(if now < deadline {
            Status::Issued
        } else {
            Status::Expired
        })
    }

    pub(crate) fn view(self, now: OffsetDateTime) -> Result<Quotation, Error> {
        Ok(Quotation {
            status: self.status(now)?,
            id: self.id,
            revision: self.revision,
            created_at: self.created_at,
            updated_at: self.updated_at,
            calculation_only: self.calculation_only,
            offer: self.offer,
            version: self.version,
            draft: self.draft,
            issuance: self.issuance,
            decision: self.decision,
            conversion: self.conversion.map(|saved| ConversionView {
                order_id: saved.order_id,
                converted_at: saved.converted_at,
                converted_by: saved.converted_by,
                converted_by_name: saved.converted_by_name,
            }),
            tags: None,
        })
    }

    /// The quotation's own timeline: drafted, issued, the customer's decision and the order it
    /// became, with the quotation PDF once issued.
    pub(crate) fn timeline(&self) -> nabs_record_file::Timeline {
        use super::timeline::{ORDER, QUOTATION, path};
        use nabs_record_file::{Attachment, Entry, Link, RecordRef, Severity, Source, Timeline};
        let number = self.issuance.as_ref().map(|i| i.quotation_number.clone());
        let record = RecordRef::new(QUOTATION, self.id, number.as_deref());
        let mut timeline = Timeline::new(record.clone());
        let customer = self.offer.customer().map(Prospect::name);
        let (key, text) = match customer {
            Some(name) => (
                "sales-quotation.created",
                format!("Quotation drafted for {name}"),
            ),
            None => (
                "sales-quotation.created-without-customer",
                "Quotation drafted, customer still open".to_owned(),
            ),
        };
        let mut created = Entry::new(
            &record,
            "created",
            &self.created_at,
            Source::User,
            key,
            text,
        )
        .by(Some(&self.created_by), None);
        if let Some(name) = customer {
            created = created.param("customer", name);
        }
        timeline.entries.push(created);
        let issued = self
            .history
            .iter()
            .map(|old| (old.version, &old.issuance))
            .chain(
                self.issuance
                    .iter()
                    .map(|issuance| (self.version, issuance)),
            );
        for (version, issuance) in issued {
            let number = &issuance.quotation_number;
            // The first version reads as a quotation without versions does.
            let (step, key, text, href) = if version == 1 {
                (
                    "issued".to_owned(),
                    "sales-quotation.issued",
                    format!(
                        "Quotation {number} issued, valid until {}",
                        issuance.valid_through
                    ),
                    if self.version == 1 {
                        format!("/v1/sales/quotations/{}/pdf", self.id)
                    } else {
                        format!("/v1/sales/quotations/{}/versions/1/pdf", self.id)
                    },
                )
            } else {
                (
                    format!("issued:{version}"),
                    "sales-quotation.version-issued",
                    format!(
                        "Version {version} of quotation {number} issued, valid until {}",
                        issuance.valid_through
                    ),
                    format!("/v1/sales/quotations/{}/versions/{version}/pdf", self.id),
                )
            };
            timeline.entries.push(
                Entry::new(&record, &step, &issuance.issued_at, Source::User, key, text)
                    .by(
                        Some(&issuance.issued_by),
                        issuance.issued_by_name.as_deref(),
                    )
                    .param("number", number)
                    .param("valid_until", &issuance.valid_through)
                    .param("version", version.to_string())
                    .attach(Attachment {
                        name: format!("{number}.pdf"),
                        media_type: "application/pdf".to_owned(),
                        href: Some(href),
                        document_id: None,
                    }),
            );
        }
        // A replaced version keeps what the customer said to it.
        let decided = self
            .history
            .iter()
            .map(|old| (old.version, &old.decision))
            .chain([(self.version, &self.decision)]);
        for (version, decision) in decided {
            let Some(decision) = decision else { continue };
            let step = if version == 1 {
                "decided".to_owned()
            } else {
                format!("decided:{version}")
            };
            let (key, text, severity) = match decision.outcome {
                Decision::Accepted => (
                    "sales-quotation.accepted",
                    "Customer accepted the quotation",
                    Severity::Info,
                ),
                Decision::Declined => (
                    "sales-quotation.declined",
                    "Customer declined the quotation",
                    Severity::Warning,
                ),
            };
            timeline.entries.push(
                Entry::new(
                    &record,
                    &step,
                    &decision.decided_at,
                    Source::User,
                    key,
                    text,
                )
                .by(
                    Some(&decision.recorded_by),
                    decision.recorded_by_name.as_deref(),
                )
                .severity(severity),
            );
        }
        if let Some(conversion) = &self.conversion {
            let order = RecordRef::new(ORDER, conversion.order_id, None);
            timeline.entries.push(
                Entry::new(
                    &record,
                    "converted",
                    &conversion.converted_at,
                    Source::User,
                    "sales-quotation.converted",
                    "Quotation turned into an order",
                )
                .by(
                    Some(&conversion.converted_by),
                    conversion.converted_by_name.as_deref(),
                )
                .refer(order.clone()),
            );
            timeline.links.push(Link {
                record: order,
                state: None,
                timeline: path(ORDER, conversion.order_id),
            });
        }
        timeline
    }

    /// The quotation as a link from its order, with its state word.
    pub(crate) fn state(&self, now: OffsetDateTime) -> &'static str {
        match self.status(now) {
            Ok(Status::Draft) => "draft",
            Ok(Status::Issued) => "issued",
            Ok(Status::Expired) => "expired",
            Ok(Status::Accepted) => "accepted",
            Ok(Status::Declined) => "declined",
            Err(_) => "unknown",
        }
    }

    pub(super) fn owner(&self) -> Option<Scope> {
        scoped_ids(&self.tenant_id, &self.organization_id)
    }

    /// The printed quotation of the version issued last; a first draft has none.
    pub(crate) fn paper(&self) -> Option<Paper<'_>> {
        Some(Paper::Quotation {
            id: self.id,
            version: self.version,
            issuance: self.issuance.as_ref()?,
            offer: &self.offer,
        })
    }

    /// A repeated decision by the same actor at the same expected revision.
    fn decision_replay(&self, scope: Scope, revision: u32, outcome: Decision) -> bool {
        self.decision.as_ref().is_some_and(|decision| {
            decision.outcome == outcome
                && decision.recorded_by == scope.actor.to_string()
                && revision.checked_add(1) == Some(decision.revision)
        })
    }

    pub(crate) fn create_retry(self, scope: Scope, input: &OfferInput) -> Option<Quotation> {
        (self.created_by == scope.actor.to_string() && &self.original_input == input).then(|| {
            Quotation {
                id: self.id,
                revision: 1,
                status: Status::Draft,
                updated_at: self.created_at.clone(),
                created_at: self.created_at,
                calculation_only: self.calculation_only,
                offer: self.original_offer,
                version: 1,
                draft: None,
                issuance: None,
                decision: None,
                conversion: None,
                tags: None,
            }
        })
    }
}

/// Where replaced versions are kept, so lists of quotations stay small.
const ARCHIVE: &str = "quotation_versions";

pub(super) async fn open(
    db: &Database,
) -> Result<(Collection<SavedQuotation>, Collection<Sequence>), Error> {
    let options = CollectionOptions::builder()
        .read_concern(ReadConcern::majority())
        .write_concern(WriteConcern::majority())
        .build();
    let quotations = db.collection_with_options("quotations", options.clone());
    quotations
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "id": 1 })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    quotations
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "issuance.quotation_number": 1 })
                .options(
                    IndexOptions::builder()
                        .unique(true)
                        .partial_filter_expression(
                            doc! { "issuance.quotation_number": { "$exists": true } },
                        )
                        .build(),
                )
                .build(),
        )
        .await?;
    quotations
        .create_index(super::newest_first("created_at", "id"))
        .await?;
    // The last texts of an article's lines.
    quotations
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "tenant_id": 1, "organization_id": 1, "offer.lines.sku": 1, "updated_at": -1,
                })
                .build(),
        )
        .await?;
    super::calculation::open(db).await?;
    db.collection::<ArchivedVersion>(ARCHIVE)
        .create_index(
            IndexModel::builder()
                .keys(
                    doc! { "tenant_id": 1, "organization_id": 1, "quotation_id": 1, "version": 1 },
                )
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok((
        quotations,
        db.collection_with_options("quotation_sequences", options),
    ))
}

fn filter(scope: Scope, id: Uuid) -> Document {
    let mut filter = scoped(scope);
    filter.insert("id", id.to_string());
    filter
}

fn revision_filter(scope: Scope, id: Uuid, revision: u32) -> Document {
    let mut filter = filter(scope, id);
    filter.insert("revision", i64::from(revision));
    filter
}

fn next_revision(revision: u32) -> Result<u32, Error> {
    revision
        .checked_add(1)
        .ok_or_else(|| Error::custom("Sales quotation revision exhausted"))
}

fn timestamp(value: OffsetDateTime) -> Result<String, Error> {
    value.format(&Rfc3339).map_err(Error::custom)
}

fn document<T: Serialize>(value: &T) -> Result<Document, Error> {
    bson::to_document(value).map_err(Error::custom)
}

impl Store {
    pub(crate) async fn get_quotation(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> Result<Option<SavedQuotation>, Error> {
        self.quotations.find_one(filter(scope, id)).await
    }

    pub(crate) async fn quotation_by_number(
        &self,
        scope: Scope,
        number: &str,
    ) -> Result<Option<SavedQuotation>, Error> {
        let mut filter = scoped(scope);
        filter.insert("issuance.quotation_number", number);
        self.quotations.find_one(filter).await
    }

    pub(crate) async fn insert_quotation(
        &self,
        scope: Scope,
        id: Uuid,
        (input, offer): (&OfferInput, QuotedOffer),
        calculation_only: bool,
    ) -> Result<Option<Quotation>, Error> {
        let now = OffsetDateTime::now_utc();
        let recorded_at = timestamp(now)?;
        let saved = SavedQuotation {
            schema_version: 2,
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            id,
            created_by: scope.actor.to_string(),
            created_at: recorded_at.clone(),
            updated_at: recorded_at,
            revision: 1,
            calculation_only,
            original_input: input.clone(),
            original_offer: offer.clone(),
            offer,
            version: 1,
            draft: None,
            history: Vec::new(),
            issuance: None,
            decision: None,
            conversion: None,
        };
        match self.quotations.insert_one(&saved).await {
            Ok(_) => saved.view(now).map(Some),
            Err(error) if duplicate_key(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Only issued offers still awaiting a decision, evaluated at one instant.
    pub(crate) async fn open_quotations(
        &self,
        scope: Scope,
        now: OffsetDateTime,
    ) -> Result<(Vec<Quotation>, u64), Error> {
        let mut filter = scoped(scope);
        filter.insert("issuance", doc! {"$exists": true});
        filter.insert("decision", doc! {"$exists": false});
        let mut cursor = self
            .quotations
            .find(filter)
            .sort(doc! {"issuance.quotation_number": -1})
            .await?;
        let mut items = Vec::new();
        let mut total = 0;
        while cursor.advance().await? {
            let quote = cursor.deserialize_current()?.view(now)?;
            if quote.status == Status::Issued {
                total += 1;
                if items.len() < 50 {
                    items.push(quote);
                }
            }
        }
        Ok((items, total))
    }

    /// A page of quotations, newest first.
    pub(crate) async fn quotation_page(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: usize,
        number: Option<NumberFilter>,
        customer: Option<Uuid>,
        ids: Option<Vec<String>>,
    ) -> Result<(Vec<Quotation>, Option<Uuid>), Error> {
        let mut filter = scoped(scope);
        // What is still only a calculation is listed with the calculations.
        filter.insert("calculation_only", doc! { "$ne": true });
        if let Some(ids) = ids {
            filter.insert("id", doc! { "$in": ids });
        }
        if let Some(customer) = customer {
            filter.insert("offer.customer.id", customer.to_string());
        }
        match number {
            Some(NumberFilter::Exact(number)) => {
                filter.insert("issuance.quotation_number", number);
            }
            // Only `S`, `Q`, `-` and digits: nothing a regular expression reads specially.
            Some(NumberFilter::Prefix(prefix)) => {
                filter.insert(
                    "issuance.quotation_number",
                    doc! { "$regex": format!("^{prefix}") },
                );
            }
            Some(NumberFilter::Pending(Pending::Issue)) => {
                filter.insert(
                    "$or",
                    vec![
                        doc! { "issuance": { "$exists": false } },
                        doc! { "draft": { "$exists": true } },
                    ],
                );
            }
            Some(NumberFilter::Pending(Pending::Answer)) => {
                filter.insert("issuance", doc! { "$exists": true });
                filter.insert("decision", doc! { "$exists": false });
            }
            Some(NumberFilter::Pending(Pending::Convert)) => {
                filter.insert("decision.outcome", "accepted");
                filter.insert("conversion", doc! { "$exists": false });
            }
            None => {}
        }
        if let Some(after) = after {
            let Some(last) = self.get_quotation(scope, after).await? else {
                return Ok((Vec::new(), None));
            };
            let position = older(("created_at", &last.created_at), ("id", after));
            filter.insert("$and", vec![position]);
        }
        let mut cursor = self
            .quotations
            .find(filter)
            .sort(doc! { "created_at": -1, "id": -1 })
            .limit(limit as i64 + 1)
            .await?;
        let now = OffsetDateTime::now_utc();
        let mut items: Vec<Quotation> = Vec::with_capacity(limit);
        while cursor.advance().await? {
            if items.len() == limit {
                let next_after = items.last().map(|quote| quote.id);
                return Ok((items, next_after));
            }
            items.push(cursor.deserialize_current()?.view(now)?);
        }
        Ok((items, None))
    }

    /// The texts lines of this article had in the last 100 quotations with one, newest first and
    /// each once, at most 10.
    pub(crate) async fn used_texts(&self, scope: Scope, sku: &str) -> Result<Vec<UsedText>, Error> {
        let mut filter = scoped(scope);
        filter.insert(
            "offer.lines",
            doc! { "$elemMatch": { "sku": sku, "text": { "$exists": true } } },
        );
        let mut cursor = self
            .quotations
            .find(filter)
            .sort(doc! { "updated_at": -1 })
            .limit(100)
            .await?;
        let mut used: Vec<UsedText> = Vec::new();
        while used.len() < 10 && cursor.advance().await? {
            let saved = cursor.deserialize_current()?;
            for line in saved.offer.lines().iter().filter(|line| line.sku() == sku) {
                let Some(text) = line.text() else { continue };
                if used.len() == 10 || used.iter().any(|known| known.text == *text) {
                    continue;
                }
                used.push(UsedText {
                    text: text.clone(),
                    customer: saved.offer.customer().map(|c| c.name().to_owned()),
                    subject: saved.offer.subject().map(str::to_owned),
                    used_at: saved.updated_at.clone(),
                    quotation_id: saved.id,
                    quotation_number: saved.issuance.as_ref().map(|i| i.quotation_number.clone()),
                });
            }
        }
        Ok(used)
    }

    pub(crate) async fn update_quotation(
        &self,
        scope: Scope,
        id: Uuid,
        revision: u32,
        offer: QuotedOffer,
    ) -> Result<Change<Quotation>, Error> {
        let now = OffsetDateTime::now_utc();
        // The revision tells whether the first draft or the next version is written.
        let field = match self.get_quotation(scope, id).await? {
            None => return Ok(Change::Missing),
            Some(saved) if !saved.can_edit(revision) => return Ok(Change::Conflict),
            Some(saved) if saved.draft.is_some() => "draft.offer",
            Some(_) => "offer",
        };
        let fields = doc! { (field): document(&offer)? };
        // With its first lines a calculation has become a quotation.
        let dropped = if offer.lines().is_empty() {
            Document::new()
        } else {
            doc! { "calculation_only": "" }
        };
        self.change_quotation(
            revision_filter(scope, id, revision),
            (fields, dropped),
            revision,
            now,
        )
        .await
    }

    /// Starts the next version as a copy of the one issued last. The issued one stays the
    /// valid offer until the next is issued.
    pub(crate) async fn start_version(
        &self,
        scope: Scope,
        id: Uuid,
        revision: u32,
    ) -> Result<Change<Quotation>, Error> {
        let Some(saved) = self.get_quotation(scope, id).await? else {
            return Ok(Change::Missing);
        };
        let now = OffsetDateTime::now_utc();
        if saved.revision != revision
            || saved.working().is_some()
            || saved.status(now)? == Status::Accepted
        {
            return Ok(Change::Conflict);
        }
        let version = next_revision(saved.version)?;
        let draft = DraftVersion {
            version,
            offer: saved.offer.clone(),
            created_at: timestamp(now)?,
            created_by: scope.actor.to_string(),
        };
        self.copy_calculation(scope, id, (saved.version, version), now)
            .await?;
        self.change_quotation(
            revision_filter(scope, id, revision),
            (doc! { "draft": document(&draft)? }, Document::new()),
            revision,
            now,
        )
        .await
    }

    /// Drops the next version while it is a draft, with its calculation.
    pub(crate) async fn discard_version(
        &self,
        scope: Scope,
        id: Uuid,
        revision: u32,
    ) -> Result<Change<Quotation>, Error> {
        let Some(saved) = self.get_quotation(scope, id).await? else {
            return Ok(Change::Missing);
        };
        let Some(draft) = saved.draft.as_ref().filter(|_| saved.revision == revision) else {
            return Ok(Change::Conflict);
        };
        let changed = self
            .change_quotation(
                revision_filter(scope, id, revision),
                (Document::new(), doc! { "draft": "" }),
                revision,
                OffsetDateTime::now_utc(),
            )
            .await?;
        if matches!(changed, Change::Saved(_)) {
            self.drop_calculation(scope, id, draft.version).await?;
        }
        Ok(changed)
    }

    /// Deletes a quotation that was never issued, with its calculation. It has no number, so
    /// nothing is missing in the series.
    pub(crate) async fn discard_calculation(
        &self,
        scope: Scope,
        id: Uuid,
        quotation_revision: u32,
        calculation_revision: u32,
    ) -> Result<bool, Error> {
        let mut never_issued = revision_filter(scope, id, quotation_revision);
        never_issued.insert("issuance", doc! { "$exists": false });
        let mut session = self.db.client().start_session().await?;
        session
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .await?;
        let calculation = self
            .delete_calculation(&mut session, scope, id, calculation_revision)
            .await?;
        let quotation = self
            .quotations
            .delete_one(never_issued)
            .session(&mut session)
            .await?;
        // Nothing goes when one of them changed meanwhile.
        if !calculation || quotation.deleted_count != 1 {
            session.abort_transaction().await?;
            return Ok(false);
        }
        session.commit_transaction().await?;
        Ok(true)
    }

    /// A replaced version as it was issued.
    pub(crate) async fn archived_version(
        &self,
        scope: Scope,
        id: Uuid,
        version: u32,
    ) -> Result<Option<ArchivedVersion>, Error> {
        let mut filter = scoped(scope);
        filter.insert("quotation_id", id.to_string());
        filter.insert("version", i64::from(version));
        self.archive().find_one(filter).await
    }

    pub(super) fn archive(&self) -> Collection<ArchivedVersion> {
        self.db.collection(ARCHIVE)
    }

    /// The country of the company, which says when its day ends.
    async fn country(
        &self,
        scope: Scope,
        letterhead: Option<u32>,
    ) -> Result<Option<String>, Error> {
        match letterhead {
            Some(revision) => Ok(self
                .letterhead(scope, revision)
                .await?
                .map(|letterhead| letterhead.address.country.clone())),
            None => Ok(None),
        }
    }

    /// Extends the deadlines saved before quotations were valid through whole days to the end
    /// of the day their paper and their page show, never the other way round.
    pub(super) async fn extend_deadlines(&self) -> Result<(), Error> {
        let earlier = |field: &str| {
            doc! {
                format!("{field}.valid_until"): { "$exists": true },
                format!("{field}.valid_through"): { "$exists": false },
            }
        };
        let mut quotations = self.quotations.find(earlier("issuance")).await?;
        while quotations.advance().await? {
            let mut saved = quotations.deserialize_current()?;
            let (Some(scope), Some(mut issuance)) = (saved.owner(), saved.issuance.take()) else {
                continue;
            };
            self.extend(scope, &mut issuance).await?;
            let mut set = doc! { "issuance": document(&issuance)? };
            for (index, old) in saved.history.iter_mut().enumerate() {
                self.extend(scope, &mut old.issuance).await?;
                set.insert(
                    format!("history.{index}.issuance"),
                    document(&old.issuance)?,
                );
            }
            // Another process of Sales may have done it; both write the same.
            self.quotations
                .update_one(
                    revision_filter(scope, saved.id, saved.revision),
                    doc! { "$set": set },
                )
                .await?;
        }
        let mut versions = self.archive().find(earlier("issuance")).await?;
        while versions.advance().await? {
            let mut saved = versions.deserialize_current()?;
            let Some(scope) = saved.owner() else { continue };
            self.extend(scope, &mut saved.issuance).await?;
            let mut filter = scoped(scope);
            filter.insert("quotation_id", saved.quotation_id.to_string());
            filter.insert("version", i64::from(saved.version));
            self.archive()
                .update_one(
                    filter,
                    doc! { "$set": { "issuance": document(&saved.issuance)? } },
                )
                .await?;
        }
        Ok(())
    }

    async fn extend(&self, scope: Scope, issuance: &mut Issuance) -> Result<(), Error> {
        let country = self.country(scope, issuance.letterhead_revision).await?;
        let until =
            OffsetDateTime::parse(&issuance.valid_until, &Rfc3339).map_err(Error::custom)?;
        let (day, end) = whole_day(until, country.as_deref())
            .ok_or_else(|| Error::custom("Sales quotation deadline out of range"))?;
        issuance.valid_through = day;
        issuance.valid_until = timestamp(end)?;
        Ok(())
    }

    async fn change_quotation(
        &self,
        filter: Document,
        (mut fields, dropped): (Document, Document),
        revision: u32,
        now: OffsetDateTime,
    ) -> Result<Change<Quotation>, Error> {
        fields.insert("updated_at", timestamp(now)?);
        fields.insert("revision", i64::from(next_revision(revision)?));
        let mut update = doc! { "$set": fields };
        if !dropped.is_empty() {
            update.insert("$unset", dropped);
        }
        match self
            .quotations
            .find_one_and_update(filter, update)
            .return_document(ReturnDocument::After)
            .await?
        {
            Some(saved) => Ok(Change::Saved(saved.view(now)?)),
            None => Ok(Change::Conflict),
        }
    }

    pub(crate) async fn decide_quotation(
        &self,
        scope: Scope,
        id: Uuid,
        revision: u32,
        outcome: Decision,
        actor_name: Option<&str>,
    ) -> Result<Change<Quotation>, Error> {
        let Some(saved) = self.get_quotation(scope, id).await? else {
            return Ok(Change::Missing);
        };
        let now = OffsetDateTime::now_utc();
        if saved.decision_replay(scope, revision, outcome) {
            return Ok(Change::Saved(saved.view(now)?));
        }
        match saved.status(now)? {
            Status::Expired if saved.revision == revision => return Ok(Change::Rejected),
            Status::Issued if saved.revision == revision => {}
            _ => return Ok(Change::Conflict),
        }
        let decision = CustomerDecision {
            outcome,
            decided_at: timestamp(now)?,
            recorded_by: scope.actor.to_string(),
            recorded_by_name: actor_name.map(str::to_owned),
            revision: next_revision(revision)?,
        };
        // The customer takes the issued version: a next one that was being written is void.
        // After a refusal it is often the answer, so it stays.
        let draft = saved
            .draft
            .as_ref()
            .filter(|_| outcome == Decision::Accepted)
            .map(|draft| draft.version);
        let mut dropped = Document::new();
        if draft.is_some() {
            dropped.insert("draft", "");
        }
        let change = self
            .change_quotation(
                revision_filter(scope, id, revision),
                (doc! { "decision": document(&decision)? }, dropped),
                revision,
                now,
            )
            .await?;
        if !matches!(change, Change::Conflict) {
            if let Some(version) = draft {
                self.drop_calculation(scope, id, version).await?;
            }
            return Ok(change);
        }
        // A concurrent identical command may have won; report its result.
        match self.get_quotation(scope, id).await? {
            Some(saved) if saved.decision_replay(scope, revision, outcome) => {
                Ok(Change::Saved(saved.view(now)?))
            }
            _ => Ok(Change::Conflict),
        }
    }

    pub(crate) async fn issue_quotation(
        &self,
        scope: Scope,
        id: Uuid,
        revision: u32,
        valid: &Validity,
        (letterhead, actor_name): (Option<u32>, Option<&str>),
    ) -> Result<Change<Quotation>, Error> {
        let Some(saved) = self.get_quotation(scope, id).await? else {
            return Ok(Change::Missing);
        };
        if !saved.can_edit(revision) {
            return Ok(Change::Conflict);
        }
        if saved
            .working()
            .is_none_or(|(_, offer)| offer.lines().is_empty() || offer.sold().is_none())
        {
            return Ok(Change::Rejected);
        }
        let country = self.country(scope, letterhead).await?;
        let Some((day, end)) = (match valid {
            Validity::Day(day) => end_of(day, country.as_deref()).map(|end| (day.clone(), end)),
            Validity::Until(until) => whole_day(*until, country.as_deref()),
        }) else {
            return Ok(Change::Rejected);
        };
        if end <= OffsetDateTime::now_utc() {
            return Ok(Change::Rejected);
        }
        self.quotation_sequences
            .update_one(
                doc! { "_id": scoped(scope) },
                doc! { "$setOnInsert": { "last": 0_i64 } },
            )
            .upsert(true)
            .await?;
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, &day), |session, context| {
                let (store, day) = *context;
                Box::pin(store.issue_in_session(
                    session,
                    scope,
                    id,
                    (revision, day, end, letterhead, actor_name),
                ))
            })
            .await
    }

    async fn issue_in_session(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        id: Uuid,
        (revision, valid_through, valid_until, letterhead, actor_name): (
            u32,
            &str,
            OffsetDateTime,
            Option<u32>,
            Option<&str>,
        ),
    ) -> Result<Change<Quotation>, Error> {
        let Some(saved) = self
            .quotations
            .find_one(filter(scope, id))
            .session(&mut *session)
            .await?
        else {
            return Ok(Change::Missing);
        };
        let now = OffsetDateTime::now_utc();
        if !saved.can_edit(revision) || valid_until <= now {
            return Ok(Change::Conflict);
        }
        let mut fields = Document::new();
        let mut update = Document::new();
        // A later version keeps the number and puts the one before away as it was issued.
        let (version, number, replaces) = match (&saved.draft, &saved.issuance) {
            (Some(draft), Some(issuance)) => {
                let replaced = ArchivedVersion {
                    tenant_id: saved.tenant_id.clone(),
                    organization_id: saved.organization_id.clone(),
                    quotation_id: id,
                    version: saved.version,
                    offer: saved.offer.clone(),
                    issuance: issuance.clone(),
                    decision: saved.decision.clone(),
                };
                self.db
                    .collection::<ArchivedVersion>(ARCHIVE)
                    .insert_one(&replaced)
                    .session(&mut *session)
                    .await?;
                let summary = ReplacedVersion {
                    version: saved.version,
                    total: *saved.offer.total_amount(),
                    issuance: issuance.clone(),
                    decision: saved.decision.clone(),
                };
                fields.insert("offer", document(&draft.offer)?);
                fields.insert("version", i64::from(draft.version));
                update.insert("$unset", doc! { "draft": "", "decision": "" });
                update.insert("$push", doc! { "history": document(&summary)? });
                let replaces = Replaced {
                    version: saved.version,
                    issued_at: issuance.issued_at.clone(),
                };
                (
                    draft.version,
                    issuance.quotation_number.clone(),
                    Some(replaces),
                )
            }
            _ => {
                let sequence = self
                    .quotation_sequences
                    .find_one_and_update(
                        doc! { "_id": scoped(scope), "last": { "$gte": 0_i64, "$lt": i64::MAX } },
                        doc! { "$inc": { "last": 1_i64 } },
                    )
                    .return_document(ReturnDocument::After)
                    .session(&mut *session)
                    .await?
                    .ok_or_else(|| {
                        Error::custom("Sales quotation sequence missing or exhausted")
                    })?;
                (saved.version, format!("SQ-{:08}", sequence.last), None)
            }
        };
        self.freeze_calculation(session, scope, id, version, now)
            .await?;
        let issuance = Issuance {
            quotation_number: number,
            replaces,
            issued_at: timestamp(now)?,
            issued_by: scope.actor.to_string(),
            issued_by_name: actor_name.map(str::to_owned),
            valid_through: valid_through.to_owned(),
            valid_until: timestamp(valid_until)?,
            issued_revision: next_revision(revision)?,
            letterhead_revision: letterhead,
        };
        fields.insert("issuance", document(&issuance)?);
        fields.insert("revision", i64::from(issuance.issued_revision));
        fields.insert("updated_at", &issuance.issued_at);
        update.insert("$set", fields);
        let saved = self
            .quotations
            .find_one_and_update(revision_filter(scope, id, revision), update)
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(|| Error::custom("Sales quotation changed during issuance"))?;
        let paper = saved
            .paper()
            .ok_or_else(|| Error::custom("Issued quotation has no issuance"))?;
        self.issue_paper(session, scope, paper).await?;
        Ok(Change::Saved(saved.view(now)?))
    }

    pub(crate) async fn convert_quotation(
        &self,
        scope: Scope,
        id: Uuid,
        input: &ConvertQuotation,
        actor_name: Option<&str>,
    ) -> Result<Change<Conversion>, Error> {
        self.initialize_order_sequence(scope).await?;
        let result = self
            .db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, input), |session, context| {
                let (store, input) = *context;
                Box::pin(store.convert_in_session(session, scope, id, input, actor_name))
            })
            .await;
        match result {
            Err(error) if duplicate_key(&error) => Ok(Change::Conflict),
            result => result,
        }
    }

    async fn convert_in_session(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        id: Uuid,
        input: &ConvertQuotation,
        actor_name: Option<&str>,
    ) -> Result<Change<Conversion>, Error> {
        let Some(saved) = self
            .quotations
            .find_one(filter(scope, id))
            .session(&mut *session)
            .await?
        else {
            return Ok(Change::Missing);
        };
        let actor = scope.actor.to_string();
        if let Some(conversion) = saved.conversion {
            if conversion.converted_by != actor
                || conversion.command_id != input.command_id
                || conversion.expected_revision != input.expected_revision
                || conversion.order_id != input.order_id()
                || conversion.delivery_date != input.delivery_date
            {
                return Ok(Change::Conflict);
            }
            let order = self
                .orders
                .find_one(order_filter(scope, conversion.order_id))
                .session(session)
                .await?
                .ok_or_else(|| Error::custom("Converted Sales order is missing"))?;
            return Ok(Change::Saved(Conversion::Replayed(order.view())));
        }
        let now = OffsetDateTime::now_utc();
        if saved.revision != input.expected_revision || saved.status(now)? != Status::Accepted {
            return Ok(Change::Conflict);
        }
        if input
            .delivery_date
            .as_deref()
            .is_some_and(|date| !valid_delivery_date(date, now.date()))
        {
            return Ok(Change::Rejected);
        }
        let issuance = saved
            .issuance
            .ok_or_else(|| Error::custom("Accepted quotation has no issuance"))?;
        let conversion = SavedConversion {
            command_id: input.command_id,
            order_id: input.order_id(),
            expected_revision: input.expected_revision,
            converted_by: actor,
            converted_by_name: actor_name.map(str::to_owned),
            converted_at: timestamp(now)?,
            delivery_date: input.delivery_date.clone(),
        };
        // Without a date of its own, the order keeps the date the customer asked for in the
        // quotation while that date has not passed.
        let delivery_date = input.delivery_date.clone().or_else(|| {
            saved
                .offer
                .delivery_date()
                .filter(|date| valid_delivery_date(date, now.date()))
                .map(str::to_owned)
        });
        // Every line, price, discount and total comes from the accepted snapshot.
        let offer = saved
            .offer
            .sold()
            .ok_or_else(|| Error::custom("Accepted quotation has no customer"))?;
        let order = Draft::from_quotation(
            input.order_id(),
            &offer,
            conversion.converted_at.clone(),
            QuotationSource {
                id,
                quotation_number: issuance.quotation_number,
                accepted_revision: input.expected_revision,
            },
            delivery_date,
        );
        let mut order = SavedOrder::converted(scope, order);
        // The accepted quotation is the customer's order: confirm it in the same write.
        let number = self.next_order_number(session, scope).await?;
        let by = (input.command_id, input.letterhead_revision);
        order.confirm_new(scope, by, input.traceparent.clone(), number)?;
        // Write the quote first so simultaneous conversions contend on the
        // same document. If order insertion fails, Mongo rolls both writes back.
        let result = self.quotations.update_one(revision_filter(scope, id, saved.revision),
            doc! { "$set": { "conversion": document(&conversion)?,
                "revision": i64::from(next_revision(saved.revision)?), "updated_at": &conversion.converted_at } },
        ).session(&mut *session).await?;
        if result.matched_count != 1 {
            return Err(Error::custom("Sales quotation changed during conversion"));
        }
        self.orders
            .insert_one(&order)
            .session(&mut *session)
            .await?;
        self.issue_paper(session, scope, Paper::Order(&order))
            .await?;
        Ok(Change::Saved(Conversion::Created(order.view())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Product;
    use serde_json::json;

    /// A saved single-line draft quotation.
    fn quotation(actor: Uuid) -> SavedQuotation {
        let address =
            doc! {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"};
        let customer = doc! {
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "revision": 1,
            "code": "CUS-SYNTH",
            "name": "Synthetic Customer",
            "profile": {
                "contact": "Synthetic Buyer",
                "address": address.clone(),
                "delivery_address": address,
                "payment_days": 30,
                "currency": "EUR",
                "language": "de",
            },
        };
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [{
                "sku": "NM-1000",
                "product_revision": "A",
                "quantity": {"value": "3", "unit": "EA"},
            }],
        }))
        .unwrap();
        let product =
            Product::revision_of("NM-1000".into(), "A".into(), "Module".into(), "0.07").unwrap();
        let customer: Prospect = bson::from_document(customer).unwrap();
        let offer = QuotedOffer::new(&input, Some(customer), &[product])
            .unwrap_or_else(|_| panic!("offer"));
        let offer = bson::to_bson(&offer).unwrap();
        let saved = doc! {
            "schema_version": 2,
            "tenant_id": Uuid::from_u128(1).to_string(),
            "organization_id": Uuid::from_u128(2).to_string(),
            "id": "6f0a3c58-2f7f-4a43-a3b0-2a4c5c2f1e01",
            "created_by": actor.to_string(),
            "created_at": "2026-12-01T09:00:00Z",
            "updated_at": "2026-12-01T09:00:00Z",
            "revision": 1,
            "original_input": bson::to_bson(&input).unwrap(),
            "original_offer": offer.clone(),
            "offer": offer,
        };
        bson::from_document(saved).unwrap()
    }

    #[test]
    fn decisions_replay_only_for_the_same_actor_outcome_and_revision() {
        let actor = Uuid::from_u128(3);
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor,
        };
        let mut saved = quotation(actor);
        assert!(!saved.decision_replay(scope, 2, Decision::Accepted));
        saved.decision = Some(CustomerDecision {
            outcome: Decision::Accepted,
            decided_at: "2026-12-02T09:00:00Z".into(),
            recorded_by: actor.to_string(),
            recorded_by_name: None,
            revision: 3,
        });
        assert!(saved.decision_replay(scope, 2, Decision::Accepted));
        assert!(!saved.decision_replay(scope, 3, Decision::Accepted));
        assert!(!saved.decision_replay(scope, 2, Decision::Declined));
        let other = Scope {
            actor: Uuid::from_u128(4),
            ..scope
        };
        assert!(!saved.decision_replay(other, 2, Decision::Accepted));
    }

    #[test]
    fn a_refused_version_stays_in_the_timeline_after_the_next_one_is_issued() {
        let actor = Uuid::from_u128(3);
        let issuance = |day: &str| Issuance {
            quotation_number: "SQ-00000001".into(),
            issued_at: format!("{day}T09:30:00Z"),
            issued_by: actor.to_string(),
            issued_by_name: None,
            valid_through: "2026-12-31".into(),
            valid_until: "2026-12-31T23:00:00Z".into(),
            issued_revision: 2,
            letterhead_revision: None,
            replaces: None,
        };
        let decision = |outcome, day: &str| CustomerDecision {
            outcome,
            decided_at: format!("{day}T09:00:00Z"),
            recorded_by: actor.to_string(),
            recorded_by_name: None,
            revision: 3,
        };
        let mut saved = quotation(actor);
        saved.history.push(ReplacedVersion {
            version: 1,
            total: *saved.offer.total_amount(),
            issuance: issuance("2026-12-01"),
            decision: Some(decision(Decision::Declined, "2026-12-02")),
        });
        saved.version = 2;
        saved.issuance = Some(issuance("2026-12-03"));
        saved.decision = Some(decision(Decision::Accepted, "2026-12-04"));
        let timeline = saved.timeline();
        let decisions: Vec<_> = timeline
            .entries
            .iter()
            .filter(|entry| entry.id.contains(":decided"))
            .map(|entry| (entry.title.key.as_str(), &entry.at[..10]))
            .collect();
        assert_eq!(
            decisions,
            [
                ("sales-quotation.declined", "2026-12-02"),
                ("sales-quotation.accepted", "2026-12-04"),
            ]
        );
        let ids: std::collections::BTreeSet<_> =
            timeline.entries.iter().map(|entry| &entry.id).collect();
        assert_eq!(ids.len(), timeline.entries.len());
    }

    #[test]
    fn step_names_are_kept_with_the_step_and_absent_on_older_steps() {
        let actor = Uuid::from_u128(3);
        let mut saved = quotation(actor);
        saved.issuance = Some(Issuance {
            quotation_number: "SQ-00000001".into(),
            issued_at: "2026-12-01T09:30:00Z".into(),
            issued_by: actor.to_string(),
            issued_by_name: Some("Alex Example".into()),
            valid_through: "2026-12-31".into(),
            valid_until: "2026-12-31T23:00:00Z".into(),
            issued_revision: 2,
            letterhead_revision: None,
            replaces: None,
        });
        saved.decision = Some(CustomerDecision {
            outcome: Decision::Accepted,
            decided_at: "2026-12-02T09:00:00Z".into(),
            recorded_by: actor.to_string(),
            recorded_by_name: None,
            revision: 3,
        });
        let stored: SavedQuotation = bson::from_slice(&bson::to_vec(&saved).unwrap()).unwrap();
        let view = serde_json::to_value(stored.view(OffsetDateTime::now_utc()).unwrap()).unwrap();
        assert_eq!(view["issued_by_name"], "Alex Example");
        assert_eq!(view["decision"]["recorded_by"], actor.to_string());
        assert!(view["decision"].get("recorded_by_name").is_none());
    }
}
