use crate::order::{present, timestamp, validate_offer};
use crate::{
    Currency, LineSnapshot, Money, Pieces, Profile, QuotationNumber, Scope, ValidationError,
    decode_id,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, num::NonZeroU32};
use uuid::Uuid;

/// One catalog line. Sales resolves the customer, product and price snapshots.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfferInput {
    pub customer_id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub pieces: Pieces,
}

impl OfferInput {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        validate_offer(self.customer_id, &self.sku, &self.product_revision)
    }

    pub(crate) fn matches(&self, offer: &OfferSnapshot) -> bool {
        offer
            .customer
            .as_ref()
            .is_some_and(|customer| customer.id == self.customer_id)
            && offer.line.sku == self.sku
            && offer.line.product_revision == self.product_revision
            && offer.line.pieces == self.pieces
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateQuotation {
    pub id: Uuid,
    pub offer: OfferInput,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateQuotation {
    pub expected_revision: NonZeroU32,
    pub offer: OfferInput,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueQuotation {
    pub expected_revision: NonZeroU32,
    /// RFC 3339 deadline in the future; the offer is valid through the day it falls on.
    pub valid_until: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Accepted,
    Declined,
}

/// Keep all fields, the quotation ID, the verified actor and scope for exact replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConvertQuotation {
    pub expected_revision: NonZeroU32,
    pub command_id: Uuid,
    pub order_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuotationSource {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    pub quotation_number: QuotationNumber,
    pub accepted_revision: NonZeroU32,
}

/// The customer of a quotation; a draft may be for one without an address yet.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuotedCustomer {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    pub revision: NonZeroU32,
    pub code: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<Profile>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OfferSnapshot {
    /// Absent on a draft whose customer is still open.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub customer: Option<QuotedCustomer>,
    pub line: LineSnapshot,
    pub currency: Currency,
    pub total: Money,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuotationIssuance {
    pub quotation_number: QuotationNumber,
    #[serde(deserialize_with = "timestamp")]
    pub issued_at: String,
    #[serde(deserialize_with = "decode_id")]
    pub issued_by: Uuid,
    pub issued_revision: NonZeroU32,
    #[serde(deserialize_with = "timestamp")]
    pub valid_until: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CustomerDecision {
    pub outcome: Decision,
    #[serde(deserialize_with = "timestamp")]
    pub decided_at: String,
    #[serde(deserialize_with = "decode_id")]
    pub recorded_by: Uuid,
    pub revision: NonZeroU32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuotationConversion {
    #[serde(deserialize_with = "decode_id")]
    pub order_id: Uuid,
    #[serde(deserialize_with = "timestamp")]
    pub converted_at: String,
    #[serde(deserialize_with = "decode_id")]
    pub converted_by: Uuid,
}

/// The owner's observed state. In particular, expiry is evaluated by Sales at read time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QuotationState {
    Draft,
    Issued(QuotationIssuance),
    Expired(QuotationIssuance),
    Accepted {
        #[serde(flatten)]
        issuance: QuotationIssuance,
        decision: CustomerDecision,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        conversion: Option<QuotationConversion>,
    },
    Declined {
        #[serde(flatten)]
        issuance: QuotationIssuance,
        decision: CustomerDecision,
    },
}

impl QuotationState {
    pub fn issuance(&self) -> Option<&QuotationIssuance> {
        match self {
            Self::Draft => None,
            Self::Issued(issuance)
            | Self::Expired(issuance)
            | Self::Accepted { issuance, .. }
            | Self::Declined { issuance, .. } => Some(issuance),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Quotation {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    pub revision: NonZeroU32,
    #[serde(flatten)]
    pub state: QuotationState,
    #[serde(deserialize_with = "timestamp")]
    pub created_at: String,
    #[serde(deserialize_with = "timestamp")]
    pub updated_at: String,
    pub offer: OfferSnapshot,
}

impl Quotation {
    pub(crate) fn consistent(&self) -> bool {
        // Only a draft can wait for its customer.
        let addressed = self
            .offer
            .customer
            .as_ref()
            .is_some_and(|customer| customer.profile.is_some());
        if !addressed && self.state != QuotationState::Draft {
            return false;
        }
        match &self.state {
            QuotationState::Draft => true,
            QuotationState::Issued(issuance) | QuotationState::Expired(issuance) => {
                self.revision == issuance.issued_revision
            }
            QuotationState::Accepted {
                issuance,
                decision,
                conversion,
            } => {
                decision.outcome == Decision::Accepted
                    && decision.follows(issuance)
                    && decision
                        .revision
                        .get()
                        .checked_add(u32::from(conversion.is_some()))
                        == Some(self.revision.get())
            }
            QuotationState::Declined { issuance, decision } => {
                decision.outcome == Decision::Declined
                    && decision.follows(issuance)
                    && self.revision == decision.revision
            }
        }
    }
}

impl CustomerDecision {
    fn follows(&self, issuance: &QuotationIssuance) -> bool {
        issuance.issued_revision.get().checked_add(1) == Some(self.revision.get())
    }
}

/// Starts a live list within the selected scope, with the owner's default limit of 25.
#[derive(Clone, Debug, Serialize)]
pub struct QuotationQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<Uuid>,
}

impl QuotationQuery {
    pub fn new(limit: Option<u8>) -> Result<Self, ValidationError> {
        if limit.is_some_and(|limit| !(1..=50).contains(&limit)) {
            return Err(ValidationError::Limit);
        }
        Ok(Self { limit, after: None })
    }
}

#[derive(Deserialize)]
pub(crate) struct PageWire {
    items: Vec<Quotation>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    next_after: Option<Uuid>,
}

/// A live, UUID-ordered page. Continue with `Client::next_quotation_page`.
#[derive(Debug)]
pub struct QuotationPage {
    items: Vec<Quotation>,
    next: Option<QuotationQuery>,
    scope: Scope,
}

impl QuotationPage {
    pub fn items(&self) -> &[Quotation] {
        &self.items
    }

    pub fn next_after(&self) -> Option<Uuid> {
        self.next.as_ref().and_then(|query| query.after)
    }

    pub(crate) fn next(&self, scope: Scope) -> Result<Option<&QuotationQuery>, ValidationError> {
        if self.scope != scope {
            return Err(ValidationError::Scope);
        }
        Ok(self.next.as_ref())
    }

    pub(crate) fn validated(scope: Scope, query: &QuotationQuery, wire: PageWire) -> Option<Self> {
        let limit = usize::from(query.limit.unwrap_or(25));
        if wire.items.len() > limit {
            return None;
        }
        let mut previous = query.after;
        let mut numbers = HashSet::new();
        for item in &wire.items {
            if previous.is_some_and(|id| item.id <= id)
                || !item.consistent()
                || item
                    .state
                    .issuance()
                    .is_some_and(|issuance| !numbers.insert(&issuance.quotation_number))
            {
                return None;
            }
            previous = Some(item.id);
        }
        let next = match wire.next_after {
            Some(after) if wire.items.len() == limit && Some(after) == previous => {
                Some(QuotationQuery {
                    after: Some(after),
                    ..query.clone()
                })
            }
            Some(_) => return None,
            None => None,
        };
        Some(Self {
            items: wire.items,
            next,
            scope,
        })
    }
}
