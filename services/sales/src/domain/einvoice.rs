//! EN 16931 Cross Industry Invoice, using the ZUGFeRD EN 16931 profile.
use super::{
    Letterhead,
    cash_discount::CashDiscount,
    invoice::{Correction, Invoice, InvoiceLine, Tax},
    parse_date,
    progress::Deduction,
    tax_case::TaxCase,
};
use nabs_values::{Decimal, FormattedText};

fn text(value: &str) -> Option<String> {
    if value.trim().is_empty()
        || value
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
    {
        return None;
    }
    Some(
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    )
}

fn date(value: &str) -> Option<String> {
    let day = value.get(..10)?;
    parse_date(day)?;
    Some(format!(
        r#"<udt:DateTimeString format="102">{}</udt:DateTimeString>"#,
        day.replace('-', "")
    ))
}

/// The UN/ECE Recommendation 20 code of a line's unit.
fn unit_code(unit: &str) -> &'static str {
    match unit {
        "H" => "HUR",
        "LS" => "LS",
        _ => "C62",
    }
}

fn category(rate: Decimal, case: TaxCase) -> &'static str {
    match case {
        TaxCase::EuDelivery => "K",
        TaxCase::ReverseCharge => "AE",
        TaxCase::Export => "G",
        TaxCase::SmallBusiness => "E",
        TaxCase::Domestic if rate == Decimal::ZERO => "Z",
        TaxCase::Domestic => "S",
    }
}

fn address(street: &str, postal_code: &str, city: &str, country: &str) -> Option<String> {
    Some(format!(
        r#"<ram:PostalTradeAddress>
        <ram:PostcodeCode>{}</ram:PostcodeCode>
        <ram:LineOne>{}</ram:LineOne>
        <ram:CityName>{}</ram:CityName>
        <ram:CountryID>{}</ram:CountryID>
      </ram:PostalTradeAddress>"#,
        text(postal_code)?,
        text(street)?,
        text(city)?,
        text(country)?
    ))
}

/// What the line covers, as it prints under its name.
fn description(line: &InvoiceLine) -> Option<String> {
    let Some(covers) = line.text.as_ref().map(FormattedText::plain) else {
        return Some(String::new());
    };
    let covers = text(&covers.split_whitespace().collect::<Vec<_>>().join(" "))?;
    Some(format!("<ram:Description>{covers}</ram:Description>"))
}

/// Without a VAT ID the tax number also identifies the seller (EN 16931, BR-CO-26).
fn identifier(seller: &Letterhead) -> Option<String> {
    let own = seller.tax_number.as_deref();
    match own.filter(|_| seller.vat_id.is_none()) {
        Some(number) => Some(format!("<ram:ID>{}</ram:ID>\n        ", text(number)?)),
        None => Some(String::new()),
    }
}

/// The numbers the tax authorities know the seller by.
fn registrations(seller: &Letterhead) -> Option<String> {
    let mut lines = String::new();
    for (scheme, number) in [("VA", &seller.vat_id), ("FC", &seller.tax_number)] {
        if let Some(number) = number {
            lines.push_str(&format!(
                r#"
        <ram:SpecifiedTaxRegistration><ram:ID schemeID="{scheme}">{}</ram:ID></ram:SpecifiedTaxRegistration>"#,
                text(number)?
            ));
        }
    }
    Some(lines)
}

/// The account the customer pays to, by credit transfer.
fn payment_means(seller: &Letterhead) -> Option<String> {
    let Some(bank) = &seller.bank else {
        return Some(String::new());
    };
    let bic = match &bank.bic {
        Some(bic) => format!(
            r#"
        <ram:PayeeSpecifiedCreditorFinancialInstitution>
          <ram:BICID>{}</ram:BICID>
        </ram:PayeeSpecifiedCreditorFinancialInstitution>"#,
            text(bic)?
        ),
        None => String::new(),
    };
    Some(format!(
        r#"      <ram:SpecifiedTradeSettlementPaymentMeans>
        <ram:TypeCode>58</ram:TypeCode>
        <ram:PayeePartyCreditorFinancialAccount>
          <ram:IBANID>{}</ram:IBANID>
        </ram:PayeePartyCreditorFinancialAccount>{bic}
      </ram:SpecifiedTradeSettlementPaymentMeans>
"#,
        text(&bank.iban)?
    ))
}

