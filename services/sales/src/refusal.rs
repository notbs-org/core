//! Why a command of the order flow was refused, in words a screen can show. A refusal the
//! handler answered with a bare status gets a problem whose `type` ends in a stable code and
//! whose `detail` says what to change; every other response passes unchanged.
use crate::domain::{NotQuotable, OfferError, Prospect};
use axum::{
    Json,
    body::HttpBody,
    extract::{MatchedPath, Request},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use nabs_owner_http::problem::Problem;
use nabs_values::Money;

/// Where the stable codes live: the problem `type` is this followed by the code.
const PROBLEMS: &str = "https://notbs.org/problems/";

/// One refusal: method, route, status, then the code, a title and what to change.
type Reason = (
    &'static str,
    &'static str,
    StatusCode,
    &'static str,
    &'static str,
    &'static str,
);

pub(crate) async fn explain(request: Request, next: Next) -> Response {
    let method = request.method().as_str().to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    explained(&method, route.as_deref(), next.run(request).await)
}

/// The response, with a problem body that says why when it is a known refusal without one.
fn explained(method: &str, route: Option<&str>, response: Response) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error())
        || response.body().size_hint().exact() != Some(0)
    {
        return response;
    }
    let Some((_, _, _, code, title, detail)) = route.and_then(|route| {
        REASONS
            .iter()
            .find(|reason| reason.0 == method && reason.1 == route && reason.2 == status)
    }) else {
        return response;
    };
    let (mut parts, _) = response.into_parts();
    let (problem, body) = Problem::new(status)
        .with_type(format!("{PROBLEMS}{code}"), *title)
        .with_detail(*detail)
        .into_response()
        .into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.extend(problem.headers);
    Response::from_parts(parts, body)
}

/// A refused command: a bare status that [`explain`] words, or a problem that names the
/// records it is about.
pub(crate) struct Refusal(Box<Response>);

impl From<StatusCode> for Refusal {
    fn from(status: StatusCode) -> Self {
        Self(Box::new(status.into_response()))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<NotQuotable> for Refusal {
    fn from(reason: NotQuotable) -> Self {
        match reason {
            NotQuotable::Customer => StatusCode::UNPROCESSABLE_ENTITY.into(),
            NotQuotable::Currency { customer, currency } => customer_currency(&customer, &currency),
        }
    }
}

/// A line cannot be quoted; `sku` names its article for a client that words the refusal itself.
impl From<OfferError> for Refusal {
    fn from(error: OfferError) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        let (code, title, detail, sku) = match error {
            OfferError::NoPrice { sku } => (
                LINE_PRICE_MISSING,
                "Article without a sales price",
                format!("{sku} has no sales price in EUR. Enter a price on the line."),
                sku,
            ),
            OfferError::Unit { sku } => (
                LINE_UNIT,
                "Unit does not fit the article",
                format!(
                    "{sku} is sold in another unit. Goods are sold per EA, services per H or LS, \
                     and the price uses the unit of the quantity."
                ),
                sku,
            ),
            OfferError::Measured { sku, unit } => (
                LINE_MEASURED,
                "Article not counted in pieces",
                format!(
                    "{sku} is counted in {unit} and cannot be sold by the piece yet. Use an \
                     article counted in pieces."
                ),
                sku,
            ),
            OfferError::UnknownArticle { sku } => (
                LINE_ARTICLE_UNKNOWN,
                "Article not for sale",
                format!("{sku} is not an article of this company or is discontinued."),
                sku,
            ),
            OfferError::PriceBasis { sku } => (
                LINE_PRICE_BASIS,
                "Sales price changed between net and incl. VAT",
                format!(
                    "The company switched between net prices and prices incl. VAT after this \
                     document was created, so the sales price of {sku} does not fit it. Enter a \
                     price on the line or create a new document."
                ),
                sku,
            ),
            OfferError::Line | OfferError::Value(_) => return status.into(),
        };
        Self::about(status, code, title, detail, &sku)
    }
}

/// The customer bills in a currency Sales does not sell in; `customer` and `currency` name it
/// for a client that words the refusal itself.
fn customer_currency(customer: &str, currency: &str) -> Refusal {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let body = serde_json::json!({
        "type": format!("{PROBLEMS}{CUSTOMER_CURRENCY}"),
        "title": "Customer currency not supported",
        "status": status.as_u16(),
        "detail": format!("{customer} bills in {currency}. Quotations and orders are only \
            possible for customers billing in EUR; change the customer's currency to EUR."),
        "customer": customer,
        "currency": currency,
    });
    Refusal(Box::new(
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(body),
        )
            .into_response(),
    ))
}

