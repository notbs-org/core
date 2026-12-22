use crate::{
    ConfirmOrder, Confirmation, ConvertQuotation, CreateDraft, CreateQuotation, DIRECTORY_PATH,
    Decision, DirectoryPage, DirectoryQuery, IssueQuotation, Method, ORDERS_PATH, Order,
    OrderState, QUOTATIONS_PATH, Quotation, QuotationPage, QuotationQuery, QuotationState, Request,
    Response, Scope, ScopedTransport, UpdateQuotation, ValidationError, check_id,
};
use nabs_owner_http::{
    AsyncScopedTransport, ExchangeError, MetadataError, ResponseWithMetadata, check_exchange,
    exchange_with,
};
use serde::Serialize;
use std::{fmt, future::Future, num::NonZeroU32};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Adapter response. Preserve every occurrence of `Sales-Order-Number`,
/// matched case-insensitively, as its raw value. A combined or duplicate
/// value is invalid. An empty vector means the header was absent.
pub struct SalesResponse {
    pub response: Response,
    pub order_number_headers: Vec<Vec<u8>>,
}

/// Inventory's collected-body ceiling for a v1 order read. The adapter applies
/// the same limit while reading from the network.
pub const ORDER_READ_MAX_BYTES: usize = 256 * 1024;

#[non_exhaustive]
pub enum Error<E> {
    InvalidInput(ValidationError),
    Encode,
    Transport(E),
    InvalidResponse,
    ResponseMetadata(MetadataError),
    MalformedRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    /// More than one visible Sales order has the exact business number.
    AmbiguousOrderNumber,
    /// Sales may already have saved the partial-order command.
    PartialOrderOutcomeUnknown(Box<Error<E>>),
    PayloadTooLarge,
    UnsupportedMediaType,
    Ineligible,
    Unavailable,
    UnexpectedStatus(u16),
}

impl<E> Error<E> {
    pub(crate) fn from_exchange(error: ExchangeError<E>) -> Self {
        match error {
            ExchangeError::Transport(error) => Self::Transport(error),
            ExchangeError::Status(status) => match status {
                400 => Self::MalformedRequest,
                401 => Self::Unauthorized,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 => Self::Conflict,
                413 => Self::PayloadTooLarge,
                415 => Self::UnsupportedMediaType,
                422 => Self::Ineligible,
                503 => Self::Unavailable,
                _ => Self::UnexpectedStatus(status),
            },
        }
    }
}

impl<E> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidInput(error) => return error.fmt(f),
            Self::Encode => "could not encode Sales request",
            Self::Transport(_) => "Sales transport failed",
            Self::InvalidResponse => "invalid Sales owner response",
            Self::ResponseMetadata(error) => return error.fmt(f),
            Self::MalformedRequest => "Sales rejected the request shape",
            Self::Unauthorized => "Sales requires authentication",
            Self::Forbidden => "Sales denied the operation",
            Self::NotFound => "Sales resource not found in the selected scope",
            Self::Conflict => "Sales command conflicts with saved state",
            Self::AmbiguousOrderNumber => "multiple Sales orders have this business number",
            Self::PartialOrderOutcomeUnknown(error) => {
                return write!(f, "Sales partial-order outcome uncertain: {error}");
            }
            Self::PayloadTooLarge => "Sales command payload is too large",
            Self::UnsupportedMediaType => "Sales command media type is unsupported",
            Self::Ineligible => "Sales rejected the command input",
            Self::Unavailable => "Sales or its dependency is unavailable",
            Self::UnexpectedStatus(status) => {
                return write!(f, "unexpected Sales HTTP status {status}");
            }
        };
        f.write_str(message)
    }
}

impl<E> fmt::Debug for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E> std::error::Error for Error<E> {}

/// The adapter selects the trusted Sales endpoint, supplies verified identity,
/// sends both scope headers exactly once, bounds the exchange and disables
/// caching, redirects and automatic write retries.
pub struct Client<T> {
    transport: ScopedTransport<T>,
}

