use super::{
    SavedOrder, Sequence, Store, after_timestamp, duplicate_key, issued::Paper, newest_first,
    older, order_filter, scoped, scoped_ids,
};
pub(super) mod outbox;
use crate::domain::{
    Customer, Status,
    bank_match::{DAYS_APART, NamedOrder},
    bank_statement::Incoming,
    cash_discount::{CashDiscount, Granted},
    credit::{Amounts, Credit, CreditInvoice, SavedCredit},
    invoice::{Billing, Cancel, Cancellation, EarlierFinal, Invoice, Issue},
    parse_date,
    payment::{Item, Payment, RecordPayment, ReversePayment, Reversed, Status as Balance},
    progress::{OpenProgress, deducted},
};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Bson, Document, doc},
    error::Error,
    options::{CollectionOptions, IndexOptions, ReadConcern, ReturnDocument, WriteConcern},
};
use nabs_identity::Scope;
use nabs_values::{Currency, Decimal, Money};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use time::{Date, Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Invoices looked at beside those a bank statement names.
const STATEMENT_INVOICES: usize = 2000;

/// The numbers invoices take, one sequence per company.
pub(super) const INVOICE_NUMBERS: &str = "invoice_sequences";

/// The numbers cancellations and credit notes take together.
const CREDIT_NUMBERS: &str = "invoice_cancellation_sequences";

/// What one customer was invoiced in a period.
pub(crate) struct Revenue {
    pub id: String,
    pub code: String,
    pub name: String,
    /// Net, in EUR cents.
    pub cents: i128,
    /// Issued less cancelled ones.
    pub invoices: i64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedInvoice {
    tenant_id: String,
    organization_id: String,
    input: Issue,
    pub invoice: Invoice,
    // The immutable invoice doubles as the durable source of the issuance event.
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    pending: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payments: Vec<SavedPayment>,
    /// Payments recorded wrongly and taken back; the balances above are without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reversed_payments: Vec<Reversed>,
    /// The invoice itself never changes; its cancellation is kept beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<Cancellation>,
    /// The credit notes over a part of it, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<SavedCredit>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedPayment {
    pub entry: Payment,
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    pending: bool,
}

pub(crate) enum PaymentResult {
    Saved(Box<Payment>),
    Missing,
    Conflict,
    /// The invoice already has this payment, recorded with another command.
    Repeated,
    /// The payment came after the last day of the cash discount.
    DiscountLate,
}

pub(crate) enum ReversalResult {
    /// The invoice without the payment.
    Saved(Box<SavedInvoice>),
    Missing,
    /// The invoice changed meanwhile, or the command ID was used for another reversal.
    Conflict,
}

pub(crate) enum CancelResult {
    Created(Cancellation),
    Replay(Cancellation),
    /// Cancelled by another command.
    Already,
    /// Payments are recorded.
    Paid,
    /// A part is credited.
    Credited,
    /// A progress invoice another invoice deducts.
    Deducted,
    Missing,
}

pub(crate) enum CreditResult {
    Created(Box<Credit>),
    Replay(Box<Credit>),
    /// The invoice is cancelled, or the command ID was used for another credit note.
    Conflict,
    /// A line the invoice does not have, or more than is left of it.
    Invalid,
    Missing,
}

pub(crate) enum ResultOfIssue {
    Created(Box<Invoice>),
    Replay(Box<Invoice>),
    Conflict,
    Invalid,
    /// Without VAT for a business abroad, whose VAT ID is not known.
    CustomerVatId,
    /// The final invoice has nothing to deduct the rest of a progress invoice from.
    ProgressLeft,
    /// Not the total the person confirmed, but this one.
    TotalChanged(Money),
    Missing,
}

impl SavedOrder {
    /// This invoice, if it is a valid progress invoice of the order.
    pub(crate) fn progress(&self, invoice: Uuid) -> Option<&OpenProgress> {
        let mut progress = self.progress_invoices.iter();
        progress.find(|own| own.invoice_id == invoice)
    }

    /// What was billed in advance and this final invoice does not deduct, before VAT.
    pub(crate) fn progress_left(&self, invoice: &Invoice) -> Option<Money> {
        let left = deducted(&self.progress_invoices, &invoice.deductions, -1)?;
        let left: Vec<_> = left.iter().filter_map(OpenProgress::left).collect();
        (invoice.final_invoice && !left.is_empty())
            .then(|| Money::sum(Currency::EUR, &left).ok())?
    }
}

fn progress_list(open: &[OpenProgress]) -> Result<Bson, Error> {
    mongodb::bson::to_bson(open).map_err(Error::custom)
}

impl SavedInvoice {
    pub(super) fn owner(&self) -> Option<Scope> {
        scoped_ids(&self.tenant_id, &self.organization_id)
    }

    pub fn item(&self, today: Date) -> Item {
        if let Some(cancellation) = &self.cancellation {
            let nothing = Money::from_minor(0, self.invoice.total.currency());
            return Item {
                status: Balance::Cancelled,
                cancellation: Some(cancellation.clone()),
                ..self
                    .invoice
                    .item(nothing.unwrap_or(self.invoice.total), today)
            };
        }
        let balance = self.balance();
        let mut item = self.invoice.item(self.cents(balance.max(0)), today);
        if self.payments.is_empty() && item.status == Balance::PartlyPaid {
            item.status = Balance::Open;
        }
        if !self.credits.is_empty() {
            item.credits = self.credits.iter().map(|own| (&own.entry).into()).collect();
            item.credited = Some(self.cents(self.credited()));
        }
        item.cash_discount = self.cash_discount();
        if balance < 0 {
            item.to_refund = Some(self.cents(-balance));
        }
        item
    }

    /// Cents as money; sums of what is already on the invoice always fit.
    fn cents(&self, minor: i128) -> Money {
        Money::from_minor(minor, self.invoice.total.currency()).unwrap_or(self.invoice.total)
    }

    /// What the credit notes come to, with VAT, in cents.
    fn credited(&self) -> i128 {
        let totals = self.credits.iter().map(|own| own.entry.amounts.total);
        totals.map(|total| total.minor_units()).sum()
    }

    /// The discount for paying early on what the credit notes left, while it can still be taken.
    fn cash_discount(&self) -> Option<CashDiscount> {
        let left = self.invoice.total.minor_units() - self.credited();
        let own = self.invoice.cash_discount.as_ref()?;
        own.of(&self.cents(left))
            .filter(|own| own.amount.minor_units() < self.balance())
    }

    /// What a payment short by the discount for paying early is granted.
    fn granted(&self, input: &RecordPayment) -> Option<Granted> {
        let short = self.balance() - input.amount.minor_units();
        let agreed = self.cash_discount()?.amount.minor_units();
        let credits = self.credits.iter();
        (1..=agreed).contains(&short).then(|| {
            let credited = credits.flat_map(|own| &own.entry.amounts.taxes);
            Granted::split(&self.invoice, credited, self.cents(short))
        })?
    }

    /// What is left to pay in cents; below zero the customer gets money back.
    fn balance(&self) -> i128 {
        let paid = self.payments.iter().map(|own| own.entry.settles());
        self.invoice.total.minor_units() - self.credited() - paid.sum::<i128>()
    }

    /// Writes the balance after each payment and credit note anew, once a payment is gone.
    fn rebalance(&mut self) {
        let at = |text: &str| OffsetDateTime::parse(text, &Rfc3339).ok();
        let total = self.invoice.total;
        let currency = total.currency();
        let mut entries: Vec<(Option<OffsetDateTime>, i128, &mut Money)> = Vec::new();
        for own in &mut self.credits {
            let own = &mut own.entry;
            let credited = own.amounts.total.minor_units();
            entries.push((at(&own.issued_at), credited, &mut own.remaining));
        }
        for own in &mut self.payments {
            let own = &mut own.entry;
            let paid = own.settles();
            entries.push((at(&own.recorded_at), paid, &mut own.remaining));
        }
        entries.sort_by_key(|entry| entry.0);
        let mut balance = total.minor_units();
        for (_, settles, remaining) in entries {
            balance -= settles;
            *remaining = Money::from_minor(balance.max(0), currency).unwrap_or(total);
        }
    }

    /// What the command would credit now, by the rules of the credit note itself.
    pub(crate) fn credit(&self, order: &SavedOrder, input: &CreditInvoice) -> Option<Amounts> {
        let amounts = self.invoice.credited(&self.credits, input)?;
        if let Some(own) = order.progress(self.invoice.id) {
            own.clone().change(&amounts.taxes, -1)?;
        }
        Some(amounts)
    }

    /// Why the command cannot cancel this invoice, or what it already did.
    fn cancelled(&self, scope: Scope, input: &Cancel) -> Option<CancelResult> {
        match &self.cancellation {
            Some(own)
                if own.id == input.command_id
                    && own.cancelled_by == scope.actor
                    && own.reason == input.reason =>
            {
                Some(CancelResult::Replay(own.clone()))
            }
            Some(_) => Some(CancelResult::Already),
            None if !self.payments.is_empty() => Some(CancelResult::Paid),
            None if !self.credits.is_empty() => Some(CancelResult::Credited),
            None => None,
        }
    }

    fn replay_payment(self, scope: Scope, input: &RecordPayment) -> PaymentResult {
        self.payments
            .into_iter()
            .find(|p| p.entry.recorded_by == scope.actor && p.entry.payment == *input)
            .map_or(PaymentResult::Conflict, |p| {
                PaymentResult::Saved(Box::new(p.entry))
            })
    }

    pub fn replay(self, scope: Scope, order: Uuid, input: &Issue) -> ResultOfIssue {
        if self.invoice.issued_by == scope.actor
            && self.invoice.order_id == order
            && self.input == *input
        {
            ResultOfIssue::Replay(Box::new(self.invoice))
        } else {
            ResultOfIssue::Conflict
        }
    }
}

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    db.collection::<SavedInvoice>("invoices")
        .create_index(newest_first("invoice.issued_at", "invoice.id"))
        .await?;
    db.collection::<SavedInvoice>("invoices")
        .create_indexes(["invoice.issued_at", "invoice.order_id"].map(|field| {
            let mut keys = doc! {"tenant_id": 1, "organization_id": 1};
            keys.insert(field, 1);
            IndexModel::builder().keys(keys).build()
        }))
        .await?;
    db.collection::<SavedInvoice>("invoices")
        .create_indexes(
            ["pending", "payments.pending"]
                .map(|field| IndexModel::builder().keys(doc! {(field):1}).build()),
        )
        .await?;
    let indexes = ["invoice.id", "invoice.invoice_number"].map(|field| {
        let mut keys = doc! {"tenant_id": 1, "organization_id": 1};
        keys.insert(field, 1);
        IndexModel::builder()
            .keys(keys)
            .options(IndexOptions::builder().unique(true).build())
            .build()
    });
    let invoices = db.collection::<SavedInvoice>("invoices");
    // What is billed is decided on the order. Earlier databases also allow one invoice per
    // delivery note, which would refuse the correct invoice after a cancelled one.
    for name in invoices.list_index_names().await? {
        if name == "one_invoice_per_delivery_note" || name.contains("delivery_notes.shipment_id") {
            invoices.drop_index(name).await?;
        }
    }
    invoices.create_indexes(indexes).await?;
    db.collection::<SavedInvoice>("invoices")
        .create_index(
            IndexModel::builder()
                .keys(
                    doc! {"tenant_id":1,"organization_id":1,"payments.entry.payment.command_id":1},
                )
                .options(
                    IndexOptions::builder()
                        .unique(true)
                        .partial_filter_expression(
                            doc! {"payments.entry.payment.command_id":{"$exists":true}},
                        )
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

fn filter(scope: Scope, id: Uuid) -> Document {
    let mut filter = scoped(scope);
    filter.insert("invoice.id", id.to_string());
    filter
}

/// Which invoices a list shows: all, only those with a balance, only overdue ones, or only
/// settled ones.
#[derive(Clone, Copy, Default)]
pub(crate) struct Balances {
    pub unpaid: bool,
    pub overdue: bool,
    pub paid: bool,
    /// Only the invoices of this customer.
    pub customer: Option<Uuid>,
}

/// Every word is in the customer's name or code.
fn named(customer: &str) -> Vec<Document> {
    let words = customer.split_whitespace().map(|word| {
        let word = super::contains(word.trim_matches(','));
        doc! {"$or":[{"invoice.customer.name":word.clone()},{"invoice.customer.code":word}]}
    });
    words.collect()
}

fn balances(scope: Scope, today: Date, wanted: Balances) -> Document {
    let Balances {
        unpaid,
        overdue,
        paid,
        customer,
    } = wanted;
    let mut query = scoped(scope);
    if let Some(customer) = customer {
        query.insert("invoice.customer.id", customer.to_string());
    }
    if paid {
        // Once nothing is left to pay, later refunds and credit notes leave it so.
        query.insert(
            "$or",
            vec![
                doc! {"invoice.total.amount":"0.00"},
                doc! {"payments.entry.remaining.amount":"0.00"},
                doc! {"credits.entry.remaining.amount":"0.00"},
            ],
        );
        query.insert("cancellation", doc! {"$exists":false});
    }
    if unpaid || overdue {
        query.insert("invoice.total.amount", doc! {"$ne":"0.00"});
        query.insert("payments.entry.remaining.amount", doc! {"$ne":"0.00"});
        query.insert("credits.entry.remaining.amount", doc! {"$ne":"0.00"});
        query.insert("cancellation", doc! {"$exists":false});
    }
    if overdue {
        query.insert("invoice.due_date", doc! {"$lt":today.to_string()});
    }
    query
}

/// The next document number, taken in the transaction that issues the document.
async fn next_number(
    numbers: &Collection<Sequence>,
    scope: Scope,
    session: &mut ClientSession,
) -> Result<i64, Error> {
    numbers
        .find_one_and_update(
            doc! {"_id": scoped(scope), "last":{"$gte":0_i64,"$lt":i64::MAX}},
            doc! {"$inc":{"last":1_i64}},
        )
        .return_document(ReturnDocument::After)
        .session(&mut *session)
        .await?
        .map(|number| number.last)
        .ok_or_else(|| Error::custom("Invoice sequence unavailable"))
}

/// Invoices issued, credited or cancelled from `from` until before `until`.
fn issued_or_corrected(from: &str, until: &str) -> Vec<Document> {
    let within = doc! {"$gte":from,"$lt":until};
    vec![
        doc! {"invoice.issued_at": within.clone()},
        doc! {"cancellation.cancelled_at": within.clone()},
        doc! {"credits.entry.issued_at": within},
    ]
}

/// The VAT rates of the articles by SKU, the customer and whether the company is a small
/// business, as Master Data has them now.
type Now<'a> = (&'a HashMap<String, Decimal>, Option<&'a Customer>, bool);

/// The company profile revision a document prints and the moment on the company's clocks.
pub(super) type Issuing = (Option<u32>, OffsetDateTime);

/// The invoice these delivery notes and services make, without a number; nothing is written.
fn bill(
    order: &SavedOrder,
    scope: Scope,
    (id, billable): (Uuid, &Issue),
    (profile, now): Issuing,
    (article_vat, customer_now, small_business): Now<'_>,
) -> Result<ResultOfIssue, Error> {
    let draft = order.current();
    let Some(order_number) = order.document_number() else {
        return Ok(ResultOfIssue::Conflict);
    };
    let any =
        |billed: &[String], ids: &[Uuid]| ids.iter().any(|id| billed.contains(&id.to_string()));
    if draft.is_internal() {
        return Ok(ResultOfIssue::Invalid);
    }
    if draft.status() != Status::Confirmed
        || draft.revision() != billable.expected_revision
        || any(&order.billed_shipments, &billable.shipment_ids)
        || any(&order.billed_services, &billable.service_line_ids)
    {
        return Ok(ResultOfIssue::Conflict);
    }
    let billing = Billing {
        order_id: id,
        order_number,
        offer: draft.offer(),
        shipments: &order.shipments,
        billed: &order.billed_shipments,
        services_done: &order.services_done,
        billed_services: &order.billed_services,
        progress: &order.progress_invoices,
        article_vat,
        customer_now,
        customer_reference: draft.customer_reference(),
        small_business,
    };
    let issued_at = after_timestamp(now)?;
    Ok(billing
        .issue(billable, now.date(), scope.actor, issued_at, profile)
        .map_or(ResultOfIssue::Invalid, |mut invoice| {
            if let Some(direct) = &order.direct {
                invoice.direct = true;
                invoice.service_period.clone_from(&direct.service_period);
            }
            ResultOfIssue::Created(Box::new(invoice))
        }))
}

/// What issuing `input` now would invoice, by the same rules; nothing is written.
pub(crate) fn preview(
    order: &SavedOrder,
    scope: Scope,
    input: &Issue,
    master_data: Now<'_>,
    now: OffsetDateTime,
) -> Result<ResultOfIssue, Error> {
    let billable = order.billable(input);
    let order_id = order.draft.id;
    bill(
        order,
        scope,
        (order_id, &billable),
        (None, now),
        master_data,
    )
}

impl Store {
    pub(super) fn invoices(&self) -> Collection<SavedInvoice> {
        self.db.collection_with_options(
            "invoices",
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(WriteConcern::majority())
                .build(),
        )
    }

    pub(crate) async fn invoice(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> Result<Option<SavedInvoice>, Error> {
        self.invoices().find_one(filter(scope, id)).await
    }

    pub(crate) async fn invoice_by_number(
        &self,
        scope: Scope,
        number: &str,
    ) -> Result<Option<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.invoice_number", number);
        self.invoices().find_one(query).await
    }

    /// A page of invoices, newest first.
    pub(crate) async fn items(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: usize,
        today: Date,
        wanted: Balances,
    ) -> Result<(Vec<Item>, Option<Uuid>), Error> {
        let mut query = balances(scope, today, wanted);
        if let Some(after) = after {
            let Some(last) = self.invoice(scope, after).await? else {
                return Ok((Vec::new(), None));
            };
            let position = older(
                ("invoice.issued_at", &last.invoice.issued_at),
                ("invoice.id", after),
            );
            query.insert("$and", vec![position]);
        }
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":-1,"invoice.id":-1})
            .limit((limit + 1) as i64)
            .await?;
        let mut items: Vec<Item> = Vec::new();
        while cursor.advance().await? {
            if items.len() == limit {
                let next = items.last().map(|item| item.invoice_id);
                return Ok((items, next));
            }
            items.push(cursor.deserialize_current()?.item(today));
        }
        Ok((items, None))
    }

    /// How many invoices a list with these filters holds, without reading them.
    pub(crate) async fn count_items(
        &self,
        scope: Scope,
        today: Date,
        wanted: Balances,
    ) -> Result<u64, Error> {
        self.invoices()
            .count_documents(balances(scope, today, wanted))
            .await
    }

    /// The invoices of one order, oldest first. An order has at most one invoice per delivery
    /// note, so the list stays short.
    pub(crate) async fn order_invoices(
        &self,
        scope: Scope,
        order: Uuid,
        today: Date,
    ) -> Result<Vec<Item>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.order_id", order.to_string());
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":1,"invoice.id":1})
            .limit(200)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?.item(today));
        }
        Ok(items)
    }

    /// The last final invoice of an order that is not cancelled.
    pub(crate) async fn earlier_final(
        &self,
        scope: Scope,
        order: Uuid,
    ) -> Result<Option<EarlierFinal>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.order_id", order.to_string());
        query.insert("invoice.final_invoice", true);
        query.insert("cancellation", Bson::Null);
        let found = self
            .invoices()
            .find_one(query)
            .sort(doc! {"invoice.issued_at":-1,"invoice.id":-1})
            .await?;
        Ok(found.map(|saved| EarlierFinal {
            invoice_id: saved.invoice.id,
            invoice_number: saved.invoice.invoice_number,
            issued_at: saved.invoice.issued_at,
        }))
    }

    /// The invoices of one order with their payments, oldest first, for the order file.
    pub(crate) async fn saved_order_invoices(
        &self,
        scope: Scope,
        order: Uuid,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        query.insert("invoice.order_id", order.to_string());
        self.invoices()
            .find(query)
            .sort(doc! {"invoice.issued_at":1,"invoice.id":1})
            .limit(200)
            .await?
            .try_collect()
            .await
    }

    /// The invoices of these orders with their payments, for the order board.
    pub(crate) async fn invoices_of_orders(
        &self,
        scope: Scope,
        orders: &[Uuid],
    ) -> Result<Vec<SavedInvoice>, Error> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = scoped(scope);
        let ids: Vec<String> = orders.iter().map(Uuid::to_string).collect();
        query.insert("invoice.order_id", doc! {"$in": ids});
        self.invoices()
            .find(query)
            .limit(5000)
            .max_time(std::time::Duration::from_secs(4))
            .await?
            .try_collect()
            .await
    }

    pub(crate) async fn outstanding(
        &self,
        scope: Scope,
        today: Date,
        overdue: bool,
        customer: Option<&str>,
    ) -> Result<(Vec<Item>, u64), Error> {
        let wanted = Balances {
            unpaid: true,
            overdue,
            paid: false,
            customer: None,
        };
        let mut query = balances(scope, today, wanted);
        if let Some(customer) = customer {
            query.insert("$and", named(customer));
        }
        let invoices = self.invoices();
        let mut cursor = invoices
            .find(query.clone())
            .sort(doc! {"invoice.due_date":1,"invoice.id":1})
            .limit(50)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?.item(today));
        }
        let count = if items.len() == 50 {
            invoices.count_documents(query).await?
        } else {
            items.len() as u64
        };
        Ok((items, count))
    }

    /// The currency of an invoice to the customer with this name or code, if there is any.
    pub(crate) async fn invoiced(
        &self,
        scope: Scope,
        customer: &str,
    ) -> Result<Option<Currency>, Error> {
        let mut query = scoped(scope);
        query.insert("$and", named(customer));
        let found = self.saved_invoices(query, doc! {"invoice.id":1}, 1).await?;
        Ok(found.first().map(|saved| saved.invoice.total.currency()))
    }

    /// Net revenue from `from` to `until`: what was invoiced less what was credited or
    /// cancelled in it.
    pub(crate) async fn net_revenue(
        &self,
        scope: Scope,
        from: Date,
        until: Date,
    ) -> Result<Money, Error> {
        let revenue = self.revenue(scope, from, until).await?;
        let cents = revenue.iter().map(|customer| customer.cents).sum();
        Money::from_minor(cents, Currency::EUR).map_err(Error::custom)
    }

    /// Net revenue per customer from `from` to `until`: what was invoiced on these days less
    /// what was credited or cancelled on them.
    pub(crate) async fn revenue(
        &self,
        scope: Scope,
        from: Date,
        until: Date,
    ) -> Result<Vec<Revenue>, Error> {
        #[derive(Deserialize)]
        struct Amount {
            invoice: Net,
            cancellation: Option<Cancelled>,
            #[serde(default)]
            credits: Vec<Credited>,
        }
        #[derive(Deserialize)]
        struct Credited {
            entry: Entry,
        }
        #[derive(Deserialize)]
        struct Entry {
            issued_at: String,
            net: Money,
        }
        #[derive(Deserialize)]
        struct Net {
            issued_at: String,
            net: Money,
            customer: Billed,
        }
        #[derive(Deserialize)]
        struct Billed {
            id: String,
            code: String,
            name: String,
        }
        #[derive(Deserialize)]
        struct Cancelled {
            cancelled_at: String,
        }
        let mut query = scoped(scope);
        let (from, until) = (from.to_string(), format!("{until}~"));
        query.insert("$or", issued_or_corrected(&from, &until));
        let mut cursor = self
            .invoices()
            .clone_with_type::<Amount>()
            .find(query)
            .projection(doc! {
                "invoice.net":1,"invoice.issued_at":1,"invoice.customer.id":1,
                "invoice.customer.code":1,"invoice.customer.name":1,
                "cancellation.cancelled_at":1,
                "credits.entry.issued_at":1,"credits.entry.net":1,"_id":0
            })
            .await?;
        // Sales currently issues in EUR only. Mixed currencies must never be added.
        let within = |at: &str| at >= from.as_str() && at < until.as_str();
        let mut customers: HashMap<String, Revenue> = HashMap::new();
        while cursor.advance().await? {
            let Amount {
                invoice,
                cancellation,
                credits,
            } = cursor.deserialize_current()?;
            let Billed { id, code, name } = invoice.customer;
            let customer = customers.entry(id.clone()).or_insert(Revenue {
                id,
                code,
                name,
                cents: 0,
                invoices: 0,
            });
            if within(&invoice.issued_at) {
                customer.cents += invoice.net.minor_units();
                customer.invoices += 1;
            }
            if cancellation.is_some_and(|own| within(&own.cancelled_at)) {
                customer.cents -= invoice.net.minor_units();
                customer.invoices -= 1;
            }
            for Credited { entry } in credits {
                if within(&entry.issued_at) {
                    customer.cents -= entry.net.minor_units();
                }
            }
        }
        Ok(customers.into_values().collect())
    }

    pub(crate) async fn record_payment(
        &self,
        (scope, name): (Scope, Option<&str>),
        id: Uuid,
        input: RecordPayment,
        now: OffsetDateTime,
    ) -> Result<PaymentResult, Error> {
        let Some(saved) = self.invoice(scope, id).await? else {
            return Ok(PaymentResult::Missing);
        };
        if saved
            .payments
            .iter()
            .any(|p| p.entry.payment.command_id == input.command_id)
        {
            return Ok(saved.replay_payment(scope, &input));
        }
        if (saved.payments.iter()).any(|p| input.repeats(&p.entry.payment)) {
            return Ok(PaymentResult::Repeated);
        }
        let late = |own: CashDiscount| !own.in_time(&input.payment_date);
        if input.cash_discount
            && !input.late_cash_discount
            && saved.cash_discount().is_some_and(late)
        {
            return Ok(PaymentResult::DiscountLate);
        }
        let granted = input.cash_discount.then(|| saved.granted(&input)).flatten();
        // Money goes back only as far as the customer paid too much.
        let settled = if input.cash_discount {
            granted.as_ref().map(|_| saved.cents(0))
        } else if input.refund {
            let owed = saved.cents((-saved.balance()).max(0));
            input.apply(owed).map(|_| saved.cents(0))
        } else {
            input.apply(saved.cents(saved.balance().max(0)))
        };
        let Some(remaining) = settled else {
            return Ok(PaymentResult::Conflict);
        };
        let payment = SavedPayment {
            entry: Payment {
                payment: input,
                recorded_by: scope.actor,
                recorded_by_name: name.map(str::to_owned),
                recorded_at: after_timestamp(now)?,
                remaining,
                cash_discount: granted,
            },
            message_id: Uuid::new_v4(),
            pending: true,
        };
        // Only append to the exact ledger prefix we priced. A concurrent append requires a
        // fresh balance check, while a repeated command returns its original receipt.
        let mut guard = filter(scope, id);
        guard.insert(
            format!("payments.{}", saved.payments.len()),
            doc! {"$exists":false},
        );
        // A credit note and taking a payment back change the balance too.
        for (list, length) in [
            ("credits", saved.credits.len()),
            ("reversed_payments", saved.reversed_payments.len()),
        ] {
            guard.insert(format!("{list}.{length}"), doc! {"$exists":false});
        }
        guard.insert("cancellation", doc! {"$exists":false});
        let update = doc! {"$push":{"payments":mongodb::bson::to_document(&payment).map_err(Error::custom)?}};
        match self.invoices().update_one(guard, update).await {
            Ok(result) if result.modified_count == 1 => {
                Ok(PaymentResult::Saved(Box::new(payment.entry)))
            }
            Err(error) if !duplicate_key(&error) => Err(error),
            _ => Ok(self
                .invoice(scope, id)
                .await?
                .map_or(PaymentResult::Conflict, |saved| {
                    saved.replay_payment(scope, &payment.entry.payment)
                })),
        }
    }

    /// Takes a payment back that was recorded wrongly. The payments and credit notes after it
    /// keep their amounts; their balances are those without it.
    pub(crate) async fn reverse_payment(
        &self,
        (scope, name): (Scope, Option<&str>),
        (id, payment): (Uuid, Uuid),
        input: &ReversePayment,
    ) -> Result<ReversalResult, Error> {
        let Some(mut saved) = self.invoice(scope, id).await? else {
            return Ok(ReversalResult::Missing);
        };
        if let Some(own) = saved
            .reversed_payments
            .iter()
            .find(|own| own.id == input.command_id)
        {
            let same = own.entry.payment.command_id == payment
                && own.reversed_by == scope.actor
                && own.reason == input.reason;
            return Ok(if same {
                ReversalResult::Saved(Box::new(saved))
            } else {
                ReversalResult::Conflict
            });
        }
        let Some(at) = saved
            .payments
            .iter()
            .position(|own| own.entry.payment.command_id == payment)
        else {
            return Ok(ReversalResult::Missing);
        };
        let mut guard = filter(scope, id);
        let before = mongodb::bson::to_bson(&saved.payments).map_err(Error::custom)?;
        guard.insert("payments", before);
        let credits = format!("credits.{}", saved.credits.len());
        guard.insert(credits, doc! {"$exists":false});
        // Its event is announced from the entry; that takes a moment.
        if saved.payments[at].pending {
            return Ok(ReversalResult::Conflict);
        }
        let taken = saved.payments.remove(at).entry;
        saved.rebalance();
        saved.reversed_payments.push(Reversed {
            id: input.command_id,
            entry: taken,
            reason: input.reason.clone(),
            reversed_at: after_timestamp(OffsetDateTime::now_utc())?,
            reversed_by: scope.actor,
            reversed_by_name: name.map(str::to_owned),
        });
        let payments = mongodb::bson::to_bson(&saved.payments).map_err(Error::custom)?;
        let reversed = mongodb::bson::to_bson(&saved.reversed_payments).map_err(Error::custom)?;
        let mut set = doc! {"reversed_payments":reversed};
        if !saved.credits.is_empty() {
            let credits = mongodb::bson::to_bson(&saved.credits).map_err(Error::custom)?;
            set.insert("credits", credits);
        }
        let update = if saved.payments.is_empty() {
            doc! {"$set":set,"$unset":{"payments":""}}
        } else {
            set.insert("payments", payments);
            doc! {"$set":set}
        };
        let result = self.invoices().update_one(guard, update).await?;
        Ok(if result.modified_count == 1 {
            ReversalResult::Saved(Box::new(saved))
        } else {
            ReversalResult::Conflict
        })
    }

    /// The number of the last invoice, and whether it can still be set: only while the company
    /// has not issued any.
    pub(crate) async fn invoice_numbers(&self, scope: Scope) -> Result<(i64, bool), Error> {
        let numbers = self.sequence(scope, INVOICE_NUMBERS).await?;
        let last = numbers
            .find_one(doc! {"_id": scoped(scope)})
            .await?
            .map_or(0, |number| number.last);
        let first = self.invoices().find_one(scoped(scope)).await?.is_none();
        Ok((last, first))
    }

    /// Lets the first invoice continue the numbers of the system before; `false` once there is
    /// an invoice.
    pub(crate) async fn start_invoice_numbers(
        &self,
        scope: Scope,
        next: i64,
    ) -> Result<bool, Error> {
        let (last, first) = self.invoice_numbers(scope).await?;
        if !first {
            return Ok(false);
        }
        // An invoice issued meanwhile took the number read above.
        let set = self
            .db
            .collection::<Sequence>(INVOICE_NUMBERS)
            .update_one(
                doc! {"_id": scoped(scope), "last": last},
                doc! {"$set":{"last": next - 1}},
            )
            .await?;
        Ok(set.matched_count == 1)
    }

    /// Cancels the whole invoice: its delivery notes and services can be billed again.
    pub(crate) async fn cancel_invoice(
        &self,
        (scope, name): (Scope, Option<&str>),
        id: Uuid,
        input: &Cancel,
        issuing: Issuing,
    ) -> Result<CancelResult, Error> {
        let numbers = self.sequence(scope, CREDIT_NUMBERS).await?;
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, input, &numbers), |session, context| {
                let (store, input, numbers) = *context;
                Box::pin(store.cancel_once(session, (scope, name), (id, input), issuing, numbers))
            })
            .await
    }

    async fn cancel_once(
        &self,
        session: &mut ClientSession,
        (scope, name): (Scope, Option<&str>),
        (id, input): (Uuid, &Cancel),
        (letterhead_revision, now): Issuing,
        numbers: &Collection<Sequence>,
    ) -> Result<CancelResult, Error> {
        let Some(saved) = self
            .invoices()
            .find_one(filter(scope, id))
            .session(&mut *session)
            .await?
        else {
            return Ok(CancelResult::Missing);
        };
        if let Some(refused) = saved.cancelled(scope, input) {
            return Ok(refused);
        }
        let invoice = &saved.invoice;
        let notes: Vec<_> = invoice
            .delivery_notes
            .iter()
            .map(|note| note.shipment_id.to_string())
            .collect();
        let services: Vec<_> = invoice
            .lines
            .iter()
            .filter(|line| line.performed_at.is_some())
            .map(|line| line.line_id.to_string())
            .collect();
        let Some(order) = self.order_of(session, scope, invoice).await? else {
            return Ok(CancelResult::Missing);
        };
        let mut progress = deducted(&order.progress_invoices, &invoice.deductions, 1)
            .ok_or_else(|| Error::custom("Progress invoices of the order do not add up"))?;
        if let Some(own) = order.progress(invoice.id) {
            if own.taxes != invoice.taxes {
                return Ok(CancelResult::Deducted);
            }
            progress.retain(|own| own.invoice_id != invoice.id);
        }
        self.orders
            .update_one(
                order_filter(scope, invoice.order_id),
                doc! {
                    "$pull":{
                        "billed_shipments":{"$in":notes},
                        "billed_services":{"$in":services},
                    },
                    "$set":{"progress_invoices":progress_list(&progress)?},
                },
            )
            .session(&mut *session)
            .await?;
        let number = next_number(numbers, scope, session).await?;
        let cancellation = Cancellation {
            id: input.command_id,
            cancellation_number: format!("CAN-{number:08}"),
            reason: input.reason.clone(),
            cancelled_at: after_timestamp(now)?,
            cancelled_by: scope.actor,
            cancelled_by_name: name.map(str::to_owned),
            letterhead_revision,
        };
        let value = mongodb::bson::to_document(&cancellation).map_err(Error::custom)?;
        self.invoices()
            .update_one(filter(scope, id), doc! {"$set":{"cancellation":value}})
            .session(&mut *session)
            .await?;
        self.issue_paper(session, scope, Paper::Cancellation(invoice, &cancellation))
            .await?;
        self.issue_paper(session, scope, Paper::ECancellation(invoice, &cancellation))
            .await?;
        Ok(CancelResult::Created(cancellation))
    }

    async fn order_of(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        invoice: &Invoice,
    ) -> Result<Option<SavedOrder>, Error> {
        self.orders
            .find_one(order_filter(scope, invoice.order_id))
            .session(&mut *session)
            .await
    }

    /// Credits a part of an invoice. What it bills stays billed.
    pub(crate) async fn credit_invoice(
        &self,
        (scope, name): (Scope, Option<&str>),
        id: Uuid,
        input: &CreditInvoice,
        issuing: Issuing,
    ) -> Result<CreditResult, Error> {
        let numbers = self.sequence(scope, CREDIT_NUMBERS).await?;
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, input, &numbers), |session, context| {
                let (store, input, numbers) = *context;
                Box::pin(store.credit_once(session, (scope, name), (id, input), issuing, numbers))
            })
            .await
    }

    async fn credit_once(
        &self,
        session: &mut ClientSession,
        (scope, name): (Scope, Option<&str>),
        (id, input): (Uuid, &CreditInvoice),
        (letterhead_revision, now): Issuing,
        numbers: &Collection<Sequence>,
    ) -> Result<CreditResult, Error> {
        let Some(saved) = self
            .invoices()
            .find_one(filter(scope, id))
            .session(&mut *session)
            .await?
        else {
            return Ok(CreditResult::Missing);
        };
        let mut earlier = saved.credits.iter();
        if let Some(own) = earlier.find(|own| own.entry.id == input.command_id) {
            return Ok(
                if own.entry.issued_by == scope.actor && own.input == *input {
                    CreditResult::Replay(Box::new(own.entry.clone()))
                } else {
                    CreditResult::Conflict
                },
            );
        }
        if saved.cancellation.is_some() {
            return Ok(CreditResult::Conflict);
        }
        let Some(order) = self.order_of(session, scope, &saved.invoice).await? else {
            return Ok(CreditResult::Missing);
        };
        let Some(amounts) = saved.credit(&order, input) else {
            return Ok(CreditResult::Invalid);
        };
        // What is credited of a progress invoice is not deducted any more.
        if order.progress(id).is_some() {
            let mut progress = order.progress_invoices.clone();
            for own in progress.iter_mut().filter(|own| own.invoice_id == id) {
                own.change(&amounts.taxes, -1)
                    .ok_or_else(|| Error::custom("Progress invoice credited beyond its rest"))?;
            }
            self.orders
                .update_one(
                    order_filter(scope, saved.invoice.order_id),
                    doc! {"$set":{"progress_invoices":progress_list(&progress)?}},
                )
                .session(&mut *session)
                .await?;
        }
        let left = saved.balance() - amounts.total.minor_units();
        let number = next_number(numbers, scope, session).await?;
        let own = SavedCredit {
            input: input.clone(),
            entry: Credit {
                id: input.command_id,
                credit_number: format!("CAN-{number:08}"),
                reason: input.reason.clone(),
                issued_at: after_timestamp(now)?,
                issued_by: scope.actor,
                issued_by_name: name.map(str::to_owned),
                letterhead_revision,
                amounts,
                remaining: saved.cents(left.max(0)),
            },
        };
        let value = mongodb::bson::to_document(&own).map_err(Error::custom)?;
        self.invoices()
            .update_one(filter(scope, id), doc! {"$push":{"credits":value}})
            .session(&mut *session)
            .await?;
        self.issue_paper(session, scope, Paper::Credit(&saved.invoice, &own.entry))
            .await?;
        self.issue_paper(session, scope, Paper::ECredit(&saved.invoice, &own.entry))
            .await?;
        Ok(CreditResult::Created(Box::new(own.entry)))
    }

    /// The numbers one kind of document of this company takes, ready for a transaction.
    pub(super) async fn sequence(
        &self,
        scope: Scope,
        name: &str,
    ) -> Result<Collection<Sequence>, Error> {
        let numbers = self.db.collection::<Sequence>(name);
        numbers
            .update_one(
                doc! {"_id": scoped(scope)},
                doc! {"$setOnInsert":{"last":0_i64}},
            )
            .upsert(true)
            .await?;
        Ok(numbers)
    }

    pub(crate) async fn issue(
        &self,
        (scope, name): (Scope, Option<&str>),
        order: Uuid,
        input: &Issue,
        issuing: Issuing,
        master_data: Now<'_>,
    ) -> Result<ResultOfIssue, Error> {
        let numbers = self.sequence(scope, INVOICE_NUMBERS).await?;
        let result = self
            .db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, input, &numbers, master_data), |session, context| {
                let (store, input, numbers, master_data) = *context;
                Box::pin(store.issue_once(
                    session,
                    (scope, name),
                    (order, input),
                    issuing,
                    master_data,
                    numbers,
                ))
            })
            .await;
        match result {
            Err(error) if duplicate_key(&error) => Ok(self
                .invoice(scope, input.command_id)
                .await?
                .map_or(ResultOfIssue::Conflict, |old| {
                    old.replay(scope, order, input)
                })),
            other => other,
        }
    }

    pub(super) async fn issue_once(
        &self,
        session: &mut ClientSession,
        (scope, name): (Scope, Option<&str>),
        (id, input): (Uuid, &Issue),
        issuing: Issuing,
        master_data: Now<'_>,
        numbers: &Collection<Sequence>,
    ) -> Result<ResultOfIssue, Error> {
        let invoices = self.invoices();
        if let Some(old) = invoices
            .find_one(filter(scope, input.command_id))
            .session(&mut *session)
            .await?
        {
            return Ok(old.replay(scope, id, input));
        }
        let key = order_filter(scope, id);
        let Some(order) = self
            .orders
            .find_one(key.clone())
            .session(&mut *session)
            .await?
        else {
            return Ok(ResultOfIssue::Missing);
        };
        let billable = order.billable(input);
        let mut invoice = match bill(&order, scope, (id, &billable), issuing, master_data)? {
            ResultOfIssue::Created(invoice) => *invoice,
            refused => return Ok(refused),
        };
        if invoice.needs_vat_id() && invoice.customer.vat_id().is_none() {
            return Ok(ResultOfIssue::CustomerVatId);
        }
        if order.progress_left(&invoice).is_some() {
            return Ok(ResultOfIssue::ProgressLeft);
        }
        if !input.confirms(&invoice) {
            return Ok(ResultOfIssue::TotalChanged(invoice.total));
        }
        let number = next_number(numbers, scope, session).await?;
        invoice.invoice_number = format!("INV-{number:08}");
        invoice.issued_by_name = name.map(str::to_owned);
        let mut progress = deducted(&order.progress_invoices, &invoice.deductions, -1)
            .ok_or_else(|| Error::custom("Progress invoices of the order do not add up"))?;
        if invoice.progress.is_some() {
            progress.push(OpenProgress {
                invoice_id: invoice.id,
                invoice_number: invoice.invoice_number.clone(),
                issued_at: invoice.issued_at.clone(),
                taxes: invoice.taxes.clone(),
            });
        }
        let notes: Vec<_> = billable.shipment_ids.iter().map(Uuid::to_string).collect();
        let services: Vec<_> = billable
            .service_line_ids
            .iter()
            .map(Uuid::to_string)
            .collect();
        if order.direct.is_some() {
            self.billed_again(session, scope, &invoice).await?;
        }
        // Concurrent issues and reductions contend on the same order. A transaction retry
        // re-reads both the billed set and the current order before allocating a number.
        self.orders
            .update_one(
                key,
                doc! {
                    "$push":{
                        "billed_shipments":{"$each":notes},
                        "billed_services":{"$each":services},
                    },
                    "$set":{"progress_invoices":progress_list(&progress)?},
                },
            )
            .session(&mut *session)
            .await?;
        let saved = SavedInvoice {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            input: input.clone(),
            invoice,
            message_id: Uuid::new_v4(),
            pending: true,
            payments: Vec::new(),
            reversed_payments: Vec::new(),
            cancellation: None,
            credits: Vec::new(),
        };
        invoices.insert_one(&saved).session(&mut *session).await?;
        self.issue_paper(session, scope, Paper::Invoice(&saved.invoice))
            .await?;
        self.issue_paper(session, scope, Paper::EInvoice(&saved.invoice))
            .await?;
        Ok(ResultOfIssue::Created(Box::new(saved.invoice)))
    }
}

