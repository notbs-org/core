use super::*;
use serde_json::json;

const A: &str = "00000000-0000-4000-8000-00000000000a";
const B: &str = "00000000-0000-4000-8000-00000000000b";
const C: &str = "00000000-0000-4000-8000-00000000000c";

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
    assert_eq!(parts.entries.len(), 3);
    assert_eq!(parts.entries[1].title.params["state"], "overdue");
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
               "issued_at": issued, "expected_date": due, "overdue": false, "total": eur("10.00"),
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
        &mut parts,
    );
    let reliable = figure(&parts, "delivery_reliability");
    assert_eq!(
        (reliable.count, reliable.of, reliable.percent),
        (Some(1), Some(2), Some(50))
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
    assert_eq!(amounts(invoices), vec!["119.50 EUR"]);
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
