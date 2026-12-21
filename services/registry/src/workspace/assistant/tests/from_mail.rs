use super::{
    BEARER, Gateway, ORGANIZATION, Reply, TENANT,
    support::{Mock, exchange, serve},
};
use serde_json::{Value, json};

const MAIL: &str = "00000000-0000-4000-8000-000000000044";
const PARTNER: &str = "00000000-0000-4000-8000-000000000055";
const PO: &str = "00000000-0000-4000-8000-000000000011";
const QUOTATION: &str = "00000000-0000-4000-8000-000000000066";
const ORDER: &str = "00000000-0000-4000-8000-000000000099";

fn reference(kind: &str, id: &str, number: Option<&str>) -> Value {
    json!({"kind": kind, "id": id, "number": number, "source": "thread", "confidence": "high"})
}

/// Documents with one received mail of `mail_type`, an earlier mail and Procurement's order.
async fn start(mail_type: &str, references: Vec<Value>, earlier: Vec<Value>) -> (Gateway, Mock) {
    let mail = json!({"id": MAIL, "direction": "inbound", "state": "received", "from": "buyer@customer.example",
        "subject": "AW: Bestellung", "references": references, "work": {"state": "new"},
        "analysis": {"type": mail_type, "customer_order_number": "4500-17"},
        "text": "Supplier: SUP-1\nArticle: AX-4 | 2027-02-02 | 2 EA | 12.00 EUR per 1 EA\nBestellnummer: 4500-17"});
    let order = json!({"purchase_order_number":"PO-00000042","purchase_order_id":PO,
        "revision":3,"state":"issued","expected_date":"2027-01-30","supplier":{"code":"SUP-1","name":"Synthetic Works"},
        "lines":[{"line_id":"00000000-0000-4000-8000-000000000022","supplier_article_number":"AX-4","received":{"value":"0","unit":"EA"},"quantity":{"value":"2","unit":"EA"},
        "unit_price":{"amount":"12","currency":"EUR","per":{"value":"1","unit":"EA"}}}]});
    let owner = serve(move |request| match request.path.as_str() {
        "/v1/documents/mail/00000000-0000-4000-8000-000000000044" => Reply::json(200, &mail),
        "/v1/documents/mail?direction=inbound&customer_order=4500-17&limit=20" => {
            Reply::json(200, &json!({"items": earlier}))
        }
        "/v1/procurement/order-purchase-orders?purchase_order_number=PO-00000042&limit=2" => {
            Reply::json(200, &json!({"items": [order]}))
        }
        "/v1/sales/quotations?quotation_number=SQ-00000012&limit=1" => Reply::json(
            200,
            &json!({"items": [{"id": QUOTATION, "revision": 2, "status": "accepted",
                "quotation_number": "SQ-00000012", "offer": {
                    "customer": {"id": PARTNER, "code": "CUST-SYN", "name": "Synthetic Works"},
                    "lines": [], "total": {"amount": "10.00", "currency": "EUR"}}}],
                "next_after": null}),
        ),
        "/v1/sales/quotations/00000000-0000-4000-8000-000000000066/conversion" => {
            Reply::json(201, &json!({"id": ORDER, "status": "confirmed", "revision": 2, "order_number": "SO-00000043"}))
        }
        "/v1/documents/mail/00000000-0000-4000-8000-000000000044/assign" => {
            Reply::json(200, &json!({"id": MAIL}))
        }
        _ => Reply::json(404, &Value::Null),
    })
    .await;
    let config = json!({"master_data": owner.addr, "inventory": owner.addr, "sales": owner.addr, "documents": owner.addr, "procurement": owner.addr});
    let permissions = [
        "documents.mail.read",
        "documents.mail.process",
        "procurement.purchase-order.read",
        "procurement.purchase-order.confirmation.write",
        "sales.quotation.read",
        "sales.quotation.convert",
        "sales.order.draft.create",
        "sales.order.confirm",
        "sales.order.write",
    ];
    (
        Gateway::start_with_config(&permissions, config, None).await,
        owner,
    )
}