impl Store {
    /// Invoices with a balance, by due date; `limit` + 1 to tell whether there are more.
    pub(crate) async fn open_invoices(
        &self,
        scope: Scope,
        today: Date,
        overdue: bool,
        due_until: Option<Date>,
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let wanted = Balances {
            unpaid: true,
            overdue,
            paid: false,
            customer: None,
        };
        let mut query = balances(scope, today, wanted);
        if let Some(until) = due_until {
            let mut due = query
                .get_document("invoice.due_date")
                .cloned()
                .unwrap_or_default();
            due.insert("$lte", until.to_string());
            query.insert("invoice.due_date", due);
        }
        self.saved_invoices(query, doc! {"invoice.due_date":1,"invoice.id":1}, limit + 1)
            .await
    }

    /// Invoices issued, credited, cancelled or granted a cash discount from `from` to `to` (UTC
    /// dates), oldest first; `limit` + 1 at most.
    pub(crate) async fn issued_between(
        &self,
        scope: Scope,
        (from, to): (Date, Date),
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        let (from, until) = (from.to_string(), format!("{to}~"));
        let mut found = issued_or_corrected(&from, &until);
        // Granting a cash discount and taking it back changes what the invoice came to.
        let discounts = [
            ("payments", "entry.recorded_at"),
            ("reversed_payments", "entry.recorded_at"),
            ("reversed_payments", "reversed_at"),
        ];
        for (list, at) in discounts {
            let within = doc! {"$gte":&from,"$lt":&until};
            found.push(doc! {list:{"$elemMatch":{
                at: within, "entry.cash_discount":{"$exists":true},
            }}});
        }
        query.insert("$or", found);
        self.saved_invoices(
            query,
            doc! {"invoice.issued_at":1,"invoice.id":1},
            limit + 1,
        )
        .await
    }

