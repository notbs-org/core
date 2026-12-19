use crate::{
    Money, OrderNumber, Pieces, Profile, QuotationSource, ValidationError, check_id, code,
    decode_id,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use std::num::NonZeroU32;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Caller-owned input. Persist it with the original scope and verified actor
/// for a deliberate replay; Sales returns the original draft on exact replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDraft {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub pieces: Pieces,
}

impl CreateDraft {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        check_id(self.id)?;
        validate_offer(self.customer_id, &self.sku, &self.product_revision)
    }

    pub(crate) fn matches(&self, order: &Order) -> bool {
        order.id == self.id
            && order.state == OrderState::Draft
            && order.customer.id == self.customer_id
            && order.line.sku == self.sku
            && order.line.product_revision == self.product_revision
            && order.line.pieces == self.pieces
            && order.source_quotation.is_none()
    }
}

/// Replay with the same order ID, body, scope and verified actor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmOrder {
    pub command_id: Uuid,
    pub expected_revision: NonZeroU32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Confirmation {
    pub order: Order,
    /// `None` represents a legacy confirmation without a business number.
    pub order_number: Option<OrderNumber>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Order {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    #[serde(flatten)]
    pub state: OrderState,
    #[serde(deserialize_with = "timestamp")]
    pub created_at: String,
    pub customer: CustomerSnapshot,
    pub line: LineSnapshot,
    pub currency: Currency,
    pub total: Money,
    /// Present on drafts and confirmed orders created by quotation conversion.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_quotation: Option<QuotationSource>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "StateWire", into = "StateWire")]
pub enum OrderState {
    Draft,
    Confirmed {
        confirmed_at: String,
        confirmation_event_id: Uuid,
    },
}

impl OrderState {
    pub fn revision(&self) -> u32 {
        match self {
            Self::Draft => 1,
            Self::Confirmed { .. } => 2,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Draft,
    Confirmed,
}

#[derive(Deserialize, Serialize)]
struct StateWire {
    status: Status,
    revision: u32,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    confirmed_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    confirmation_event_id: Option<Uuid>,
}

impl TryFrom<StateWire> for OrderState {
    type Error = &'static str;

    fn try_from(wire: StateWire) -> Result<Self, Self::Error> {
        match (
            wire.status,
            wire.revision,
            wire.confirmed_at,
            wire.confirmation_event_id,
        ) {
            (Status::Draft, 1, None, None) => Ok(Self::Draft),
            (Status::Confirmed, 2, Some(confirmed_at), Some(confirmation_event_id))
                if !confirmation_event_id.is_nil()
                    && OffsetDateTime::parse(&confirmed_at, &Rfc3339).is_ok() =>
            {
                Ok(Self::Confirmed {
                    confirmed_at,
                    confirmation_event_id,
                })
            }
            _ => Err("invalid Sales order status, revision or confirmation evidence"),
        }
    }
}

impl From<OrderState> for StateWire {
    fn from(state: OrderState) -> Self {
        let revision = state.revision();
        let (status, confirmed_at, confirmation_event_id) = match state {
            OrderState::Draft => (Status::Draft, None, None),
            OrderState::Confirmed {
                confirmed_at,
                confirmation_event_id,
            } => (
                Status::Confirmed,
                Some(confirmed_at),
                Some(confirmation_event_id),
            ),
        };
        Self {
            status,
            revision,
            confirmed_at,
            confirmation_event_id,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CustomerSnapshot {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    pub revision: NonZeroU32,
    pub code: String,
    pub name: String,
    pub profile: Profile,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LineSnapshot {
    #[serde(deserialize_with = "decode_id")]
    pub id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub name: String,
    pub unit: Unit,
    pub pieces: Pieces,
    pub unit_price: Money,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Unit {
    #[serde(rename = "EA")]
    Each,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Currency {
    #[serde(rename = "EUR")]
    Eur,
}

pub(crate) fn validate_offer(
    customer_id: Uuid,
    sku: &str,
    product_revision: &str,
) -> Result<(), ValidationError> {
    check_id(customer_id)?;
    validate_product(sku, product_revision)
}

pub(crate) fn validate_product(sku: &str, product_revision: &str) -> Result<(), ValidationError> {
    if !code(sku, 64) {
        return Err(ValidationError::Sku);
    }
    if !(1..=32).contains(&product_revision.len())
        || !product_revision
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(ValidationError::ProductRevision);
    }
    Ok(())
}

pub(crate) fn timestamp<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    OffsetDateTime::parse(&value, &Rfc3339)
        .map_err(|_| D::Error::custom("invalid Sales timestamp"))?;
    Ok(value)
}

pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
