//! Bill whole delivery notes and services done. Order terms and delivered quantities come only
//! from Sales. A service has no delivery note: its line is billed whole, once it is done.
use super::{
    Customer, Letterhead, Line, MAX_LINES, Offer, ServiceDone, Shipment,
    cash_discount::{CashDiscount, Terms},
    credit::Credit,
    document::Language,
    each, einvoice, offer,
    progress::{Deduction, OpenProgress, Progress, deduct},
    recurring::Period,
    tax_case::{TaxCase, home},
    vat,
};
use nabs_values::{
    Currency, Decimal, FormattedText, Money, Quantity, Rounding, UnitPrice, percent_of,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use time::{Date, Duration};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Issue {
    #[serde(with = "uuid::serde::hyphenated")]
    pub command_id: Uuid,
    pub expected_revision: u32,
    /// The delivery notes to bill. Naming neither delivery notes nor services bills everything
    /// delivered or done and not billed yet.
    #[serde(default)]
    pub shipment_ids: Vec<Uuid>,
    /// The service lines to bill, each marked done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_line_ids: Vec<Uuid>,
    /// Rates for some or all billed lines; the others take their article's VAT rate.
    #[serde(default)]
    pub vat_rates: Vec<Rate>,
    pub payment_days: Option<u16>,
    /// The discount for paying early: absent is the customer's, `null` is none.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cash_discount: Option<Option<Terms>>,
    /// Bill a part of the order before the delivery instead of delivery notes and services.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// What the customer pays as the preview said it; another total is not issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_total: Option<Money>,
}

pub(crate) fn present<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Option<Terms>>, D::Error> {
    Option::<Terms>::deserialize(input).map(Some)
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rate {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub percent: Decimal,
    /// Anything but domestic is billed at 0 %.
    #[serde(default, skip_serializing_if = "TaxCase::is_domestic")]
    pub tax_case: TaxCase,
}

/// The rate when neither the command nor the article names one.
pub(crate) fn standard_vat() -> Option<Decimal> {
    Decimal::new(19, 0).ok()
}

impl Issue {
    pub fn rate(&self, line_id: Uuid) -> Option<(Decimal, TaxCase)> {
        self.vat_rates
            .iter()
            .find(|rate| rate.line_id == line_id)
            .map(|rate| (rate.percent, rate.tax_case))
    }

    /// Whether this is the total the person confirmed.
    pub fn confirms(&self, invoice: &Invoice) -> bool {
        self.expected_total
            .is_none_or(|expected| expected == invoice.total)
    }

    pub fn valid(&self) -> bool {
        let mut lines = HashSet::new();
        let mut notes = HashSet::new();
        let mut services = HashSet::new();
        let progress = self.progress.as_ref().is_none_or(|own| {
            own.valid() && self.shipment_ids.is_empty() && self.service_line_ids.is_empty()
        });
        progress
            && !self.command_id.is_nil()
            && self.expected_revision > 0
            && self.payment_days.is_none_or(|days| days <= 365)
            && self.shipment_ids.len() <= 50
            && self
                .shipment_ids
                .iter()
                .all(|id| !id.is_nil() && notes.insert(id))
            && self.service_line_ids.len() <= MAX_LINES
            && self
                .service_line_ids
                .iter()
                .all(|id| !id.is_nil() && services.insert(id))
            && self.vat_rates.len() <= MAX_LINES
            && self.vat_rates.iter().all(|rate| {
                !rate.line_id.is_nil()
                    && lines.insert(rate.line_id)
                    && offer::valid_percent(Some(&rate.percent))
                    && (rate.tax_case.is_domestic() || rate.percent.is_zero())
            })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Invoice {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub invoice_number: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub order_id: Uuid,
    pub order_number: String,
    pub issued_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub issued_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by_name: Option<String>,
    pub letterhead_revision: Option<u32>,
    pub customer: Customer,
    /// The customer's own number for the order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_reference: Option<String>,
    pub payment_days: u16,
    pub due_date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<CashDiscount>,
    pub final_invoice: bool,
    /// Issued without an order of the customer; the one it names was made for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    /// When the services billed are rendered; then the days they were marked done say nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_period: Option<Period>,
    /// A progress invoice, and what it was to bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    pub delivery_notes: Vec<Note>,
    pub lines: Vec<InvoiceLine>,
    /// Progress invoices deducted from the lines; the amounts below are what is left.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deductions: Vec<Deduction>,
    pub taxes: Vec<Tax>,
    pub net: Money,
    pub vat: Money,
    pub total: Money,
    /// The order's prices include VAT: the lines name their gross amounts, which add up to
    /// `total`. `net`, `vat` and `taxes` mean the same on every invoice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prices_include_vat: bool,
    /// What a progress invoice was spread over, for the hints of its preview only.
    #[serde(skip)]
    pub basis: Vec<InvoiceLine>,
}

/// Cancel a whole invoice. The command names the cancellation document.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cancel {
    #[serde(with = "uuid::serde::hyphenated")]
    pub command_id: Uuid,
    /// Printed on the cancellation document.
    pub reason: String,
}

impl Cancel {
    pub fn valid(&self) -> bool {
        !self.command_id.is_nil() && Cancellation::valid_reason(&self.reason)
    }
}

/// The document that cancels an invoice. Its lines, VAT and amounts are those of the invoice,
/// credited in full, so it only adds its own number, date and reason.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Cancellation {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub cancellation_number: String,
    pub reason: String,
    pub cancelled_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub cancelled_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_by_name: Option<String>,
    pub letterhead_revision: Option<u32>,
}

impl Cancellation {
    /// One line the customer reads on the document.
    pub(super) fn valid_reason(reason: &str) -> bool {
        (1..=140).contains(&reason.chars().count())
            && reason.trim() == reason
            && !reason.chars().any(char::is_control)
    }
}

/// A document that takes back an invoice, or a part of it.
#[derive(Clone, Copy)]
pub(crate) struct Correction<'a> {
    pub number: &'a str,
    pub at: &'a str,
    pub reason: &'a str,
    /// The invoice is cancelled as a whole.
    pub whole: bool,
}

impl<'a> From<&'a Cancellation> for Correction<'a> {
    fn from(own: &'a Cancellation) -> Self {
        Self {
            number: &own.cancellation_number,
            at: &own.cancelled_at,
            reason: &own.reason,
            whole: true,
        }
    }
}

