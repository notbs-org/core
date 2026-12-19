//! Scoped, transport-independent consumer for the Sales HTTP v1 API.

mod client;
mod combined_directory;
mod directory;
mod order;
mod partial;
mod quotation;
mod values;

pub use client::{AsyncClient, Client, Error, ORDER_READ_MAX_BYTES, SalesResponse};
pub use combined_directory::{
    COMBINED_DIRECTORY_MAX_BYTES, COMBINED_DIRECTORY_PATH, CombinedDirectoryEntry,
    CombinedDirectoryPage, CombinedDirectoryQuery,
};
pub use directory::{DirectoryEntry, DirectoryFilter, DirectoryPage, DirectoryQuery};
pub use nabs_owner_http::{
    AsyncScopedTransport, Method, Request, Response, Scope, ScopedTransport,
};
pub use nabs_partner_catalog::Profile;
pub use order::{
    ConfirmOrder, Confirmation, CreateDraft, Currency, CustomerSnapshot, LineSnapshot, Order,
    OrderState, Unit,
};
pub use partial::{
    ConfirmedPartialLine, CreatePartialOrder, PartialDelivery, PartialLineInput, PartialOrder,
    PartialOrderState, PartialOrderTotal,
};
pub use quotation::{
    ConvertQuotation, CreateQuotation, CustomerDecision, Decision, IssueQuotation, OfferInput,
    OfferSnapshot, Quotation, QuotationConversion, QuotationIssuance, QuotationPage,
    QuotationQuery, QuotationSource, QuotationState, UpdateQuotation,
};
pub use values::{Money, OrderNumber, Pieces, QuotationNumber};

use serde::{Deserialize, Deserializer, de::Error as _};
use std::fmt;
use uuid::Uuid;

pub const ORDERS_PATH: &str = "/v1/sales/orders";
pub const DIRECTORY_PATH: &str = "/v1/sales/order-directory";
pub const QUOTATIONS_PATH: &str = "/v1/sales/quotations";
pub const ORDER_NUMBER_HEADER: &str = "Sales-Order-Number";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ValidationError {
    Scope,
    Id,
    Sku,
    CustomerCode,
    ProductRevision,
    Limit,
    PartialLineCount,
    OrderNumber,
    QuotationNumber,
    Timestamp,
    Pieces,
    Money,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Scope => "invalid or mismatched Sales scope",
            Self::Id => "invalid Sales identifier",
            Self::Sku => "invalid Sales SKU",
            Self::CustomerCode => "invalid Sales customer code",
            Self::ProductRevision => "invalid Sales product revision",
            Self::Limit => "Sales page limit must be between 1 and 50",
            Self::PartialLineCount => "a partial Sales order must have two to eight lines",
            Self::OrderNumber => "invalid Sales order number",
            Self::QuotationNumber => "invalid Sales quotation number",
            Self::Timestamp => "invalid Sales RFC 3339 timestamp",
            Self::Pieces => "invalid Sales pieces",
            Self::Money => "invalid Sales money",
        })
    }
}

impl std::error::Error for ValidationError {}

fn check_id(id: Uuid) -> Result<(), ValidationError> {
    if id.is_nil() {
        return Err(ValidationError::Id);
    }
    Ok(())
}

fn decode_id<'de, D: Deserializer<'de>>(d: D) -> Result<Uuid, D::Error> {
    let id = Uuid::deserialize(d)?;
    check_id(id).map_err(D::Error::custom)?;
    Ok(id)
}

fn code(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'-')
}
