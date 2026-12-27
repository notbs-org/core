//! Which invoice an incoming payment of a bank statement belongs to. Only a proposal: a person
//! confirms every payment.
use super::{
    bank_statement::{Doubt, Incoming},
    parse_date,
    payment::{Item, RecordPayment, Status},
};
use nabs_values::Money;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use time::Date;
use uuid::Uuid;

/// People type a payment in on another day than the bank books it.
pub(crate) const DAYS_APART: i64 = 7;

const LEGAL_FORMS: &[&str] = &[
    "gmbh", "mbh", "ag", "kg", "kgaa", "co", "ohg", "ug", "ek", "ev", "eg", "se", "gbr", "ltd",
    "inc", "llc", "bv", "sarl", "srl", "spa",
];

/// An invoice of the company with the payments recorded on it.
pub(crate) struct Known {
    pub item: Item,
    pub payments: Vec<RecordPayment>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// This entry of the bank is recorded.
    Recorded,
    /// An equal payment is recorded, probably typed in by hand.
    ProbablyRecorded,
    /// The text names one invoice, and at least the amount is open on it.
    Clear,
    /// Like `Clear`, but something speaks against it: the doubt says what.
    Check,
    /// The text names one invoice, but less is open on it.
    Exceeds,
    /// The text names several invoices.
    Several,
    /// The text names no invoice.
    Unnamed,
}

/// A sales order the text of an entry names.
#[derive(Clone, Serialize)]
pub(crate) struct NamedOrder {
    pub order_id: Uuid,
    pub order_number: String,
    pub customer: String,
}

#[derive(Serialize)]
pub(crate) struct Proposal {
    pub invoice: Item,
    /// The text names the order the invoice bills.
    pub order_matches: bool,
    pub amount_matches: bool,
    pub customer_matches: bool,
    /// The amount is exactly what is open less the discount for paying early, and in time.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cash_discount: bool,
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub payment: RecordPayment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payer: Option<String>,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doubt: Option<Doubt>,
    /// The invoices the state is about: where the payment is recorded, else those its text names.
    pub invoices: Vec<Item>,
    /// The sales orders its text names, when it names no invoice.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub orders: Vec<NamedOrder>,
    /// Order numbers its text names that no sales order has.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknown_orders: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Proposal>,
}

/// A recorded payment that is no entry of this statement.
struct ByHand<'a> {
    invoice: &'a Item,
    payment: &'a RecordPayment,
    explains_an_entry: bool,
}

