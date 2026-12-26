//! Reading a supplier's e-invoice: CII (ZUGFeRD, Factur-X, XRechnung) or UBL (XRechnung)
//! Invoice and CreditNote, as XML or as the XML embedded in a ZUGFeRD/Factur-X PDF.
//!
//! The XML parser never reads a document type declaration, so no entity, internal or external,
//! is ever expanded; such a file is refused like any malformed one. Only the fields the check
//! needs are read; everything else in the file stays in the original, which is kept unchanged.
use jiff::civil::Date;
use nabs_values::Decimal;
use roxmltree::{Document, Node, ParsingOptions};
use serde::{Deserialize, Serialize};

/// Largest XML read; real invoices are a few hundred kilobytes at most.
pub(crate) const MAX_XML_BYTES: usize = 4 * 1024 * 1024;
/// Largest PDF read, the attachment limit of mail intake.
pub(crate) const MAX_PDF_BYTES: usize = 10 * 1024 * 1024;
const MAX_NODES: u32 = 200_000;
const MAX_LINES: usize = 1000;
const MAX_TEXT: usize = 300;

const CII: &str = "urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100";
const UBL_INVOICE: &str = "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2";
const UBL_CREDIT_NOTE: &str = "urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Syntax {
    Cii,
    Ubl,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DocumentKind {
    Invoice,
    CreditNote,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Party {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vat_id: Option<String>,
    /// The seller's own identifier (BT-29), when the file has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Line {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seller_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buyer_item_id: Option<String>,
    /// The order line the supplier refers to (BT-132), as the file states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_line: Option<String>,
    pub quantity: Decimal,
    /// UN/ECE Recommendation 20 unit code, e.g. `H87` (piece) or `C62` (one).
    pub unit: String,
    /// Net price per `price_basis` units (1 when the file states no basis).
    pub unit_price: Decimal,
    pub price_basis: Decimal,
    /// What the line's own charges add and its discounts take off (negative); part of `net`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustment: Option<Decimal>,
    pub net: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vat_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vat_percent: Option<Decimal>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct VatBreakdown {
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<Decimal>,
    pub basis: Decimal,
    pub amount: Decimal,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Totals {
    /// Sum of the line net amounts (BT-106).
    pub lines: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowances: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charges: Option<Decimal>,
    /// Net amount (BT-109).
    pub net: Decimal,
    /// VAT (BT-110); zero when the file states none.
    pub vat: Decimal,
    /// Gross amount (BT-112).
    pub gross: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepaid: Option<Decimal>,
    /// Amount due for payment (BT-115).
    pub due: Decimal,
}

/// The cash discount an XRechnung states in its payment terms (`#SKONTO#TAGE=14#PROZENT=2.00#`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct CashDiscount {
    pub days: u16,
    pub percent: Decimal,
    /// Issue date plus `days`.
    pub until: String,
}

/// What the check reads from an e-invoice.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Invoice {
    pub syntax: Syntax,
    pub kind: DocumentKind,
    pub number: String,
    pub type_code: String,
    pub issue_date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_date: Option<String>,
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_reference: Option<String>,
    pub seller: Party,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buyer_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buyer_vat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_terms: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<CashDiscount>,
    pub lines: Vec<Line>,
    pub vat: Vec<VatBreakdown>,
    pub totals: Totals,
}

/// Why a file is not read as an e-invoice. The text is safe to show.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    TooLarge,
    NotXml,
    Malformed,
    NotInvoice,
    NoEmbeddedInvoice,
    Missing(Vec<&'static str>),
    Invalid(&'static str),
}

impl Refusal {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::TooLarge => "The file is larger than an e-invoice may be".into(),
            Self::NotXml => "The file is neither an XML e-invoice nor a PDF with one".into(),
            Self::Malformed => {
                "The XML is not well-formed or has a document type declaration".into()
            }
            Self::NotInvoice => {
                "The XML is not an e-invoice: expected a CII CrossIndustryInvoice or a UBL Invoice or CreditNote".into()
            }
            Self::NoEmbeddedInvoice => {
                "The PDF has no embedded ZUGFeRD, Factur-X or XRechnung invoice".into()
            }
            Self::Missing(fields) => format!("The e-invoice lacks {}", fields.join(", ")),
            Self::Invalid(field) => format!("The e-invoice has an invalid {field}"),
        }
    }
}

/// The XML of the file: the file itself, or the invoice embedded in a PDF.
pub(crate) fn xml_of(bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
    if bytes.starts_with(b"%PDF-") {
        if bytes.len() > MAX_PDF_BYTES {
            return Err(Refusal::TooLarge);
        }
        return embedded_xml(bytes);
    }
    if bytes.len() > MAX_XML_BYTES {
        return Err(Refusal::TooLarge);
    }
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if !text.trim_ascii_start().starts_with(b"<") {
        return Err(Refusal::NotXml);
    }
    Ok(bytes.to_vec())
}