impl Refusal {
    /// A refusal about one article, named for a client that words it itself.
    fn about(status: StatusCode, code: &str, title: &str, detail: String, sku: &str) -> Self {
        let body = serde_json::json!({
            "type": format!("{PROBLEMS}{code}"),
            "title": title,
            "status": status.as_u16(),
            "detail": detail,
            "sku": sku,
        });
        Self(Box::new(
            (
                status,
                [(header::CONTENT_TYPE, "application/problem+json")],
                Json(body),
            )
                .into_response(),
        ))
    }

    /// A refusal about the quotation itself.
    fn invalid(code: &str, title: &str, detail: &str) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        let body = serde_json::json!({
            "type": format!("{PROBLEMS}{code}"),
            "title": title,
            "status": status.as_u16(),
            "detail": detail,
        });
        let kind = [(header::CONTENT_TYPE, "application/problem+json")];
        Self(Box::new((status, kind, Json(body)).into_response()))
    }

    /// Nothing says which quotation it is.
    pub(crate) fn unnamed() -> Self {
        Self::invalid(
            QUOTATION_UNNAMED,
            "Quotation without a customer and a subject",
            "Name the customer or give the quotation a subject, so that it can be found again.",
        )
    }

    /// Only a draft can be without a customer.
    pub(crate) fn customer_missing() -> Self {
        Self::invalid(
            CUSTOMER_MISSING,
            "Customer missing",
            "Choose the customer before issuing the quotation.",
        )
    }

    /// The customer has a name and a number, but no address to print; `customer` and
    /// `customer_id` name it for a client that leads there.
    pub(crate) fn address_missing(customer: Option<&Prospect>) -> Self {
        let Some(customer) = customer else {
            return Self::customer_missing();
        };
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        let body = serde_json::json!({
            "type": format!("{PROBLEMS}{ADDRESS_MISSING}"),
            "title": "Customer without an address",
            "status": status.as_u16(),
            "detail": format!("{} has no address yet. Enter address and terms at the customer \
                before issuing a quotation or creating an order.", customer.code()),
            "customer": customer.code(),
            "customer_id": customer.id(),
        });
        let kind = [(header::CONTENT_TYPE, "application/problem+json")];
        Self(Box::new((status, kind, Json(body)).into_response()))
    }

    /// The next version of an issued quotation is for the same customer.
    pub(crate) fn customer_kept() -> Self {
        Self::invalid(
            CUSTOMER_KEPT,
            "Customer cannot change",
            "A new version keeps the customer the quotation was issued to. Create a new \
             quotation for another customer.",
        )
    }

    /// A calculation is net; its prices cannot go into an offer whose prices include VAT.
    pub(crate) fn calculation_gross() -> Self {
        Self::invalid(
            CALCULATION_GROSS,
            "Quotation with prices incl. VAT",
            "The calculation works with net prices, but the prices of this quotation include \
             VAT. Enter the prices on the quotation yourself.",
        )
    }

    /// Money already came in, so the invoice cannot simply disappear from the open items.
    pub(crate) fn invoice_paid() -> Self {
        let status = StatusCode::CONFLICT;
        Self(Box::new(
            Problem::new(status)
                .with_type(format!("{PROBLEMS}{INVOICE_PAID}"), "Payments recorded")
                .with_detail(
                    "Payments are recorded for this invoice, so it cannot be cancelled. Credit \
                     the amount the customer gets back instead.",
                )
                .into_response(),
        ))
    }

    /// Cancelling would credit the credited part a second time.
    pub(crate) fn invoice_credited() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}sales-invoice-credited"),
                    "Part of the invoice credited",
                )
                .with_detail(
                    "A part of this invoice is credited already, so it cannot be cancelled as a \
                     whole. Credit the rest instead.",
                )
                .into_response(),
        ))
    }

    /// Another invoice was reduced by it.
    pub(crate) fn progress_deducted() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}sales-invoice-deducted"),
                    "Progress invoice already deducted",
                )
                .with_detail(
                    "A later invoice of the order deducts this progress invoice, so it cannot be \
                     cancelled. Cancel the later invoice first.",
                )
                .into_response(),
        ))
    }

    /// More was billed in advance than this delivery comes to at a rate or tax case.
    pub(crate) fn progress_left() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}sales-progress-left"),
                    "Progress invoice not fully deducted",
                )
                .with_detail(
                    "This is the final invoice of the order, but a progress invoice billed more \
                     at a VAT rate or tax case than is left to deduct it from. Credit the rest of \
                     the progress invoice first, or bill the lines as it did.",
                )
                .into_response(),
        ))
    }

    /// An invoice without its issuer's name and tax number is none.
    pub(crate) fn seller_incomplete() -> Self {
        Self::invalid(
            SELLER_INCOMPLETE,
            "Company data incomplete",
            "An invoice names the company with its address and its tax number or VAT ID. Complete \
             them in the company profile, then issue the invoice.",
        )
    }

    /// An order of the company for itself carries its name and address.
    pub(crate) fn company_missing() -> Self {
        Self::invalid(
            "sales-company-profile-missing",
            "Company data missing",
            "An internal order names the company. Enter the company profile, then create the order.",
        )
    }

    /// Goods leave with a delivery note, and that needs an order.
    pub(crate) fn direct_goods(sku: &str) -> Self {
        Self::about(
            StatusCode::UNPROCESSABLE_ENTITY,
            DIRECT_GOODS,
            "Goods need an order",
            "Only services in H or LS are invoiced without an order. Goods need an order and a \
             delivery; the invoice then bills the delivery note."
                .into(),
            sku,
        )
    }

    /// Prices, rates or terms changed since the preview; `total` is what it would be now.
    pub(crate) fn invoice_total_changed(total: &Money) -> Self {
        let status = StatusCode::CONFLICT;
        let body = serde_json::json!({
            "type": format!("{PROBLEMS}{INVOICE_TOTAL_CHANGED}"),
            "title": "Invoice total changed",
            "status": status.as_u16(),
            "detail": format!(
                "The invoice now comes to {} {}, not to expected_total. Nothing was issued; look \
                 at the preview again.",
                total.amount(),
                total.currency().as_str(),
            ),
            "total": total,
        });
        let kind = [(header::CONTENT_TYPE, "application/problem+json")];
        Self(Box::new((status, kind, Json(body)).into_response()))
    }

    /// Its periods are counted from the first day.
    pub(crate) fn recurring_schedule_fixed() -> Self {
        Self::invalid(
            RECURRING_SCHEDULE_FIXED,
            "Interval and start are fixed",
            "A period is already billed, so the interval and the first day no longer change. End \
             this recurring invoice and create a new one.",
        )
    }

    /// Somebody was faster, or the page is old.
    pub(crate) fn recurring_period_billed() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}{RECURRING_PERIOD_BILLED}"),
                    "Period already billed",
                )
                .with_detail(
                    "This period is billed already, or the recurring invoice was changed \
                     meanwhile. Reload it to see its last invoice and its next period.",
                )
                .into_response(),
        ))
    }

    /// What was agreed is no longer what the person saw.
    pub(crate) fn recurring_changed() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}{RECURRING_CHANGED}"),
                    "Recurring invoice changed",
                )
                .with_detail(
                    "The recurring invoice was changed after it was read. Nothing was issued; \
                     reload it and look at the preview again.",
                )
                .into_response(),
        ))
    }

    pub(crate) fn recurring_not_due() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(format!("{PROBLEMS}{RECURRING_NOT_DUE}"), "Period not due")
                .with_detail(
                    "This period has not started, an earlier one is not billed yet, or the \
                     recurring invoice has ended. Reload it to see its next period.",
                )
                .into_response(),
        ))
    }

    /// A delivery or service to a business abroad goes without VAT only with its VAT ID.
    pub(crate) fn customer_vat_id_missing() -> Self {
        Self::invalid(
            CUSTOMER_VAT_ID_MISSING,
            "VAT ID of the customer missing",
            "An invoice without VAT for a business in another country names its VAT ID. Enter it \
             at the customer, or charge VAT.",
        )
    }

    /// The same transfer was recorded already, perhaps by a colleague a moment ago.
    pub(crate) fn payment_repeated() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}sales-payment-repeated"),
                    "Payment already recorded",
                )
                .with_detail(
                    "The invoice already has a payment with this amount, date and reference. \
                     Record it again only if a second payment came in.",
                )
                .into_response(),
        ))
    }

    /// Granting the discount all the same is up to a person.
    pub(crate) fn cash_discount_late() -> Self {
        Self(Box::new(
            Problem::new(StatusCode::CONFLICT)
                .with_type(
                    format!("{PROBLEMS}sales-cash-discount-late"),
                    "Cash discount expired",
                )
                .with_detail(
                    "The payment came after the last day of the cash discount. Record it without \
                     the discount, or grant the discount all the same.",
                )
                .into_response(),
        ))
    }

    /// The file is no bank statement Sales can read exactly.
    pub(crate) fn bank_statement(detail: &str) -> Self {
        Self::invalid(BANK_STATEMENT, "Bank statement not readable", detail)
    }

    /// A cost line names an article or a bill of materials nobody knows.
    pub(crate) fn unknown_source(sku: &str, revision: Option<&str>) -> Self {
        let detail = match revision {
            Some(revision) => format!("{sku} has no bill of materials {revision}."),
            None => format!("{sku} is not an article of this company."),
        };
        Self::about(
            StatusCode::UNPROCESSABLE_ENTITY,
            CALCULATION_SOURCE_UNKNOWN,
            "Article or bill of materials unknown",
            detail,
            sku,
        )
    }

    /// The person may calculate, but not read what a cost line refers to.
    pub(crate) fn unreadable_source(sku: &str) -> Self {
        Self::about(
            StatusCode::FORBIDDEN,
            CALCULATION_SOURCE_FORBIDDEN,
            "Costs not readable",
            format!(
                "Reading what {sku} costs needs the permissions for articles and purchase prices \
                 and, for a bill of materials, for manufacturing plans."
            ),
            sku,
        )
    }
}