/// Matches the entries in the order of the file with the invoices they name, the payments
/// recorded lately and the invoices with a balance.
pub(crate) fn matched(
    incoming: Vec<Incoming>,
    known: &[Known],
    orders: &[NamedOrder],
    today: Date,
) -> Vec<Entry> {
    let listed: HashSet<Uuid> = incoming.iter().map(|e| e.payment.command_id).collect();
    let mut by_number = HashMap::new();
    let mut recorded_on = HashMap::new();
    let mut by_hand = Vec::new();
    for Known { item, payments } in known {
        if by_number
            .insert(item.invoice_number.as_str(), item)
            .is_some()
        {
            continue;
        }
        for payment in payments {
            if listed.contains(&payment.command_id) {
                recorded_on.insert(payment.command_id, item);
            } else {
                by_hand.push(ByHand {
                    invoice: item,
                    payment,
                    explains_an_entry: false,
                });
            }
        }
    }
    // Another payment of the file already asks for these.
    let named: HashSet<&str> = incoming
        .iter()
        .filter(|entry| !recorded_on.contains_key(&entry.payment.command_id))
        .flat_map(|entry| &entry.numbers)
        .map(String::as_str)
        .collect();
    let open: Vec<&Item> = by_number
        .values()
        .copied()
        .filter(|item| !named.contains(item.invoice_number.as_str()))
        .collect();
    let mut left: HashMap<Uuid, Money> = HashMap::new();
    incoming
        .into_iter()
        .map(|mut entry| {
            let (mut state, invoices) =
                state(&entry, orders, &recorded_on, &by_number, &mut by_hand);
            let doubt = match (state, &invoices[..]) {
                (State::Recorded | State::ProbablyRecorded, _) => None,
                (State::Clear, [item]) => entry
                    .doubt
                    .or_else(|| doubt(&entry, item, &by_number, today))
                    .or_else(|| {
                        let open = left.entry(item.invoice_id).or_insert(item.remaining);
                        let discounted = *open == item.remaining && discounted(&entry, item);
                        match entry.payment.apply(*open) {
                            Some(_) if discounted && !early(&entry, item) => {
                                Some(Doubt::CashDiscountLate)
                            }
                            // The discount settles the rest: an equal entry after it is refused.
                            Some(rest) => {
                                let settled = Money::zero(open.currency()).unwrap_or(rest);
                                *open = if discounted { settled } else { rest };
                                entry.payment.cash_discount = discounted;
                                None
                            }
                            None => Some(Doubt::Together),
                        }
                    }),
                _ if !entry.payment.valid(today) => Some(Doubt::Date),
                _ => entry.doubt,
            };
            if state == State::Clear && doubt.is_some() {
                state = State::Check;
            }
            let unknown_orders = entry
                .orders
                .iter()
                .filter(|number| {
                    state == State::Unnamed && !orders.iter().any(|o| o.order_number == **number)
                })
                .cloned()
                .collect();
            let orders: Vec<NamedOrder> = orders
                .iter()
                .filter(|order| {
                    state == State::Unnamed && entry.orders.contains(&order.order_number)
                })
                .cloned()
                .collect();
            let proposal = (state == State::Unnamed)
                .then(|| proposal(&entry, &orders, &open, &by_hand))
                .flatten();
            Entry {
                payment: entry.payment,
                payer: entry.payer,
                state,
                doubt,
                invoices: invoices.into_iter().cloned().collect(),
                orders,
                unknown_orders,
                proposal,
            }
        })
        .collect()
}

/// What speaks against recording the entry on the one invoice its text names.
fn doubt(
    entry: &Incoming,
    item: &Item,
    by_number: &HashMap<&str, &Item>,
    today: Date,
) -> Option<Doubt> {
    let all_known = entry.readings.iter().any(|numbers| {
        !numbers.is_empty() && numbers.iter().all(|n| by_number.contains_key(n.as_str()))
    });
    if !entry.payment.valid(today) {
        Some(Doubt::Date)
    } else if entry.payer.is_some() && !same_customer(entry, item) && !settles(entry, item) {
        Some(Doubt::Payer)
    } else if !all_known {
        Some(Doubt::Number)
    } else {
        None
    }
}

fn state<'a>(
    entry: &Incoming,
    orders: &[NamedOrder],
    recorded_on: &HashMap<Uuid, &'a Item>,
    by_number: &HashMap<&str, &'a Item>,
    by_hand: &mut [ByHand<'a>],
) -> (State, Vec<&'a Item>) {
    let payment = &entry.payment;
    if let Some(item) = recorded_on.get(&payment.command_id) {
        return (State::Recorded, vec![item]);
    }
    let named: Vec<&Item> = entry
        .numbers
        .iter()
        .filter_map(|number| by_number.get(number.as_str()).copied())
        .collect();
    // A payment typed in for another order is not this one, whoever paid it.
    let billed: Vec<Uuid> = orders
        .iter()
        .filter(|order| named.is_empty() && entry.orders.contains(&order.order_number))
        .map(|order| order.order_id)
        .collect();
    let same = by_hand.iter_mut().find(|typed| {
        !typed.explains_an_entry
            && (billed.is_empty() || billed.contains(&typed.invoice.order_id))
            && alike(payment, typed.payment)
            && if named.is_empty() {
                typed
                    .payment
                    .reference
                    .eq_ignore_ascii_case(&payment.reference)
                    || same_customer(entry, typed.invoice)
            } else {
                named
                    .iter()
                    .any(|item| item.invoice_id == typed.invoice.invoice_id)
            }
    });
    if let Some(typed) = same {
        typed.explains_an_entry = true;
        return (State::ProbablyRecorded, vec![typed.invoice]);
    }
    let state = match named[..] {
        [] => State::Unnamed,
        [item] if covers(item, payment) => State::Clear,
        [_] => State::Exceeds,
        _ => State::Several,
    };
    (state, named)
}

