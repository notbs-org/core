use super::{
    cash_discount::{CashDiscount, Granted},
    credit::Summary,
    invoice::{Cancellation, Invoice},
    parse_date,
};
use nabs_values::{Currency, Money};
use serde::{Deserialize, Serialize};
use time::Date;
use uuid::Uuid;

const YEARS_BACK: i32 = 5;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordPayment {
    #[serde(with = "uuid::serde::hyphenated")]
    pub command_id: Uuid,
    pub amount: Money,
    pub payment_date: String,
    pub reference: String,
    /// Money that went back to the customer, or was set off elsewhere.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refund: bool,
    /// The person confirmed that what the payment is short of is the discount for paying early.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cash_discount: bool,
    /// They grant it although the payment came late.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late_cash_discount: bool,
    /// The person confirmed that a second, equal payment came in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub second_payment: bool,
}

impl RecordPayment {
    pub fn valid(&self, today: Date) -> bool {
        !self.command_id.is_nil()
            && self.amount.currency() == Currency::EUR
            && self.amount.minor_units() > 0
            // An older date is a year typed wrongly.
            && parse_date(&self.payment_date)
                .is_some_and(|date| date <= today && date.year() >= today.year() - YEARS_BACK)
            && (1..=140).contains(&self.reference.chars().count())
            && self.reference.trim() == self.reference
            && !self.reference.chars().any(char::is_control)
            && !(self.refund && self.cash_discount)
            && (self.cash_discount || !self.late_cash_discount)
    }

    /// Two people booking one bank transfer enter the same amount, date and reference.
    pub fn repeats(&self, recorded: &Self) -> bool {
        !self.second_payment
            && self.amount == recorded.amount
            && self.payment_date == recorded.payment_date
            && self.reference.eq_ignore_ascii_case(&recorded.reference)
            && self.refund == recorded.refund
    }

    /// What came in, in cents; below zero what went back.
    pub fn received(&self) -> i128 {
        let amount = self.amount.minor_units();
        if self.refund { -amount } else { amount }
    }

    /// The balance after a payment, if it covers it.
    pub fn apply(&self, balance: Money) -> Option<Money> {
        let left = balance.minor_units() - self.amount.minor_units();
        if left < 0 || self.amount.currency() != balance.currency() {
            return None;
        }
        Money::from_minor(left, balance.currency()).ok()
    }
}

/// Takes back a payment that was recorded wrongly.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReversePayment {
    pub command_id: Uuid,
    pub reason: String,
}

impl ReversePayment {
    pub fn valid(&self) -> bool {
        !self.command_id.is_nil()
            && (1..=140).contains(&self.reason.chars().count())
            && self.reason.trim() == self.reason
            && !self.reason.chars().any(char::is_control)
    }
}

/// A payment that was taken back; it counts nowhere and stays visible.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Reversed {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub entry: Payment,
    pub reason: String,
    pub reversed_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub reversed_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reversed_by_name: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Payment {
    pub payment: RecordPayment,
    #[serde(with = "uuid::serde::hyphenated")]
    pub recorded_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_by_name: Option<String>,
    pub recorded_at: String,
    pub remaining: Money,
    /// The discount for paying early it was granted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<Granted>,
}

impl Payment {
    /// What the payment takes off the balance, in cents.
    pub fn settles(&self) -> i128 {
        let granted = self.cash_discount.as_ref();
        self.payment.received() + granted.map_or(0, |own| own.amount.minor_units())
    }
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Open,
    PartlyPaid,
    Paid,
    Overdue,
    Cancelled,
}

#[derive(Clone, Serialize)]
pub(crate) struct Item {
    pub invoice_id: Uuid,
    pub invoice_number: String,
    pub order_id: Uuid,
    pub order_number: String,
    pub issued_at: String,
    pub customer: String,
    pub due_date: String,
    pub net: Money,
    pub total: Money,
    pub remaining: Money,
    pub status: Status,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub progress: bool,
    /// It billed everything that was open on the order then.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub final_invoice: bool,
    /// The document that cancelled the invoice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<Cancellation>,
    /// The credit notes over a part of the invoice, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<Summary>,
    /// What they come to, with VAT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credited: Option<Money>,
    /// The discount for paying early that still settles the invoice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<CashDiscount>,
    /// What the customer paid beyond what is left of the invoice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_refund: Option<Money>,
}

impl Invoice {
    pub fn item(&self, remaining: Money, today: Date) -> Item {
        let status = if remaining.minor_units() == 0 {
            Status::Paid
        } else if self.due_date < today.to_string() {
            Status::Overdue
        } else if remaining == self.total {
            Status::Open
        } else {
            Status::PartlyPaid
        };
        Item {
            invoice_id: self.id,
            invoice_number: self.invoice_number.clone(),
            order_id: self.order_id,
            order_number: self.order_number.clone(),
            issued_at: self.issued_at.clone(),
            customer: self.customer.name().to_owned(),
            due_date: self.due_date.clone(),
            net: self.net,
            total: self.total,
            remaining,
            status,
            progress: self.progress.is_some(),
            final_invoice: self.final_invoice && !self.direct,
            cancellation: None,
            credits: Vec::new(),
            credited: None,
            cash_discount: None,
            to_refund: None,
        }
    }
}

#[test]
fn overdue_only_after_due_date_until_settled() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let invoice: Invoice = serde_json::from_value(example["invoice"].clone()).unwrap();
    let mut input: RecordPayment = serde_json::from_value(example["payment"].clone()).unwrap();
    let due = parse_date(&invoice.due_date).unwrap();
    let later = due.next_day().unwrap();
    assert!(input.valid(due));
    let recorded = std::mem::replace(&mut input.payment_date, "1900-01-01".to_owned());
    assert!(!input.valid(due));
    input.payment_date = recorded;
    assert_eq!(invoice.item(invoice.total, due).status, Status::Open);
    let left = input.apply(invoice.total).unwrap();
    let mut second = input.clone();
    second.command_id = Uuid::new_v4();
    assert!(second.repeats(&input));
    second.second_payment = true;
    assert!(!second.repeats(&input));
    assert_eq!(invoice.item(left, due).status, Status::PartlyPaid);
    assert_eq!(invoice.item(left, later).status, Status::Overdue);
    assert!(input.apply(left).is_none());
    input.amount = left;
    let settled = input.apply(left).unwrap();
    assert_eq!(invoice.item(settled, later).status, Status::Paid);
    input.amount = settled;
    assert!(!input.valid(later));
}