    /// The invoices with these IDs, oldest first.
    pub(crate) async fn invoices_by_id(
        &self,
        scope: Scope,
        ids: &[Uuid],
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut query = scoped(scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        query.insert("invoice.id", doc! {"$in": ids.clone()});
        self.saved_invoices(
            query,
            doc! {"invoice.issued_at":1,"invoice.id":1},
            ids.len(),
        )
        .await
    }

    /// The invoices a bank statement can be about: those it names or is recorded on, those with
    /// an equal payment recorded in its period, and those with a balance. Some come twice.
    pub(crate) async fn invoices_for_statement(
        &self,
        scope: Scope,
        today: Date,
        incoming: &[Incoming],
    ) -> Result<Vec<SavedInvoice>, Error> {
        let payments = || incoming.iter().map(|entry| &entry.payment);
        let dates = || payments().filter_map(|payment| parse_date(&payment.payment_date));
        let (Some(first), Some(last)) = (dates().min(), dates().max()) else {
            return Ok(Vec::new());
        };
        let numbers: Vec<&String> = incoming.iter().flat_map(|entry| &entry.numbers).collect();
        let commands: Vec<String> = payments().map(|p| p.command_id.to_string()).collect();
        let amounts: Vec<String> = payments().map(|p| p.amount.amount()).collect();
        let near = Duration::days(DAYS_APART);
        let from = first.saturating_sub(near).to_string();
        let until = last.saturating_add(near).to_string();
        let orders: Vec<&String> = incoming.iter().flat_map(|entry| &entry.orders).collect();
        let limit = numbers.len() + commands.len() + STATEMENT_INVOICES;
        let mut about = scoped(scope);
        about.insert(
            "$or",
            vec![
                doc! {"invoice.invoice_number":{"$in":numbers}},
                doc! {"invoice.order_number":{"$in":orders}},
                doc! {"payments.entry.payment.command_id":{"$in":commands}},
            ],
        );
        let mut paid = scoped(scope);
        paid.insert(
            "payments",
            doc! {"$elemMatch":{
                "entry.payment.amount.amount":{"$in":amounts},
                "entry.payment.payment_date":{"$gte":from,"$lte":until},
            }},
        );
        let by_id = doc! {"invoice.id":1};
        let mut found = self.saved_invoices(about, by_id.clone(), limit).await?;
        found.extend(self.saved_invoices(paid, by_id, STATEMENT_INVOICES).await?);
        found.extend(
            self.open_invoices(scope, today, false, None, STATEMENT_INVOICES)
                .await?,
        );
        Ok(found)
    }

    /// The sales orders the entries of a bank statement name.
    pub(crate) async fn orders_for_statement(
        &self,
        scope: Scope,
        incoming: &[Incoming],
    ) -> Result<Vec<NamedOrder>, Error> {
        let numbers: BTreeSet<&String> = incoming.iter().flat_map(|entry| &entry.orders).collect();
        if numbers.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = scoped(scope);
        filter.insert(
            "confirmation.order_number",
            doc! {"$in": numbers.into_iter().collect::<Vec<_>>()},
        );
        let saved: Vec<SavedOrder> = self.orders.find(filter).await?.try_collect().await?;
        Ok(saved
            .iter()
            .filter_map(|order| {
                Some(NamedOrder {
                    order_id: order.draft.id,
                    order_number: order.confirmation.as_ref()?.order_number.clone(),
                    customer: order.current().offer().customer().name().to_owned(),
                })
            })
            .collect())
    }

    async fn saved_invoices(
        &self,
        query: Document,
        sort: Document,
        limit: usize,
    ) -> Result<Vec<SavedInvoice>, Error> {
        let mut cursor = self
            .invoices()
            .find(query)
            .sort(sort)
            .limit(i64::try_from(limit).map_err(Error::custom)?)
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            found.push(cursor.deserialize_current()?);
        }
        Ok(found)
    }
}