/// The code of a refusal for a customer whose profile currency is not EUR.
const CUSTOMER_CURRENCY: &str = "sales-customer-currency-unsupported";
const QUOTATION_UNNAMED: &str = "sales-quotation-unnamed";
const CUSTOMER_MISSING: &str = "sales-quotation-customer-missing";
const ADDRESS_MISSING: &str = "sales-customer-address-missing";
const CUSTOMER_KEPT: &str = "sales-quotation-customer-kept";
const LINE_PRICE_MISSING: &str = "sales-line-price-missing";
const LINE_UNIT: &str = "sales-line-unit";
const LINE_MEASURED: &str = "sales-line-measured";
const LINE_PRICE_BASIS: &str = "sales-line-price-basis";
const LINE_ARTICLE_UNKNOWN: &str = "sales-line-article-unknown";
const BANK_STATEMENT: &str = "sales-bank-statement-unreadable";
const CUSTOMER_VAT_ID_MISSING: &str = "sales-invoice-customer-vat-id-missing";
const SELLER_INCOMPLETE: &str = "sales-invoice-seller-incomplete";
const DIRECT_GOODS: &str = "sales-direct-invoice-goods";
const RECURRING_SCHEDULE_FIXED: &str = "sales-recurring-invoice-schedule-fixed";
const RECURRING_PERIOD_BILLED: &str = "sales-recurring-invoice-period-billed";
const INVOICE_TOTAL_CHANGED: &str = "sales-invoice-total-changed";
const RECURRING_CHANGED: &str = "sales-recurring-invoice-changed";
const RECURRING_NOT_DUE: &str = "sales-recurring-invoice-not-due";
const INVOICE_PAID: &str = "sales-invoice-paid";
const CALCULATION_GROSS: &str = "sales-calculation-gross-prices";
const CALCULATION_SOURCE_UNKNOWN: &str = "sales-calculation-source-unknown";
const CALCULATION_SOURCE_FORBIDDEN: &str = "sales-calculation-source-forbidden";

