//! Process questions through the real gateway, identity and owner client: exact
//! answers without a model, the model path with the same tools, sources and permissions.
use super::support::{Mock, owner, post};
use super::{BEARER, Gateway, ORGANIZATION, Setup, TENANT, done, reason, scripted, tool};
use serde_json::{Value, json};

const ORDER_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const LINE_ID: &str = "00000000-0000-4000-8000-0000000000c2";
const OTHER_LINE_ID: &str = "00000000-0000-4000-8000-0000000000c3";
const PURCHASE_ORDER_ID: &str = "00000000-0000-4000-8000-0000000000d1";
const ARTICLE_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const WAREHOUSE_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const PROCESS: [&str; 5] = [
    "sales.order.read",
    "procurement.purchase-order.read",
    "inventory.reservation.read",
    "master-data.article.read",
    "inventory.stock-threshold.read",
];
const DIRECTORY: &str = "/v1/sales/order-directory/combined?order_number=SO-00000042";
const AVAILABILITY: &str =
    "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/availability";
const ORDER_PURCHASES: &str = "/v1/procurement/order-purchase-orders?sales_order_id=00000000-0000-4000-8000-0000000000c1&limit=50";
const STAGE: &str = "/v1/sales/stage/sales-order/00000000-0000-4000-8000-0000000000c1";
const LATE: &str = "/v1/procurement/order-purchase-orders?overdue=true&limit=50";

fn each(value: &str) -> Value {
    json!({"value": value, "unit": "EA"})
}

fn directory() -> Value {
    json!({"items": [{"kind": "legacy", "order_number": "SO-00000042", "order": {
        "id": ORDER_ID, "status": "confirmed", "revision": 3,
        "tenant_id": TENANT, "organization_id": ORGANIZATION,
        "lines": [
            {"id": LINE_ID, "sku": "NM-1000", "product_revision": "A", "quantity": each("3")},
            {"id": OTHER_LINE_ID, "sku": "NM-2000", "product_revision": "A", "quantity": each("4")}
        ],
        "fulfillment": {"status": "partly_shipped", "shipments": [], "lines": [
            {"line_id": LINE_ID, "ordered": each("3"), "shipped": each("1"), "open": each("2")},
            {"line_id": OTHER_LINE_ID, "ordered": each("4"), "shipped": each("0"), "open": each("4")}
        ]}
    }}], "next_after": null})
}

fn availability() -> Value {
    json!({"sales_order_id": ORDER_ID, "order_state": "active", "sales_revision": 3,
        "blocked": false, "parts": [
        {"sku": "NM-1000", "product_revision": "A", "line_ids": [LINE_ID], "needed": each("2"),
         "in_stock": each("1"), "available": each("0"), "reserved": each("1"),
         "drafted": each("0"), "ordered": each("1"), "missing": each("0")},
        {"sku": "NM-2000", "product_revision": "A", "line_ids": [OTHER_LINE_ID], "needed": each("4"),
         "in_stock": null, "available": each("0"), "reserved": each("0"),
         "drafted": each("0"), "ordered": each("0"), "missing": each("4")}
    ]})
}

fn purchase_orders() -> Value {
    json!({"items": [{
        "purchase_order_id": PURCHASE_ORDER_ID, "purchase_order_number": "PO-00000007",
        "sales_order_id": ORDER_ID, "revision": 2, "state": "issued",
        "supplier": {"id": "00000000-0000-4000-8000-0000000000e1", "code": "SUP-WORKS", "name": "Synthetic Works"},
        "currency": "EUR", "total": {"amount": "120.00", "currency": "EUR"},
        "expected_date": "2026-12-01", "due_date": "2026-12-01", "due_date_source": "expected", "overdue": true,
        "lines": [{"line_id": "00000000-0000-4000-8000-0000000000d2", "sku": "NM-1000",
                   "product_revision": "A", "name": "Motor 24V", "quantity": each("1"),
                   "received": each("0")}],
        "created_at": "2026-11-20T08:00:00Z", "issued_at": "2026-11-20T09:00:00Z",
        "confirmation": null, "cancellation": null
    }], "next_cursor": null})
}

#[tokio::test]
async fn a_date_that_counts_on_goods_nobody_ordered_is_an_estimate() {
    let mut board = stage();
    board["item"].as_object_mut().unwrap().remove("next_step");
    let mut needs = availability();
    needs["parts"][0]["in_assembly"] = each("1");
    needs["parts"][0]["ordered"] = each("0");
    let mut draft = purchase_orders();
    draft["items"][0]["state"] = json!("draft");
    draft["items"][0]["purchase_order_number"] = json!(null);
    draft["items"][0]["overdue"] = json!(false);
    let supplier = json!({"id": PURCHASE_ORDER_ID, "code": "SUP-WORKS", "name": "Synthetic Works"});
    let proposal = json!({"sales_order_id": ORDER_ID, "sales_revision": 3, "blocked": false,
        "today": "2026-12-15", "delivery_date": "2099-01-08", "lines": [
        {"line_id": OTHER_LINE_ID, "sku": "NM-2000", "product_revision": "A", "name": "Frame",
         "quantity": each("4"), "delivery_date": "2099-01-08", "unknown": null, "sources": [
            {"source": "new_purchase", "quantity": each("4"), "date": "2099-01-08",
             "supplier": supplier, "lead_time_days": 24}]}
    ]});
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, directory()),
        (STAGE, 200, board),
        (AVAILABILITY, 200, needs),
        ("/v1/procurement/order-purchase-orders", 200, draft),
        (
            "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/delivery-date-proposal",
            200,
            proposal,
        ),
    ])
    .await;
    let permissions = [PROCESS.as_slice(), &["master-data.partner.read"]].concat();
    let gateway = start(&permissions, &owner).await;
    let (status, body) = gateway
        .ask("Was fehlt noch für SO-00000042 und wann können wir liefern?")
        .await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.starts_with(
            "Für Auftrag SO-00000042 ist noch keine Bestellung ausgelöst; 1 Bestellung ist erst \
             im Entwurf. SO-00000042 ist frühestens am 08.01.2099 lieferbar, wenn wir heute \
             bestellen. 4 Stück NM-2000 A Frame: 08.01.2099 (4 Stück zukaufen bei \
             Synthetic Works, noch nicht bestellt (24 Tage Lieferzeit, bei Bestellung heute da am \
             08.01.2099))."
        ),
        "{answer}"
    );
    // The decision, not every part: that is a question of its own.
    assert!(
        answer.ends_with("Alle Teile einzeln: „Was fehlt für SO-00000042?“"),
        "{answer}"
    );
    // An assembly order is open: nobody is told to create one.
    assert!(!answer.contains("anlegen"), "{answer}");
}