/// The invoice a document is about or deducts.
fn preceding(number: &str, issued_at: &str) -> Option<String> {
    Some(format!(
        r#"
      <ram:InvoiceReferencedDocument>
        <ram:IssuerAssignedID>{}</ram:IssuerAssignedID>
        <ram:FormattedIssueDateTime>
          <qdt:DateTimeString xmlns:qdt="urn:un:unece:uncefact:data:standard:QualifiedDataType:100" format="102">{}</qdt:DateTimeString>
        </ram:FormattedIssueDateTime>
      </ram:InvoiceReferencedDocument>"#,
        text(number)?,
        issued_at.get(..10)?.replace('-', "")
    ))
}

/// The progress invoices an invoice deducts, per rate and tax case.
fn deducted(invoice: &Invoice) -> impl Iterator<Item = (&Deduction, &Tax)> {
    let own = invoice.deductions.iter();
    own.flat_map(|own| own.taxes.iter().map(move |tax| (own, tax)))
}

/// The discount for paying early in the notation German e-invoices agreed on: two decimals and a
/// line break at the end.
fn cash_discount(own: &CashDiscount) -> String {
    let hundredths = own.percent.units() * 10i128.pow(2 - u32::from(own.percent.scale().min(2)));
    format!(
        "<ram:Description>#SKONTO#TAGE={}#PROZENT={}.{:02}#\n</ram:Description>\n        ",
        own.days,
        hundredths / 100,
        hundredths % 100
    )
}

/// What the electronic invoice needs and master data lacks, so that it can be completed before
/// the invoice is final.
pub(crate) fn missing(invoice: &Invoice, seller: Option<&Letterhead>) -> Vec<&'static str> {
    let mut missing = Vec::new();
    let needs_vat_id = invoice.needs_vat_id();
    // At home the tax number does as well as the VAT ID.
    if seller
        .and_then(|own| {
            let number = own.tax_number.as_deref().filter(|_| !needs_vat_id);
            text(own.vat_id.as_deref().or(number)?)
        })
        .is_none()
    {
        missing.push("company_vat_id");
    }
    if seller
        .and_then(|own| {
            text(&own.legal_name)?;
            let from = &own.address;
            address(&from.street, &from.postal_code, &from.city, &from.country)
        })
        .is_none()
    {
        missing.push("company_address");
    }
    let to = &invoice.customer.profile.address;
    if address(&to.street, &to.postal_code, &to.city, &to.country).is_none() {
        missing.push("customer_address");
    }
    if needs_vat_id && invoice.customer.vat_id().is_none() {
        missing.push("customer_vat_id");
    }
    missing
}