#[cfg(test)]
const CONTRACT: &str = include_str!("../../../contracts/openapi/sales-v1.yaml");

const CONFLICT: StatusCode = StatusCode::CONFLICT;
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

const QUOTATION_LINES: &str = "The customer, an article, a quantity or the requested delivery \
    date cannot be quoted. The customer must be an active customer, every quantity more than 0 \
    and at most 1000000 whole EA, 1000 hours to the hundredth or 1000 whole LS, and the delivery \
    date today or later.";
const DECISION: &str = "Only an issued quotation that is still valid can be accepted or \
    declined, at its current revision. Reload the quotation to see its status.";

const CALCULATION_CHANGED: &str = "The calculation or the quotation was changed meanwhile, or \
    this version is already issued. Reload it; an issued version is not changed.";

const CREDIT: &str = "A credit note needs a reason in one line of at most 140 characters and at \
    least one line of the invoice, each with a quantity or an amount of at most what is left of it. What a later invoice deducts of a progress invoice is not left.";

const DIRECT: &str = "The invoice needs an active customer billing in EUR, at least one service \
    with a valid quantity and price, a service period that ends on or after its first day, VAT \
    rates only for lines it bills, and payment days and a cash discount within their limits.";
const RECURRING: &str = "A recurring invoice needs a title in one line of at most 120 characters, \
    an active customer billing in EUR, at least one service with a valid quantity and price, and \
    valid dates.";