impl Client<()> {
    pub fn with_transport<T, E>(
        transport: &mut ScopedTransport<T>,
    ) -> Client<impl FnMut(Scope, Request) -> Result<SalesResponse, E>>
    where
        T: FnMut(Scope, Request) -> Result<SalesResponse, E>,
    {
        Client::new(transport.scope(), move |_, request| transport.send(request))
    }
}

impl<T, E> Client<T>
where
    T: FnMut(Scope, Request) -> Result<SalesResponse, E>,
{
    pub fn new(scope: Scope, send: T) -> Self {
        Self {
            transport: ScopedTransport::with_requests(scope, send),
        }
    }

    pub fn create_draft(&mut self, command: &CreateDraft) -> Result<Order, Error<E>> {
        command.validate().map_err(Error::InvalidInput)?;
        let response = self.send(Method::Post, ORDERS_PATH.into(), Some(command), &[201, 200])?;
        let order = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        if !command.matches(&order) {
            return Err(Error::InvalidResponse);
        }
        Ok(order)
    }

    /// Reads the unchanged v1 body. Use the directory's `OrderId` filter
    /// when the current Sales number (or its explicit absence) is needed.
    pub fn order(&mut self, id: Uuid) -> Result<Order, Error<E>> {
        let request = order_request(self.transport.scope(), id)?;
        let response = self.exchange(request, &[200])?;
        check_order(
            id,
            response
                .response
                .decode()
                .map_err(|_| Error::InvalidResponse)?,
        )
    }

    /// Invokes the adapter exactly once. An uncertain reply may follow a
    /// committed write; retain the original command and context for replay.
    pub fn confirm(&mut self, id: Uuid, command: &ConfirmOrder) -> Result<Confirmation, Error<E>> {
        check_id(id)
            .and_then(|()| check_id(command.command_id))
            .map_err(Error::InvalidInput)?;
        let response = self.send(
            Method::Post,
            format!("{ORDERS_PATH}/{id}/confirmation"),
            Some(command),
            &[200],
        )?;
        let order: Order = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        if order.id != id
            || order.state == OrderState::Draft
            || command.expected_revision.get().checked_add(1) != Some(order.state.revision())
        {
            return Err(Error::InvalidResponse);
        }
        let order_number = match response.order_number_headers.as_slice() {
            [] => None,
            [header] => Some(
                std::str::from_utf8(header)
                    .map_err(|_| Error::InvalidResponse)?
                    .parse()
                    .map_err(|_| Error::InvalidResponse)?,
            ),
            _ => return Err(Error::InvalidResponse),
        };
        Ok(Confirmation {
            order,
            order_number,
        })
    }

    pub fn directory(&mut self, query: &DirectoryQuery) -> Result<DirectoryPage, Error<E>> {
        let response = self.send(Method::Get, DIRECTORY_PATH.into(), Some(query), &[200])?;
        let wire = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        DirectoryPage::validated(self.transport.scope(), query, wire).ok_or(Error::InvalidResponse)
    }

    pub fn next_page(&mut self, page: &DirectoryPage) -> Result<Option<DirectoryPage>, Error<E>> {
        page.next(self.transport.scope())
            .map_err(Error::InvalidInput)?
            .map(|query| self.directory(query))
            .transpose()
    }

    /// An exact replay by the original creator returns the original draft.
    pub fn create_quotation(&mut self, command: &CreateQuotation) -> Result<Quotation, Error<E>> {
        check_id(command.id)
            .and_then(|()| command.offer.validate())
            .map_err(Error::InvalidInput)?;
        let response = self.send(
            Method::Post,
            QUOTATIONS_PATH.into(),
            Some(command),
            &[201, 200],
        )?;
        let quote = Self::decode_quotation(response, command.id)?;
        if quote.state != QuotationState::Draft
            || quote.revision.get() != 1
            || !command.offer.matches(&quote.offer)
        {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    /// Reads the current quotation, including any decision and linked order.
    /// Use this after an uncertain write before choosing a new action.
    pub fn quotation(&mut self, id: Uuid) -> Result<Quotation, Error<E>> {
        check_id(id).map_err(Error::InvalidInput)?;
        let response = self.send(
            Method::Get,
            format!("{QUOTATIONS_PATH}/{id}"),
            None::<&()>,
            &[200],
        )?;
        Self::decode_quotation(response, id)
    }

    pub fn quotations(&mut self, query: &QuotationQuery) -> Result<QuotationPage, Error<E>> {
        let response = self.send(Method::Get, QUOTATIONS_PATH.into(), Some(query), &[200])?;
        let wire = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        QuotationPage::validated(self.transport.scope(), query, wire).ok_or(Error::InvalidResponse)
    }

    pub fn next_quotation_page(
        &mut self,
        page: &QuotationPage,
    ) -> Result<Option<QuotationPage>, Error<E>> {
        page.next(self.transport.scope())
            .map_err(Error::InvalidInput)?
            .map(|query| self.quotations(query))
            .transpose()
    }

    /// Replaces the draft offer with owner-resolved snapshots. Read the quotation
    /// after an uncertain reply; the command is not replayable.
    pub fn update_quotation(
        &mut self,
        id: Uuid,
        command: &UpdateQuotation,
    ) -> Result<Quotation, Error<E>> {
        check_id(id)
            .and_then(|()| command.offer.validate())
            .map_err(Error::InvalidInput)?;
        let response = self.send(
            Method::Put,
            format!("{QUOTATIONS_PATH}/{id}"),
            Some(command),
            &[200],
        )?;
        let quote = Self::decode_quotation_change(response, id, command.expected_revision)?;
        if quote.state != QuotationState::Draft || !command.offer.matches(&quote.offer) {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    /// Freezes the draft, valid through the day of the deadline. On uncertainty, read it back.
    pub fn issue_quotation(
        &mut self,
        id: Uuid,
        command: &IssueQuotation,
    ) -> Result<Quotation, Error<E>> {
        check_id(id).map_err(Error::InvalidInput)?;
        // A deadline Sales extends to the end of the day it falls on.
        let deadline = OffsetDateTime::parse(&command.valid_until, &Rfc3339)
            .map_err(|_| Error::InvalidInput(ValidationError::Timestamp))?;
        let response = self.send(
            Method::Post,
            format!("{QUOTATIONS_PATH}/{id}/issue"),
            Some(command),
            &[200],
        )?;
        let quote = Self::decode_quotation_change(response, id, command.expected_revision)?;
        let QuotationState::Issued(issuance) = &quote.state else {
            return Err(Error::InvalidResponse);
        };
        if !OffsetDateTime::parse(&issuance.valid_until, &Rfc3339)
            .is_ok_and(|until| until >= deadline)
        {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    /// Records a decision on the displayed issued revision. On uncertainty, read it back.
    pub fn record_decision(
        &mut self,
        id: Uuid,
        expected_revision: NonZeroU32,
        decision: Decision,
    ) -> Result<Quotation, Error<E>> {
        #[derive(Serialize)]
        struct Command {
            expected_revision: NonZeroU32,
        }

        check_id(id).map_err(Error::InvalidInput)?;
        let action = match decision {
            Decision::Accepted => "accept",
            Decision::Declined => "decline",
        };
        let response = self.send(
            Method::Post,
            format!("{QUOTATIONS_PATH}/{id}/{action}"),
            Some(&Command { expected_revision }),
            &[200],
        )?;
        let quote = Self::decode_quotation_change(response, id, expected_revision)?;
        if !matches!(
            (&quote.state, decision),
            (
                QuotationState::Accepted {
                    conversion: None,
                    ..
                },
                Decision::Accepted
            ) | (QuotationState::Declined { .. }, Decision::Declined)
        ) {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    /// Sends one attempt; the order comes back confirmed. On uncertainty, replay
    /// the identical command with the original quotation ID, scope and verified
    /// actor, or read the quotation's conversion link and then `order`.
    pub fn convert_quotation(
        &mut self,
        id: Uuid,
        command: &ConvertQuotation,
    ) -> Result<Order, Error<E>> {
        check_id(id)
            .and_then(|()| check_id(command.command_id))
            .and_then(|()| check_id(command.order_id))
            .map_err(Error::InvalidInput)?;
        let response = self.send(
            Method::Post,
            format!("{QUOTATIONS_PATH}/{id}/conversion"),
            Some(command),
            &[201, 200],
        )?;
        let order: Order = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        if order.id != command.order_id
            || !matches!(order.state, OrderState::Confirmed { .. })
            || !order.source_quotation.as_ref().is_some_and(|source| {
                source.id == id && source.accepted_revision == command.expected_revision
            })
        {
            return Err(Error::InvalidResponse);
        }
        Ok(order)
    }

    fn decode_quotation(response: SalesResponse, id: Uuid) -> Result<Quotation, Error<E>> {
        let quote: Quotation = response
            .response
            .decode()
            .map_err(|_| Error::InvalidResponse)?;
        if quote.id != id || !quote.consistent() {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    fn decode_quotation_change(
        response: SalesResponse,
        id: Uuid,
        expected_revision: NonZeroU32,
    ) -> Result<Quotation, Error<E>> {
        let quote = Self::decode_quotation(response, id)?;
        if expected_revision.get().checked_add(1) != Some(quote.revision.get()) {
            return Err(Error::InvalidResponse);
        }
        Ok(quote)
    }

    fn send(
        &mut self,
        method: Method,
        path: String,
        payload: Option<&impl Serialize>,
        expected: &[u16],
    ) -> Result<SalesResponse, Error<E>> {
        check_scope(self.transport.scope())?;
        let request = Request::encode(method, path, payload).map_err(|_| Error::Encode)?;
        self.exchange(request, expected)
    }

    fn exchange(&mut self, request: Request, expected: &[u16]) -> Result<SalesResponse, Error<E>> {
        exchange_with(
            || self.transport.send(request),
            |reply| reply.response.status,
            expected,
        )
        .map_err(Error::from_exchange)
    }
}

/// Awaitable Sales v1 operations using an adapter for the trusted Sales peer.
pub struct AsyncClient<T> {
    pub(crate) transport: AsyncScopedTransport<T>,
}

impl<T, F, E> AsyncClient<T>
where
    T: Fn(Scope, Request, usize) -> F,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    pub fn with_transport(transport: AsyncScopedTransport<T>) -> Self {
        Self { transport }
    }

    pub async fn order(&self, id: Uuid) -> Result<Order, Error<E>> {
        let request = order_request(self.transport.scope(), id)?;
        let response = check_exchange(
            self.transport.send(request, ORDER_READ_MAX_BYTES).await,
            |reply| reply.response.status,
            &[200],
        )
        .map_err(Error::from_exchange)?;
        response
            .metadata
            .require_json()
            .map_err(Error::ResponseMetadata)?;
        check_order(
            id,
            response
                .response
                .decode_bounded(ORDER_READ_MAX_BYTES)
                .map_err(|_| Error::InvalidResponse)?,
        )
    }
}

pub(crate) fn check_scope<E>(scope: Scope) -> Result<(), Error<E>> {
    if scope.tenant_id.is_nil() || scope.organization_id.is_nil() {
        return Err(Error::InvalidInput(ValidationError::Scope));
    }
    Ok(())
}

fn order_request<E>(scope: Scope, id: Uuid) -> Result<Request, Error<E>> {
    check_id(id).map_err(Error::InvalidInput)?;
    check_scope(scope)?;
    Ok(Request {
        method: Method::Get,
        path: format!("{ORDERS_PATH}/{id}"),
        query: None,
        body: None,
    })
}

fn check_order<E>(id: Uuid, order: Order) -> Result<Order, Error<E>> {
    if order.id != id {
        return Err(Error::InvalidResponse);
    }
    Ok(order)
}