/// The order as the order board and its file show it.
fn stage() -> Value {
    json!({"stages": [], "incomplete": [], "item": {
        "record": {"kind": "sales-order", "id": ORDER_ID, "number": "SO-00000042"},
        "title": "Synthetic Customer", "stage": "procurement", "severity": "blocked",
        "reasons": [{"severity": "blocked", "key": "sales-order.reason.missing-parts",
                     "params": {"parts": "1"}, "text": "1 article is neither in stock nor ordered"}],
        "file": format!("/v1/sales/orders/{ORDER_ID}/file"),
        "next_step": {"key": "sales-order.next.order-part",
                      "params": {"sku": "NM-2000", "missing": "4", "more_parts": "0"},
                      "text": "Order 4 x NM-2000: nobody reserved or ordered it yet; create the purchase order from the purchase proposal"}
    }})
}

fn stock() -> Value {
    json!({"sku": "NM-1000", "revisions": [{"sku": "NM-1000", "product_revision": "A", "warehouses": [{
        "warehouse_id": WAREHOUSE_ID, "in_stock": each("5"), "available": each("2"),
        "reserved": each("3"), "outstanding": each("1"), "on_order": each("1"),
        "orders": [{"sales_order_id": ORDER_ID, "line_id": LINE_ID, "delivery_date": null,
                    "needed": each("4"), "reserved": each("3"), "outstanding": each("1")}],
        "purchase_orders": [], "unshelved": each("1"),
        "shelves": [{"location_id": LINE_ID, "code": "B-01", "name": "Bay 1", "quantity": each("4")}]
    }]}]})
}

fn article() -> Value {
    // As Master Data returns an article by SKU.
    json!({"id": ARTICLE_ID, "sku": "NM-1000", "name": "Motor 24V", "revision": 2,
           "commercial": {"kind": "purchased", "sales_price": {
               "amount": "36089.55", "currency": "EUR", "per": each("1")}}})
}

async fn owners() -> Mock {
    owner(vec![
        ("/v1/sales/order-directory/combined", 200, directory()),
        (STAGE, 200, stage()),
        (AVAILABILITY, 200, availability()),
        ("/v1/procurement/order-purchase-orders", 200, purchase_orders()),
        ("/v1/inventory/article-stock/revisions", 200, stock()),
        ("/v1/articles:find-by-sku", 200, article()),
        (
            "/v1/articles:search",
            200,
            json!({"matches": [
                {"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Motor 24V"},
                {"article_id": "00000000-0000-4000-8000-0000000000a2", "sku": "NM-1001", "name": "Motor 24V brake"}
            ], "truncated": false}),
        ),
    ])
    .await
}

fn config(owner: &Mock, model: Option<Value>) -> Value {
    let mut config = json!({
        "master_data": owner.addr, "inventory": owner.addr,
        "procurement": owner.addr, "sales": owner.addr
    });
    if let Some(model) = model {
        config["model"] = model;
    }
    config
}

async fn start(permissions: &[&str], owner: &Mock) -> Gateway {
    Gateway::start_with_config(permissions, config(owner, None), None).await
}

fn paths(owner: &Mock) -> Vec<String> {
    owner.requests().into_iter().map(|seen| seen.path).collect()
}

fn source(body: &Value, resource: &str) -> Value {
    body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["resource"] == resource)
        .cloned()
        .unwrap_or_else(|| panic!("no {resource} source in {body}"))
}

#[tokio::test]
async fn what_is_missing_for_an_order_is_answered_from_owner_facts_without_a_model() {
    let owner = owners().await;
    let gateway = start(&PROCESS, &owner).await;
    for mode in [json!(null), json!("assistant_v1")] {
        let (status, body) = gateway
            .send(
                TENANT,
                &json!({"text": "What is missing for order 42?", "mode": mode}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["kind"], "assistant_answer");
        assert_eq!(body["source"], "deterministic");
        assert_eq!(body["grounding"], "verified");
        assert_eq!(
            body["answer"],
            "Order SO-00000042 is confirmed and partly shipped. \
             The order file shows SO-00000042 blocked: 1 article is neither in stock nor ordered. \
             Next step: Order 4 x NM-2000: nobody reserved or ordered it yet; create the purchase \
             order from the purchase proposal. Still waiting for stock: \
             NM-1000 A: 1 pcs of 2 waiting, 1 pcs on order; \
             NM-2000 A: 4 pcs of 4 waiting. \
             Neither reserved, ordered nor in assembly: NM-2000 A 4 pcs. \
             Open purchase orders: PO-00000007 from Synthetic Works (issued, expected 2026-12-01, late)."
        );
        assert_eq!(body["usage"]["model_calls"], 0);
        assert!(body.get("missing_permissions").is_none(), "{body}");
        let tools: Vec<_> = body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["tool"].as_str().unwrap())
            .collect();
        assert_eq!(
            tools,
            [
                "sales_order_by_number",
                "sales_order_stage",
                "order_availability",
                "order_purchase_orders"
            ]
        );
        // Every answer names its sources with the owner API and the Workspace page.
        assert_eq!(
            source(&body, "sales_order"),
            json!({"service": "sales", "resource": "sales_order", "id": ORDER_ID,
                   "label": "SO-00000042", "api": format!("/v1/sales/orders/{ORDER_ID}"),
                   "ui": format!("/sales/orders/{ORDER_ID}"), "basis": "current_fact"})
        );
        assert_eq!(
            source(&body, "sales_order_availability")["api"],
            AVAILABILITY
        );
        // The order file, by its number.
        assert_eq!(
            source(&body, "sales_order_file"),
            json!({"service": "sales", "resource": "sales_order_file", "id": ORDER_ID,
                   "label": "SO-00000042", "api": STAGE,
                   "ui": format!("/sales/orders/{ORDER_ID}/file"), "basis": "current_fact"})
        );
        assert_eq!(
            source(&body, "purchase_order"),
            json!({"service": "procurement", "resource": "purchase_order",
                   "id": PURCHASE_ORDER_ID, "label": "PO-00000007",
                   "api": format!("/v1/procurement/order-purchase-orders/{PURCHASE_ORDER_ID}"),
                   "ui": format!("/sales/orders/{ORDER_ID}"), "basis": "current_fact"})
        );
        // Scope identifiers never leave the gateway in a result.
        assert!(!body.to_string().contains(&TENANT.to_string()));
    }
    assert_eq!(
        paths(&owner)[..4],
        [DIRECTORY, STAGE, AVAILABILITY, ORDER_PURCHASES]
    );
    for read in owner.requests() {
        assert_eq!(read.headers["authorization"], BEARER);
        assert_eq!(read.headers["x-nabs-tenant"], TENANT.to_string());
        assert_eq!(
            read.headers["x-nabs-organization"],
            ORGANIZATION.to_string()
        );
    }
}