#[rustfmt::skip]
const REASONS: &[Reason] = &[
    ("POST", "/v1/sales/quotations", CONFLICT, "sales-quotation-id-in-use", "Quotation ID in use",
     "This quotation ID already belongs to another quotation. Create the quotation with a new ID."),
    ("POST", "/v1/sales/quotations", INVALID, "sales-quotation-lines", "Lines cannot be quoted", QUOTATION_LINES),
    ("PUT", "/v1/sales/quotations/{id}", CONFLICT, "sales-quotation-not-editable", "Quotation not editable",
     "Only a draft can be changed, and only at its current revision. Reload it; an issued version is not changed, start a new one instead."),
    ("PUT", "/v1/sales/quotations/{id}", INVALID, "sales-quotation-lines", "Lines cannot be quoted", QUOTATION_LINES),
    ("PUT", "/v1/sales/quotations/{id}/heading", CONFLICT, "sales-quotation-not-editable", "Quotation not editable",
     "Only a draft can be changed, and only at its current revision. Reload it; an issued version is not changed."),
    ("PUT", "/v1/sales/quotations/{id}/heading", INVALID, "sales-quotation-lines", "Customer or subject not valid",
     "The customer must be an active customer billing in EUR, and the subject one line of at most 80 characters."),
    ("POST", "/v1/sales/quotations/{id}/issue", CONFLICT, "sales-quotation-not-issuable", "Quotation not issuable",
     "The quotation is no longer a draft or was changed meanwhile. Reload it and issue its current revision."),
    ("POST", "/v1/sales/quotations/{id}/issue", INVALID, "sales-quotation-valid-until", "Validity in the past",
     "valid_until must be a date and time in the future, and the quotation needs at least one line."),
    ("POST", "/v1/sales/quotations/{id}/versions", CONFLICT, "sales-quotation-version-not-startable", "New version not possible",
     "A new version starts from an issued quotation the customer has not accepted, one at a time. Reload the quotation to see its status."),
    ("POST", "/v1/sales/quotations/{id}/draft-version/discard", CONFLICT, "sales-quotation-no-draft-version", "No new version to discard",
     "The quotation has no unissued version or was changed meanwhile. Reload it."),
    ("GET", "/v1/sales/quotations/{id}/versions/{version}/pdf", CONFLICT, "sales-quotation-version-not-issued", "Version not issued",
     "A version has a document once it is issued."),
    ("PUT", "/v1/sales/quotations/{id}/calculation", CONFLICT, "sales-calculation-changed", "Calculation not saved", CALCULATION_CHANGED),
    ("PUT", "/v1/sales/quotations/{id}/calculation", INVALID, "sales-calculation-invalid", "Calculation not valid",
     "A line, a percentage or the rounding step is not valid. Labour counts in H or LS, a bill of materials in whole EA, prices are in EUR, and rates use the unit of the quantity."),
    ("POST", "/v1/sales/quotations/{id}/calculation/recalculate", CONFLICT, "sales-calculation-changed", "Calculation not saved", CALCULATION_CHANGED),
    ("POST", "/v1/sales/quotations/{id}/calculation/offer", CONFLICT, "sales-calculation-changed", "Offer not written", CALCULATION_CHANGED),
    ("POST", "/v1/sales/quotations/{id}/calculation/offer", INVALID, "sales-calculation-incomplete", "Calculation incomplete",
     "Every package needs a price before the offer can be written. Enter the missing quantities, charge rates and purchase prices."),
    ("POST", "/v1/sales/calculations", CONFLICT, "sales-quotation-id-in-use", "Quotation ID in use",
     "This quotation ID already belongs to another quotation. Start the calculation with a new ID."),
    ("POST", "/v1/sales/calculations", INVALID, "sales-calculation-invalid", "Calculation not valid",
     "The customer must be an active customer billing in EUR, and every line, percentage and the rounding step must be valid."),
    ("POST", "/v1/sales/calculations/{id}/discard", CONFLICT, "sales-calculation-not-discardable", "Calculation not deleted",
     "Only a calculation whose quotation was never issued can be deleted, and only as it was last read. Reload it."),
    ("POST", "/v1/sales/quotations/{id}/calculation/copy", CONFLICT, "sales-quotation-id-in-use", "Quotation ID in use",
     "This quotation ID already belongs to another quotation. Copy the calculation with a new ID."),
    ("POST", "/v1/sales/quotations/{id}/calculation/copy", INVALID, "sales-quotation-lines", "Customer cannot be quoted",
     "The customer must be an active customer billing in EUR."),
    ("POST", "/v1/sales/quotations/{id}/accept", CONFLICT, "sales-quotation-not-open", "Quotation not open", DECISION),
    ("POST", "/v1/sales/quotations/{id}/accept", INVALID, "sales-quotation-expired", "Quotation expired",
     "The quotation has expired. Issue a new quotation to the customer."),
    ("POST", "/v1/sales/quotations/{id}/decline", CONFLICT, "sales-quotation-not-open", "Quotation not open", DECISION),
    ("POST", "/v1/sales/quotations/{id}/decline", INVALID, "sales-quotation-expired", "Quotation expired",
     "The quotation has expired; it needs no decision."),
    ("POST", "/v1/sales/quotations/{id}/conversion", CONFLICT, "sales-quotation-not-convertible", "Quotation not convertible",
     "Only an accepted quotation converts into an order, once, at its current revision. Reload it: it may already have an order."),
    ("POST", "/v1/sales/quotations/{id}/conversion", INVALID, "sales-delivery-date-past", "Delivery date in the past",
     "The delivery date lies in the past. Choose today or a later date."),
    ("POST", "/v1/sales/orders/{id}/confirmation", CONFLICT, "sales-order-not-confirmable", "Order not confirmable",
     "The order was changed meanwhile or is already confirmed or cancelled. Reload it and confirm its current revision."),
    ("POST", "/v1/sales/orders/{id}/change", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and change its current revision."),
    ("POST", "/v1/sales/orders/{id}/change", INVALID, "sales-order-not-changeable", "Order cannot change",
     "The change cannot be applied: goods have shipped, a service is invoiced, a line of a service already done would change, the order is cancelled, the delivery date lies in the past, or a line or quantity is not valid. After shipping, cancel the open rest instead."),
    ("POST", "/v1/sales/orders/{id}/details", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and correct its current revision."),
    ("POST", "/v1/sales/orders/{id}/details", INVALID, "sales-order-details-invalid", "Correction not possible",
     "The order is cancelled, a line is on a valid invoice, or a price, the order number or the address is not valid. Cancel the invoice first to correct a price it bills."),
    ("POST", "/v1/sales/orders/{id}/cancellation", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and cancel its current revision."),
    ("POST", "/v1/sales/orders/{id}/cancellation", INVALID, "sales-order-not-cancellable", "Order cannot be cancelled",
     "Goods of this order have shipped, a service is invoiced or it is already cancelled: cancel the open rest instead. A progress invoice is open: cancel or credit it first."),
    ("POST", "/v1/sales/orders/{id}/remainder-cancellation", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and try again."),
    ("POST", "/v1/sales/orders/{id}/remainder-cancellation", INVALID, "sales-order-no-open-rest", "No open rest to cancel",
     "Only a confirmed order with an open rest can shrink, each line to at least what shipped. If nothing shipped yet, cancel the order."),
    ("POST", "/v1/sales/orders/{id}/invoices", CONFLICT, "sales-invoice-not-issuable", "Invoice not issuable",
     "The order is not confirmed, was changed meanwhile, or a delivery note or service is already billed. Reload the order and bill what is not yet invoiced."),
    ("POST", "/v1/sales/orders/{id}/invoices", INVALID, "sales-invoice-invalid", "Invoice cannot be issued",
     "Nothing is left to bill, a delivery note is not one of this order's shipments, a service is not done yet, a VAT rate names a line the invoice does not bill, a progress invoice asks for more than is left to bill, or payment days or cash discount are out of range."),
    ("POST", "/v1/sales/orders/{id}/invoices:preview", CONFLICT, "sales-invoice-not-issuable", "Invoice not issuable",
     "The order is not confirmed, was changed meanwhile, or a delivery note or service is already billed. Reload the order and bill what is not yet invoiced."),
    ("POST", "/v1/sales/orders/{id}/invoices:preview", INVALID, "sales-invoice-invalid", "Invoice cannot be issued",
     "Nothing is left to bill, a delivery note is not one of this order's shipments, a service is not done yet, a VAT rate names a line the invoice does not bill, a progress invoice asks for more than is left to bill, or payment days or cash discount are out of range."),
    ("POST", "/v1/sales/invoices", CONFLICT, "sales-invoice-command-in-use", "Command ID in use",
     "This command ID already belongs to another invoice or order. Look for the invoice in the list before you issue it again with a new ID."),
    ("POST", "/v1/sales/invoices", INVALID, "sales-invoice-invalid", "Invoice cannot be issued", DIRECT),
    ("POST", "/v1/sales/invoices:preview", INVALID, "sales-invoice-invalid", "Invoice cannot be issued", DIRECT),
    ("POST", "/v1/sales/recurring-invoices", CONFLICT, "sales-recurring-invoice-id-in-use", "ID in use",
     "This ID already belongs to another recurring invoice. Create it with a new ID."),
    ("POST", "/v1/sales/recurring-invoices", INVALID, "sales-recurring-invoice-invalid", "Recurring invoice not valid", RECURRING),
    ("PUT", "/v1/sales/recurring-invoices/{id}", CONFLICT, "sales-recurring-invoice-changed", "Recurring invoice not saved",
     "The recurring invoice was changed or billed meanwhile. Reload it and make the change again."),
    ("PUT", "/v1/sales/recurring-invoices/{id}", INVALID, "sales-recurring-invoice-invalid", "Recurring invoice not valid", RECURRING),
    ("POST", "/v1/sales/recurring-invoices/{id}/invoices", INVALID, "sales-invoice-invalid", "Invoice cannot be issued", DIRECT),
    ("POST", "/v1/sales/recurring-invoices/{id}/invoices:preview", INVALID, "sales-invoice-invalid", "Invoice cannot be issued", DIRECT),
    ("POST", "/v1/sales/invoices/{id}/cancellation", CONFLICT, "sales-invoice-cancelled", "Invoice already cancelled",
     "The invoice was already cancelled. Reload it to see the cancellation document."),
    ("POST", "/v1/sales/invoices/{id}/cancellation", INVALID, "sales-invoice-cancellation-invalid", "Reason missing",
     "Say in one line of at most 140 characters why the invoice is cancelled; the customer reads it on the document."),
    ("POST", "/v1/sales/invoices/{id}/credits", CONFLICT, "sales-invoice-credit-conflict", "Credit note not issued",
     "The invoice is cancelled, or this command ID was used for another credit note. Reload the invoice."),
    ("POST", "/v1/sales/invoices/{id}/credits", INVALID, "sales-invoice-credit-invalid", "Credit note not valid", CREDIT),
    ("POST", "/v1/sales/invoices/{id}/credits:preview", CONFLICT, "sales-invoice-credit-conflict", "Credit note not possible",
     "The invoice is cancelled. Reload it."),
    ("POST", "/v1/sales/invoices/{id}/credits:preview", INVALID, "sales-invoice-credit-invalid", "Credit note not valid", CREDIT),
    ("POST", "/v1/sales/invoices/{id}/payments", CONFLICT, "sales-payment-exceeds-balance", "Payment not recorded",
     "The payment is more than the open balance of the invoice, a refund is more than the customer gets back, it is short of the balance by more than the cash discount, the invoice was cancelled, or this command ID was used for another payment. Reload the invoice and record at most its balance."),
    ("POST", "/v1/sales/invoices/{id}/payments", INVALID, "sales-payment-invalid", "Payment not valid",
     "A payment needs an amount in the invoice currency other than zero, a payment date no later than today and a reference."),
    ("POST", "/v1/sales/invoices/{id}/payments/{payment_id}/reversal", CONFLICT, "sales-payment-changed", "Payment not taken back",
     "The payments of this invoice changed meanwhile, or this command ID was used for another one. Reload the invoice and try again."),
    ("POST", "/v1/sales/invoices/{id}/payments/{payment_id}/reversal", INVALID, "sales-payment-reversal-invalid", "Reason missing",
     "Say in one line of at most 140 characters why the payment is taken back."),
    ("PUT", "/v1/sales/invoice-numbers", CONFLICT, "sales-invoice-numbers-started", "Invoice numbers already in use",
     "The company has already issued an invoice. Invoice numbers continue without a gap from there."),
    ("PUT", "/v1/sales/invoice-numbers", INVALID, "sales-invoice-numbers-invalid", "Start number not valid",
     "The next invoice number is a whole number from 1 to 99999999."),
];

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, Bytes, to_bytes};

    async fn body(response: Response) -> Bytes {
        to_bytes(response.into_body(), 4096).await.unwrap()
    }

    #[tokio::test]
    async fn a_bare_refusal_says_why_and_other_responses_pass() {
        let (method, route, status, code, _, detail) = REASONS[0];
        let refused = explained(method, Some(route), status.into_response());
        assert_eq!(refused.status(), status);
        assert_eq!(
            refused.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let problem: serde_json::Value = serde_json::from_slice(&body(refused).await).unwrap();
        assert_eq!(problem["type"], format!("{PROBLEMS}{code}"));
        assert_eq!(problem["detail"], detail);
        assert!(
            body(explained(method, Some("/unknown"), status.into_response()))
                .await
                .is_empty()
        );
        assert!(
            body(explained("GET", Some(route), status.into_response()))
                .await
                .is_empty()
        );
        let own = (status, Body::from("own")).into_response();
        assert_eq!(body(explained(method, Some(route), own)).await, "own");
    }

    #[tokio::test]
    async fn a_foreign_currency_customer_is_named_with_the_currency() {
        let refused = Refusal::from(NotQuotable::Currency {
            customer: "K-10002".into(),
            currency: "CHF".into(),
        })
        .into_response();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let problem: serde_json::Value = serde_json::from_slice(&body(refused).await).unwrap();
        assert_eq!(problem["type"], format!("{PROBLEMS}{CUSTOMER_CURRENCY}"));
        assert_eq!(
            (&problem["customer"], &problem["currency"]),
            (&"K-10002".into(), &"CHF".into())
        );
        assert!(
            problem["detail"]
                .as_str()
                .unwrap()
                .starts_with("K-10002 bills in CHF.")
        );
        assert!(CONTRACT.contains(CUSTOMER_CURRENCY));
        for code in [
            QUOTATION_UNNAMED,
            CUSTOMER_MISSING,
            CUSTOMER_KEPT,
            ADDRESS_MISSING,
            LINE_PRICE_MISSING,
            LINE_UNIT,
            LINE_MEASURED,
            LINE_ARTICLE_UNKNOWN,
            LINE_PRICE_BASIS,
            DIRECT_GOODS,
            INVOICE_TOTAL_CHANGED,
            RECURRING_SCHEDULE_FIXED,
            RECURRING_PERIOD_BILLED,
            RECURRING_NOT_DUE,
            BANK_STATEMENT,
            CALCULATION_GROSS,
            CALCULATION_SOURCE_UNKNOWN,
            CALCULATION_SOURCE_FORBIDDEN,
        ] {
            assert!(CONTRACT.contains(code), "{code}");
        }
        let sku = "LE-B-001".to_owned();
        let unpriced = Refusal::from(OfferError::NoPrice { sku }).into_response();
        let problem: serde_json::Value = serde_json::from_slice(&body(unpriced).await).unwrap();
        assert_eq!(problem["sku"], "LE-B-001");
        assert_eq!(problem["type"], format!("{PROBLEMS}{LINE_PRICE_MISSING}"));
        let other = Refusal::from(NotQuotable::Customer).into_response();
        assert!(body(other).await.is_empty());
    }

    #[test]
    fn every_reason_names_a_published_route_once() {
        for (index, (method, route, status, code, title, detail)) in REASONS.iter().enumerate() {
            assert!(CONTRACT.contains(&format!("\n  {route}:")), "{route}");
            assert!(status.is_client_error() && !code.is_empty() && !title.is_empty());
            assert!(detail.ends_with('.'), "{code}");
            assert!(
                REASONS[..index]
                    .iter()
                    .all(|other| (other.0, other.1, other.2) != (*method, *route, *status)),
                "{method} {route} {status}"
            );
        }
    }
}