/// The embedded file of a ZUGFeRD/Factur-X/XRechnung PDF. Nothing in the PDF is rendered or run.
fn embedded_xml(bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
    const NAMES: [&str; 4] = [
        "factur-x.xml",
        "zugferd-invoice.xml",
        "xrechnung.xml",
        "zugferd_invoice.xml",
    ];
    let document = lopdf::Document::load_mem(bytes).map_err(|_| Refusal::NoEmbeddedInvoice)?;
    if document.is_encrypted() {
        return Err(Refusal::NoEmbeddedInvoice);
    }
    let mut fallback = None;
    for object in document.objects.values() {
        let Ok(spec) = object.as_dict() else {
            continue;
        };
        let Ok(files) = spec.get(b"EF").and_then(|ef| match ef {
            lopdf::Object::Reference(id) => document.get_dictionary(*id),
            other => other.as_dict(),
        }) else {
            continue;
        };
        let name = [b"UF".as_slice(), b"F".as_slice()]
            .iter()
            .find_map(|key| spec.get(key).ok())
            // The name is often UTF-16.
            .and_then(|name| lopdf::decode_text_string(name).ok())
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_default();
        let Some(stream) = [b"UF".as_slice(), b"F".as_slice()]
            .iter()
            .find_map(|key| files.get(key).ok())
            .and_then(|file| file.as_reference().ok())
            .and_then(|id| document.get_object(id).ok())
            .and_then(|object| object.as_stream().ok())
        else {
            continue;
        };
        let content = if stream.dict.get(b"Filter").is_ok() {
            stream
                .decompressed_content_with_limit(MAX_XML_BYTES)
                .map_err(|_| Refusal::NoEmbeddedInvoice)?
        } else {
            stream.content.clone()
        };
        if content.len() > MAX_XML_BYTES {
            return Err(Refusal::TooLarge);
        }
        if NAMES.contains(&name.as_str()) {
            return Ok(content);
        }
        if name.ends_with(".xml") && fallback.is_none() {
            fallback = Some(content);
        }
    }
    fallback.ok_or(Refusal::NoEmbeddedInvoice)
}

/// Parses the XML of an e-invoice and reads the fields the check needs.
pub(crate) fn parse(xml: &[u8]) -> Result<Invoice, Refusal> {
    let text = std::str::from_utf8(xml).map_err(|_| Refusal::Malformed)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(text, options).map_err(|_| Refusal::Malformed)?;
    let root = document.root_element();
    let mut missing = Vec::new();
    let invoice = match (root.tag_name().namespace(), root.tag_name().name()) {
        (Some(CII), "CrossIndustryInvoice") => cii(root, &mut missing),
        (Some(UBL_INVOICE), "Invoice") => ubl(root, DocumentKind::Invoice, &mut missing),
        (Some(UBL_CREDIT_NOTE), "CreditNote") => ubl(root, DocumentKind::CreditNote, &mut missing),
        _ => return Err(Refusal::NotInvoice),
    }?;
    if !missing.is_empty() {
        missing.dedup();
        return Err(Refusal::Missing(missing));
    }
    invoice.ok_or(Refusal::Malformed)
}

// --- reading helpers ---------------------------------------------------------

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

fn at<'a, 'i>(node: Node<'a, 'i>, path: &[&str]) -> Option<Node<'a, 'i>> {
    path.iter().try_fold(node, |node, name| child(node, name))
}

/// Trimmed text without control characters, at most [`MAX_TEXT`] characters; none when empty.
fn text(node: Option<Node<'_, '_>>) -> Option<String> {
    let value: String = node?
        .text()?
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_TEXT)
        .collect();
    (!value.is_empty()).then_some(value)
}

/// A decimal as XML Schema writes it: optional sign, digits, optional fraction.
pub(crate) fn number(value: &str) -> Option<Decimal> {
    let value = value.trim();
    let (negative, digits) = match value.as_bytes().first()? {
        b'-' => (true, &value[1..]),
        b'+' => (false, &value[1..]),
        _ => (false, value),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let fraction = fraction.trim_end_matches('0');
    if (whole.is_empty() && fraction.is_empty() && !digits.contains('0'))
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || whole.len() > 18
        || fraction.len() > 6
    {
        return None;
    }
    let units: i128 = format!("0{whole}{fraction}").parse().ok()?;
    let scale = u8::try_from(fraction.len()).ok()?;
    Decimal::new(if negative { -units } else { units }, scale).ok()
}

struct Reader<'m> {
    missing: &'m mut Vec<&'static str>,
}

impl Reader<'_> {
    fn text(&mut self, node: Option<Node<'_, '_>>, field: &'static str) -> String {
        text(node).unwrap_or_else(|| {
            self.missing.push(field);
            String::new()
        })
    }

    fn amount(
        &mut self,
        node: Option<Node<'_, '_>>,
        field: &'static str,
    ) -> Result<Decimal, Refusal> {
        match text(node) {
            None => {
                self.missing.push(field);
                Ok(Decimal::ZERO)
            }
            Some(value) => number(&value).ok_or(Refusal::Invalid(field)),
        }
    }

    /// The net price of a line and the quantity it is for, 1 when the file states none. A price
    /// with more than six decimals is kept exact for a larger quantity: 0.061232374 per kWh is
    /// 61.232374 per 1000.
    fn price(
        &mut self,
        price: Option<Node<'_, '_>>,
        basis: Option<Node<'_, '_>>,
    ) -> Result<(Decimal, Decimal), Refusal> {
        const BASIS: Refusal = Refusal::Invalid("price basis");
        let basis = match optional_amount(basis, "price basis")?.filter(Decimal::is_positive) {
            Some(basis) => basis,
            None => Decimal::new(1, 0).map_err(|_| BASIS)?,
        };
        let stated = text(price).unwrap_or_default();
        let Some((whole, fraction)) = stated
            .trim_end_matches('0')
            .split_once('.')
            .filter(|(_, fraction)| fraction.is_ascii() && fraction.len() > 6)
        else {
            return Ok((self.amount(price, "line net price")?, basis));
        };
        let (moved, rest) = fraction.split_at(fraction.len() - 6);
        let price =
            number(&format!("{whole}{moved}.{rest}")).ok_or(Refusal::Invalid("line net price"))?;
        let basis = u32::try_from(moved.len())
            .ok()
            .and_then(|digits| 10i128.checked_pow(digits))
            .and_then(|factor| basis.units().checked_mul(factor))
            .and_then(|units| Decimal::new(units, basis.scale()).ok())
            .ok_or(BASIS)?;
        Ok((price, basis))
    }
}