#[tokio::test]
async fn what_can_be_billed_comes_with_its_amounts_and_the_invoices_so_far() {
    let first = "00000000-0000-4000-8000-0000000000b1";
    let second = "00000000-0000-4000-8000-0000000000b2";
    let customer = "00000000-0000-4000-8000-0000000000c1";
    let mut page = directory();
    let order = &mut page["items"][0]["order"];
    order["customer"]["id"] = json!(customer);
    order["fulfillment"]["shipments"] = json!([{"shipment_id": first}, {"shipment_id": second}]);
    order["billed_shipment_ids"] = json!([first]);
    let euro = |amount: &str| json!({"amount": amount, "currency": "EUR"});
    let preview = format!("/v1/sales/orders/{ORDER_ID}/invoices:preview");
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, page),
        (
            Box::leak(preview.into_boxed_str()),
            200,
            json!({"net": euro("1000.00"), "vat": euro("190.00"), "total": euro("1190.00")}),
        ),
        (
            "/v1/sales/invoices",
            200,
            json!({"items": [
                {"invoice_number": "INV-00000009", "order_number": "SO-00000041",
                 "total": euro("5.00"), "remaining": euro("5.00"), "status": "open"},
                {"invoice_number": "INV-00000008", "order_number": "SO-00000042",
                 "total": euro("595.00"), "remaining": euro("95.00"), "status": "partly_paid"},
            ]}),
        ),
    ])
    .await;
    let gateway = start(&PROCESS, &owner).await;
    let (_, body) = gateway.ask("Rechnung für Auftrag 42 erstellen").await;
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.ends_with(
            "Diese Rechnung wäre 1.000,00 € netto plus 190,00 € USt., zusammen 1.190,00 € brutto. \
             Noch zu liefern: NM-1000 A 2 Stück, NM-2000 A 4 Stück. \
             Bisher berechnet: INV-00000008 über 595,00 € (noch 95,00 € offen)."
        ),
        "{answer}"
    );
}

#[tokio::test]
async fn an_invoice_is_written_on_the_order_the_answer_links() {
    let delivered = "00000000-0000-4000-8000-0000000000b1";
    let mut open = directory();
    let order = &mut open["items"][0]["order"];
    order["fulfillment"]["shipments"] = json!([{"shipment_id": delivered}]);
    order["fulfillment"]["services"] = json!([
        {"line_id": LINE_ID, "status": "done"}, {"line_id": OTHER_LINE_ID, "status": "open"}
    ]);
    let mut billed = open.clone();
    billed["items"][0]["order"]["billed_shipment_ids"] = json!([delivered]);
    billed["items"][0]["order"]["billed_service_ids"] = json!([LINE_ID]);
    for (page, question, expected) in [
        (
            directory(),
            "Rechnung für Auftrag 42 erstellen",
            "Für Auftrag SO-00000042 ist noch nichts geliefert oder erledigt. Danach folgt \
             die Rechnung. Noch zu liefern: NM-1000 A 2 Stück, NM-2000 A 4 Stück.",
        ),
        (
            open.clone(),
            "Erstelle bitte die Rechnung für Auftrag 42",
            "Auftrag SO-00000042: 1 Lieferschein und 1 erledigte Dienstleistung noch nicht \
             berechnet. Öffne den Auftrag und erstelle die Rechnung dort im Abschnitt „Rechnung“. \
             Noch zu liefern: NM-1000 A 2 Stück, NM-2000 A 4 Stück.",
        ),
        (
            open,
            "Create an invoice for order 42",
            "Order SO-00000042: 1 delivery note and 1 finished service can be billed. Open the \
             order and create the invoice in the “Invoice” section. Still to deliver: NM-1000 A \
             2 pcs, NM-2000 A 4 pcs.",
        ),
        (
            billed,
            "Auftrag 42 in Rechnung stellen",
            "Für Auftrag SO-00000042 ist alles Gelieferte schon berechnet. Noch zu liefern: NM-1000 A \
             2 Stück, NM-2000 A 4 Stück.",
        ),
    ] {
        let owner = owner(vec![("/v1/sales/order-directory/combined", 200, page)]).await;
        let gateway = start(&PROCESS, &owner).await;
        let (status, body) = gateway.ask(question).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["answer"], expected, "{question}");
        assert_eq!(
            source(&body, "sales_order")["ui"],
            format!("/sales/orders/{ORDER_ID}")
        );
    }
}