/// The one invoice that fits best; none when several fit equally well. An entry that names an
/// order belongs to that order, never to somebody else's invoice over the same amount.
fn proposal(
    entry: &Incoming,
    orders: &[NamedOrder],
    open: &[&Item],
    by_hand: &[ByHand<'_>],
) -> Option<Proposal> {
    let order_matches = !orders.is_empty();
    let mut fitting: Vec<_> = open
        .iter()
        .filter(|item| !order_matches || orders.iter().any(|order| order.order_id == item.order_id))
        .filter(|item| covers(item, &entry.payment))
        // An equal payment typed in on this invoice may be this very one.
        .filter(|item| {
            !by_hand.iter().any(|typed| {
                typed.invoice.invoice_id == item.invoice_id && alike(&entry.payment, typed.payment)
            })
        })
        .map(|item| (settles(entry, item), same_customer(entry, item), item))
        .filter(|(amount, customer, _)| *amount || *customer || order_matches)
        .collect();
    fitting.sort_by_key(|(amount, customer, _)| std::cmp::Reverse((*amount, *customer)));
    let (amount_matches, customer_matches, item) = *fitting.first()?;
    if fitting
        .get(1)
        .is_some_and(|next| (next.0, next.1) == (amount_matches, customer_matches))
    {
        return None;
    }
    Some(Proposal {
        invoice: (**item).clone(),
        order_matches,
        amount_matches,
        customer_matches,
        cash_discount: discounted(entry, item) && early(entry, item),
    })
}

/// The amount is exactly what is open, or that less the discount for paying early.
fn settles(entry: &Incoming, item: &Item) -> bool {
    entry.payment.amount == item.remaining || discounted(entry, item)
}

/// Exactly what is open less the discount for paying early.
fn discounted(entry: &Incoming, item: &Item) -> bool {
    item.cash_discount.as_ref().is_some_and(|own| {
        entry.payment.amount.minor_units() + own.amount.minor_units()
            == item.remaining.minor_units()
    })
}

fn early(entry: &Incoming, item: &Item) -> bool {
    let discount = item.cash_discount.as_ref();
    discount.is_some_and(|own| own.in_time(&entry.payment.payment_date))
}

fn covers(item: &Item, payment: &RecordPayment) -> bool {
    item.status != Status::Cancelled && payment.apply(item.remaining).is_some()
}

/// The same amount within a few days.
fn alike(entry: &RecordPayment, typed: &RecordPayment) -> bool {
    entry.amount == typed.amount
        && parse_date(&entry.payment_date)
            .zip(parse_date(&typed.payment_date))
            .is_some_and(|(booked, typed)| (typed - booked).whole_days().abs() <= DAYS_APART)
}

/// Every word of one name is in the other: banks write `MUELLER ANNA` for `Anna Müller`.
fn same_customer(entry: &Incoming, item: &Item) -> bool {
    let payer = words(entry.payer.as_deref().unwrap_or_default());
    let customer = words(&item.customer);
    !payer.is_empty()
        && !customer.is_empty()
        && (payer.is_subset(&customer) || customer.is_subset(&payer))
}

fn words(name: &str) -> HashSet<String> {
    name.to_lowercase()
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('ß', "ss")
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().count() > 1 && !LEGAL_FORMS.contains(word))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> Date {
        parse_date("2027-01-31").unwrap()
    }

    fn eur(amount: &str) -> Money {
        Money::parse(amount, "EUR").unwrap()
    }

    fn payment(id: u128, amount: &str, date: &str) -> RecordPayment {
        RecordPayment {
            command_id: Uuid::from_u128(id),
            amount: eur(amount),
            payment_date: date.to_owned(),
            reference: "Synthetic".to_owned(),
            refund: false,
            cash_discount: false,
            late_cash_discount: false,
            second_payment: false,
        }
    }

    fn paid_in(id: u128, amount: &str, payer: &str, numbers: &[u32]) -> Incoming {
        Incoming {
            payment: payment(id, amount, "2027-01-11"),
            payer: Some(payer.to_owned()),
            numbers: numbers.iter().map(|n| format!("INV-{n:08}")).collect(),
            readings: [(); 2].map(|()| numbers.iter().map(|n| format!("INV-{n:08}")).collect()),
            orders: std::collections::BTreeSet::new(),
            doubt: None,
        }
    }

    fn invoice(number: u32, customer: &str, remaining: &str, payments: &[RecordPayment]) -> Known {
        Known {
            item: Item {
                invoice_id: Uuid::from_u128(number.into()),
                invoice_number: format!("INV-{number:08}"),
                order_id: Uuid::nil(),
                order_number: String::new(),
                issued_at: String::new(),
                customer: customer.to_owned(),
                due_date: String::new(),
                net: eur("500.00"),
                total: eur("500.00"),
                remaining: eur(remaining),
                status: Status::Open,
                progress: false,
                final_invoice: false,
                cancellation: None,
                credits: Vec::new(),
                credited: None,
                cash_discount: None,
                to_refund: None,
            },
            payments: payments.to_vec(),
        }
    }

    #[test]
    fn an_entry_that_names_an_order_belongs_to_that_order() {
        let order = NamedOrder {
            order_id: Uuid::from_u128(21),
            order_number: "SO-00000021".into(),
            customer: "Mill".into(),
        };
        let named = order.order_number.clone();
        let entries = || {
            let mut entry = paid_in(1, "100.00", "MILL", &[]);
            entry.orders.insert(named.clone());
            vec![entry]
        };
        // Somebody else owes the same amount: a prepayment is not theirs.
        let others = invoice(1, "Baker", "100.00", &[]);
        let known = [others];
        let found = matched(entries(), &known, std::slice::from_ref(&order), today());
        assert!(found[0].proposal.is_none());
        assert_eq!(found[0].orders[0].customer, "Mill");
        assert!(found[0].unknown_orders.is_empty());
        let unknown = matched(entries(), &known, &[], today());
        assert_eq!(unknown[0].unknown_orders, ["SO-00000021"]);
        let mut own = invoice(2, "Mill", "300.00", &[]);
        own.item.order_id = order.order_id;
        // The same customer paid the same amount for another order.
        let typed = RecordPayment {
            command_id: Uuid::from_u128(77),
            ..entries().remove(0).payment
        };
        let paid = invoice(3, "Mill", "0.00", &[typed]);
        let [others] = known;
        let found = matched(entries(), &[others, own, paid], &[order], today());
        assert_eq!(found[0].state, State::Unnamed);
        let proposal = found[0].proposal.as_ref().unwrap();
        assert_eq!(proposal.invoice.invoice_number, "INV-00000002");
        assert!(proposal.order_matches && !proposal.amount_matches);
    }

    fn states(incoming: Vec<Incoming>, known: &[Known]) -> Vec<(State, Vec<String>)> {
        matched(incoming, known, &[], today())
            .into_iter()
            .map(|entry| {
                let numbers = entry.invoices.into_iter().map(|item| item.invoice_number);
                (entry.state, numbers.collect())
            })
            .collect()
    }

    #[test]
    fn exactly_the_amount_less_the_cash_discount_is_clear_while_it_is_in_time() {
        let mut known = invoice(1, "Mill", "500.00", &[]);
        known.item.cash_discount = serde_json::from_value(serde_json::json!({
            "percent": "2", "days": 14, "until": "2027-01-11",
            "amount": {"amount": "10.00", "currency": "EUR"},
        }))
        .unwrap();
        let known = [known];
        let read = |amount: &str, date: &str, numbers: &[u32]| {
            let mut entry = paid_in(12, amount, "MILL", numbers);
            entry.payment.payment_date = date.to_owned();
            matched(vec![entry], &known, &[], today()).remove(0)
        };
        let early = read("490.00", "2027-01-11", &[1]);
        assert!(early.state == State::Clear && early.payment.cash_discount);
        let late = read("490.00", "2027-01-12", &[1]);
        assert_eq!(
            (late.state, late.doubt),
            (State::Check, Some(Doubt::CashDiscountLate))
        );
        assert!(!late.payment.cash_discount);
        let part = read("489.99", "2027-01-11", &[1]);
        assert!(part.state == State::Clear && !part.payment.cash_discount);
        let guessed = read("490.00", "2027-01-11", &[]).proposal.unwrap();
        assert!(guessed.amount_matches && guessed.cash_discount);
        // It settles the invoice, so a second one is too much.
        let twice = ["2027-01-10", "2027-01-11"].map(|date| {
            let mut entry = paid_in(date.len() as u128, "490.00", "MILL", &[1]);
            entry.payment.payment_date = date.to_owned();
            entry
        });
        let twice = matched(twice.into(), &known, &[], today());
        assert_eq!(twice[1].doubt, Some(Doubt::Together));
    }

    #[test]
    fn says_what_the_text_of_each_payment_names() {
        let mut cancelled = invoice(4, "D", "0.00", &[]);
        cancelled.item.status = Status::Cancelled;
        let known = [
            invoice(1, "A", "200.00", &[payment(11, "300.00", "2027-01-11")]),
            invoice(2, "B", "500.00", &[]),
            invoice(3, "C", "0.00", &[]),
            cancelled,
        ];
        let one = |n: u32| vec![format!("INV-{n:08}")];
        assert_eq!(
            states(
                vec![
                    paid_in(11, "300.00", "A", &[1]),
                    paid_in(12, "200.00", "A", &[1]),
                    paid_in(13, "500.01", "B", &[2, 99]),
                    paid_in(14, "20.00", "B", &[2, 3]),
                    paid_in(15, "20.00", "C", &[3]),
                    paid_in(16, "20.00", "D", &[4]),
                    paid_in(17, "20.00", "E", &[99]),
                ],
                &known,
            ),
            [
                (State::Recorded, one(1)),
                (State::Clear, one(1)),
                (State::Exceeds, one(2)),
                (State::Several, [one(2), one(3)].concat()),
                (State::Exceeds, one(3)),
                (State::Exceeds, one(4)),
                (State::Unnamed, vec![]),
            ]
        );
    }

    #[test]
    fn what_speaks_against_the_named_invoice_is_checked() {
        let known = [
            invoice(1, "Quirquarn GmbH", "500.00", &[]),
            invoice(2, "Pelmenta GmbH", "80.00", &[]),
        ];
        let of = |entry: Incoming| {
            let entry = matched(vec![entry], &known, &[], today()).remove(0);
            (entry.state, entry.doubt)
        };
        let clear = (State::Clear, None);
        assert_eq!(of(paid_in(1, "80.00", "QUIRQUARN", &[1])), clear);
        // Somebody else pays exactly what is open.
        assert_eq!(of(paid_in(1, "500.00", "Pelmenta", &[1])), clear);
        let doubted = |doubt| (State::Check, Some(doubt));
        assert_eq!(
            of(paid_in(1, "80.00", "Pelmenta", &[1])),
            doubted(Doubt::Payer)
        );
        assert_eq!(
            of(paid_in(1, "80.00", "Quirquarn", &[1, 99])),
            doubted(Doubt::Number)
        );
        // A number broken into two lines is read right one way.
        let mut broken = paid_in(1, "80.00", "Quirquarn", &[0, 1]);
        broken.readings[1] = ["INV-00000001".to_owned()].into();
        assert_eq!(of(broken), clear);
        let mut later = paid_in(1, "80.00", "Quirquarn", &[1]);
        later.payment.payment_date = "2030-01-01".to_owned();
        assert_eq!(of(later), doubted(Doubt::Date));
        let mut twice = paid_in(1, "80.00", "Quirquarn", &[1]);
        twice.doubt = Some(Doubt::Repeated);
        assert_eq!(of(twice), doubted(Doubt::Repeated));
        // Each fits alone, not both.
        let both = [1, 2].map(|id| paid_in(id, "300.00", "Quirquarn", &[1]));
        let doubts: Vec<_> = matched(both.into(), &known, &[], today())
            .into_iter()
            .map(|entry| entry.doubt)
            .collect();
        assert_eq!(doubts, [None, Some(Doubt::Together)]);
        let mut unnamed = paid_in(1, "500.00", "Quirquarn", &[]);
        unnamed.payment.payment_date = "2027-02-01".to_owned();
        assert_eq!(of(unnamed), (State::Unnamed, Some(Doubt::Date)));
    }

    #[test]
    fn a_payment_typed_in_by_hand_is_probably_the_one_of_the_bank() {
        let typed = |date: &str| [payment(900, "50.00", date)];
        let entry = |id, payer: &str, numbers: &[u32]| paid_in(id, "50.00", payer, numbers);
        let of = |incoming, known: &[Known]| -> Vec<State> {
            states(incoming, known).into_iter().map(|e| e.0).collect()
        };
        // Typed in some days later, on the invoice the text names. It explains one entry only.
        let known = [invoice(1, "A & Co", "50.00", &typed("2027-01-15"))];
        assert_eq!(
            of(vec![entry(1, "X", &[1]), entry(2, "X", &[1])], &known),
            [State::ProbablyRecorded, State::Clear]
        );
        // An instalment of the month before is another payment.
        let earlier = [invoice(1, "Anna Beispiel", "50.00", &typed("2026-12-11"))];
        assert_eq!(of(vec![entry(1, "X", &[1])], &earlier), [State::Clear]);
        // Without a number, the customer tells.
        let paid = [invoice(1, "Anna Beispiel", "0.00", &typed("2027-01-11"))];
        assert_eq!(
            of(vec![entry(1, "BEISPIEL ANNA", &[])], &paid),
            [State::ProbablyRecorded]
        );
        // Of somebody else with another text it stays open, but is no proposal either.
        let mut other = paid_in(1, "50.00", "Somebody", &[]);
        other.payment.reference = "Other".to_owned();
        let [entry] = &matched(vec![other], &known, &[], today())[..] else {
            panic!("one entry");
        };
        assert_eq!(entry.state, State::Unnamed);
        assert!(entry.proposal.is_none());
    }

    #[test]
    fn proposes_only_the_one_invoice_that_fits_best() {
        let proposed = |incoming: Incoming, known: &[Known]| {
            matched(vec![incoming], known, &[], today())
                .remove(0)
                .proposal
                .map(|p| {
                    (
                        p.invoice.invoice_number,
                        p.amount_matches,
                        p.customer_matches,
                    )
                })
        };
        let known = [
            invoice(1, "Müller Maschinenbau GmbH", "119.00", &[]),
            invoice(2, "Example Trading GmbH", "119.00", &[]),
            invoice(3, "Example Trading GmbH", "80.00", &[]),
            invoice(4, "Beispiel AG", "70.00", &[]),
        ];
        let entry = |amount: &str, payer: &str| paid_in(1, amount, payer, &[]);
        let number = |n: u32| format!("INV-{n:08}");
        assert_eq!(
            proposed(entry("119.00", "MUELLER MASCHINENBAU GMBH"), &known),
            Some((number(1), true, true))
        );
        assert_eq!(
            proposed(entry("80.00", "Somebody"), &known),
            Some((number(3), true, false))
        );
        assert_eq!(
            proposed(entry("20.00", "Beispiel AG"), &known),
            Some((number(4), false, true))
        );
        // Two fit equally well, or less is open than was paid.
        assert_eq!(proposed(entry("119.00", "Somebody"), &known), None);
        assert_eq!(
            proposed(entry("20.00", "Example Trading GmbH"), &known),
            None
        );
        assert_eq!(proposed(entry("71.00", "Beispiel AG"), &known), None);
        assert_eq!(proposed(entry("20.00", "GmbH & Co. KG"), &known), None);
        // Another payment of the file names the invoice.
        let both = vec![
            entry("70.00", "Somebody"),
            paid_in(2, "70.00", "Beispiel AG", &[4]),
        ];
        assert!(matched(both, &known, &[], today())[0].proposal.is_none());
    }
}