fn optional_amount(
    node: Option<Node<'_, '_>>,
    field: &'static str,
) -> Result<Option<Decimal>, Refusal> {
    text(node)
        .map(|value| number(&value).ok_or(Refusal::Invalid(field)))
        .transpose()
}

/// The charges less the discounts of a line, in either syntax; none when it states none.
fn adjustment(line: Option<Node<'_, '_>>, name: &str) -> Result<Option<Decimal>, Refusal> {
    const FIELD: &str = "line discount or charge";
    let mut sum = None;
    for item in line.into_iter().flat_map(|line| children(line, name)) {
        let amount = child(item, "ActualAmount").or_else(|| child(item, "Amount"));
        let Some(amount) = optional_amount(amount, FIELD)? else {
            continue;
        };
        let indicator = child(item, "ChargeIndicator");
        let charge = matches!(
            text(indicator.and_then(|i| child(i, "Indicator")).or(indicator)).as_deref(),
            Some("true" | "1")
        );
        let amount = if charge { amount } else { amount.negate() };
        sum = Some(
            sum.unwrap_or(Decimal::ZERO)
                .checked_add(&amount)
                .map_err(|_| Refusal::Invalid(FIELD))?,
        );
    }
    Ok(sum)
}

fn iso_date(value: &str, field: &'static str) -> Result<String, Refusal> {
    value
        .parse::<Date>()
        .map(|date| date.to_string())
        .map_err(|_| Refusal::Invalid(field))
}

/// A CII date: format 102 (`20261218`) as the standard requires.
fn cii_date(node: Option<Node<'_, '_>>, field: &'static str) -> Result<Option<String>, Refusal> {
    let Some(node) = node.and_then(|node| child(node, "DateTimeString")) else {
        return Ok(None);
    };
    let Some(value) = text(Some(node)) else {
        return Ok(None);
    };
    if value.len() != 8 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::Invalid(field));
    }
    iso_date(
        &format!("{}-{}-{}", &value[..4], &value[4..6], &value[6..]),
        field,
    )
    .map(Some)
}

fn ubl_date(node: Option<Node<'_, '_>>, field: &'static str) -> Result<Option<String>, Refusal> {
    text(node).map(|value| iso_date(&value, field)).transpose()
}

/// The VAT identifier among the tax registrations, else none.
fn cii_vat_id(party: Node<'_, '_>) -> Option<String> {
    children(party, "SpecifiedTaxRegistration")
        .filter_map(|registration| child(registration, "ID"))
        .find(|id| id.attribute("schemeID") == Some("VA"))
        .and_then(|id| text(Some(id)))
}

fn ubl_vat_id(party: Node<'_, '_>) -> Option<String> {
    children(party, "PartyTaxScheme")
        .find(|scheme| text(at(*scheme, &["TaxScheme", "ID"])).as_deref() == Some("VAT"))
        .and_then(|scheme| text(child(scheme, "CompanyID")))
}

fn cash_discount(terms: Option<&str>, issue_date: &str) -> Option<CashDiscount> {
    let terms = terms?;
    let start = terms.find("#SKONTO#")?;
    let mut days = None;
    let mut percent = None;
    for part in terms[start + 8..].split('#').take(4) {
        if let Some(value) = part.strip_prefix("TAGE=") {
            days = value.trim().parse::<u16>().ok();
        } else if let Some(value) = part.strip_prefix("PROZENT=") {
            percent = number(value);
        }
    }
    let (days, percent) = (days?, percent?);
    let until = issue_date
        .parse::<Date>()
        .ok()?
        .checked_add(jiff::Span::new().days(i64::from(days)))
        .ok()?;
    Some(CashDiscount {
        days,
        percent,
        until: until.to_string(),
    })
}

fn kind_of(type_code: &str, root: DocumentKind) -> DocumentKind {
    // 381 credit note, 261 self-billed credit note; everything else is an invoice.
    if root == DocumentKind::CreditNote || matches!(type_code, "381" | "261" | "396" | "532") {
        DocumentKind::CreditNote
    } else {
        DocumentKind::Invoice
    }
}

// --- CII ---------------------------------------------------------------------