#[tokio::test]
async fn an_uncovered_part_without_a_step_from_the_order_file_still_ends_in_what_to_do() {
    let mut board = stage();
    board["item"].as_object_mut().unwrap().remove("next_step");
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, directory()),
        (STAGE, 200, board),
        (AVAILABILITY, 200, availability()),
        (
            "/v1/procurement/order-purchase-orders",
            200,
            purchase_orders(),
        ),
    ])
    .await;
    let gateway = start(&PROCESS, &owner).await;
    let (status, body) = gateway.ask("Was fehlt für Auftrag 42?").await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.contains(
            "Weder reserviert noch bestellt noch in Montage: NM-2000 A 4 Stück. Nächster Schritt: In Auftrag \
             SO-00000042 unter „Was fehlt“ die fehlenden Teile bestellen, die Montage anlegen \
             oder den Lieferanten am Artikel festlegen."
        ),
        "{answer}"
    );
    assert_eq!(
        source(&body, "sales_order_file")["ui"],
        format!("/sales/orders/{ORDER_ID}/file")
    );
}

#[tokio::test]
async fn reads_the_caller_may_not_make_are_left_out_and_named() {
    let owner = owners().await;
    let gateway = start(&["sales.order.read"], &owner).await;
    let (status, body) = gateway.ask("Was fehlt für Auftrag 42?").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Auftrag SO-00000042 ist bestätigt und teilweise geliefert. \
         Laut Auftragsakte ist SO-00000042 blockiert: 1 Artikel ist weder am Lager noch bestellt. \
         Nächster Schritt: 4 Stück NM-2000 bestellen: aus dem Bestellvorschlag die Bestellung anlegen. \
         Noch zu liefern: NM-1000 A 2 Stück, NM-2000 A 4 Stück."
    );
    assert_eq!(
        body["missing_permissions"],
        json!([
            "procurement.purchase-order.read",
            "inventory.reservation.read"
        ])
    );
    assert_eq!(paths(&owner), [DIRECTORY, STAGE]);

    // Without the owner's read permission nothing is asked at all.
    let owner = owners().await;
    let gateway = start(&["procurement.purchase-order.read"], &owner).await;
    assert_eq!(gateway.ask("What is missing for order 42?").await.0, 403);
    let gateway = start(&["sales.order.read"], &owner).await;
    assert_eq!(gateway.ask("Which purchase orders are late?").await.0, 403);
    assert_eq!(owner.count(), 0);
}

#[tokio::test]
async fn an_owner_refusal_is_reported_not_hidden() {
    let refusing = owner(vec![
        ("/v1/sales/order-directory/combined", 200, directory()),
        ("/v1/procurement/", 403, json!({})),
    ])
    .await;
    let gateway = start(&PROCESS, &refusing).await;
    let (status, body) = gateway.ask("What is missing for order 42").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["steps"][2]["outcome"], "forbidden");
    assert_eq!(body["steps"][3]["outcome"], "forbidden");
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("You may not read the purchase orders, so they are not part of this answer."),
        "{body}"
    );
    // When the first read is refused there is no answer: the caller gets the owner's 403.
    let (status, _) = gateway.ask("Which purchase orders are late?").await;
    assert_eq!(status, 403);

    let missing = owner(vec![(
        "/v1/sales/order-directory/combined",
        200,
        json!({"items": [], "next_after": null}),
    )])
    .await;
    let gateway = start(&PROCESS, &missing).await;
    let (_, body) = gateway.ask("What is missing for order SO-00000043?").await;
    assert_eq!(
        body["answer"],
        "There is no order SO-00000043 that you may see."
    );
    assert_eq!(body["sources"], json!([]));
    assert_eq!(missing.count(), 1);
}

#[tokio::test]
async fn late_purchase_orders_and_article_stock_are_exact_lookups() {
    let owner = owners().await;
    let gateway = start(&PROCESS, &owner).await;
    let (status, body) = gateway.ask("Which purchase orders are late?").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "1 purchase order is late: PO-00000007 from Synthetic Works, due 2026-12-01, open 1 pcs NM-1000 A."
    );
    assert_eq!(source(&body, "purchase_order")["label"], "PO-00000007");
    assert_eq!(paths(&owner), [LATE]);

    let (_, body) = gateway
        .ask("What do we have in stock of part NM-1000?")
        .await;
    assert_eq!(
        body["answer"],
        "NM-1000 (Motor 24V) revision A: 5 pcs in stock, 2 pcs free, 3 pcs reserved for 1 open order lines, \
         1 pcs still needed by them, 1 pcs on order. \
         Storage places: B-01 4 pcs, 1 pcs without a storage place; reserved pieces are not tied to a place."
    );
    assert_eq!(
        source(&body, "article")["ui"],
        format!("/products/{ARTICLE_ID}")
    );
    assert_eq!(
        source(&body, "article_stock")["api"],
        "/v1/inventory/article-stock/revisions?sku=NM-1000"
    );

    // Price and free stock in one answer, with the article card as source.
    let (_, body) = gateway
        .ask("Was kostet NM-1000 und wie viele sind frei verfügbar?")
        .await;
    assert_eq!(
        body["answer"],
        "NM-1000 kostet im Verkauf 36.089,55 € je Stück. NM-1000 (Motor 24V) Revision A: \
         5 Stück am Lager, 2 Stück frei, 3 Stück reserviert für 1 offene Auftragspositionen, \
         1 Stück dafür noch benötigt, 1 Stück bestellt. \
         Lagerplätze: B-01 4 Stück, 1 Stück ohne Lagerplatz; reservierte Stücke sind keinem Platz zugeordnet."
    );
    // Asked for the places, it says no price.
    let (_, body) = gateway
        .ask("Wie viele Stück NM-1000 sind insgesamt frei, je Lagerplatz?")
        .await;
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.contains("Lagerplätze: B-01 4 Stück") && !answer.contains("€"),
        "{answer}"
    );
    assert_eq!(
        source(&body, "article")["ui"],
        format!("/products/{ARTICLE_ID}")
    );

    // A name is resolved through Master Data; the exact name wins over similar ones.
    let (_, body) = gateway.ask("What do we have in stock of Motor 24V?").await;
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .starts_with("NM-1000 (Motor 24V) revision A: 5 pcs in stock"),
        "{body}"
    );
    let (_, body) = gateway.ask("stock of motor").await;
    assert_eq!(
        body["answer"],
        "Several articles match \"motor\": NM-1000 (Motor 24V), NM-1001 (Motor 24V brake). \
         Ask again with the SKU."
    );
    assert!(
        paths(&owner)
            .iter()
            .all(|path| !path.contains("tenant") && !path.contains("organization"))
    );
}

