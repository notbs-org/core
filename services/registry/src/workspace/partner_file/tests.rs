use super::*;
use serde_json::json;

const A: &str = "00000000-0000-4000-8000-00000000000a";
const B: &str = "00000000-0000-4000-8000-00000000000b";
const C: &str = "00000000-0000-4000-8000-00000000000c";
const D: &str = "00000000-0000-4000-8000-00000000000d";

fn eur(amount: &str) -> Value {
    json!({"amount": amount, "currency": "EUR"})
}

fn today() -> Date {
    Date::from_calendar_date(2026, time::Month::December, 20).unwrap()
}

fn figure<'a>(parts: &'a Parts, key: &str) -> &'a Figure {
    parts
        .figures
        .iter()
        .find(|figure| figure.key == key)
        .unwrap()
}

fn amounts(figure: &Figure) -> Vec<String> {
    figure.amounts.iter().map(ToString::to_string).collect()
}

#[test]
fn revenue_counts_net_by_year_and_open_items_by_balance() {
    let invoice = |id, issued: &str, net, total, remaining, status| {
        json!({"invoice_id": id, "invoice_number": format!("RE-{issued}"), "issued_at": issued,
               "due_date": "2026-12-01", "net": eur(net), "total": eur(total),
               "remaining": eur(remaining), "status": status})
    };
    let mut parts = Parts::default();
    invoices(
        &[
            invoice(
                A,
                "2026-03-01T10:00:00Z",
                "100.00",
                "119.00",
                "0.00",
                "paid",
            ),
            invoice(
                B,
                "2026-11-01T10:00:00Z",
                "200.00",
                "238.00",
                "38.00",
                "overdue",
            ),
            invoice(C, "2025-06-01T10:00:00Z", "50.00", "59.50", "0.00", "paid"),
            // Cancelled: listed, but neither revenue nor open.
            invoice(
                D,
                "2026-11-02T10:00:00Z",
                "70.00",
                "83.30",
                "0.00",
                "cancelled",
            ),
        ],
        today(),
        &mut parts,
    );
    let revenue: Vec<_> = parts
        .figures
        .iter()
        .filter(|figure| figure.key == "revenue")
        .map(|figure| (figure.year, amounts(figure)))
        .collect();
    assert_eq!(
        revenue,
        vec![
            (Some(2026), vec!["300.00 EUR".to_owned()]),
            (Some(2025), vec!["50.00 EUR".to_owned()])
        ]
    );
    let open = figure(&parts, "open_items");
    assert_eq!((open.count, open.overdue), (Some(1), Some(1)));
    assert_eq!(amounts(open), vec!["38.00 EUR"]);
    assert_eq!(parts.exceptions.len(), 1);
    assert_eq!(
        parts.exceptions[0].title.key,
        "partner-file.invoice-overdue"
    );
    assert_eq!(
        parts.exceptions[0].next.as_ref().unwrap().key,
        "partner-file.next.remind-invoice"
    );
    assert_eq!(parts.entries.len(), 4);
    assert_eq!(parts.entries[1].title.params["state"], "overdue");
}

#[test]
fn an_open_service_case_says_who_looks_after_it() {
    let case = |id, number: &str, more: Value| {
        let mut case = json!({"id": id, "number": number, "serial_number": "PS-2026-0002",
            "problem": "Belt stops", "state": "open"});
        case.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        case
    };
    let mut parts = Parts::default();
    service_cases(
        &[
            case(
                A,
                "SF-00000003",
                json!({"assignee": "Lars Lager", "due_on": "2020-01-02"}),
            ),
            case(B, "SF-00000004", json!({})),
        ],
        today(),
        &mut parts,
    );
    let [late, free] = &parts.exceptions[..] else {
        panic!("two open cases");
    };
    assert_eq!(late.severity, Severity::Problem);
    assert_eq!(late.next.as_ref().unwrap().params["assignee"], "Lars Lager");
    assert_eq!(free.severity, Severity::Warning);
    assert_eq!(
        free.next.as_ref().unwrap().key,
        "partner-file.next.assign-service-case"
    );
}