impl<'a> From<&'a Credit> for Correction<'a> {
    fn from(own: &'a Credit) -> Self {
        Self {
            number: &own.credit_number,
            at: &own.issued_at,
            reason: &own.reason,
            whole: false,
        }
    }
}

/// What an invoice would say, before it is issued.
#[derive(Serialize)]
pub(crate) struct Preview {
    pub prices_include_vat: bool,
    pub payment_days: u16,
    pub due_date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<CashDiscount>,
    pub final_invoice: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_period: Option<Period>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    pub lines: Vec<InvoiceLine>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deductions: Vec<Deduction>,
    /// A final invoice the order already has: this one bills what came after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earlier_final: Option<EarlierFinal>,
    /// Billed in advance, but this final invoice has nothing to deduct it from: before VAT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_left: Option<Money>,
    pub taxes: Vec<Tax>,
    pub net: Money,
    pub vat: Money,
    /// What the customer pays.
    pub total: Money,
    /// What the company profile lacks before any invoice may leave; empty when it can.
    pub seller_missing: Vec<&'static str>,
    /// Entries the electronic invoice needs and master data lacks.
    pub e_invoice_missing: Vec<&'static str>,
    /// What to look at before the invoice is final, per line; empty when all is as usual.
    pub hints: Vec<Hint>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct EarlierFinal {
    #[serde(with = "uuid::serde::hyphenated")]
    pub invoice_id: Uuid,
    pub invoice_number: String,
    pub issued_at: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Hint {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    /// The rate of the article, else the standard rate, where the line has another one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usual_vat_percent: Option<Decimal>,
    /// The tax case that fits the customer's country, where the line has another one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_tax_case: Option<TaxCase>,
}

/// What is unusual about the VAT of the lines.
fn hints(invoice: &Invoice, article_vat: &HashMap<String, Decimal>, home: &str) -> Vec<Hint> {
    let of_line = |line: &InvoiceLine| {
        let service = line.performed_at.is_some();
        let fits = TaxCase::suggested(&invoice.customer, service, home).unwrap_or_default();
        if line.tax_case == TaxCase::SmallBusiness {
            // Only what the customer abroad owes the VAT for is billed another way.
            return (fits == TaxCase::ReverseCharge).then_some(Hint {
                line_id: line.line_id,
                usual_vat_percent: None,
                suggested_tax_case: Some(fits),
            });
        }
        let usual = article_vat.get(&line.sku).copied().or_else(standard_vat)?;
        let hint = Hint {
            line_id: line.line_id,
            usual_vat_percent: Some(usual)
                .filter(|usual| line.tax_case.is_domestic() && *usual != line.vat_percent),
            suggested_tax_case: Some(fits).filter(|fits| *fits != line.tax_case),
        };
        (hint.usual_vat_percent.is_some() || hint.suggested_tax_case.is_some()).then_some(hint)
    };
    let lines = match &invoice.progress {
        Some(_) => &invoice.basis,
        None => &invoice.lines,
    };
    lines.iter().filter_map(of_line).collect()
}

/// What an invoice must say about who writes it (§ 14 (4) UStG) and the company profile lacks.
/// The profile itself always has the name and the address.
/// Billing a business abroad without VAT takes the VAT ID (§ 14a UStG).
pub(crate) fn seller_missing(seller: Option<&Letterhead>, needs_vat_id: bool) -> Vec<&'static str> {
    match seller {
        None => vec!["company_profile"],
        Some(own) if own.vat_id.is_none() && own.tax_number.is_none() => vec!["company_tax_id"],
        Some(own) if own.vat_id.is_none() && needs_vat_id => vec!["company_vat_id"],
        Some(_) => Vec::new(),
    }
}

impl Invoice {
    /// Whether a line is billed without VAT to a business the tax authorities match by VAT ID.
    pub(crate) fn needs_vat_id(&self) -> bool {
        self.lines.iter().any(|line| line.tax_case.needs_vat_id())
    }
}

impl Preview {
    pub(crate) fn new(
        invoice: Invoice,
        seller: Option<&Letterhead>,
        article_vat: &HashMap<String, Decimal>,
        progress_left: Option<Money>,
    ) -> Self {
        Self {
            earlier_final: None,
            progress_left,
            hints: hints(&invoice, article_vat, home(seller)),
            seller_missing: seller_missing(seller, invoice.needs_vat_id()),
            e_invoice_missing: einvoice::missing(&invoice, seller),
            prices_include_vat: invoice.prices_include_vat,
            payment_days: invoice.payment_days,
            due_date: invoice.due_date,
            cash_discount: invoice.cash_discount,
            final_invoice: invoice.final_invoice,
            service_period: invoice.service_period,
            progress: invoice.progress,
            lines: invoice.lines,
            deductions: invoice.deductions,
            taxes: invoice.taxes,
            net: invoice.net,
            vat: invoice.vat,
            total: invoice.total,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Note {
    #[serde(with = "uuid::serde::hyphenated")]
    pub shipment_id: Uuid,
    pub delivery_note_number: String,
    pub shipped_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct InvoiceLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    /// Absent for a free line of the order.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sku: String,
    pub name: String,
    pub quantity: Quantity,
    pub unit_price: UnitPrice,
    pub discount_percent: Option<Decimal>,
    /// The line's share of the order discount, with VAT when the prices include it.
    pub order_discount: Money,
    pub net: Money,
    /// The amount with VAT, on an invoice whose prices include it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross: Option<Money>,
    pub vat_percent: Decimal,
    #[serde(default, skip_serializing_if = "TaxCase::is_domestic")]
    pub tax_case: TaxCase,
    /// When the service was done; goods name their delivery notes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performed_at: Option<String>,
    /// The order line's text, printed under the article name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Tax {
    pub percent: Decimal,
    #[serde(default, skip_serializing_if = "TaxCase::is_domestic")]
    pub tax_case: TaxCase,
    pub taxable: Money,
    pub amount: Money,
}

impl Tax {
    /// With VAT, in cents.
    pub(crate) fn total(&self) -> i128 {
        self.taxable.minor_units() + self.amount.minor_units()
    }

    /// The amount as the order prices it, in cents.
    pub(super) fn priced(&self, gross: bool) -> i128 {
        if gross {
            self.total()
        } else {
            self.taxable.minor_units()
        }
    }
}

// Price the cumulative quantity, then subtract what was priced before. Rounding each
// shipment independently could charge an extra cent for each split of a price per 100.
fn priced(line: &Line, count: i128) -> Option<i128> {
    if count == 0 {
        return Some(0);
    }
    let quantity = each(&count.to_string()).ok()?;
    if quantity.value > line.quantity.value {
        return None;
    }
    Some(line.with_quantity(quantity).ok()?.net.minor_units())
}

fn eur(minor: i128) -> Option<Money> {
    Money::from_minor(minor, Currency::EUR).ok()
}

/// The VAT of the lines per rate and tax case, rounded once each. `net` of the lines comes in as
/// the order prices them; where that includes VAT it becomes their `gross`. `before` is what
/// earlier documents about the same lines took per rate, so that all of them together have the
/// VAT of one.
pub(super) fn taxed(
    lines: &mut [InvoiceLine],
    gross: bool,
    before: &BTreeMap<Decimal, i128>,
) -> Option<Vec<Tax>> {
    let mut taxes = Vec::new();
    let mut add = |percent, taxable, amount| {
        taxes.push(Tax {
            percent,
            tax_case: TaxCase::Domestic,
            taxable: eur(taxable)?,
            amount: eur(amount)?,
        });
        Some(())
    };
    let amounts: Vec<_> = lines
        .iter()
        .map(|line| (line.vat_percent, line.net.minor_units()))
        .collect();
    if gross {
        let split = vat::split(&amounts, before)?;
        for (line, net) in lines.iter_mut().zip(split.nets) {
            line.gross = Some(line.net);
            line.net = eur(net)?;
        }
        for (percent, taxable, amount) in split.taxes {
            add(percent, taxable, amount)?;
        }
    } else {
        let mut groups = BTreeMap::<Decimal, i128>::new();
        for (percent, cents) in amounts {
            *groups.entry(percent).or_default() += cents;
        }
        for (percent, cents) in groups {
            let upto = |cents| {
                let amount = percent_of(&eur(cents)?, &percent, Rounding::COMMERCIAL);
                Some(amount.ok()?.minor_units())
            };
            let earlier = before.get(&percent).copied().unwrap_or(0);
            add(percent, cents, upto(earlier + cents)? - upto(earlier)?)?;
        }
    }
    // What is not taxed is listed by its reason instead of its rate.
    if lines.iter().any(|line| !line.tax_case.is_domestic()) {
        taxes.retain(|tax| !tax.percent.is_zero());
        let mut free = BTreeMap::<TaxCase, i128>::new();
        for line in lines.iter().filter(|line| line.vat_percent.is_zero()) {
            *free.entry(line.tax_case).or_default() += line.net.minor_units();
        }
        for (tax_case, cents) in free {
            taxes.push(Tax {
                percent: Decimal::ZERO,
                tax_case,
                taxable: eur(cents)?,
                amount: eur(0)?,
            });
        }
    }
    Some(taxes)
}

/// Net, VAT and total of a document.
pub(super) fn sums(taxes: &[Tax]) -> Option<(Money, Money, Money)> {
    let net = Money::sum(Currency::EUR, taxes.iter().map(|tax| &tax.taxable)).ok()?;
    let vat = Money::sum(Currency::EUR, taxes.iter().map(|tax| &tax.amount)).ok()?;
    Some((net, vat, net.checked_add(&vat).ok()?))
}

pub(crate) struct Billing<'a> {
    pub order_id: Uuid,
    pub order_number: String,
    pub offer: &'a Offer,
    pub shipments: &'a [Shipment],
    pub billed: &'a [String],
    pub services_done: &'a [ServiceDone],
    pub billed_services: &'a [String],
    pub progress: &'a [OpenProgress],
    /// The VAT rate of each Master Data article by SKU, for lines the command does not rate.
    pub article_vat: &'a HashMap<String, Decimal>,
    /// The customer as it is now; the order may have been written with an old address.
    pub customer_now: Option<&'a Customer>,
    pub customer_reference: Option<&'a str>,
    /// The company bills without VAT (§ 19 UStG).
    pub small_business: bool,
}

impl Billing<'_> {
    pub fn issue(
        &self,
        input: &Issue,
        today: Date,
        actor: Uuid,
        issued_at: String,
        letterhead_revision: Option<u32>,
    ) -> Option<Invoice> {
        let mut counts = BTreeMap::<Uuid, (i128, i128)>::new();
        let mut notes = Vec::new();
        let billed: HashSet<_> = self.billed.iter().map(String::as_str).collect();
        for shipment in self.shipments {
            let old = billed.contains(shipment.shipment_id.to_string().as_str());
            if input.shipment_ids.contains(&shipment.shipment_id) {
                if old {
                    return None;
                }
                notes.push(Note {
                    shipment_id: shipment.shipment_id,
                    delivery_note_number: shipment.delivery_note_number.clone(),
                    shipped_at: shipment.shipped_at.clone(),
                });
            } else if !old {
                continue;
            }
            if !shipment.valid() {
                return None;
            }
            for item in &shipment.lines {
                let line = self
                    .offer
                    .lines()
                    .iter()
                    .find(|line| line.id == item.line_id)?;
                if line.is_service()
                    || item.sku != line.sku
                    || item.product_revision != line.product_revision
                {
                    return None;
                }
                let (before, now) = counts.entry(item.line_id).or_default();
                if old {
                    *before += item.quantity.value.units();
                } else {
                    *now += item.quantity.value.units();
                }
            }
        }
        let mut services = input.service_line_ids.clone();
        if input.progress.is_some() {
            // All that is not billed yet, whether delivered or not.
            for line in self.offer.lines() {
                if !line.is_service() {
                    let (before, now) = counts.entry(line.id).or_default();
                    *now = line.quantity.value.units() - *before;
                } else if !self.billed_services.contains(&line.id.to_string()) {
                    services.push(line.id);
                }
            }
        } else if notes.len() != input.shipment_ids.len() || notes.is_empty() && services.is_empty()
        {
            return None;
        }
        let (mut lines, all) = self.lines(input, &counts, &services)?;
        let gross = self.offer.prices_include_vat();
        let customer = self.offer.customer().clone().billed_as(self.customer_now);
        let mut basis = Vec::new();
        let mut before = BTreeMap::new();
        if let Some(progress) = &input.progress {
            let order = (self.order_number.as_str(), self.offer.total_amount());
            let language = Language::of(&customer);
            basis = std::mem::take(&mut lines);
            lines = progress.lines(order, &basis, self.progress, gross, language)?;
            // All progress invoices together have the VAT of one.
            for tax in self.progress.iter().flat_map(|own| &own.taxes) {
                *before.entry(tax.percent).or_default() += tax.priced(gross);
            }
        }
        let mut taxes = taxed(&mut lines, gross, &before)?;
        let deductions = match &input.progress {
            Some(_) => Vec::new(),
            None => deduct(self.progress, &mut taxes)?,
        };
        let (net, vat, total) = sums(&taxes)?;
        let payment_days = input.payment_days.unwrap_or(customer.profile.payment_days);
        let terms = match input.cash_discount {
            Some(Some(terms)) if !terms.valid(payment_days) => return None,
            Some(own) => own,
            None => customer.cash_discount(payment_days),
        };
        Some(Invoice {
            id: input.command_id,
            invoice_number: String::new(),
            order_id: self.order_id,
            order_number: self.order_number.clone(),
            issued_by: actor,
            issued_by_name: None,
            issued_at,
            letterhead_revision,
            customer,
            customer_reference: self.customer_reference.map(str::to_owned),
            payment_days,
            due_date: today
                .checked_add(Duration::days(payment_days.into()))?
                .to_string(),
            cash_discount: terms.and_then(|terms| terms.on(&total, today)),
            final_invoice: all && input.progress.is_none(),
            direct: false,
            service_period: None,
            progress: input.progress.clone(),
            delivery_notes: notes,
            lines,
            deductions,
            taxes,
            net,
            vat,
            total,
            prices_include_vat: gross,
            basis,
        })
    }

    /// The lines of the pieces per order line billed before and now and of these services, with
    /// their amounts as the order prices them; and whether they bill all that was open.
    fn lines(
        &self,
        input: &Issue,
        counts: &BTreeMap<Uuid, (i128, i128)>,
        services: &[Uuid],
    ) -> Option<(Vec<InvoiceLine>, bool)> {
        let count = |id: Uuid| counts.get(&id).copied().unwrap_or_default();
        // Every line's amount billed before and with this invoice. A service is billed whole.
        let service = |line: &Line, billed: bool| {
            if billed { line.net.minor_units() } else { 0 }
        };
        let mut subtotal = 0;
        let mut found = 0;
        for line in self.offer.lines() {
            if line.is_service() {
                let old = self.billed_services.contains(&line.id.to_string());
                if services.contains(&line.id) {
                    if old {
                        return None;
                    }
                    found += 1;
                }
                subtotal += service(line, old);
            } else {
                subtotal += priced(line, count(line.id).0)?;
            }
        }
        if found != services.len() {
            return None;
        }
        let discount = |cents| match self.offer.discount() {
            Some((rate, _)) => Some(
                percent_of(&eur(cents)?, rate, Rounding::COMMERCIAL)
                    .ok()?
                    .minor_units(),
            ),
            None => Some(0),
        };
        let mut final_invoice = true;
        let mut lines = Vec::new();
        let mut rated = 0;
        for line in self.offer.lines() {
            let (increment, quantity, performed_at) = if line.is_service() {
                let now = services.contains(&line.id);
                final_invoice &= now || self.billed_services.contains(&line.id.to_string());
                if !now {
                    continue;
                }
                let mut done = self.services_done.iter();
                let done = match done.find(|done| done.line_id == line.id) {
                    Some(done) => done.done_at.clone(),
                    None if input.progress.is_some() => String::new(),
                    None => return None,
                };
                (service(line, true), line.quantity.clone(), Some(done))
            } else {
                let (before, now) = count(line.id);
                final_invoice &= before + now == line.quantity.value.units();
                if now == 0 {
                    continue;
                }
                let increment = priced(line, before + now)? - priced(line, before)?;
                (increment, each(&now.to_string()).ok()?, None)
            };
            let (rate, tax_case) = match input.rate(line.id) {
                Some(rate) => {
                    rated += 1;
                    rate
                }
                None => {
                    let of_article = || self.article_vat.get(&line.sku).copied();
                    let known = line.product_revision.is_none().then(of_article);
                    (known.flatten().or_else(standard_vat)?, TaxCase::Domestic)
                }
            };
            let (rate, tax_case) = match tax_case {
                TaxCase::Domestic if self.small_business => (Decimal::ZERO, TaxCase::SmallBusiness),
                TaxCase::SmallBusiness if !self.small_business => return None,
                own => (rate, own),
            };
            let allowance = discount(subtotal + increment)? - discount(subtotal)?;
            subtotal += increment;
            let amount = increment - allowance;
            lines.push(InvoiceLine {
                line_id: line.id,
                sku: line.sku.clone(),
                name: line.name.clone(),
                quantity,
                unit_price: line.unit_price.clone(),
                discount_percent: line.discount_percent,
                order_discount: eur(allowance)?,
                net: eur(amount)?,
                gross: None,
                vat_percent: rate,
                tax_case,
                performed_at,
                text: line.text.clone(),
            });
        }
        // Every rate the command names must belong to a line it bills.
        if rated != input.vat_rates.len() {
            return None;
        }
        Some((lines, final_invoice))
    }
}

#[test]
fn split_deliveries_reconcile_discounts_and_cannot_be_billed_twice() {
    use super::shipment::tests::shipment;
    use serde_json::{Value, from_value, to_value};
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let expected = &example["invoice"];
    let mut input: Issue = from_value(example["issue"].clone()).unwrap();
    let id = input.vat_rates[0].line_id;
    let line = Line::new(
        id,
        "NM-1000".into(),
        Some("A".into()),
        "Motor".into(),
        each("2").unwrap(),
        from_value(expected["lines"][0]["unit_price"].clone()).unwrap(),
        Some("10".parse().unwrap()),
    )
    .unwrap();
    let offer = Offer::total(
        from_value(expected["customer"].clone()).unwrap(),
        vec![line],
        Some("10".parse().unwrap()),
        false,
    )
    .unwrap();
    let first = input.shipment_ids[0];
    let second = Uuid::from_u128(2);
    let shipments = [
        shipment(first.as_u128(), "DN-00000001", &[(id, "1", "1")]),
        shipment(second.as_u128(), "DN-00000002", &[(id, "1", "2")]),
    ];
    let mut billing = Billing {
        order_id: from_value(expected["order_id"].clone()).unwrap(),
        order_number: "SO-00000001".into(),
        offer: &offer,
        shipments: &shipments,
        billed: &[],
        services_done: &[],
        billed_services: &[],
        progress: &[],
        article_vat: &HashMap::new(),
        customer_now: None,
        customer_reference: Some("4500012345"),
        small_business: false,
    };
    let issue = |b: &Billing<'_>, i: &Issue| {
        b.issue(
            i,
            super::parse_date("2026-12-17").unwrap(),
            from_value(expected["issued_by"].clone()).unwrap(),
            "2026-12-17T09:00:00Z".into(),
            Some(1),
        )
    };
    let mut partial = issue(&billing, &input).unwrap();
    partial.invoice_number = "INV-00000001".into();
    assert_eq!(&to_value(&partial).unwrap(), expected);
    input.shipment_ids.push(second);
    let all = issue(&billing, &input).unwrap();
    assert!(all.final_invoice);
    assert_eq!(&all.net, offer.total_amount());
    let billed = [first.to_string()];
    billing.billed = &billed;
    assert!(issue(&billing, &input).is_none());
    input.shipment_ids = vec![second];
    let last = issue(&billing, &input).unwrap();
    assert!(last.final_invoice);
    assert_eq!(partial.net.checked_add(&last.net).unwrap(), all.net);
    input.shipment_ids.push(second);
    assert!(!input.valid());
    // Unrated lines take the article's rate, or the standard rate without one.
    input.shipment_ids = vec![second];
    input.vat_rates.clear();
    assert!(input.valid());
    let standard = issue(&billing, &input).unwrap();
    assert_eq!(standard.lines[0].vat_percent, "19".parse().unwrap());
    // A Manufacturing product is no Master Data article; only articles take their own rate.
    let reduced = HashMap::from([("NM-1000".to_owned(), "7".parse().unwrap())]);
    billing.article_vat = &reduced;
    assert_eq!(
        standard.lines[0].vat_percent,
        issue(&billing, &input).unwrap().lines[0].vat_percent
    );
    let article = Line::new(
        id,
        "NM-1000".into(),
        None,
        "Motor".into(),
        each("2").unwrap(),
        from_value(expected["lines"][0]["unit_price"].clone()).unwrap(),
        None,
    )
    .unwrap();
    let customer = from_value(expected["customer"].clone()).unwrap();
    let offer = Offer::total(customer, vec![article], None, false).unwrap();
    let mut shipments = shipments.clone();
    for line in shipments.iter_mut().flat_map(|s| s.lines.iter_mut()) {
        line.product_revision = None;
    }
    billing.offer = &offer;
    billing.shipments = &shipments;
    let article = issue(&billing, &input).unwrap();
    assert_eq!(article.lines[0].vat_percent, "7".parse().unwrap());
    // A rate for a line the invoice does not bill is refused.
    input.vat_rates.push(Rate {
        line_id: Uuid::from_u128(9),
        percent: "7".parse().unwrap(),
        tax_case: TaxCase::Domestic,
    });
    assert!(issue(&billing, &input).is_none());