fn cii(root: Node<'_, '_>, missing: &mut Vec<&'static str>) -> Result<Option<Invoice>, Refusal> {
    let mut read = Reader { missing };
    let document = child(root, "ExchangedDocument");
    let number = read.text(document.and_then(|d| child(d, "ID")), "invoice number");
    let type_code =
        text(document.and_then(|d| child(d, "TypeCode"))).unwrap_or_else(|| "380".into());
    let issue_date = cii_date(
        document.and_then(|d| child(d, "IssueDateTime")),
        "issue date",
    )?;
    if issue_date.is_none() {
        read.missing.push("issue date");
    }
    let Some(transaction) = child(root, "SupplyChainTradeTransaction") else {
        read.missing.push("trade transaction");
        return Ok(None);
    };
    let agreement = child(transaction, "ApplicableHeaderTradeAgreement");
    let settlement = child(transaction, "ApplicableHeaderTradeSettlement");
    let seller_node = agreement.and_then(|a| child(a, "SellerTradeParty"));
    let seller = Party {
        name: read.text(seller_node.and_then(|s| child(s, "Name")), "seller name"),
        vat_id: seller_node.and_then(cii_vat_id),
        id: text(seller_node.and_then(|s| child(s, "ID"))),
    };
    let buyer = agreement.and_then(|a| child(a, "BuyerTradeParty"));
    let buyer_name = text(buyer.and_then(|b| child(b, "Name")));
    let buyer_vat_id = buyer.and_then(cii_vat_id);
    let order_reference =
        text(agreement.and_then(|a| at(a, &["BuyerOrderReferencedDocument", "IssuerAssignedID"])));
    let delivery_date = cii_date(
        at(
            transaction,
            &[
                "ApplicableHeaderTradeDelivery",
                "ActualDeliverySupplyChainEvent",
                "OccurrenceDateTime",
            ],
        ),
        "delivery date",
    )?;
    let currency = read.text(
        settlement.and_then(|s| child(s, "InvoiceCurrencyCode")),
        "currency",
    );
    let terms = settlement.and_then(|s| child(s, "SpecifiedTradePaymentTerms"));
    let payment_terms = text(terms.and_then(|t| child(t, "Description")));
    let due_date = cii_date(terms.and_then(|t| child(t, "DueDateDateTime")), "due date")?;
    let summation =
        settlement.and_then(|s| child(s, "SpecifiedTradeSettlementHeaderMonetarySummation"));
    let field = |name| summation.and_then(|s| child(s, name));
    let vat_total = summation.and_then(|s| {
        children(s, "TaxTotalAmount")
            .find(|node| node.attribute("currencyID").is_none_or(|id| id == currency))
    });
    let totals = Totals {
        lines: read.amount(field("LineTotalAmount"), "line total")?,
        allowances: optional_amount(field("AllowanceTotalAmount"), "allowance total")?,
        charges: optional_amount(field("ChargeTotalAmount"), "charge total")?,
        net: read.amount(field("TaxBasisTotalAmount"), "net total")?,
        vat: optional_amount(vat_total, "VAT total")?.unwrap_or(Decimal::ZERO),
        gross: read.amount(field("GrandTotalAmount"), "gross total")?,
        prepaid: optional_amount(field("TotalPrepaidAmount"), "prepaid amount")?,
        due: read.amount(field("DuePayableAmount"), "amount due")?,
    };
    let mut vat = Vec::new();
    for tax in settlement
        .into_iter()
        .flat_map(|s| children(s, "ApplicableTradeTax"))
    {
        vat.push(VatBreakdown {
            category: read.text(child(tax, "CategoryCode"), "VAT category"),
            percent: optional_amount(child(tax, "RateApplicablePercent"), "VAT rate")?,
            basis: read.amount(child(tax, "BasisAmount"), "VAT basis")?,
            amount: read.amount(child(tax, "CalculatedAmount"), "VAT amount")?,
        });
    }
    let mut lines = Vec::new();
    for item in children(transaction, "IncludedSupplyChainTradeLineItem") {
        if lines.len() == MAX_LINES {
            return Err(Refusal::Invalid("number of lines"));
        }
        let product = child(item, "SpecifiedTradeProduct");
        let line_agreement = child(item, "SpecifiedLineTradeAgreement");
        let price = line_agreement.and_then(|a| child(a, "NetPriceProductTradePrice"));
        let (unit_price, price_basis) = read.price(
            price.and_then(|p| child(p, "ChargeAmount")),
            price.and_then(|p| child(p, "BasisQuantity")),
        )?;
        let quantity = at(item, &["SpecifiedLineTradeDelivery", "BilledQuantity"]);
        let tax = at(
            item,
            &["SpecifiedLineTradeSettlement", "ApplicableTradeTax"],
        );
        lines.push(Line {
            id: read.text(
                at(item, &["AssociatedDocumentLineDocument", "LineID"]),
                "line number",
            ),
            name: read.text(product.and_then(|p| child(p, "Name")), "line item name"),
            seller_item_id: text(product.and_then(|p| child(p, "SellerAssignedID"))),
            buyer_item_id: text(product.and_then(|p| child(p, "BuyerAssignedID"))),
            order_line: text(
                line_agreement.and_then(|a| at(a, &["BuyerOrderReferencedDocument", "LineID"])),
            ),
            quantity: read.amount(quantity, "line quantity")?,
            unit: quantity
                .and_then(|q| q.attribute("unitCode"))
                .map(str::trim)
                .filter(|unit| !unit.is_empty() && unit.len() <= 8)
                .unwrap_or("C62")
                .to_owned(),
            unit_price,
            price_basis,
            adjustment: adjustment(
                child(item, "SpecifiedLineTradeSettlement"),
                "SpecifiedTradeAllowanceCharge",
            )?,
            net: read.amount(
                at(
                    item,
                    &[
                        "SpecifiedLineTradeSettlement",
                        "SpecifiedTradeSettlementLineMonetarySummation",
                        "LineTotalAmount",
                    ],
                ),
                "line net amount",
            )?,
            vat_category: text(tax.and_then(|t| child(t, "CategoryCode"))),
            vat_percent: optional_amount(
                tax.and_then(|t| child(t, "RateApplicablePercent")),
                "line VAT rate",
            )?,
        });
    }
    if lines.is_empty() {
        read.missing.push("invoice lines");
    }
    let issue_date = issue_date.unwrap_or_default();
    let cash_discount = cash_discount(payment_terms.as_deref(), &issue_date);
    Ok(Some(Invoice {
        syntax: Syntax::Cii,
        kind: kind_of(&type_code, DocumentKind::Invoice),
        number,
        type_code,
        issue_date,
        due_date,
        delivery_date,
        currency,
        order_reference,
        seller,
        buyer_name,
        buyer_vat_id,
        payment_terms,
        cash_discount,
        lines,
        vat,
        totals,
    }))
}