/// The invoice, or with `correction` the credit note (381) that takes back what it lists, as
/// positive amounts and with the invoice as the preceding document.
pub(crate) fn render(
    invoice: &Invoice,
    correction: Option<Correction<'_>>,
    seller: &Letterhead,
) -> Option<String> {
    if !missing(invoice, Some(seller)).is_empty() {
        return None;
    }
    let (number, issued_at, code, note) = match correction {
        Some(own) => (
            own.number,
            own.at,
            381,
            format!(
                "\n    <ram:IncludedNote><ram:Content>{}</ram:Content></ram:IncludedNote>",
                text(own.reason)?
            ),
        ),
        None => (
            invoice.invoice_number.as_str(),
            invoice.issued_at.as_str(),
            // 326: a partial invoice, 380: an invoice
            if invoice.progress.is_some() { 326 } else { 380 },
            String::new(),
        ),
    };
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rsm:CrossIndustryInvoice xmlns:rsm="urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100"
 xmlns:ram="urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100"
 xmlns:udt="urn:un:unece:uncefact:data:standard:UnqualifiedDataType:100">
  <rsm:ExchangedDocumentContext>
    <ram:GuidelineSpecifiedDocumentContextParameter>
      <ram:ID>urn:cen.eu:en16931:2017</ram:ID>
    </ram:GuidelineSpecifiedDocumentContextParameter>
  </rsm:ExchangedDocumentContext>
  <rsm:ExchangedDocument>
    <ram:ID>{}</ram:ID>
    <ram:TypeCode>{code}</ram:TypeCode>
    <ram:IssueDateTime>{}</ram:IssueDateTime>{note}
  </rsm:ExchangedDocument>
  <rsm:SupplyChainTradeTransaction>
"#,
        text(number)?,
        date(issued_at)?
    );
    for (index, line) in invoice.lines.iter().enumerate() {
        // The net price is for the billed lot. Its basis preserves the exact apportioned
        // discounts and rounding even for a fractional price per piece.
        xml.push_str(&format!(r#"    <ram:IncludedSupplyChainTradeLineItem>
      <ram:AssociatedDocumentLineDocument><ram:LineID>{position}</ram:LineID></ram:AssociatedDocumentLineDocument>
      <ram:SpecifiedTradeProduct><ram:Name>{name}</ram:Name>{description}</ram:SpecifiedTradeProduct>
      <ram:SpecifiedLineTradeAgreement>
        <ram:NetPriceProductTradePrice>
          <ram:ChargeAmount>{net}</ram:ChargeAmount>
          <ram:BasisQuantity unitCode="{unit}">{quantity}</ram:BasisQuantity>
        </ram:NetPriceProductTradePrice>
      </ram:SpecifiedLineTradeAgreement>
      <ram:SpecifiedLineTradeDelivery>
        <ram:BilledQuantity unitCode="{unit}">{quantity}</ram:BilledQuantity>
      </ram:SpecifiedLineTradeDelivery>
      <ram:SpecifiedLineTradeSettlement>
        <ram:ApplicableTradeTax>
          <ram:TypeCode>VAT</ram:TypeCode>
          <ram:CategoryCode>{code}</ram:CategoryCode>
          <ram:RateApplicablePercent>{rate}</ram:RateApplicablePercent>
        </ram:ApplicableTradeTax>
        <ram:SpecifiedTradeSettlementLineMonetarySummation>
          <ram:LineTotalAmount>{net}</ram:LineTotalAmount>
        </ram:SpecifiedTradeSettlementLineMonetarySummation>
      </ram:SpecifiedLineTradeSettlement>
    </ram:IncludedSupplyChainTradeLineItem>
"#,position=index+1,name=text(&line.name)?,description=description(line)?,net=line.net.amount(),quantity=line.quantity.value,
            unit=unit_code(line.quantity.unit.as_str()),code=category(line.vat_percent,line.tax_case),rate=line.vat_percent));
    }
    for (index, (own, tax)) in deducted(invoice).enumerate() {
        // The price stays positive, as EN 16931 wants it; the quantity takes it off.
        xml.push_str(&format!(r#"    <ram:IncludedSupplyChainTradeLineItem>
      <ram:AssociatedDocumentLineDocument><ram:LineID>{position}</ram:LineID></ram:AssociatedDocumentLineDocument>
      <ram:SpecifiedTradeProduct><ram:Name>Less progress invoice {number} of {day}</ram:Name></ram:SpecifiedTradeProduct>
      <ram:SpecifiedLineTradeAgreement>
        <ram:NetPriceProductTradePrice>
          <ram:ChargeAmount>{net}</ram:ChargeAmount>
        </ram:NetPriceProductTradePrice>
      </ram:SpecifiedLineTradeAgreement>
      <ram:SpecifiedLineTradeDelivery>
        <ram:BilledQuantity unitCode="LS">-1</ram:BilledQuantity>
      </ram:SpecifiedLineTradeDelivery>
      <ram:SpecifiedLineTradeSettlement>
        <ram:ApplicableTradeTax>
          <ram:TypeCode>VAT</ram:TypeCode>
          <ram:CategoryCode>{code}</ram:CategoryCode>
          <ram:RateApplicablePercent>{rate}</ram:RateApplicablePercent>
        </ram:ApplicableTradeTax>
        <ram:SpecifiedTradeSettlementLineMonetarySummation>
          <ram:LineTotalAmount>-{net}</ram:LineTotalAmount>
        </ram:SpecifiedTradeSettlementLineMonetarySummation>
      </ram:SpecifiedLineTradeSettlement>
    </ram:IncludedSupplyChainTradeLineItem>
"#, position = invoice.lines.len() + index + 1, number = text(&own.invoice_number)?,
            day = own.issued_at.get(..10)?, net = tax.taxable.amount(),
            code = category(tax.percent, tax.tax_case), rate = tax.percent));
    }
    let days = invoice
        .delivery_notes
        .iter()
        .map(|note| note.shipped_at.as_str())
        .chain(
            invoice
                .lines
                .iter()
                .filter_map(|line| line.performed_at.as_deref()),
        );
    // A progress invoice comes before the delivery. Only within the EU a day is required: its own.
    let within_eu = (invoice.lines.iter()).any(|line| line.tax_case == TaxCase::EuDelivery);
    let issued = within_eu.then_some(invoice.issued_at.as_str());
    let last = days.clone().max();
    if last.is_none() && invoice.progress.is_none() {
        return None;
    }
    // A service period stands alone: no single day says when the service was rendered.
    let agreed = invoice.service_period.as_ref();
    let last = last.filter(|_| agreed.is_none());
    let event = match last {
        Some(day) => format!(
            r#"
      <ram:ActualDeliverySupplyChainEvent>
        <ram:OccurrenceDateTime>{}</ram:OccurrenceDateTime>
      </ram:ActualDeliverySupplyChainEvent>"#,
            date(day)?
        ),
        None => String::new(),
    };
    let period = match agreed
        .map(|own| (own.from.as_str(), own.to.as_str()))
        .or_else(|| days.min().or(issued).zip(last.or(issued)))
    {
        Some((start, end)) => format!(
            r#"      <ram:BillingSpecifiedPeriod>
        <ram:StartDateTime>{}</ram:StartDateTime>
        <ram:EndDateTime>{}</ram:EndDateTime>
      </ram:BillingSpecifiedPeriod>
"#,
            date(start)?,
            date(end)?
        ),
        None => String::new(),
    };
    let from = &seller.address;
    let to = &invoice.customer.profile.address;
    let buyer_vat = match invoice.customer.vat_id() {
        Some(vat_id) => format!(
            r#"
        <ram:SpecifiedTaxRegistration><ram:ID schemeID="VA">{}</ram:ID></ram:SpecifiedTaxRegistration>"#,
            text(vat_id)?
        ),
        None => String::new(),
    };
    // The number the customer ordered with, so that their purchasing can match the invoice.
    let ordered = match &invoice.customer_reference {
        Some(reference) => format!(
            r#"
      <ram:BuyerOrderReferencedDocument><ram:IssuerAssignedID>{}</ram:IssuerAssignedID></ram:BuyerOrderReferencedDocument>"#,
            text(reference)?
        ),
        None => String::new(),
    };
    // Nothing is paid on a credit note.
    let (pay, means) = match correction {
        Some(_) => Default::default(),
        None => (
            format!(
                "\n      <ram:PaymentReference>{}</ram:PaymentReference>",
                text(number)?
            ),
            payment_means(seller)?,
        ),
    };
    // A delivery within the EU names where the goods went, a progress invoice where they will go.
    let delivered = &invoice.customer.profile.delivery_address;
    let ship_to = if within_eu || invoice.progress.is_some() {
        format!(
            r#"
      <ram:ShipToTradeParty>
        {}
      </ram:ShipToTradeParty>"#,
            address(
                &delivered.street,
                &delivered.postal_code,
                &delivered.city,
                &delivered.country
            )?
        )
    } else {
        String::new()
    };
    xml.push_str(&format!(
        r#"    <ram:ApplicableHeaderTradeAgreement>
      <ram:SellerTradeParty>
        {}<ram:Name>{}</ram:Name>
        {}{}
      </ram:SellerTradeParty>
      <ram:BuyerTradeParty>
        <ram:Name>{}</ram:Name>
        {}{buyer_vat}
      </ram:BuyerTradeParty>{ordered}
    </ram:ApplicableHeaderTradeAgreement>
    <ram:ApplicableHeaderTradeDelivery>{ship_to}{event}
    </ram:ApplicableHeaderTradeDelivery>
    <ram:ApplicableHeaderTradeSettlement>{pay}
      <ram:InvoiceCurrencyCode>EUR</ram:InvoiceCurrencyCode>
{means}"#,
        identifier(seller)?,
        text(&seller.legal_name)?,
        address(&from.street, &from.postal_code, &from.city, &from.country)?,
        registrations(seller)?,
        text(invoice.customer.name())?,
        address(&to.street, &to.postal_code, &to.city, &to.country)?
    ));
    for tax in &invoice.taxes {
        let reason = tax
            .tax_case
            .reason()
            .map_or_else(String::new, |(reason, _)| {
                format!("\n        <ram:ExemptionReason>{reason}</ram:ExemptionReason>")
            });
        let code = tax.tax_case.reason_code().map_or_else(String::new, |code| {
            format!("\n        <ram:ExemptionReasonCode>{code}</ram:ExemptionReasonCode>")
        });
        xml.push_str(&format!(
            r#"      <ram:ApplicableTradeTax>
        <ram:CalculatedAmount>{}</ram:CalculatedAmount>
        <ram:TypeCode>VAT</ram:TypeCode>{}
        <ram:BasisAmount>{}</ram:BasisAmount>
        <ram:CategoryCode>{}</ram:CategoryCode>{}
        <ram:RateApplicablePercent>{}</ram:RateApplicablePercent>
      </ram:ApplicableTradeTax>
"#,
            tax.amount.amount(),
            reason,
            tax.taxable.amount(),
            category(tax.percent, tax.tax_case),
            code,
            tax.percent
        ));
    }
    let (terms, reference) = match correction {
        Some(own) => (
            format!(
                "<ram:Description>Credited in {}</ram:Description>",
                if own.whole { "full" } else { "part" }
            ),
            preceding(&invoice.invoice_number, &invoice.issued_at)?,
        ),
        None => (
            format!(
                "{}<ram:DueDateDateTime>{}</ram:DueDateDateTime>",
                invoice
                    .cash_discount
                    .as_ref()
                    .map(cash_discount)
                    .unwrap_or_default(),
                date(&invoice.due_date)?
            ),
            (invoice.deductions.iter())
                .map(|own| preceding(&own.invoice_number, &own.issued_at))
                .collect::<Option<String>>()?,
        ),
    };
    xml.push_str(&format!(
        r#"{period}      <ram:SpecifiedTradePaymentTerms>
        {terms}
      </ram:SpecifiedTradePaymentTerms>
      <ram:SpecifiedTradeSettlementHeaderMonetarySummation>
        <ram:LineTotalAmount>{net}</ram:LineTotalAmount>
        <ram:TaxBasisTotalAmount>{net}</ram:TaxBasisTotalAmount>
        <ram:TaxTotalAmount currencyID="EUR">{vat}</ram:TaxTotalAmount>
        <ram:GrandTotalAmount>{total}</ram:GrandTotalAmount>
        <ram:DuePayableAmount>{total}</ram:DuePayableAmount>
      </ram:SpecifiedTradeSettlementHeaderMonetarySummation>{reference}
    </ram:ApplicableHeaderTradeSettlement>
  </rsm:SupplyChainTradeTransaction>
</rsm:CrossIndustryInvoice>
"#,
        net = invoice.net.amount(),
        vat = invoice.vat.amount(),
        total = invoice.total.amount()
    ));
    Some(xml)
}