#[tokio::test]
async fn the_model_phrases_free_questions_with_the_same_tools_and_cites_what_it_used() {
    let owner = owners().await;
    let model = scripted(vec![
        tool("sales_order_by_number", &json!({"order_number": "42"})),
        tool("order_availability", &json!({"order_id": ORDER_ID})),
        done("NM-2000 still waits for 4 EA; nothing is ordered yet."),
    ])
    .await;
    let setup = Setup::new();
    let gateway = Gateway::start_with_config(
        &PROCESS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let (status, body) = gateway.ask("Where do we stand with order 42?").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "model");
    assert_eq!(body["grounding"], "verified");
    assert_eq!(
        body["answer"],
        "NM-2000 still waits for 4 EA; nothing is ordered yet."
    );
    let sources = body["sources"].as_array().unwrap();
    assert_eq!(sources[1]["resource"], "sales_order_availability");
    assert_eq!(sources[1]["api"], AVAILABILITY);
    assert_eq!(body["steps"][0]["sources"][0]["label"], "SO-00000042");
    let request: Value = serde_json::from_str(&model.requests()[0].body).unwrap();
    let tools = request["tools"].to_string();
    for name in [
        "sales_order_by_number",
        "order_availability",
        "late_purchase_orders",
        "article_stock",
    ] {
        assert!(tools.contains(name), "{name}");
    }
    assert_eq!(paths(&owner), [DIRECTORY, AVAILABILITY]);

    // A model cannot invent the order a later tool reads.
    let invented = || {
        tool(
            "order_availability",
            &json!({"order_id": "00000000-0000-4000-8000-0000000000c9"}),
        )
    };
    let model = scripted(vec![invented(), super::unsupported(None)]).await;
    let gateway = Gateway::start_with_config(
        &PROCESS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let (_, body) = gateway.ask("Where do we stand with order 42?").await;
    assert_eq!(reason(&body), "asked_back");
}

#[tokio::test]
async fn without_a_configured_sales_owner_the_question_keeps_its_existing_route() {
    let owner = owners().await;
    let config = json!({"master_data": owner.addr, "inventory": owner.addr});
    let gateway = Gateway::start_with_config(&PROCESS, config, None).await;
    let (status, body) = gateway.ask("What is missing for order 42?").await;
    assert_eq!(status, 200);
    assert_eq!(reason(&body), "model_disabled");
    assert_eq!(owner.count(), 0);
}

const ASSEMBLY_ID: &str = "00000000-0000-4000-8000-0000000000b1";

/// Order 42 waits for its machine's motor: confirmed two days late on PO-00000007.
fn late_assembly(earliest: &str) -> Value {
    json!({"sales_order_id": ORDER_ID, "sales_revision": 3, "blocked": false,
        "today": "2026-12-15", "delivery_date": earliest, "lines": [
        {"line_id": LINE_ID, "sku": "NM-1000", "product_revision": "A", "name": "Machine NM",
         "quantity": each("1"), "delivery_date": earliest, "unknown": null, "sources": [
            {"source": "assembly", "quantity": each("1"), "date": earliest,
             "assembly_order_id": ASSEMBLY_ID, "lead_time_days": 2, "parts_date": "2099-01-06",
             "latest_part": {"sku": "SPR-2005", "product_revision": null,
                             "purchase_order_id": PURCHASE_ORDER_ID,
                             "purchase_order_number": "PO-00000007", "date_basis": "confirmed"}}]},
        {"line_id": OTHER_LINE_ID, "sku": "SPR-2005", "product_revision": null, "name": "Motor",
         "quantity": each("1"), "delivery_date": "2099-01-06", "unknown": null,
         "assembly_order_id": ASSEMBLY_ID, "sources": [
            {"source": "purchase_order", "quantity": each("1"), "date": "2099-01-06",
             "date_basis": "confirmed", "purchase_order_id": PURCHASE_ORDER_ID,
             "purchase_order_number": "PO-00000007"}]}
    ]})
}

#[tokio::test]
async fn can_we_deliver_order_42_on_a_day_is_answered_without_a_model_with_the_late_part() {
    let proposal =
        "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/delivery-date-proposal";
    let mut order = directory();
    order["items"][0]["order"]["delivery_date"] = json!("2099-01-07");
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, order),
        (proposal, 200, late_assembly("2099-01-08")),
        (
            "/v1/manufacturing/assembly-orders",
            200,
            json!({"items": [{"id": ASSEMBLY_ID, "assembly_order_number": "AO-00000012"}]}),
        ),
    ])
    .await;
    let mut config = config(&owner, None);
    config["manufacturing"] = json!(owner.addr);
    let permissions = [PROCESS.as_slice(), &["master-data.partner.read"]].concat();
    let gateway = Gateway::start_with_config(&permissions, config, None).await;
    let (status, body) = gateway
        .send(
            TENANT,
            &json!({"text": "Können wir Auftrag 42 am Freitag liefern?"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert_eq!(body["usage"]["model_calls"], 0);
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.starts_with(
            "Nein. Auftrag SO-00000042 kann frühestens am 08.01.2099 geliefert werden, nach Fr., "
        ),
        "{answer}"
    );
    assert!(!answer.contains(".."), "{answer}");
    assert!(
        answer.contains(
            "1 Stück NM-1000 A Machine NM: 08.01.2099 (1 Stück noch in Montage in AO-00000012, rechnerisch fertig am 08.01.2099; \
             das letzte Teil dafür ist SPR-2005 (auf PO-00000007 bestätigt für 06.01.2099), danach 2 Tage Montage)"
        ),
        "{answer}"
    );
    assert!(
        answer.contains("Im Auftrag eingetragen ist der 07.01.2099."),
        "{answer}"
    );
    assert!(
        answer.contains("„Liefertermin für Auftrag SO-00000042 vorschlagen“"),
        "{answer}"
    );
    // The evidence: the purchase order with the supplier's date and the assembly order.
    assert_eq!(source(&body, "purchase_order")["label"], "PO-00000007");
    assert_eq!(source(&body, "assembly_order")["label"], "AO-00000012");
    assert!(body.get("proposal").is_none_or(Value::is_null), "{body}");

    // On a day after the earliest date the answer is yes.
    let (_, body) = gateway
        .send(
            TENANT,
            &json!({"text": "Can we deliver order 42 on 2099-01-09?"}),
        )
        .await;
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.starts_with("Yes. Order SO-00000042 can be delivered on Friday 2099-01-09: everything is there by 2099-01-08."),
        "{answer}"
    );
}

