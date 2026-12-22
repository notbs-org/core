//! "Order it" with a supplier's offer, through the real gateway: the draft names what the offer
//! says and what it could not take over, and only the confirmation writes (#652).
use super::support::{Mock, Reply, Seen, exchange, serve};
use super::{BEARER, Gateway, ORGANIZATION, TENANT};
use serde_json::{Value, json};

const DOCUMENT_ID: &str = "00000000-0000-4000-8000-0000000000e1";
const REQUEST_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const SUPPLIER_ID: &str = "00000000-0000-4000-8000-0000000000b9";
const ORDER_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const PERMISSIONS: [&str; 7] = [
    "procurement.purchase-order.draft.write",
    "procurement.purchase-order.read",
    "inventory.reservation.read",
    "master-data.article.read",
    "master-data.partner.read",
    "documents.document.read",
    "documents.version.read",
];
const OFFER: &str = "Beispielantriebe GmbH\nAngebot 4711\n\
    1 HK/20 Hubkolben 4 Stk 120,00 480,00\n\
    2 NM-2000 Dichtsatz 10 Stk auf Anfrage\n\
    3 ZZ-9 Sonderteil 1 Stk 50,00 50,00\n\
    Gesamt EUR 530,00\nWir freuen uns auf Ihre Bestellung\n";

fn owners(known: bool) -> impl Fn(&Seen) -> Reply + Send + Sync + 'static {
    move |seen| {
        let supplier_number = format!(
            "/v1/articles?preferred_supplier={SUPPLIER_ID}&supplier_article_number=HK%2F20&limit=2"
        );
        let (status, answer) = match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", path) if path == format!("/v1/documents/{DOCUMENT_ID}/text") => (
                200,
                json!({"title": "Angebot 4711", "file_name": "angebot.pdf", "text": OFFER}),
            ),
            ("GET", path) if path == format!("/v1/documents/{DOCUMENT_ID}") => {
                (200, json!({"id": DOCUMENT_ID, "revision": 2}))
            }
            ("GET", path) if path == format!("/v1/documents/assistant/requests/{REQUEST_ID}") => (
                200,
                json!({"subject": "WG: Angebot 4711", "from": "boss@example.test",
                       "text": format!("Bitte bestellen\n\nVon: Vertrieb\n{OFFER}"),
                       "attachments_text": []}),
            ),
            ("POST", "/v1/partners:search") if known => (
                200,
                json!({"matches": [{"id": SUPPLIER_ID, "code": "L-10001",
                    "name": "Beispielantriebe GmbH", "roles": ["supplier"]}], "truncated": false}),
            ),
            ("POST", "/v1/partners:search") => (200, json!({"matches": [], "truncated": false})),
            ("GET", path) if path == supplier_number => (
                200,
                json!({"items": [{"sku": "NM-1000", "name": "Kolben"}]}),
            ),
            ("GET", path) if path.starts_with("/v1/articles?") => (200, json!({"items": []})),
            ("GET", "/v1/articles:find-by-sku?sku=NM-2000") => (
                200,
                json!({"id": SUPPLIER_ID, "sku": "NM-2000", "name": "Dichtsatz", "revision": 1}),
            ),
            ("POST", "/v1/procurement/order-purchase-orders") => {
                (201, json!({"purchase_order_id": ORDER_ID, "revision": 1}))
            }
            ("POST", path) if path.ends_with("/links") => (200, json!({"ok": true})),
            _ => (404, json!({})),
        };
        Reply::json(status, &answer)
    }
}

async fn gateway(owner: &Mock) -> Gateway {
    let config = json!({"master_data": owner.addr, "inventory": owner.addr,
                        "documents": owner.addr, "procurement": owner.addr});
    Gateway::start_with_config(&PERMISSIONS, config, None).await
}

fn writes(owner: &Mock) -> Vec<(String, Value)> {
    owner
        .requests()
        .into_iter()
        .filter(|seen| seen.method == "POST" && !seen.path.ends_with(":search"))
        .map(|seen| {
            let body = serde_json::from_str(&seen.body).unwrap_or(Value::Null);
            (seen.path, body)
        })
        .collect()
}

#[tokio::test]
async fn an_offer_becomes_a_draft_purchase_order_that_keeps_the_file() {
    let owner = serve(owners(true)).await;
    let gateway = gateway(&owner).await;
    let goal = json!({"text": "Bitte bestellen", "mode": "assistant_v1", "allow_model": false,
                      "document_id": DOCUMENT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    for part in [
        "Aus Angebot 4711 (angebot.pdf):",
        "bei Beispielantriebe GmbH (L-10001) anlegen: 4 Stück NM-1000 Kolben @ 120,00 €; \
         10 Stück NM-2000 Dichtsatz. Wo kein Preis steht,",
        "Nicht übernommen, bitte prüfen:",
        "ZZ-9 Sonderteil 1 Stk.",
    ] {
        assert!(answer.contains(part), "{part}: {answer}");
    }
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "stock_purchase_order");
    let request = &proposal["request"]["body"];
    assert_eq!(request["supplier_id"], SUPPLIER_ID);
    let price = json!({"amount": "120", "currency": "EUR", "per": {"value": "1", "unit": "EA"}});
    assert_eq!(
        request["lines"],
        json!([
            {"sku": "NM-1000", "quantity": {"value": "4", "unit": "EA"}, "unit_price": price},
            {"sku": "NM-2000", "quantity": {"value": "10", "unit": "EA"}},
        ])
    );
    assert!(writes(&owner).is_empty());

    let confirm = proposal["confirm"].as_str().unwrap();
    let (tenant, organization) = (TENANT.to_string(), ORGANIZATION.to_string());
    let headers = [
        ("authorization", BEARER),
        ("x-nabs-tenant", tenant.as_str()),
        ("x-nabs-organization", organization.as_str()),
    ];
    let (status, result) = exchange(gateway.addr, "POST", confirm, &headers, None).await;
    assert_eq!(status, 201, "{result}");
    assert!(result["result"].get("incomplete").is_none(), "{result}");
    let written = writes(&owner);
    assert_eq!(written.len(), 2);
    assert_eq!(
        written[1],
        (
            format!("/v1/documents/{DOCUMENT_ID}/links"),
            json!({"expected_revision": 2,
                   "reference": {"kind": "order-purchase-order", "id": ORDER_ID}})
        )
    );
}

#[tokio::test]
async fn an_offer_forwarded_as_the_mail_itself_is_read() {
    let owner = serve(owners(true)).await;
    let gateway = gateway(&owner).await;
    let goal = json!({"text": "Mail an den Assistenten", "mode": "assistant_v1",
                      "allow_model": false, "request_id": REQUEST_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "stock_purchase_order", "{body}");
    assert_eq!(proposal["request"]["body"]["lines"][0]["sku"], "NM-1000");
}

#[tokio::test]
async fn an_unknown_supplier_comes_first() {
    let owner = serve(owners(false)).await;
    let gateway = gateway(&owner).await;
    let goal = json!({"text": "Create the purchase order", "mode": "assistant_v1",
                      "allow_model": false, "document_id": DOCUMENT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["proposal"].is_null(), "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(answer.contains("needs its supplier first"), "{answer}");
}
