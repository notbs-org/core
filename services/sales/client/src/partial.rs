use crate::{
    AsyncClient, ConfirmOrder, Currency, CustomerSnapshot, Error, LineSnapshot, Method,
    ORDER_READ_MAX_BYTES, OrderNumber, Pieces, Request, Unit, ValidationError, check_id,
    client::check_scope,
    decode_id,
    order::{present, timestamp, validate_product},
    values::valid_money,
};
use nabs_owner_http::{ResponseWithMetadata, check_exchange};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::HashSet, fmt, future::Future, num::NonZeroU32, str::FromStr};
use uuid::Uuid;

const PARTIAL_ORDERS: &str = "/v1/sales/partial-orders";
const CONFIRMED_LINE_MAX_BYTES: usize = 2048;

/// Explicit opt-in; legacy Sales shipment terms retain their own type.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PartialDelivery {
    #[serde(rename = "partial-delivery")]
    Allowed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartialLineInput {
    pub sku: String,
    pub product_revision: String,
    pub pieces: Pieces,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePartialOrder {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub shipment_terms: PartialDelivery,
    pub lines: Vec<PartialLineInput>,
}

impl CreatePartialOrder {
    fn validate(&self) -> Result<(), ValidationError> {
        check_id(self.id)?;
        check_id(self.customer_id)?;
        if !(2..=8).contains(&self.lines.len()) {
            return Err(ValidationError::PartialLineCount);
        }
        for line in &self.lines {
            validate_product(&line.sku, &line.product_revision)?;
        }
        Ok(())
    }

    fn matches(&self, order: &PartialOrder) -> bool {
        order.state == PartialOrderState::Draft
            && order.customer.id == self.customer_id
            && order.lines.len() == self.lines.len()
            && order.lines.iter().zip(&self.lines).all(|(line, input)| {
                line.sku == input.sku
                    && line.product_revision == input.product_revision
                    && line.pieces == input.pieces
            })
    }
}

/// Exact EUR total. The multi-line wire format allows eleven whole digits.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "String")]
pub struct PartialOrderTotal(String);

impl PartialOrderTotal {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PartialOrderTotal {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if valid_money(&value, 11) {
            Ok(Self(value))
        } else {
            Err(ValidationError::Money)
        }
    }
}

impl FromStr for PartialOrderTotal {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl fmt::Display for PartialOrderTotal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PartialOrderState {
    Draft,
    Confirmed {
        order_number: OrderNumber,
        confirmed_at: String,
    },
}

impl PartialOrderState {
    pub fn revision(&self) -> u32 {
        match self {
            Self::Draft => 1,
            Self::Confirmed { .. } => 2,
        }
    }
}

/// Sales' commercial snapshot. A confirmation does not report stock or shipment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "OrderBody")]
pub struct PartialOrder {
    pub id: Uuid,
    pub state: PartialOrderState,
    pub created_at: String,
    pub customer: CustomerSnapshot,
    pub shipment_terms: PartialDelivery,
    pub lines: Vec<LineSnapshot>,
    pub currency: Currency,
    pub total: PartialOrderTotal,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Draft,
    Confirmed,
}

#[derive(Deserialize)]
struct OrderBody {
    #[serde(deserialize_with = "decode_id")]
    id: Uuid,
    status: Status,
    revision: u32,
    #[serde(deserialize_with = "timestamp")]
    created_at: String,
    customer: CustomerSnapshot,
    shipment_terms: PartialDelivery,
    lines: Vec<LineSnapshot>,
    currency: Currency,
    total: PartialOrderTotal,
    #[serde(default, deserialize_with = "present")]
    order_number: Option<OrderNumber>,
    #[serde(default, deserialize_with = "present_timestamp")]
    confirmed_at: Option<String>,
}

fn present_timestamp<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    timestamp(d).map(Some)
}

impl TryFrom<OrderBody> for PartialOrder {
    type Error = &'static str;

    fn try_from(body: OrderBody) -> Result<Self, Self::Error> {
        let state = match (
            body.status,
            body.revision,
            body.order_number,
            body.confirmed_at,
        ) {
            (Status::Draft, 1, None, None) => PartialOrderState::Draft,
            (Status::Confirmed, 2, Some(order_number), Some(confirmed_at)) => {
                PartialOrderState::Confirmed {
                    order_number,
                    confirmed_at,
                }
            }
            _ => return Err("invalid partial-order revision or confirmation evidence"),
        };
        let mut line_ids = HashSet::new();
        if !(2..=8).contains(&body.lines.len())
            || !body.lines.iter().all(|line| {
                line_ids.insert(line.id)
                    && validate_product(&line.sku, &line.product_revision).is_ok()
            })
        {
            return Err("invalid partial-order lines");
        }
        Ok(Self {
            id: body.id,
            state,
            created_at: body.created_at,
            customer: body.customer,
            shipment_terms: body.shipment_terms,
            lines: body.lines,
            currency: body.currency,
            total: body.total,
        })
    }
}

/// The immutable Sales confirmation fact for one line, without commercial prices.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ConfirmedPartialLine {
    #[serde(deserialize_with = "decode_id")]
    pub order_id: Uuid,
    #[serde(deserialize_with = "decode_id")]
    pub line_id: Uuid,
    pub order_revision: NonZeroU32,
    #[serde(deserialize_with = "decode_id")]
    pub confirmation_event_id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub unit: Unit,
    pub pieces: Pieces,
    pub shipment_terms: PartialDelivery,
}