// --- UBL ---------------------------------------------------------------------

fn ubl(
    root: Node<'_, '_>,
    root_kind: DocumentKind,
    missing: &mut Vec<&'static str>,
) -> Result<Option<Invoice>, Refusal> {
    let mut read = Reader { missing };
    let credit = root_kind == DocumentKind::CreditNote;
    let number = read.text(child(root, "ID"), "invoice number");
    let type_code = text(child(
        root,
        if credit {
            "CreditNoteTypeCode"
        } else {
            "InvoiceTypeCode"
        },
    ))
    .unwrap_or_else(|| if credit { "381" } else { "380" }.into());
    let issue_date = ubl_date(child(root, "IssueDate"), "issue date")?;
    if issue_date.is_none() {
        read.missing.push("issue date");
    }
    let due_date = match ubl_date(child(root, "DueDate"), "due date")? {
        Some(date) => Some(date),
        None => ubl_date(at(root, &["PaymentMeans", "PaymentDueDate"]), "due date")?,
    };
    let currency = read.text(child(root, "DocumentCurrencyCode"), "currency");
    let seller_node = at(root, &["AccountingSupplierParty", "Party"]);
    let seller_name = text(seller_node.and_then(|p| at(p, &["PartyName", "Name"]))).or_else(|| {
        text(seller_node.and_then(|p| at(p, &["PartyLegalEntity", "RegistrationName"])))
    });
    if seller_name.is_none() {
        read.missing.push("seller name");
    }
    let seller = Party {
        name: seller_name.unwrap_or_default(),
        vat_id: seller_node.and_then(ubl_vat_id),
        id: text(seller_node.and_then(|p| at(p, &["PartyIdentification", "ID"]))),
    };
    let buyer = at(root, &["AccountingCustomerParty", "Party"]);
    let buyer_name = text(buyer.and_then(|p| at(p, &["PartyName", "Name"])))
        .or_else(|| text(buyer.and_then(|p| at(p, &["PartyLegalEntity", "RegistrationName"]))));
    let buyer_vat_id = buyer.and_then(ubl_vat_id);
    let order_reference = text(at(root, &["OrderReference", "ID"]));
    let delivery_date = ubl_date(
        at(root, &["Delivery", "ActualDeliveryDate"]),
        "delivery date",
    )?;
    let payment_terms = text(at(root, &["PaymentTerms", "Note"]));
    let tax_total = children(root, "TaxTotal").find(|total| {
        child(*total, "TaxAmount")
            .and_then(|amount| amount.attribute("currencyID"))
            .is_none_or(|id| id == currency)
    });
    let monetary = child(root, "LegalMonetaryTotal");
    let field = |name| monetary.and_then(|m| child(m, name));
    let totals = Totals {
        lines: read.amount(field("LineExtensionAmount"), "line total")?,
        allowances: optional_amount(field("AllowanceTotalAmount"), "allowance total")?,
        charges: optional_amount(field("ChargeTotalAmount"), "charge total")?,
        net: read.amount(field("TaxExclusiveAmount"), "net total")?,
        vat: optional_amount(tax_total.and_then(|t| child(t, "TaxAmount")), "VAT total")?
            .unwrap_or(Decimal::ZERO),
        gross: read.amount(field("TaxInclusiveAmount"), "gross total")?,
        prepaid: optional_amount(field("PrepaidAmount"), "prepaid amount")?,
        due: read.amount(field("PayableAmount"), "amount due")?,
    };
    let mut vat = Vec::new();
    for subtotal in tax_total
        .into_iter()
        .flat_map(|t| children(t, "TaxSubtotal"))
    {
        let category = child(subtotal, "TaxCategory");
        vat.push(VatBreakdown {
            category: read.text(category.and_then(|c| child(c, "ID")), "VAT category"),
            percent: optional_amount(category.and_then(|c| child(c, "Percent")), "VAT rate")?,
            basis: read.amount(child(subtotal, "TaxableAmount"), "VAT basis")?,
            amount: read.amount(child(subtotal, "TaxAmount"), "VAT amount")?,
        });
    }
    let (line_name, quantity_name) = if credit {
        ("CreditNoteLine", "CreditedQuantity")
    } else {
        ("InvoiceLine", "InvoicedQuantity")
    };
    let mut lines = Vec::new();
    for item in children(root, line_name) {
        if lines.len() == MAX_LINES {
            return Err(Refusal::Invalid("number of lines"));
        }
        let article = child(item, "Item");
        let price = child(item, "Price");
        let (unit_price, price_basis) = read.price(
            price.and_then(|p| child(p, "PriceAmount")),
            price.and_then(|p| child(p, "BaseQuantity")),
        )?;
        let quantity = child(item, quantity_name);
        let tax = article.and_then(|a| child(a, "ClassifiedTaxCategory"));
        lines.push(Line {
            id: read.text(child(item, "ID"), "line number"),
            name: read.text(article.and_then(|a| child(a, "Name")), "line item name"),
            seller_item_id: text(article.and_then(|a| at(a, &["SellersItemIdentification", "ID"]))),
            buyer_item_id: text(article.and_then(|a| at(a, &["BuyersItemIdentification", "ID"]))),
            order_line: text(at(item, &["OrderLineReference", "LineID"])),
            quantity: read.amount(quantity, "line quantity")?,
            unit: quantity
                .and_then(|q| q.attribute("unitCode"))
                .map(str::trim)
                .filter(|unit| !unit.is_empty() && unit.len() <= 8)
                .unwrap_or("C62")
                .to_owned(),
            unit_price,
            price_basis,
            adjustment: adjustment(Some(item), "AllowanceCharge")?,
            net: read.amount(child(item, "LineExtensionAmount"), "line net amount")?,
            vat_category: text(tax.and_then(|t| child(t, "ID"))),
            vat_percent: optional_amount(tax.and_then(|t| child(t, "Percent")), "line VAT rate")?,
        });
    }
    if lines.is_empty() {
        read.missing.push("invoice lines");
    }
    let issue_date = issue_date.unwrap_or_default();
    let cash_discount = cash_discount(payment_terms.as_deref(), &issue_date);
    Ok(Some(Invoice {
        syntax: Syntax::Ubl,
        kind: kind_of(&type_code, root_kind),
        number,
        type_code,
        issue_date,
        due_date,
        delivery_date,
        currency,
        order_reference,
        seller,
        buyer_name,
        buyer_vat_id,
        payment_terms,
        cash_discount,
        lines,
        vat,
        totals,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A synthetic CII invoice for `PO-00000042` with one line per `(sku, quantity, price)`.
    pub(crate) fn cii_invoice(number: &str, lines: &[(&str, &str, &str)]) -> String {
        let mut net = Decimal::ZERO;
        let mut items = String::new();
        for (index, (sku, quantity, price)) in lines.iter().enumerate() {
            let quantity = number_of(quantity);
            let price = number_of(price);
            let line = times(quantity, price);
            net = net.checked_add(&line).unwrap();
            items.push_str(&format!(
                "<ram:IncludedSupplyChainTradeLineItem>\
                 <ram:AssociatedDocumentLineDocument><ram:LineID>{}</ram:LineID></ram:AssociatedDocumentLineDocument>\
                 <ram:SpecifiedTradeProduct><ram:BuyerAssignedID>{sku}</ram:BuyerAssignedID><ram:Name>Part {sku}</ram:Name></ram:SpecifiedTradeProduct>\
                 <ram:SpecifiedLineTradeAgreement><ram:NetPriceProductTradePrice><ram:ChargeAmount>{price}</ram:ChargeAmount></ram:NetPriceProductTradePrice></ram:SpecifiedLineTradeAgreement>\
                 <ram:SpecifiedLineTradeDelivery><ram:BilledQuantity unitCode=\"H87\">{quantity}</ram:BilledQuantity></ram:SpecifiedLineTradeDelivery>\
                 <ram:SpecifiedLineTradeSettlement><ram:ApplicableTradeTax><ram:TypeCode>VAT</ram:TypeCode><ram:CategoryCode>S</ram:CategoryCode><ram:RateApplicablePercent>19</ram:RateApplicablePercent></ram:ApplicableTradeTax>\
                 <ram:SpecifiedTradeSettlementLineMonetarySummation><ram:LineTotalAmount>{line}</ram:LineTotalAmount></ram:SpecifiedTradeSettlementLineMonetarySummation></ram:SpecifiedLineTradeSettlement>\
                 </ram:IncludedSupplyChainTradeLineItem>",
                index + 1
            ));
        }
        let vat = nineteen_percent(net);
        let gross = net.checked_add(&vat).unwrap();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <rsm:CrossIndustryInvoice xmlns:rsm=\"{CII}\" \
             xmlns:ram=\"urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100\" \
             xmlns:udt=\"urn:un:unece:uncefact:data:standard:UnqualifiedDataType:100\">\
             <rsm:ExchangedDocument><ram:ID>{number}</ram:ID><ram:TypeCode>380</ram:TypeCode>\
             <ram:IssueDateTime><udt:DateTimeString format=\"102\">20261201</udt:DateTimeString></ram:IssueDateTime></rsm:ExchangedDocument>\
             <rsm:SupplyChainTradeTransaction>{items}\
             <ram:ApplicableHeaderTradeAgreement>\
             <ram:SellerTradeParty><ram:Name>Synthetic Sensors Ltd</ram:Name>\
             <ram:SpecifiedTaxRegistration><ram:ID schemeID=\"VA\">DE000000001</ram:ID></ram:SpecifiedTaxRegistration></ram:SellerTradeParty>\
             <ram:BuyerTradeParty><ram:Name>Synthetic Machines</ram:Name></ram:BuyerTradeParty>\
             <ram:BuyerOrderReferencedDocument><ram:IssuerAssignedID>PO-00000042</ram:IssuerAssignedID></ram:BuyerOrderReferencedDocument>\
             </ram:ApplicableHeaderTradeAgreement>\
             <ram:ApplicableHeaderTradeDelivery/>\
             <ram:ApplicableHeaderTradeSettlement><ram:InvoiceCurrencyCode>EUR</ram:InvoiceCurrencyCode>\
             <ram:ApplicableTradeTax><ram:CalculatedAmount>{vat}</ram:CalculatedAmount><ram:TypeCode>VAT</ram:TypeCode>\
             <ram:BasisAmount>{net}</ram:BasisAmount><ram:CategoryCode>S</ram:CategoryCode><ram:RateApplicablePercent>19</ram:RateApplicablePercent></ram:ApplicableTradeTax>\
             <ram:SpecifiedTradePaymentTerms><ram:Description>#SKONTO#TAGE=10#PROZENT=2.00#</ram:Description>\
             <ram:DueDateDateTime><udt:DateTimeString format=\"102\">20261231</udt:DateTimeString></ram:DueDateDateTime></ram:SpecifiedTradePaymentTerms>\
             <ram:SpecifiedTradeSettlementHeaderMonetarySummation><ram:LineTotalAmount>{net}</ram:LineTotalAmount>\
             <ram:TaxBasisTotalAmount>{net}</ram:TaxBasisTotalAmount><ram:TaxTotalAmount currencyID=\"EUR\">{vat}</ram:TaxTotalAmount>\
             <ram:GrandTotalAmount>{gross}</ram:GrandTotalAmount><ram:DuePayableAmount>{gross}</ram:DuePayableAmount>\
             </ram:SpecifiedTradeSettlementHeaderMonetarySummation></ram:ApplicableHeaderTradeSettlement>\
             </rsm:SupplyChainTradeTransaction></rsm:CrossIndustryInvoice>"
        )
    }

    fn number_of(value: &str) -> Decimal {
        number(value).unwrap()
    }

    fn times(quantity: Decimal, price: Decimal) -> Decimal {
        Decimal::new(
            quantity.units() * price.units(),
            quantity.scale() + price.scale(),
        )
        .unwrap()
    }

    fn nineteen_percent(net: Decimal) -> Decimal {
        // Cents, rounded half up.
        let cents = net.units() * 10i128.pow(u32::from(2 - net.scale().min(2)));
        Decimal::new((cents * 19 + 50) / 100, 2).unwrap()
    }

    const UBL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Invoice xmlns="urn:oasis:names:specification:ubl:schema:xsd:Invoice-2"
  xmlns:cac="urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2"
  xmlns:cbc="urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2">
  <cbc:ID>UBL-7</cbc:ID>
  <cbc:IssueDate>2026-12-01</cbc:IssueDate>
  <cbc:DueDate>2026-12-31</cbc:DueDate>
  <cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode>
  <cbc:DocumentCurrencyCode>EUR</cbc:DocumentCurrencyCode>
  <cac:OrderReference><cbc:ID>PO-00000042</cbc:ID></cac:OrderReference>
  <cac:AccountingSupplierParty><cac:Party>
    <cac:PartyTaxScheme><cbc:CompanyID>DE000000001</cbc:CompanyID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>
    <cac:PartyLegalEntity><cbc:RegistrationName>Synthetic Sensors Ltd</cbc:RegistrationName></cac:PartyLegalEntity>
  </cac:Party></cac:AccountingSupplierParty>
  <cac:PaymentTerms><cbc:Note>30 days net</cbc:Note></cac:PaymentTerms>
  <cac:TaxTotal><cbc:TaxAmount currencyID="EUR">22.61</cbc:TaxAmount>
    <cac:TaxSubtotal><cbc:TaxableAmount currencyID="EUR">119.00</cbc:TaxableAmount><cbc:TaxAmount currencyID="EUR">22.61</cbc:TaxAmount>
      <cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>19</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory></cac:TaxSubtotal>
  </cac:TaxTotal>
  <cac:LegalMonetaryTotal>
    <cbc:LineExtensionAmount currencyID="EUR">119.00</cbc:LineExtensionAmount>
    <cbc:TaxExclusiveAmount currencyID="EUR">119.00</cbc:TaxExclusiveAmount>
    <cbc:TaxInclusiveAmount currencyID="EUR">141.61</cbc:TaxInclusiveAmount>
    <cbc:PayableAmount currencyID="EUR">141.61</cbc:PayableAmount>
  </cac:LegalMonetaryTotal>
  <cac:InvoiceLine>
    <cbc:ID>1</cbc:ID>
    <cbc:InvoicedQuantity unitCode="H87">10</cbc:InvoicedQuantity>
    <cbc:LineExtensionAmount currencyID="EUR">119.00</cbc:LineExtensionAmount>
    <cac:OrderLineReference><cbc:LineID>1</cbc:LineID></cac:OrderLineReference>
    <cac:Item><cbc:Name>Sensor</cbc:Name><cac:SellersItemIdentification><cbc:ID>S-1</cbc:ID></cac:SellersItemIdentification>
      <cac:ClassifiedTaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>19</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:ClassifiedTaxCategory></cac:Item>
    <cac:Price><cbc:PriceAmount currencyID="EUR">11.90</cbc:PriceAmount></cac:Price>
  </cac:InvoiceLine>
</Invoice>"#;

    #[test]
    fn reads_cii_and_ubl() {
        let cii = parse(cii_invoice("R-1", &[("NM-SENSOR", "10", "11.90")]).as_bytes()).unwrap();
        assert_eq!(cii.syntax, Syntax::Cii);
        assert_eq!(cii.number, "R-1");
        assert_eq!(cii.issue_date, "2026-12-01");
        assert_eq!(cii.due_date.as_deref(), Some("2026-12-31"));
        assert_eq!(cii.order_reference.as_deref(), Some("PO-00000042"));
        assert_eq!(cii.seller.vat_id.as_deref(), Some("DE000000001"));
        assert_eq!(cii.lines[0].buyer_item_id.as_deref(), Some("NM-SENSOR"));
        assert_eq!(cii.lines[0].unit_price.to_string(), "11.9");
        assert_eq!(cii.totals.gross.to_string(), "141.61");
        let discount = cii.cash_discount.unwrap();
        assert_eq!((discount.days, discount.until.as_str()), (10, "2026-12-11"));

        let ubl = parse(UBL.as_bytes()).unwrap();
        assert_eq!(ubl.syntax, Syntax::Ubl);
        assert_eq!(ubl.kind, DocumentKind::Invoice);
        assert_eq!(ubl.seller.name, "Synthetic Sensors Ltd");
        assert_eq!(ubl.lines[0].seller_item_id.as_deref(), Some("S-1"));
        assert_eq!(ubl.lines[0].order_line.as_deref(), Some("1"));
        assert_eq!(ubl.totals.vat.to_string(), "22.61");
        assert_eq!(ubl.vat[0].percent.unwrap().to_string(), "19");
    }

    #[test]
    fn reads_the_discounts_and_charges_of_a_line() {
        let ubl = |charge, amount| {
            format!(
                "<cac:AllowanceCharge><cbc:ChargeIndicator>{charge}</cbc:ChargeIndicator>\
                 <cbc:Amount currencyID=\"EUR\">{amount}</cbc:Amount></cac:AllowanceCharge>"
            )
        };
        let file = UBL.replace(
            "<cac:Item>",
            &format!("{}{}<cac:Item>", ubl(false, "15.00"), ubl(true, "2.50")),
        );
        let read = |file: String| parse(file.as_bytes()).unwrap().lines[0].adjustment;
        assert_eq!(read(file).unwrap().to_string(), "-12.5");
        let cii = cii_invoice("R-1", &[("NM-SENSOR", "10", "8.50")]);
        assert_eq!(read(cii.clone()), None);
        let summary = "<ram:SpecifiedTradeSettlementLineMonetarySummation>";
        let discount = "<ram:SpecifiedTradeAllowanceCharge><ram:ChargeIndicator><udt:Indicator>false\
             </udt:Indicator></ram:ChargeIndicator><ram:ActualAmount>15</ram:ActualAmount>\
             </ram:SpecifiedTradeAllowanceCharge>";
        let file = cii.replace(summary, &format!("{discount}{summary}"));
        assert_eq!(read(file).unwrap().to_string(), "-15");
    }

    #[test]
    fn keeps_a_price_with_many_decimals_exact() {
        let price = |amount| {
            let file = UBL.replace(
                ">11.90</cbc:PriceAmount>",
                &format!(">{amount}</cbc:PriceAmount>"),
            );
            let line = parse(file.as_bytes()).unwrap().lines.remove(0);
            (line.unit_price.to_string(), line.price_basis.to_string())
        };
        let of = |price: &str, basis: &str| (price.to_owned(), basis.to_owned());
        assert_eq!(price("0.061232374"), of("61.232374", "1000"));
        assert_eq!(price("0.0612320000"), of("0.061232", "1"));
    }

    #[test]
    fn refuses_entities_malformed_and_incomplete_files() {
        let entity = format!(
            "<?xml version=\"1.0\"?><!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>{}",
            UBL[UBL.find("<Invoice").unwrap()..].replace("UBL-7", "&e;")
        );
        assert_eq!(parse(entity.as_bytes()), Err(Refusal::Malformed));
        assert_eq!(
            parse(b"<Invoice><unclosed></Invoice>"),
            Err(Refusal::Malformed)
        );
        assert_eq!(parse(b"<html xmlns=\"urn:x\"/>"), Err(Refusal::NotInvoice));
        let incomplete = UBL
            .replace("<cbc:ID>UBL-7</cbc:ID>", "")
            .replace("<cbc:IssueDate>2026-12-01</cbc:IssueDate>", "");
        assert_eq!(
            parse(incomplete.as_bytes()),
            Err(Refusal::Missing(vec!["invoice number", "issue date"]))
        );
        let bad_amount = UBL.replace(">141.61</cbc:PayableAmount>", ">1e3</cbc:PayableAmount>");
        assert_eq!(
            parse(bad_amount.as_bytes()),
            Err(Refusal::Invalid("amount due"))
        );
        assert_eq!(xml_of(b"plain text"), Err(Refusal::NotXml));
    }

    #[test]
    fn reads_numbers_as_xml_schema_writes_them() {
        for (text, expected) in [
            ("12.40", "12.4"),
            ("-3", "-3"),
            ("+0.50", "0.5"),
            ("007", "7"),
            ("0", "0"),
        ] {
            assert_eq!(number(text).unwrap().to_string(), expected, "{text}");
        }
        for text in ["", "1e3", "1,5", "-", ".", "1.1234567"] {
            assert!(number(text).is_none(), "{text}");
        }
    }

    #[test]
    fn finds_the_invoice_embedded_in_a_pdf() {
        use lopdf::{Object, Stream, dictionary};
        let xml = cii_invoice("R-PDF", &[("NM-SENSOR", "1", "11.90")]);
        let mut pdf = lopdf::Document::with_version("1.7");
        let file = pdf.add_object(Stream::new(
            dictionary! {"Type" => "EmbeddedFile"},
            xml.clone().into_bytes(),
        ));
        let utf16: Vec<u8> = "\u{feff}factur-x.xml"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        let spec = pdf.add_object(dictionary! {
            "Type" => "Filespec",
            "F" => Object::string_literal("factur-x.xml"),
            "UF" => Object::string_literal(utf16),
            "EF" => dictionary! {"F" => file},
        });
        let catalog = pdf.add_object(dictionary! {"Type" => "Catalog", "AF" => vec![spec.into()]});
        pdf.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        pdf.save_to(&mut bytes).unwrap();
        assert_eq!(xml_of(&bytes).unwrap(), xml.into_bytes());
        assert_eq!(
            xml_of(b"%PDF-1.4\n%%EOF\n"),
            Err(Refusal::NoEmbeddedInvoice)
        );
    }
}