#[test]
fn issued_invoice_matches_the_validated_xml_fixture() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let mut invoice: Invoice = serde_json::from_value(example["invoice"].clone()).unwrap();
    let mut profile = super::letterhead_fixture();
    let xml = render(&invoice, None, &profile).unwrap();
    assert_eq!(
        xml,
        include_str!("../../../../contracts/examples/sales/invoice-en16931.xml")
    );
    let cancellation: super::invoice::Cancellation =
        serde_json::from_value(example["cancellation"].clone()).unwrap();
    assert_eq!(
        render(&invoice, Some((&cancellation).into()), &profile).unwrap(),
        include_str!("../../../../contracts/examples/sales/invoice-cancellation-en16931.xml")
    );
    let terms = r##"{"percent": "2.5", "days": 14}"##;
    let terms: super::cash_discount::Terms = serde_json::from_str(terms).unwrap();
    invoice.cash_discount = terms.on(&invoice.total, parse_date("2026-12-17").unwrap());
    let discounted = render(&invoice, None, &profile).unwrap();
    assert!(discounted.contains("<ram:Description>#SKONTO#TAGE=14#PROZENT=2.50#\n</ram:Desc"));
    invoice.lines[0].name = "A&B <test>".into();
    assert!(
        render(&invoice, None, &profile)
            .unwrap()
            .contains("A&amp;B &lt;test&gt;")
    );
    assert!(missing(&invoice, Some(&profile)).is_empty());
    profile.vat_id = None;
    profile.tax_number = Some("99/000/00001".into());
    assert!(
        render(&invoice, None, &profile)
            .unwrap()
            .contains("<ram:ID schemeID=\"FC\">99/000/00001</ram:ID>")
    );
    profile.tax_number = None;
    assert!(render(&invoice, None, &profile).is_none());
    assert_eq!(missing(&invoice, Some(&profile)), ["company_vat_id"]);
    assert_eq!(
        missing(&invoice, None),
        ["company_vat_id", "company_address"]
    );
}