impl<T, F, E> AsyncClient<T>
where
    T: Fn(crate::Scope, Request, usize) -> F,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    /// Sends one attempt. On uncertainty, read the current order by ID.
    /// An exact authorized create replay returns the original draft.
    pub async fn create_partial_order(
        &self,
        command: &CreatePartialOrder,
    ) -> Result<PartialOrder, Error<E>> {
        command.validate().map_err(Error::InvalidInput)?;
        let order = self
            .partial_response(
                Method::Post,
                PARTIAL_ORDERS.into(),
                Some(command),
                &[200, 201],
                ORDER_READ_MAX_BYTES,
            )
            .await
            .and_then(|order: PartialOrder| {
                (order.id == command.id && command.matches(&order))
                    .then_some(order)
                    .ok_or(Error::InvalidResponse)
            });
        order.map_err(uncertain)
    }

    pub async fn partial_order(&self, id: Uuid) -> Result<PartialOrder, Error<E>> {
        check_id(id).map_err(Error::InvalidInput)?;
        let order: PartialOrder = self
            .partial_response(
                Method::Get,
                format!("{PARTIAL_ORDERS}/{id}"),
                None::<&()>,
                &[200],
                ORDER_READ_MAX_BYTES,
            )
            .await?;
        (order.id == id)
            .then_some(order)
            .ok_or(Error::InvalidResponse)
    }

    /// Confirmation freezes the order and allocates its scoped number.
    /// On uncertainty, read back the order or explicitly replay the same
    /// order, command, scope and verified actor within the owner's window.
    pub async fn confirm_partial_order(
        &self,
        id: Uuid,
        command: &ConfirmOrder,
    ) -> Result<PartialOrder, Error<E>> {
        check_id(id)
            .and_then(|()| check_id(command.command_id))
            .map_err(Error::InvalidInput)?;
        let order = self
            .partial_response(
                Method::Post,
                format!("{PARTIAL_ORDERS}/{id}/confirmation"),
                Some(command),
                &[200],
                ORDER_READ_MAX_BYTES,
            )
            .await
            .and_then(|order: PartialOrder| {
                (order.id == id
                    && matches!(order.state, PartialOrderState::Confirmed { .. })
                    && command.expected_revision.get().checked_add(1)
                        == Some(order.state.revision()))
                .then_some(order)
                .ok_or(Error::InvalidResponse)
            });
        order.map_err(uncertain)
    }

    /// The owner verifies the caller's grant in the selected scope and returns
    /// a line only after confirmation. The body does not echo the scope.
    pub async fn confirmed_partial_line(
        &self,
        order_id: Uuid,
        line_id: Uuid,
    ) -> Result<ConfirmedPartialLine, Error<E>> {
        check_id(order_id)
            .and_then(|()| check_id(line_id))
            .map_err(Error::InvalidInput)?;
        let line: ConfirmedPartialLine = self
            .partial_response(
                Method::Get,
                format!("{PARTIAL_ORDERS}/{order_id}/lines/{line_id}"),
                None::<&()>,
                &[200],
                CONFIRMED_LINE_MAX_BYTES,
            )
            .await?;
        (line.order_id == order_id
            && line.line_id == line_id
            && line.order_revision.get() == 2
            && validate_product(&line.sku, &line.product_revision).is_ok())
        .then_some(line)
        .ok_or(Error::InvalidResponse)
    }

    async fn partial_response<R: DeserializeOwned>(
        &self,
        method: Method,
        path: String,
        payload: Option<&impl Serialize>,
        expected: &[u16],
        max_bytes: usize,
    ) -> Result<R, Error<E>> {
        check_scope(self.transport.scope())?;
        let request = Request::encode(method, path, payload).map_err(|_| Error::Encode)?;
        let reply = check_exchange(
            self.transport.send(request, max_bytes).await,
            |reply| reply.response.status,
            expected,
        )
        .map_err(Error::from_exchange)?;
        reply
            .metadata
            .require_json()
            .and_then(|()| reply.metadata.require_no_store())
            .map_err(Error::ResponseMetadata)?;
        reply
            .response
            .decode_bounded(max_bytes)
            .map_err(|_| Error::InvalidResponse)
    }
}

fn uncertain<E>(error: Error<E>) -> Error<E> {
    match error {
        Error::Transport(_)
        | Error::Unavailable
        | Error::UnexpectedStatus(_)
        | Error::ResponseMetadata(_)
        | Error::InvalidResponse => Error::PartialOrderOutcomeUnknown(Box::new(error)),
        _ => error,
    }
}