#[test]
fn open_orders_are_confirmed_and_not_fully_shipped_and_deliveries_are_entries() {
    let order = |id, status, shipped, shipments: Value| {
        json!({"kind": "legacy", "order_number": "SO-00000001", "late": false, "order": {
            "id": id, "status": status, "created_at": "2026-12-01T08:00:00Z",
            "confirmed_at": "2026-12-01T09:00:00Z", "total": eur("80.00"),
            "fulfillment": {"status": shipped, "lines": [], "shipments": shipments}}})
    };
    let mut parts = Parts::default();
    orders(
        &[
            order(A, "confirmed", "not_shipped", json!([])),
            order(
                B,
                "confirmed",
                "shipped",
                json!([{"shipment_id": C, "delivery_note_number": "DN-00000003",
                        "shipped_at": "2026-12-05T10:00:00Z", "lines": []}]),
            ),
            order(C, "draft", "not_shipped", json!([])),
        ],
        &mut parts,
    );
    let open = figure(&parts, "open_orders");
    assert_eq!(open.count, Some(1));
    assert_eq!(amounts(open), vec!["80.00 EUR"]);
    let delivery = parts
        .entries
        .iter()
        .find(|entry| entry.title.key == "partner-file.delivery")
        .unwrap();
    assert_eq!(delivery.title.params["delivery_note"], "DN-00000003");
    assert_eq!(parts.entries[1].title.params["state"], "shipped");
}

#[test]
fn the_board_gives_late_orders_with_sales_reason_and_next_step() {
    let board = json!({"items": [
        {"record": {"kind": "sales-order", "id": A, "number": "SO-00000001"}, "stage": "procurement",
         "severity": "at_risk", "due": "2026-12-10",
         "reasons": [{"severity": "at_risk", "key": "sales-order.reason.late", "params": {"due_date": "2026-12-10"},
                      "text": "Delivery date 2026-12-10 has passed"}],
         "next_step": {"key": "sales-order.next.agree-date", "params": {}, "text": "Agree a new date"}},
        {"record": {"kind": "sales-order", "id": B}, "stage": "payment", "severity": "at_risk", "reasons": []},
        {"record": {"kind": "sales-order", "id": C}, "stage": "shipment", "severity": "ok", "reasons": []}
    ]});
    let mut parts = Parts::default();
    order_exceptions(&board, &mut parts);
    assert_eq!(parts.exceptions.len(), 1);
    let exception = &parts.exceptions[0];
    assert_eq!(exception.title.key, "sales-order.reason.late");
    assert_eq!(
        exception.next.as_ref().unwrap().key,
        "sales-order.next.agree-date"
    );
    assert_eq!(exception.due.as_deref(), Some("2026-12-10"));
}

#[test]
fn delivery_reliability_compares_the_last_receipt_with_the_due_date() {
    let po = |id, issued: &str, due: &str| {
        json!({"purchase_order_id": id, "purchase_order_number": "PO-1", "state": "received",
               "issued_at": issued, "expected_date": due, "due_date": due, "due_date_source": "expected", "overdue": false, "total": eur("10.00"),
               "confirmation": null})
    };
    let items = [
        po(A, "2026-11-01T00:00:00Z", "2026-11-10"),
        po(B, "2026-11-02T00:00:00Z", "2026-11-10"),
    ];
    let wanted = received(&items);
    assert_eq!(wanted.len(), 2);
    assert_eq!(wanted[0].0.to_string(), B, "newest first");
    let receipt = |id, at: &str, complete: &str| {
        json!({"id": format!("goods-receipt:{id}:received"), "at": at,
               "record": {"kind": "goods-receipt", "id": id}, "source": "user",
               "title": {"key": "goods-receipt.received", "params": {"complete": complete}, "text": "Goods received"}})
    };
    let on_time = json!({"entries": [receipt(A, "2026-11-09T10:00:00Z", "true")]});
    let late = json!({"entries": [receipt(B, "2026-11-05T10:00:00Z", "false"),
                                  receipt(C, "2026-11-12T10:00:00Z", "true")]});
    let mut parts = Parts::default();
    reliability(
        &[
            ("2026-11-10".to_owned(), on_time),
            ("2026-11-10".to_owned(), late),
        ],
        today(),
        &mut parts,
    );
    let reliable = figure(&parts, "delivery_reliability");
    assert_eq!(
        (reliable.count, reliable.of, reliable.percent),
        (Some(1), Some(2), Some(50))
    );
    assert_eq!(reliable.history.len(), 12);
    assert_eq!(
        (
            &*reliable.history[10].month,
            reliable.history[10].count,
            reliable.history[10].of
        ),
        ("2026-11", 1, Some(2))
    );
    assert_eq!(parts.entries.len(), 3);
    assert_eq!(parts.entries[1].title.params["state"], "partly_received");
}