    // A delivery to a business in the EU is billed without VAT and says why.
    input.vat_rates = vec![Rate {
        line_id: id,
        percent: Decimal::ZERO,
        tax_case: TaxCase::EuDelivery,
    }];
    let without_id = issue(&billing, &input).unwrap();
    assert!(einvoice::missing(&without_id, None).contains(&"customer_vat_id"));
    // The customer moved and got a VAT ID after the order was written.
    let mut now = expected["customer"].clone();
    now["revision"] = 9.into();
    now["name"] = "Renamed GmbH".into();
    now["profile"]["address"]["street"] = "New Street 1".into();
    now["profile"]["vat_id"] = "ATU12345678".into();
    now["profile"]["payment_days"] = 99.into();
    let now: Customer = from_value(now).unwrap();
    billing.customer_now = Some(&now);
    let mut seller = super::letterhead_fixture();
    assert!(seller_missing(Some(&seller), true).is_empty());
    seller.vat_id = None;
    assert_eq!(seller_missing(Some(&seller), false), ["company_tax_id"]);
    seller.tax_number = Some("99/000/00001".into());
    assert!(seller_missing(Some(&seller), false).is_empty());
    assert_eq!(seller_missing(Some(&seller), true), ["company_vat_id"]);
    assert_eq!(seller_missing(None, false), ["company_profile"]);
    let abroad = issue(&billing, &input).unwrap();
    assert_eq!(abroad.customer.name(), "Renamed GmbH");
    assert_eq!(abroad.customer.profile.address.street, "New Street 1");
    assert_ne!(abroad.payment_days, 99);
    assert_eq!(abroad.customer_reference.as_deref(), Some("4500012345"));
    assert!(!einvoice::missing(&abroad, None).contains(&"customer_vat_id"));
    assert_eq!((abroad.vat.minor_units(), abroad.total), (0, abroad.net));
    assert_eq!(abroad.taxes.len(), 1);
    assert_eq!(abroad.taxes[0].tax_case, TaxCase::EuDelivery);
    // The customer of the example sits in Germany and the article has 7 %.
    let home = hints(&abroad, billing.article_vat, "DE");
    assert_eq!(home[0].suggested_tax_case, Some(TaxCase::Domestic));
    let austria = hints(&article, billing.article_vat, "AT");
    assert_eq!(austria, []);
    input.vat_rates[0].percent = "70".parse().unwrap();
    assert!(!input.valid());
    input.vat_rates[0].tax_case = TaxCase::Domestic;
    let odd = issue(&billing, &input).unwrap();
    let odd = hints(&odd, billing.article_vat, "DE");
    assert_eq!(odd[0].usual_vat_percent, Some("7".parse().unwrap()));
}

#[test]
fn a_mixed_order_bills_goods_by_delivery_note_and_services_once_done() {
    use super::shipment::tests::shipment;
    use serde_json::{Value, from_value, json};
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let customer: Customer = from_value(example["invoice"]["customer"].clone()).unwrap();
    let line = |id: u128, sku: &str, quantity: &str, unit: &str, amount: &str| {
        let price = json!({"amount": amount, "currency": "EUR",
                           "per": {"value": "1", "unit": unit}});
        let mut line = Line::new(
            Uuid::from_u128(id),
            sku.into(),
            None,
            sku.into(),
            Quantity::parse(quantity, unit).unwrap(),
            from_value(price).unwrap(),
            None,
        )
        .unwrap();
        line.text = Some(format!("Text **{sku}**").parse().unwrap());
        line
    };
    let (goods, hours, flat) = (
        line(1, "MACHINE", "2", "EA", "1000.05"),
        line(2, "TRAINING", "1.5", "H", "110"),
        line(3, "SETUP", "1", "LS", "450"),
    );
    let discount = Some("3".parse().unwrap());
    let offer = Offer::total(customer, vec![hours, goods, flat], discount, false).unwrap();
    let shipments = [shipment(
        8,
        "DN-00000001",
        &[(Uuid::from_u128(1), "2", "2")],
    )]
    .map(|mut note| {
        note.lines[0].sku = "MACHINE".into();
        note.lines[0].product_revision = None;
        note
    });
    let done = |id: u128, day: &str| ServiceDone {
        line_id: Uuid::from_u128(id),
        done_at: format!("{day}T10:00:00Z"),
        done_by: Uuid::from_u128(9),
        done_by_name: None,
    };
    let services = [done(2, "2026-12-18"), done(3, "2026-12-19")];
    let vat = HashMap::new();
    let bill = |notes: &[u128], lines: &[u128], billed: (&[String], &[String]), done| {
        let input = Issue {
            expected_total: None,
            command_id: Uuid::from_u128(7),
            expected_revision: 2,
            shipment_ids: notes.iter().copied().map(Uuid::from_u128).collect(),
            service_line_ids: lines.iter().copied().map(Uuid::from_u128).collect(),
            vat_rates: Vec::new(),
            payment_days: None,
            cash_discount: None,
            progress: None,
        };
        Billing {
            order_id: Uuid::from_u128(6),
            order_number: "SO-00000001".into(),
            offer: &offer,
            shipments: &shipments,
            billed: billed.0,
            services_done: done,
            billed_services: billed.1,
            progress: &[],
            article_vat: &vat,
            customer_now: None,
            customer_reference: None,
            small_business: false,
        }
        .issue(
            &input,
            super::parse_date("2026-12-21").unwrap(),
            Uuid::from_u128(9),
            "2026-12-21T09:00:00Z".into(),
            None,
        )
    };
    let id = |id: u128| Uuid::from_u128(id).to_string();
    let none: (&[String], &[String]) = (&[], &[]);
    // Everything at once is the order total to the cent: (165 + 2000.10 + 450) less 3 %.
    let all = bill(&[8], &[2, 3], none, &services).unwrap();
    assert_eq!(&all.net, offer.total_amount());
    assert_eq!(all.net.amount(), "2536.65");
    assert!(all.final_invoice && all.delivery_notes.len() == 1);
    assert_eq!(all.lines[0].quantity.to_string(), "1.5 H");
    let day = Some("2026-12-18T10:00:00Z");
    assert_eq!(all.lines[0].performed_at.as_deref(), day);
    assert_eq!(all.lines[1].performed_at, None);
    assert_eq!(
        all.lines[2].text.as_ref().unwrap().as_str(),
        "Text **SETUP**"
    );
    // The goods first, then each service, add up to the same.
    let goods = bill(&[8], &[], none, &services).unwrap();
    assert!(!goods.final_invoice);
    let first = bill(&[], &[2], (&[id(8)], &[]), &services).unwrap();
    assert!(!first.final_invoice && first.delivery_notes.is_empty());
    let last = bill(&[], &[3], (&[id(8)], &[id(2)]), &services).unwrap();
    assert!(last.final_invoice);
    let parts = [&goods.net, &first.net, &last.net];
    assert_eq!(Money::sum(Currency::EUR, parts).unwrap(), all.net);
    // Not twice, not before it is done, never the goods as a service, and never nothing.
    assert!(bill(&[], &[2], (&[id(8)], &[id(2)]), &services).is_none());
    assert!(bill(&[], &[3], none, &services[..1]).is_none());
    assert!(bill(&[], &[1], none, &services).is_none());
    assert!(bill(&[], &[], none, &services).is_none());

    let mut invoice = first;
    invoice.invoice_number = "INV-00000002".into();
    let mut seller = super::letterhead_fixture();
    let xml = super::einvoice::render(&invoice, None, &seller).unwrap();
    assert!(xml.contains(r#"<ram:BilledQuantity unitCode="HUR">1.5<"#));
    assert!(xml.contains("20261218</udt:DateTimeString></ram:OccurrenceDateTime>"));
    seller.logo = None;
    let pdf = super::render_invoice(&invoice, None, Some(&seller));
    let printed = String::from_utf8_lossy(&pdf);
    for expected in ["(1,5 Std.)", "Erbracht am 18.12.2026", "(TRAINING)"] {
        assert!(printed.contains(expected), "{expected}");
    }
}

#[cfg(test)]
mod gross {
    use super::super::{
        OfferInput, Product, einvoice, letterhead_fixture, offer::OfferError, render_document,
        render_invoice, shipment::tests::shipment,
    };
    use super::*;
    use serde_json::{Value, from_value, json, to_value};

    fn customer() -> Customer {
        let example: Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/invoice-v1.json"
        ))
        .unwrap();
        from_value(example["invoice"]["customer"].clone()).unwrap()
    }

    fn per_each(price: &str) -> UnitPrice {
        UnitPrice::new(price.parse().unwrap(), Currency::EUR, each("1").unwrap()).unwrap()
    }

    fn article(sku: &str, price: &str, percent: &str) -> Product {
        let price = per_each(price);
        Product::article(sku.into(), sku.into(), Some(price), false)
            .with_vat(Some(percent.parse().unwrap()), true)
    }

    /// A shop order: SKU, pieces, line discount.
    fn order(lines: &[(&str, &str, Option<&str>)], discount: Option<&str>) -> Offer {
        let lines: Vec<Value> = lines
            .iter()
            .map(|(sku, count, discount)| {
                json!({"sku": sku, "quantity": {"value": count, "unit": "EA"},
                       "discount_percent": discount})
            })
            .collect();
        let input: OfferInput =
            from_value(json!({"lines": lines, "discount_percent": discount})).unwrap();
        let products = [
            article("BOOK", "14.9", "7"),
            article("NOVEL", "9.99", "7"),
            article("PEN", "2.49", "19"),
        ];
        Offer::priced(&input, customer(), &products, true).unwrap()
    }

    /// Bills these deliveries, each the pieces of every line in order, one invoice per delivery.
    fn bill(offer: &Offer, deliveries: &[&[&str]]) -> Vec<Invoice> {
        let notes: Vec<Shipment> = deliveries
            .iter()
            .enumerate()
            .map(|(index, pieces)| {
                let lines: Vec<_> = offer
                    .lines()
                    .iter()
                    .zip(*pieces)
                    .map(|(line, count)| (line.id, *count, *count))
                    .collect();
                let mut note = shipment(index as u128 + 1, &format!("DN-0000000{index}"), &lines);
                for (shipped, line) in note.lines.iter_mut().zip(offer.lines()) {
                    shipped.sku = line.sku().into();
                    shipped.product_revision = None;
                }
                note
            })
            .collect();
        let article_vat = [("BOOK", "7"), ("NOVEL", "7"), ("PEN", "19")]
            .map(|(sku, rate)| (sku.to_owned(), rate.parse().unwrap()))
            .into();
        let ids: Vec<String> = notes.iter().map(|n| n.shipment_id.to_string()).collect();
        notes
            .iter()
            .enumerate()
            .map(|(index, note)| {
                let input = from_value(json!({
                    "command_id": Uuid::from_u128(7), "expected_revision": 2,
                    "shipment_ids": [note.shipment_id], "payment_days": 14,
                }))
                .unwrap();
                let mut invoice = Billing {
                    order_id: Uuid::from_u128(6),
                    order_number: "SO-00000001".into(),
                    offer,
                    shipments: &notes,
                    billed: &ids[..index],
                    services_done: &[],
                    billed_services: &[],
                    progress: &[],
                    article_vat: &article_vat,
                    customer_now: None,
                    customer_reference: None,
                    small_business: false,
                }
                .issue(
                    &input,
                    super::super::parse_date("2026-12-21").unwrap(),
                    Uuid::from_u128(9),
                    "2026-12-21T09:00:00Z".into(),
                    None,
                )
                .unwrap();
                invoice.invoice_number = format!("INV-{:08}", index + 1);
                invoice
            })
            .collect()
    }

    fn amounts(invoice: &Invoice) -> [String; 3] {
        [&invoice.net, &invoice.vat, &invoice.total].map(Money::amount)
    }

    /// Everything an invoice must add up to, on paper and in the e-invoice.
    fn consistent(invoice: &Invoice) {
        let sum = |amounts: Vec<&Money>| Money::sum(Currency::EUR, amounts).unwrap();
        let lines = &invoice.lines;
        let gross = lines.iter().map(|line| line.gross.as_ref().unwrap());
        assert_eq!(sum(gross.collect()), invoice.total);
        assert_eq!(sum(lines.iter().map(|l| &l.net).collect()), invoice.net);
        assert_eq!(
            sum(invoice.taxes.iter().map(|tax| &tax.amount).collect()),
            invoice.vat
        );
        assert_eq!(
            invoice.net.checked_add(&invoice.vat).unwrap(),
            invoice.total
        );
        for tax in &invoice.taxes {
            let of_rate = lines.iter().filter(|line| line.vat_percent == tax.percent);
            assert_eq!(sum(of_rate.map(|line| &line.net).collect()), tax.taxable);
            // EN 16931 accepts a difference below one unit; ours is at most a cent.
            let from_basis = percent_of(&tax.taxable, &tax.percent, Rounding::COMMERCIAL).unwrap();
            assert!((from_basis.minor_units() - tax.amount.minor_units()).abs() <= 1);
        }
        let xml = einvoice::render(invoice, None, &letterhead_fixture()).unwrap();
        for expected in [
            format!("<ram:TaxBasisTotalAmount>{}<", invoice.net.amount()),
            format!("currencyID=\"EUR\">{}<", invoice.vat.amount()),
            format!("<ram:GrandTotalAmount>{}<", invoice.total.amount()),
        ] {
            assert!(xml.contains(&expected), "{expected}");
        }
    }

    #[test]
    fn a_book_for_14_90_costs_14_90() {
        let offer = order(&[("BOOK", "1", None)], None).with_line_ids([Uuid::from_u128(1)]);
        assert_eq!(offer.total_amount().amount(), "14.90");
        assert_eq!(offer.net_total().amount(), "13.93");
        let invoice = &bill(&offer, &[&["1"]])[0];
        assert_eq!(amounts(invoice), ["13.93", "0.97", "14.90"]);
        consistent(invoice);
        let example: Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/invoice-gross-v1.json"
        ))
        .unwrap();
        assert_eq!(to_value(invoice).unwrap(), example["invoice"]);
        let mut seller = letterhead_fixture();
        seller.logo = None;
        let pdf = render_invoice(invoice, None, Some(&seller));
        let printed = String::from_utf8_lossy(&pdf);
        for expected in [
            "(14,90)",
            "(14,90 EUR)",
            "Rechnungsbetrag inkl. USt.",
            "Enthaltene USt. 7 % auf netto 13,93 EUR",
            "(0,97 EUR)",
            "Betrag inkl. USt.",
        ] {
            assert!(printed.contains(expected), "{expected}");
        }
        assert!(!printed.contains("14,900"));
    }

    #[test]
    fn split_deliveries_add_up_to_the_order() {
        let offer = order(&[("BOOK", "3", None)], None);
        assert_eq!(offer.total_amount().amount(), "44.70");
        let parts = bill(&offer, &[&["1"], &["2"]]);
        assert_eq!(amounts(&parts[0])[2], "14.90");
        assert_eq!(amounts(&parts[1])[2], "29.80");
        assert!(parts[1].final_invoice);
        parts.iter().for_each(consistent);
        assert_eq!(amounts(&bill(&offer, &[&["3"]])[0])[2], "44.70");
    }

    #[test]
    fn mixed_rates_and_discounts_keep_the_gross_total() {
        let lines = [
            ("BOOK", "2", None),
            ("PEN", "3", None),
            ("NOVEL", "1", Some("10")),
        ];
        let plain = order(&lines, None);
        let invoice = &bill(&plain, &[&["2", "3", "1"]])[0];
        // 29.80 + 7.47 + 8.99
        assert_eq!(amounts(invoice)[2], "46.26");
        assert_eq!(invoice.taxes.len(), 2);
        assert_eq!(&invoice.net, plain.net_total());
        consistent(invoice);

        let reduced = order(&lines, Some("5"));
        assert_eq!(reduced.total_amount().amount(), "43.95");
        let whole = &bill(&reduced, &[&["2", "3", "1"]])[0];
        assert_eq!(&whole.total, reduced.total_amount());
        assert_eq!(&whole.net, reduced.net_total());
        consistent(whole);
        let parts = bill(&reduced, &[&["1", "1", "1"], &["1", "2"]]);
        parts.iter().for_each(consistent);
        let total = parts[0].total.checked_add(&parts[1].total).unwrap();
        assert_eq!(&total, reduced.total_amount());
    }

    #[test]
    fn a_document_keeps_its_price_basis() {
        let input: OfferInput = from_value(json!({
            "lines": [{"sku": "BOOK", "quantity": {"value": "1", "unit": "EA"}}],
        }))
        .unwrap();
        let gross = [article("BOOK", "14.9", "7")];
        // The company switched after the document was created.
        assert_eq!(
            Offer::priced(&input, customer(), &gross, false).err(),
            Some(OfferError::PriceBasis { sku: "BOOK".into() })
        );
        let mut own = input.clone();
        own.lines[0].unit_price = Some(per_each("13.93"));
        let net = Offer::priced(&own, customer(), &gross, false).unwrap();
        let saved = to_value(&net).unwrap();
        for absent in ["prices_include_vat", "net_total"] {
            assert_eq!(saved.get(absent), None);
        }
        assert_eq!(saved["lines"][0].get("vat_percent"), None);
        assert_eq!(net.net_total(), net.total_amount());

        let offer = Offer::priced(&input, customer(), &gross, true).unwrap();
        let read: Offer = from_value(to_value(&offer).unwrap()).unwrap();
        assert!(read.copy_for_order().prices_include_vat());
        let two = read.lines()[0].with_quantity(each("2").unwrap()).unwrap();
        let changed = read.with_lines(vec![two]).unwrap();
        assert!(changed.prices_include_vat());
        assert_eq!(changed.net_total().amount(), "27.85");
        let heading = super::super::Heading::quotation(
            "SQ-00000001",
            "2026-12-21T09:00:00Z",
            "2026-12-31",
            &offer,
            (1, None),
        );
        let pdf = render_document(&heading, &offer, None);
        let printed = String::from_utf8_lossy(&pdf);
        assert!(printed.contains("(Gesamt inkl. USt.)"));
        assert!(!printed.contains("netto)"));
    }
}