#[tokio::test]
async fn an_open_assembly_order_answers_through_its_sales_order() {
    let owner = owner(vec![
        (
            "/v1/manufacturing/assembly-orders",
            200,
            json!({"items": [{"id": ASSEMBLY_ID, "assembly_order_number": "AO-00000012",
                "state": "open", "sales_order_id": ORDER_ID, "sales_order_number": "SO-00000042",
                "line_id": LINE_ID, "sku": "NM-1000", "bom_revision": "A",
                "quantity": each("2"), "completed": each("0"), "open": each("2")}]}),
        ),
        (
            "/v1/inventory/assembly-orders/",
            200,
            json!({"assembly_order_id": ASSEMBLY_ID, "components": [
                {"sku": "NM-2000", "product_revision": "A", "per_unit": each("2"),
                 "reserved": each("0"), "outstanding": each("4")}]}),
        ),
        ("/v1/sales/order-directory/combined", 200, directory()),
        (STAGE, 200, stage()),
        (AVAILABILITY, 200, availability()),
        (
            "/v1/procurement/order-purchase-orders",
            200,
            purchase_orders(),
        ),
    ])
    .await;
    let mut config = config(&owner, None);
    config["manufacturing"] = json!(owner.addr);
    let permissions = [
        PROCESS.as_slice(),
        &[
            "manufacturing.assembly-order.read",
            "inventory.assembly-order.read",
        ],
    ]
    .concat();
    let gateway = Gateway::start_with_config(&permissions, config, None).await;
    let (status, body) = gateway
        .send(
            TENANT,
            &json!({"text": "Kann ich davon schon ein Stück fertigmelden? (AO-00000012)"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Montageauftrag AO-00000012 für Auftrag SO-00000042: 0 von 2 × NM-1000 A fertig. \
         Die reservierten Komponenten reichen jetzt für 0 von 2 offenen. \
         Es fehlen noch: 4 NM-2000 A."
    );
    let (_, body) = gateway
        .send(
            TENANT,
            &json!({"text": "Was fehlt für die Montage? (AO-00000012)"}),
        )
        .await;
    let answer = body["answer"].as_str().unwrap();
    assert_eq!(body["source"], "deterministic");
    assert!(answer.contains("NM-2000"), "{answer}");
    assert_eq!(source(&body, "sales_order")["label"], "SO-00000042");
}

#[tokio::test]
async fn an_overdue_purchase_order_is_no_promise_for_the_delivery() {
    let mut late = late_assembly("2099-01-08");
    late["lines"][0]["sources"][0]["latest_part"]["was_due"] = json!("2026-12-01");
    late["lines"][1]["sources"][0]["was_due"] = json!("2026-12-01");
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, directory()),
        (
            "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/delivery-date-proposal",
            200,
            late,
        ),
    ])
    .await;
    let permissions = [PROCESS.as_slice(), &["master-data.partner.read"]].concat();
    let gateway = Gateway::start_with_config(&permissions, config(&owner, None), None).await;
    for (question, parts) in [
        (
            "Can we deliver order 42 on 2099-01-09?",
            [
                "Only if the overdue goods come today: order SO-00000042 can then be delivered on \
                 Friday 2099-01-09",
                "SPR-2005 (on PO-00000007, was due on 2026-12-01, not here yet), then 2 days",
                "1 pcs on PO-00000007 (was due on 2026-12-01, not here yet)",
                "ask the supplier for a new date.",
            ],
        ),
        (
            "Können wir Auftrag 42 am 09.01.2099 liefern?",
            [
                "Nur wenn die überfällige Ware heute kommt: Dann kann Auftrag SO-00000042",
                "SPR-2005 (auf PO-00000007, war am 01.12.2026 fällig, noch nicht da), danach 2 Tage",
                "1 Stück aus PO-00000007 (war am 01.12.2026 fällig, noch nicht da)",
                "frage beim Lieferanten nach einem neuen Termin.",
            ],
        ),
    ] {
        let (status, body) = gateway.send(TENANT, &json!({"text": question})).await;
        assert_eq!(status, 200, "{body}");
        let answer = body["answer"].as_str().unwrap();
        assert!(answer.starts_with(parts[0]), "{answer}");
        assert!(parts.iter().all(|part| answer.contains(part)), "{answer}");
    }
}