#[test]
fn overdue_purchase_orders_and_supplier_invoices_are_exceptions() {
    let mut parts = Parts::default();
    purchase_orders(
        &[
            json!({"purchase_order_id": A, "purchase_order_number": "PO-00000007", "state": "issued",
                 "issued_at": "2026-11-01T00:00:00Z", "expected_date": "2026-11-20",
                 "due_date": "2026-11-25", "due_date_source": "confirmed",
                 "confirmation": {"delivery_date": "2026-11-25"}, "overdue": true,
                 "total": eur("100.00")}),
        ],
        &mut parts,
    );
    supplier_invoices(
        &[
            json!({"id": B, "status": "approved", "overdue": true, "invoice": {"number": "L-1",
                   "issue_date": "2026-11-01", "due_date": "2026-11-15", "currency": "EUR",
                   "totals": {"due": "119.5"}}}),
            json!({"id": C, "status": "paid", "overdue": false, "invoice": {"number": "L-2",
                   "issue_date": "2026-10-01", "currency": "EUR", "totals": {"due": "10.00"}}}),
            // A credit note lowers what is open.
            json!({"id": A, "status": "approved", "overdue": false, "invoice": {"number": "L-3",
                   "kind": "credit_note", "issue_date": "2026-11-02", "due_date": "2026-11-15",
                   "currency": "EUR", "totals": {"due": "19.50"}}}),
        ],
        &mut parts,
    );
    sort_exceptions(&mut parts.exceptions);
    let keys: Vec<_> = parts
        .exceptions
        .iter()
        .map(|exception| exception.title.key.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            "partner-file.supplier-invoice-overdue",
            "partner-file.purchase-overdue"
        ]
    );
    assert_eq!(parts.exceptions[1].due.as_deref(), Some("2026-11-25"));
    let open = figure(&parts, "open_purchase_orders");
    assert_eq!((open.count, open.overdue), (Some(1), Some(1)));
    let invoices = figure(&parts, "open_supplier_invoices");
    assert_eq!(amounts(invoices), vec!["100.00 EUR"]);
    assert_eq!((invoices.count, invoices.overdue), (Some(2), Some(1)));
}

#[test]
fn received_mail_after_the_last_sent_mail_is_unanswered() {
    let mail = |id, key: &str, at: &str| {
        json!({"id": format!("mail:{id}:{key}"), "at": at, "record": {"kind": "mail", "id": id},
               "source": "mail", "title": {"key": key, "params": {"subject": "Termin?"}, "text": "Mail"}})
    };
    let timeline = json!({"entries": [
        mail(A, "mail.received", "2026-12-03T10:00:00Z"),
        mail(B, "mail.sent", "2026-12-02T10:00:00Z"),
        mail(C, "mail.received", "2026-12-01T10:00:00Z"),
    ]});
    let mut parts = Parts::default();
    super::mail(&timeline, &mut parts);
    assert_eq!(parts.exceptions.len(), 1);
    assert_eq!(parts.exceptions[0].record.id.to_string(), A);
    assert_eq!(parts.entries.len(), 3);
}