#[test]
fn a_delivery_within_the_eu_names_both_vat_ids_the_reason_and_where_it_went() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let mut value = example["invoice"].clone();
    for (list, key) in [("lines", "vat_percent"), ("taxes", "percent")] {
        value[list].as_array_mut().unwrap().truncate(1);
        value[list][0][key] = "0".into();
        value[list][0]["tax_case"] = "eu_delivery".into();
    }
    let net = value["lines"][0]["net"].clone();
    value["taxes"][0]["taxable"] = net.clone();
    let nothing = serde_json::json!({"amount": "0.00", "currency": "EUR"});
    value["taxes"][0]["amount"] = nothing.clone();
    value["vat"] = nothing;
    value["net"] = net.clone();
    value["total"] = net;
    value["customer"]["profile"]["delivery_address"]["country"] = "AT".into();
    let profile = super::letterhead_fixture();
    let invoice: Invoice = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(missing(&invoice, Some(&profile)), ["customer_vat_id"]);
    assert!(render(&invoice, None, &profile).is_none());
    value["customer"]["profile"]["vat_id"] = "ATU12345678".into();
    let invoice: Invoice = serde_json::from_value(value).unwrap();
    let xml = render(&invoice, None, &profile).unwrap();
    for part in [
        "<ram:ID schemeID=\"VA\">ATU12345678</ram:ID>",
        "<ram:ExemptionReason>VAT-exempt intra-Community supply</ram:ExemptionReason>",
        "<ram:CategoryCode>K</ram:CategoryCode>",
        "<ram:ExemptionReasonCode>VATEX-EU-IC</ram:ExemptionReasonCode>",
        "<ram:ShipToTradeParty>",
        "<ram:CountryID>AT</ram:CountryID>",
    ] {
        assert!(xml.contains(part), "{part}\n{xml}");
    }
}