#[tokio::test]
async fn the_supplier_file_names_overdue_purchase_orders_and_what_is_left_out() {
    const SUPPLIER_ID: &str = "00000000-0000-4000-8000-0000000000e1";
    let supplier = json!({"id": SUPPLIER_ID, "code": "L-20001", "name": "Synthetic Works",
                          "roles": ["supplier"]});
    // A full page of long orders is no reason to leave them out.
    let mut orders = purchase_orders();
    orders["items"][0]["note"] = json!("x".repeat(1_500_000));
    let routes = |procurement: u16| {
        vec![
            ("/v1/partners/", 200, supplier.clone()),
            (
                "/v1/partners?",
                200,
                json!({"items": [supplier.clone()], "next_after": null}),
            ),
            (
                "/v1/procurement/order-purchase-orders",
                procurement,
                orders.clone(),
            ),
            (
                "/v1/procurement/supplier-invoices",
                procurement,
                json!({"items": [], "next_cursor": null}),
            ),
        ]
    };
    let owner = owner(routes(200)).await;
    let permissions = ["master-data.partner.read"];
    let gateway = start(&permissions, &owner).await;
    let path = format!("/v1/workspace/partners/{SUPPLIER_ID}/file");
    let headers = [
        ("authorization", super::BEARER),
        ("x-nabs-tenant", &TENANT.to_string()),
        ("x-nabs-organization", &ORGANIZATION.to_string()),
    ];
    let (status, file) = super::support::get(gateway.addr, &path, &headers).await;
    assert_eq!(status, 200, "{file}");
    assert_eq!(file["partner"]["code"], "L-20001");
    assert_eq!(
        file["exceptions"][0]["title"]["key"], "partner-file.purchase-overdue",
        "{file}"
    );
    assert_eq!(file["exceptions"][0]["due"], "2026-12-01");
    assert_eq!(file["omitted"], json!([]));
    let (status, body) = gateway.ask("Wie zuverlässig liefert L-20001?").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "L-20001 Synthetic Works hat noch keine Bestellung vollständig geliefert. \
         1 offene Bestellung ist überfällig. Zu tun: Bestellung PO-00000007 war am 01.12.2026 \
         fällig – beim Lieferanten nachfragen.",
        "{body}"
    );
    assert!(owner.requests().iter().all(|seen| seen.method == "GET"));

    let refusing = super::support::owner(routes(403)).await;
    let gateway = start(&permissions, &refusing).await;
    let (status, file) = super::support::get(gateway.addr, &path, &headers).await;
    assert_eq!(status, 200, "{file}");
    assert_eq!(
        file["omitted"][0]["text"],
        "You may not read purchase orders, so they are left out."
    );
    assert_eq!(file["omitted"][1]["section"], "supplier_invoices");
}