#[test]
fn pages_are_newest_first_and_continue_after_the_cursor() {
    let record = RecordRef::new("sales-order", Uuid::from_u128(1), None);
    let entries: Vec<Entry> = (1..=5)
        .map(|day| {
            entry(
                &record,
                &day.to_string(),
                &format!("2026-12-0{day}T10:00:00Z"),
                "k",
                String::new(),
            )
        })
        .collect();
    let (first, next) = page(entries.clone(), 2, None).unwrap();
    assert_eq!(first[0].at, "2026-12-05T10:00:00Z");
    let (second, next) = page(entries.clone(), 2, next.as_deref()).unwrap();
    assert_eq!(second[0].at, "2026-12-03T10:00:00Z");
    let (last, next) = page(entries.clone(), 2, next.as_deref()).unwrap();
    assert_eq!((last.len(), next), (1, None));
    assert_eq!(
        page(entries, 2, Some("nonsense")).unwrap_err(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn a_part_that_cannot_be_read_is_named_in_plain_words() {
    let mut parts = Parts::default();
    parts.omit("invoices", Reason::Denied);
    parts.omit("invoices", Reason::Unavailable);
    parts.omit("goods_receipts", Reason::Unavailable);
    assert_eq!(
        parts.omitted,
        vec![
            Omitted {
                section: "invoices",
                reason: Reason::Denied,
                text: "You may not read invoices, so they are left out.".to_owned()
            },
            Omitted {
                section: "goods_receipts",
                reason: Reason::Unavailable,
                text: "The goods receipts could not be read right now, so they are left out."
                    .to_owned()
            }
        ]
    );
}

#[test]
fn every_reason_of_a_blocked_order_shows_with_the_date_risk() {
    let board = json!({"items": [
        {"record": {"kind": "sales-order", "id": A, "number": "SO-00000015"}, "stage": "procurement",
         "severity": "blocked", "due": "2027-02-15",
         "reasons": [
            {"severity": "blocked", "key": "sales-order.reason.missing-parts", "params": {"parts": "4"},
             "text": "4 articles are neither in stock nor ordered"},
            {"severity": "at_risk", "key": "sales-order.reason.supply-after-due",
             "params": {"purchase_order": "PO-00000030", "supply_date": "2027-02-18", "due_date": "2027-02-15"},
             "text": "Purchase order PO-00000030 arrives 2027-02-18 after the delivery date 2027-02-15"}],
         "next_step": {"key": "sales-order.next.set-supplier", "params": {"sku": "BG-4001"}, "text": "Set the supplier"}}
    ]});
    let mut parts = Parts::default();
    order_exceptions(&board, &mut parts);
    let shown: Vec<_> = parts
        .exceptions
        .iter()
        .map(|e| (e.severity, e.title.key.as_str(), e.next.is_some()))
        .collect();
    assert_eq!(
        shown,
        [
            (Severity::Problem, "sales-order.reason.missing-parts", true),
            (
                Severity::Warning,
                "sales-order.reason.supply-after-due",
                false
            )
        ]
    );
    assert_eq!(
        parts.exceptions[1].title.params["purchase_order"],
        "PO-00000030"
    );
    assert_eq!(
        parts.exceptions[1].record.number.as_deref(),
        Some("SO-00000015")
    );
}

#[test]
fn a_decided_quotation_shows_its_number_and_state() {
    let mut parts = Parts::default();
    quotations(
        &[
            json!({"id": A, "status": "accepted", "quotation_number": "SQ-00000023",
                   "issued_at": "2026-12-20T09:00:00Z", "valid_through": "2027-01-19", "valid_until": "2027-01-19T23:00:00Z",
                   "created_at": "2026-12-20T08:00:00Z", "offer": {"total": eur("72179.10")}}),
            json!({"id": B, "status": "draft", "created_at": "2026-12-20T08:00:00Z",
                   "offer": {"total": eur("10.00")}}),
        ],
        &mut parts,
    );
    let accepted = &parts.entries[0].title;
    assert_eq!(
        (
            accepted.params["number"].as_str(),
            accepted.params["state"].as_str()
        ),
        ("SQ-00000023", "accepted")
    );
    assert_eq!(parts.entries[0].at, "2026-12-20T09:00:00Z");
    assert!(!parts.entries[1].title.params.contains_key("number"));
    assert_eq!(figure(&parts, "open_quotations").count, Some(0));
}

#[test]
fn open_purchase_orders_tell_ordered_from_outstanding_and_name_announced_delays() {
    let line = |sku: Option<&str>, quantity: &str, received: &str, net: &str| {
        let mut line = json!({"quantity": {"value": quantity, "unit": "EA"},
                              "received": {"value": received, "unit": "EA"}, "net": eur(net)});
        if let Some(sku) = sku {
            line["sku"] = json!(sku);
        }
        line
    };
    let items = [
        json!({"purchase_order_id": A, "purchase_order_number": "PO-00000005", "state": "partly_received",
               "sales_order_id": null, "expected_date": "2026-12-28", "confirmation": null,
               "due_date": "2026-12-28", "due_date_source": "expected",
               "overdue": false, "total": eur("65.00"),
               "lines": [line(Some("BUCH-1007"), "4", "2", "60.00"), line(None, "1", "0", "5.00")]}),
        json!({"purchase_order_id": B, "purchase_order_number": "PO-00000030", "state": "issued",
               "sales_order_id": C, "expected_date": "2026-12-30",
               "due_date": "2027-02-18", "due_date_source": "confirmed",
               "confirmation": {"delivery_date": "2027-02-18"}, "overdue": false,
               "total": eur("737.96"), "lines": [line(Some("PRT-3170"), "4", "0", "737.96")]}),
    ];
    let mut parts = Parts::default();
    purchase_orders(&items, &mut parts);
    let open = figure(&parts, "open_purchase_orders");
    assert_eq!(amounts(open), vec!["802.96 EUR"]);
    let outstanding: Vec<String> = open.outstanding.iter().map(ToString::to_string).collect();
    assert_eq!(outstanding, vec!["767.96 EUR"]);
    assert_eq!(delayed_orders(&items), vec![Uuid::parse_str(C).unwrap()]);

    let order = json!({"order_number": "SO-00000015", "delivery_date": "2027-02-15"});
    let orders = BTreeMap::from([(Uuid::parse_str(C).unwrap(), order)]);
    delays(&items, &orders, &mut parts);
    let delay = parts.exceptions.last().unwrap();
    assert_eq!(delay.title.key, "partner-file.purchase-delays-order");
    assert_eq!(
        (
            delay.title.params["order"].as_str(),
            delay.title.params["expected_date"].as_str()
        ),
        ("SO-00000015", "2026-12-30")
    );
    // A delay that still meets the customer's date is no exception; one whose order cannot be
    // read is named without it.
    let mut parts = Parts::default();
    let early = json!({"order_number": "SO-00000015", "delivery_date": "2027-03-01"});
    delays(
        &items,
        &BTreeMap::from([(Uuid::parse_str(C).unwrap(), early)]),
        &mut parts,
    );
    assert!(parts.exceptions.is_empty());
    delays(&items, &BTreeMap::new(), &mut parts);
    assert_eq!(
        parts.exceptions[0].title.key,
        "partner-file.purchase-delayed"
    );
}

#[test]
fn a_figure_tells_how_it_developed_month_by_month() {
    let invoice = |issued: &str, net| json!({"invoice_id": A, "issued_at": issued, "net": eur(net), "status": "paid"});
    let mut items = vec![
        invoice("2026-12-02T10:00:00Z", "10.00"),
        invoice("2026-10-02T10:00:00Z", "20.00"),
        invoice("2026-10-01T10:00:00Z", "5.00"),
        invoice("2025-12-31T10:00:00Z", "7.00"),
    ];
    let mut parts = Parts::default();
    invoices(&items, today(), &mut parts);
    history("revenue", &items, today(), invoiced, &mut parts);
    let months = |figure: &Figure| -> Vec<(String, u64, String)> {
        figure
            .history
            .iter()
            .map(|month| {
                let sum = month.amounts.first().map(ToString::to_string);
                (month.month.clone(), month.count, sum.unwrap_or_default())
            })
            .collect()
    };
    let this_year = months(&parts.figures[0]);
    assert_eq!(this_year.len(), 12);
    assert_eq!(
        this_year[9],
        ("2026-10".to_owned(), 2, "25.00 EUR".to_owned())
    );
    assert_eq!(this_year[10], ("2026-11".to_owned(), 0, String::new()));
    assert_eq!(months(&parts.figures[1])[11].2, "7.00 EUR");
    // Past open items cannot be told from the invoices.
    assert!(figure(&parts, "open_items").history.is_empty());

    // A list that was not read to its end says nothing about its oldest month and before.
    items.resize(300, invoice("2026-10-02T10:00:00Z", "1.00"));
    items.remove(3);
    items.push(invoice("2026-10-02T10:00:00Z", "1.00"));
    history("revenue", &items, today(), invoiced, &mut parts);
    let first = &parts.figures[0].history[0];
    assert_eq!((&*first.month, first.count), ("2026-11", 0));
    assert!(parts.figures[1].history.is_empty());

    let january = Date::from_calendar_date(2027, time::Month::January, 3).unwrap();
    let months = last_months(january);
    assert_eq!((&*months[0], &*months[11]), ("2026-02", "2027-01"));
    assert_eq!(months_of(2027, january), ["2027-01"]);
}