#[tokio::test]
async fn a_supplier_answer_in_the_thread_prepares_the_confirmation() {
    let po = reference("order-purchase-order", PO, Some("PO-00000042"));
    let (gateway, owner) = start("supplier_confirmation", vec![po], vec![]).await;
    let (_, answer) = gateway.ask(&format!("prepare mail {MAIL}")).await;
    assert_eq!(
        answer["proposal"]["command"], "supplier_confirmation",
        "{answer}"
    );
    assert_eq!(
        answer["proposal"]["request"]["body"]["delivery_date"],
        "2027-02-02"
    );
    // The confirmation names the mail it came with.
    assert_eq!(answer["proposal"]["request"]["body"]["mail_id"], MAIL);
    assert!(owner.requests().iter().all(|r| r.method == "GET"));
}

#[tokio::test]
async fn an_order_number_seen_before_warns_instead_of_a_second_order() {
    let partner = reference("partner", PARTNER, None);
    let quotation = reference(
        "sales-quotation",
        "00000000-0000-4000-8000-000000000066",
        Some("SQ-00000012"),
    );
    let earlier = json!({"id": "00000000-0000-4000-8000-000000000077", "from": "buyer@customer.example",
        "subject": "Bestellung 4500-17", "work": {"state": "assigned"},
        "references": [reference("sales-order", "00000000-0000-4000-8000-000000000088", Some("SO-00000009"))]});
    let (gateway, owner) = start(
        "customer_order",
        vec![partner.clone(), quotation],
        vec![earlier],
    )
    .await;
    let (_, answer) = gateway.ask(&format!("Bereite E-Mail {MAIL} vor")).await;
    assert!(answer.get("proposal").is_none(), "{answer}");
    let text = answer["answer"].as_str().unwrap();
    assert!(
        text.contains("4500-17") && text.contains("SO-00000009"),
        "{text}"
    );
    // A mail already tied to an order never prepares another one.
    let order = reference(
        "sales-order",
        "00000000-0000-4000-8000-000000000088",
        Some("SO-00000009"),
    );
    let (gateway, _) = start("customer_order", vec![partner, order], vec![]).await;
    let (_, answer) = gateway.ask(&format!("prepare mail {MAIL}")).await;
    assert!(
        answer.get("proposal").is_none()
            && answer["answer"].as_str().unwrap().contains("SO-00000009")
    );
    assert!(owner.requests().iter().all(|r| r.method == "GET"));
}

#[tokio::test]
async fn confirming_an_order_from_a_mail_ties_the_mail_to_the_order() {
    let partner = reference("partner", PARTNER, None);
    let quotation = reference("sales-quotation", QUOTATION, Some("SQ-00000012"));
    let (gateway, owner) = start("customer_order", vec![partner, quotation], vec![]).await;
    let (_, answer) = gateway.ask(&format!("prepare mail {MAIL}")).await;
    let proposal = &answer["proposal"];
    assert_eq!(proposal["details"]["mail"]["id"], MAIL, "{answer}");
    assert!(owner.requests().iter().all(|r| r.method == "GET"));

    let (tenant, organization) = (TENANT.to_string(), ORGANIZATION.to_string());
    let (status, result) = exchange(
        gateway.addr,
        "POST",
        proposal["confirm"].as_str().unwrap(),
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &tenant),
            ("x-nabs-organization", &organization),
        ],
        None,
    )
    .await;
    assert_eq!(status, 201, "{result}");
    let writes: Vec<_> = owner
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(writes.len(), 2, "the conversion, then the mail");
    assert!(writes[1].path.ends_with(&format!("/mail/{MAIL}/assign")));
    assert_eq!(writes[1].headers["authorization"], BEARER);
    let body: Value = serde_json::from_str(&writes[1].body).unwrap();
    assert_eq!(
        body,
        json!({"references": [{"kind": "sales-order", "id": ORDER, "number": "SO-00000043"}]})
    );
}