#[tokio::test]
async fn a_pickup_is_announced_only_for_what_inventory_holds_ready() {
    let mut routes = vec![(
        "/v1/inventory/sales-orders/00000000-0000-4000-8000-0000000000c1/shipments",
        200,
        json!({"sales_order_id": ORDER_ID, "lines": [
            {"line_id": LINE_ID, "sku": "NM-1000", "product_revision": "A",
             "ordered": each("3"), "shipped": each("1"), "ready": each("0"), "outstanding": each("2")}
        ]}),
    )];
    routes.push(("/v1/sales/order-directory/combined", 200, directory()));
    let owner = owner(routes).await;
    let gateway = start(&PROCESS, &owner).await;
    let (status, body) = gateway
        .send(
            TENANT,
            &json!({"text": "In SO-00000042 stehen doch drei fertige Motoren. Wie viele darf ich zur Abholung ankündigen?",
                    "mode": "assistant_v1"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic", "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.starts_with("Nein, von SO-00000042 kann heute nichts abgeholt werden."),
        "{answer}"
    );
    // A follow-up without a number stays with the order; without any order nothing is released.
    let ask = |text: &str, session: Value| json!({"text": text, "mode": "assistant_v1", "session_id": session});
    let session = json!("00000000-0000-4000-8000-0000000000f7");
    for text in [
        "Der Fahrer steht am Tor für SO-00000042, darf er beide mitnehmen?",
        "Und darf der Fahrer wenigstens einen aufladen?",
    ] {
        let (_, body) = gateway.send(TENANT, &ask(text, session.clone())).await;
        assert_eq!(body["source"], "deterministic", "{body}");
        let answer = body["answer"].as_str().unwrap();
        assert!(
            answer.contains("kann heute nichts abgeholt werden"),
            "{text}: {answer}"
        );
    }
    let (_, body) = gateway
        .send(
            TENANT,
            &ask("Darf der Fahrer die Motoren mitnehmen?", json!(null)),
        )
        .await;
    let which = body["answer"].as_str().unwrap();
    assert!(which.starts_with("Um welchen Auftrag geht es?"), "{body}");
    assert!(answer.contains("2 Stück noch nicht fertig"), "{answer}");
    // A German session gets German sentences, even for English-looking words.
    let (tenant, organization) = (TENANT.to_string(), ORGANIZATION.to_string());
    let (status, body) = post(
        gateway.addr,
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &tenant),
            ("x-nabs-organization", &organization),
            ("accept-language", "de-DE,de;q=0.9,en;q=0.8"),
        ],
        &json!({"text": "SO-00000042 pickup?", "mode": "assistant_v1"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["answer"].as_str().unwrap().contains("abgeholt"),
        "{body}"
    );
}

/// The answer to `question` with a model that replies from `script`.
async fn asked(
    question: &str,
    limits: Value,
    script: Vec<super::support::Reply>,
    owner: &Mock,
) -> (Value, Mock) {
    let model = scripted(script).await;
    let setup = Setup::new().limits(limits);
    let config = config(owner, Some(setup.model(model.addr)));
    let gateway = Gateway::start_with_config(&PROCESS, config, None).await;
    let (status, body) = gateway.ask(question).await;
    assert_eq!(status, 200, "{body}");
    (body, model)
}

const HEARD: &str = "Jemand rief wegen SO-00000042 an und war verärgert. Was sage ich dazu?";

#[tokio::test]
async fn a_note_is_held_against_its_order_without_a_model() {
    let owner = owners().await;
    let gateway = Gateway::start_with_config(&PROCESS, config(&owner, None), None).await;
    let asked = "Auf meinem Zettel steht „SO-00000042, 3 NM-1000, 5 NM-2000“. Was davon stimmt?";
    let (_, body) = gateway.ask(asked).await;
    assert_eq!(
        body["answer"], "Right: 3 pcs NM-1000. Not right: SO-00000042 has 4 pcs NM-2000, not 5.",
        "{body}"
    );
}

#[tokio::test]
async fn an_order_is_checked_with_one_call() {
    let owner = owners().await;
    let (body, model) = asked(
        HEARD,
        json!({}),
        vec![
            tool("check_order", &json!({"order_number": 42})),
            done("SO-00000042 is partly shipped, 4 pcs NM-2000 are missing."),
        ],
        &owner,
    )
    .await;
    assert_eq!(body["grounding"], "verified", "{body}");
    assert_eq!(body["steps"][0]["tool"], "check_order", "{body}");
    assert_eq!(body["sources"][0]["label"], "SO-00000042", "{body}");
    assert!(model.requests()[1].body.contains("NM-2000"));
}

#[tokio::test]
async fn a_business_number_in_place_of_an_id_is_corrected_once() {
    let owner = owners().await;
    let availability = |id: &str| tool("order_availability", &json!({"order_id": id}));
    let (body, model) = asked(
        HEARD,
        json!({}),
        vec![
            availability("SO-00000042"),
            tool("sales_order_by_number", &json!({"order_number": "42"})),
            availability(ORDER_ID),
            done("Es fehlen 4 EA NM-2000."),
        ],
        &owner,
    )
    .await;
    assert_eq!(body["grounding"], "verified", "{body}");
    assert!(
        model.requests()[1]
            .body
            .contains("An ID must come from an earlier result")
    );
    // Nothing was read with the invented ID.
    assert_eq!(paths(&owner), [DIRECTORY, AVAILABILITY]);
}

#[tokio::test]
async fn orders_already_read_are_told_when_the_model_does_not_finish() {
    let owner = owners().await;
    let read = || tool("sales_order_by_number", &json!({"order_number": "42"}));
    let facts = "I could not finish answering the question. What is certain: SO-00000042: \
                 partly shipped, 3 pcs NM-1000, 4 pcs NM-2000.";
    let question = "Please tell me about order 42 as you see it, what do you think?";
    let limits = json!({"max_model_calls": 2});
    let (body, model) = asked(question, limits, vec![read(), read()], &owner).await;
    assert_eq!(body["answer"], facts, "{body}");
    assert_eq!(body["sources"][0]["label"], "SO-00000042");
    // The last reply was asked for an answer, not for another read.
    let requests = model.requests();
    assert!(!requests[0].body.contains("No tool can be used any more"));
    assert!(requests[1].body.contains("No tool can be used any more"));

    let slow = done("Late.").after(std::time::Duration::from_secs(5));
    let limits = json!({"deadline_ms": 1500});
    let (body, _) = asked(question, limits, vec![read(), slow], &owner).await;
    let why = "The language model stopped answering in between; ask again in a moment.";
    assert_eq!(body["answer"], format!("{facts} {why}"), "{body}");
}

#[tokio::test]
async fn the_model_is_told_of_a_misread_number_and_of_a_settled_order() {
    let mut page = purchase_orders();
    page["items"][0]["state"] = json!("received");
    let owner = owner(vec![("/v1/procurement/order-purchase-orders", 200, page)]).await;
    let (body, model) = asked(
        "Auf dem Papier hier steht angeblich P0-00000007. Bestellung oder Lesefehler?",
        json!({}),
        vec![
            tool(
                "purchase_order_by_number",
                &json!({"purchase_order_number": "P0-00000007"}),
            ),
            done("P0-00000007 ist ein Lesefehler: gemeint ist PO-00000007."),
        ],
        &owner,
    )
    .await;
    assert_eq!(body["grounding"], "verified", "{body}");
    let seen = &model.requests()[1].body;
    assert!(
        seen.contains("P0-00000007 is PO-00000007 with a zero"),
        "{seen}"
    );
    assert!(seen.contains("Settled: everything on this purchase order was received"));
}

#[tokio::test]
async fn a_pickup_asked_as_a_table_answers_with_rows() {
    let mut order = directory();
    order["items"][0]["order"]["lines"][0]["name"] = json!("Prüfzelle PZB 1");
    order["items"][0]["order"]["lines"][1]["name"] = json!("Greifer");
    let owner = owner(vec![
        ("/v1/sales/order-directory/combined", 200, order),
        (
            "/v1/inventory/sales-orders/00000000-0000-4000-8000-0000000000c1/shipments",
            200,
            json!({"sales_order_id": ORDER_ID, "lines": [
                {"line_id": LINE_ID, "sku": "NM-1000", "ordered": each("3"),
                 "shipped": each("1"), "ready": each("1"), "outstanding": each("1")}]}),
        ),
    ])
    .await;
    let gateway = start(&PROCESS, &owner).await;
    let ask = async |text: &str| gateway.ask(text).await.1;
    let body = ask("Zeig mir SO-00000042 als Tabelle, nur Prüfzellen, Spalten bestellt, versandt, offen, abholbereit.").await;
    assert_eq!(body["source"], "deterministic", "{body}");
    assert_eq!(
        body["result"]["rows"],
        json!([{"order_number": "SO-00000042", "sku": "NM-1000", "name": "Prüfzelle PZB 1",
                "ordered": each("3"), "shipped": each("1"), "open": each("2"),
                "ready": each("1")}])
    );
    let labels: Vec<_> = body["result"]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels[3..],
        ["Bestellt", "Versandt", "Offen", "Abholbereit"]
    );
    // Without a name every line is there; what Inventory did not say stays empty.
    let body = ask("SO-00000042 als Tabelle: was ist abholbereit?").await;
    assert_eq!(body["result"]["total"], 2, "{body}");
    assert_eq!(body["result"]["rows"][1]["ready"], Value::Null);
}
