//! Typed reads through the real gateway: discovery, exact questions, follow-ups and
//! model-selected tools (#725).
use super::support::{Mock, Reply, get, owner, serve};
use super::{BEARER, Gateway, ORGANIZATION, Setup, TENANT, done, scripted, tool};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const SESSION: &str = "00000000-0000-4000-8000-0000000000e1";
const PERMISSIONS: [&str; 4] = [
    "master-data.article.read",
    "master-data.partner.read",
    "manufacturing.plan.read",
    "inventory.warehouse-stock.directory.read",
];

fn param(name: &str, kind: &str, required: bool) -> Value {
    json!({"name": name, "description": format!("The {name}."), "type": kind, "required": required})
}

fn column(key: &str, kind: &str) -> Value {
    json!({"key": key, "label": key, "type": kind})
}

fn spec(name: &str, kind: &str, parameters: Vec<Value>, columns: Vec<Value>) -> Value {
    let permission = match name {
        "article_search" => "master-data.article.read",
        "open_quotations" => "sales.quotation.read",
        _ => "synthetic.read",
    };
    json!({"name": name, "description": format!("Synthetic {name}."), "permission": permission,
           "kind": kind, "parameters": parameters, "columns": columns})
}

fn specs() -> Vec<Value> {
    let articles = || {
        vec![
            column("sku", "text"),
            column("name", "text"),
            column("sales_price", "money"),
        ]
    };
    vec![
        spec(
            "bin_usage",
            "bin",
            vec![param("limit", "integer", false)],
            vec![
                column("used", "quantity"),
                column("capacity", "quantity"),
                column("status", "text"),
            ],
        ),
        spec(
            "bom_where_used",
            "articles",
            vec![param("sku", "text", true)],
            articles(),
        ),
        spec(
            "bom_components",
            "articles",
            vec![param("sku", "text", true), param("revision", "text", false)],
            articles(),
        ),
        spec(
            "article_search",
            "articles",
            vec![
                param("text", "text", false),
                param("name_contains", "text", false),
                param("skus", "texts", false),
                json!({"name": "sort", "description": "Order.", "type": "choice",
                       "choices": ["sku", "sales_price", "purchase_price"]}),
                json!({"name":"direction", "description":"Direction.", "type":"choice",
                    "choices":["asc","desc"]}),
                json!({"name":"limit", "type":"integer", "description":"Rows.", "maximum":50}),
            ],
            articles(),
        ),
        spec(
            "article_stock",
            "stock",
            vec![
                param("skus", "texts", true),
                param("in_stock", "boolean", false),
            ],
            vec![
                column("sku", "text"),
                column("on_hand", "quantity"),
                column("available", "quantity"),
            ],
        ),
        spec(
            "article_prices",
            "prices",
            vec![param("sku", "text", false)],
            vec![
                column("sku", "text"),
                column("name", "text"),
                column("purchase_price", "money"),
                column("supplier", "text"),
                column("supplier_article_number", "text"),
                column("lead_time_days", "number"),
            ],
        ),
        spec(
            "open_po_lines",
            "purchase_order_lines",
            vec![
                param("text", "text", false),
                json!({"name": "when", "description": "Due.", "type": "choice",
                       "choices": ["tomorrow"]}),
                json!({"name":"limit", "type":"integer", "description":"Rows.", "maximum":50}),
            ],
            vec![
                column("sku", "text"),
                column("name", "text"),
                column("open_quantity", "quantity"),
                column("supplier", "text"),
                column("due_date", "date"),
            ],
        ),
        spec(
            "overdue_invoices",
            "invoices",
            Vec::new(),
            vec![
                column("invoice_number", "text"),
                column("customer", "text"),
                column("remaining", "money"),
                column("due_date", "date"),
                column("status", "text"),
            ],
        ),
    ]
}

#[tokio::test]
async fn german_directory_reads_use_the_owner_schema_and_repair_a_malformed_call_once() {
    let owner = serve(|request| match request.path.as_str() {
        "/v1/assistant/tools" => Reply::json(200, &json!({"tools": specs()})),
        "/v1/assistant/tools/article_search" => {
            let args: Value = serde_json::from_str(&request.body).unwrap();
            let rows = (1..=args["limit"].as_u64().unwrap_or(1))
                .map(|n| article(&format!("MCH-{n}"), "Conveyor", "12.50")).collect();
            Reply::json(200, &table("article_search", &args, rows))
        }
        "/v1/articles:find-by-sku?sku=MCH-1001" => Reply::json(200, &json!({
            "article_id": super::ARTICLE_ID, "sku":"MCH-1001","name":"Conveyor"
        })),
        "/v1/partners?role=customer&limit=25" => Reply::json(200, &json!({
            "items":[{"id":super::PARTNER_ID, "code":"K-1","name":"Testkunde", "contact":"private"}],
            "next_after":null
        })),
        _ => Reply::json(404, &json!({})),
    }).await;
    let cases = [
        (
            "Such mir drei beliebige Artikel heraus.",
            "article_search",
            json!({"limit":3}),
            "3 Artikel.",
        ),
        (
            "Nenne mir die fünf Artikel mit dem höchsten Verkaufspreis.",
            "article_search",
            json!({"sort":"sales_price","direction":"desc","limit":5}),
            "5 Artikel.",
        ),
        (
            "Welche Artikel enthalten Conveyor im Namen?",
            "article_search",
            json!({"name_contains":"Conveyor"}),
            "Conveyor",
        ),
        (
            "Wie heißt der Artikel MCH-1001?",
            "article_by_sku",
            json!({"sku":"MCH-1001"}),
            "Conveyor",
        ),
        (
            "Welche Kunden stehen bei uns im System und wer sind sie?",
            "partner_search",
            json!({"role":"customer"}),
            "Testkunde",
        ),
    ];
    let mut script = vec![super::completion(
        "<tool_call>oops</tool_call>",
        Some((20, 10)),
    )];
    for (_, name, args, answer) in &cases {
        script.extend([tool(name, args), done(answer)]);
    }
    let model = scripted(script).await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    for (i, (question, name, args, answer)) in cases.into_iter().enumerate() {
        let (status, body) = gateway.ask(question).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["answer"], answer, "{body}");
        assert_eq!(body["usage"]["model_calls"], if i == 0 { 3 } else { 2 });
        assert_eq!(body["usage"]["tool_calls"], 1, "{body}");
        assert_eq!(body["steps"][0]["tool"], name);
        assert_eq!(body["steps"][0]["arguments"], args);
        assert_eq!(owner.count(), i + 1);
        if name == "article_search" {
            assert_eq!(
                serde_json::from_str::<Value>(&owner.requests()[i].body).unwrap(),
                args
            );
        }
    }
    let prompts = model.requests();
    assert!(prompts[1].body.contains("This call could not be read."));
    assert!(!prompts.last().unwrap().body.contains("private"));
}

#[tokio::test]
async fn many_tools_of_one_service_leave_room_for_those_of_another() {
    let named = |name: &str| spec(name, "order", vec![], vec![column("sku", "text")]);
    let tools = |tools: Vec<Value>| vec![("/v1/assistant/tools", 200, json!({"tools": tools}))];
    let many = (0..32).map(|n| named(&format!("sales_{n}"))).collect();
    let sales = owner(tools(many)).await;
    let purchasing = owner(tools(vec![named("open_po_lines")])).await;
    let mut cfg = config(&purchasing);
    cfg["sales"] = json!(sales.addr);
    let gateway = Gateway::start_with_config(&BUYER, cfg, None).await;
    let (_, body) = gateway.ask("Welche Eingangsrechnungen sind offen?").await;
    let offered = |tool: &str| {
        let known = body["capabilities"].as_array().unwrap();
        known.iter().any(|own| own["tool"] == tool)
    };
    assert!(offered("sales_31") && offered("open_po_lines"), "{body}");
}

#[tokio::test]
async fn open_quotations_use_sales_even_when_purchasing_has_an_empty_list() {
    let sales = serve(|request| {
        let spec = spec(
            "open_quotations",
            "quotation",
            vec![],
            vec![column("quotation_number", "text")],
        );
        if request.path == "/v1/assistant/tools" {
            return Reply::json(200, &json!({"tools":[spec]}));
        }
        assert_eq!(request.path, "/v1/assistant/tools/open_quotations");
        Reply::json(
            200,
            &json!({"kind":"quotation","columns":spec["columns"],"total":37,
            "query":{"tool":"open_quotations", "arguments":{}},
            "rows":[{"quotation_number":"SQ-00000001"},{"quotation_number":"SQ-00000002"}]}),
        )
    })
    .await;
    let purchasing = owner(vec![(
        "/v1/assistant/tools",
        200,
        json!({"tools":[
            spec("open_po_lines","purchase_line",vec![],vec![column("sku","text")])
        ]}),
    )])
    .await;
    let mut cfg = config(&purchasing);
    cfg["sales"] = json!(sales.addr);
    let gateway =
        Gateway::start_with_config(&["sales.quotation.read", BUYER[0]], cfg.clone(), None).await;
    for (text, answer) in [
        (
            "Welche Angebote sind noch offen?",
            "Offene Verkaufsangebote: 37. Neueste: SQ-00000001; SQ-00000002; und 35 weitere.",
        ),
        (
            "Gibt es offene Angebote?",
            "Offene Verkaufsangebote: 37. Neueste: SQ-00000001; SQ-00000002; und 35 weitere.",
        ),
        (
            "Liste alle offenen Verkaufsangebote auf.",
            "Offene Verkaufsangebote: 37. Neueste: SQ-00000001; SQ-00000002; und 35 weitere.",
        ),
        (
            "Open sales quotations",
            "Open sales quotations: 37. Newest: SQ-00000001; SQ-00000002; and 35 more.",
        ),
    ] {
        let (status, body) = gateway.ask(text).await;
        assert_eq!(status, 200);
        assert_eq!(body["result"]["query"]["service"], "sales", "{body}");
        assert_eq!(body["result"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(body["answer"], answer, "{body}");
    }
    let buyer = Gateway::start_with_config(&BUYER, cfg, None).await;
    let (_, body) = buyer.ask("Welche Angebote sind noch offen?").await;
    assert_eq!(body["kind"], "clarification");
    assert_eq!((sales.count(), purchasing.count()), (4, 0));
}

#[tokio::test]
async fn an_argument_that_does_not_fit_is_named_and_never_read_with() {
    let owner = owners().await;
    for (args, hint) in [
        (json!({"limit": 51}), "limit does not fit"),
        (json!({"nonsense": "x"}), "has no argument nonsense"),
        (json!({"direction": "down"}), "direction does not fit"),
    ] {
        let model = scripted(vec![
            tool("article_search", &args),
            super::unsupported(None),
        ])
        .await;
        let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
        let (_, body) = gateway.ask("Zeige mir einige Artikel.").await;
        assert_eq!(super::reason(&body), "asked_back", "{body}");
        let told = &model.requests()[1].body;
        assert!(told.contains(hint), "{told}");
    }
    assert_eq!(owner.count(), 0);
}

#[tokio::test]
async fn one_failed_read_keeps_what_was_read_before_it() {
    let owner = serve(|seen| match seen.path.as_str() {
        "/v1/assistant/tools" => Reply::json(200, &json!({"tools": specs()})),
        "/v1/assistant/tools/article_search" => Reply::json(
            200,
            &table(
                "article_search",
                &json!({}),
                vec![article("NM-1", "Motor", "85.00")],
            ),
        ),
        _ => Reply::json(503, &json!({"title": "Service Unavailable", "status": 503})),
    })
    .await;
    let search = || tool("article_search", &json!({"limit": 1}));
    let parts = || tool("bom_components", &json!({"sku": "NM-1"}));
    // The model is told and answers from what it has.
    let model = scripted(vec![search(), parts(), done("NM-1 Motor.")]).await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    let (_, body) = gateway.ask("Which article is NM-1 made of?").await;
    assert_eq!(body["answer"], "NM-1 Motor.", "{body}");
    assert!(
        model.requests()[2]
            .body
            .contains("could not be read right now")
    );
    // Also when it was the first read.
    let model = scripted(vec![parts(), search(), done("NM-1 Motor.")]).await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    let (_, body) = gateway.ask("Which article is NM-1 made of?").await;
    assert_eq!(body["answer"], "NM-1 Motor.", "{body}");
}

#[tokio::test]
async fn a_bought_article_without_a_bill_of_materials_does_not_end_the_question() {
    let owner = serve(|seen| match seen.path.as_str() {
        "/v1/assistant/tools" => Reply::json(200, &json!({"tools": specs()})),
        "/v1/assistant/tools/article_search" => Reply::json(
            200,
            &table(
                "article_search",
                &json!({}),
                vec![article("NM-1", "Motor", "85.00")],
            ),
        ),
        _ => Reply::json(404, &json!({"title": "Not Found", "status": 404})),
    })
    .await;
    let model = scripted(vec![
        tool("bom_components", &json!({"sku": "NM-1"})),
        tool("article_search", &json!({"limit": 1})),
        done("One motor."),
    ])
    .await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    let (_, body) = gateway.ask("How many parts do we pack?").await;
    assert_eq!(body["answer"], "One motor.", "{body}");
    assert!(
        model.requests()[1]
            .body
            .contains("There is no such record.")
    );
}

fn eur(amount: &str) -> Value {
    json!({"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "EA"}})
}

fn each(value: &str) -> Value {
    json!({"value": value, "unit": "EA"})
}

fn article(sku: &str, name: &str, price: &str) -> Value {
    json!({"sku": sku, "name": name, "sales_price": eur(price)})
}

fn table(tool: &str, arguments: &Value, rows: Vec<Value>) -> Value {
    let spec = specs()
        .into_iter()
        .find(|spec| spec["name"] == tool)
        .unwrap();
    json!({"kind": spec["kind"], "columns": spec["columns"], "total": rows.len(), "rows": rows,
           "query": {"tool": tool, "arguments": arguments}})
}

async fn owners() -> Mock {
    serve(|seen| {
        if seen.path == "/v1/assistant/tools" {
            return Reply::json(200, &json!({"tools": specs()}));
        }
        let Some(tool) = seen.path.strip_prefix("/v1/assistant/tools/") else {
            return Reply::json(
                404,
                &json!({"type": "about:blank", "title": "Not Found", "status": 404}),
            );
        };
        let arguments: Value = serde_json::from_str(&seen.body).unwrap();
        let rows = match tool {
            "bom_components" => match (
                arguments["sku"].as_str().unwrap(),
                arguments["revision"].as_str(),
            ) {
                ("NM-1000", Some("B")) => vec![
                    article("NM-MOTOR-48", "Motor 48 V", "85.00"),
                    article("NM-FRAME", "Frame", "40.00"),
                ],
                ("NM-1000", _) => return Reply::json(409, &json!({"status": 409})),
                _ => return Reply::json(404, &json!({"status": 404})),
            },
            "bin_usage" => vec![
                json!({"used": each("12"), "capacity": each("10")}),
                json!({"used": each("5"), "capacity": each("10")}),
                json!({"status": "No capacity set"}),
            ],
            // Two revisions of one machine.
            "bom_where_used" if arguments["sku"] == "NM-FRAME" => vec![
                article("NM-1000", "Machine NM", "1500.00"),
                article("NM-1000", "Machine NM", "1500.00"),
            ],
            "bom_where_used" => vec![
                article("NM-1000", "Machine NM", "1500.00"),
                article("NM-2000", "Machine NM2", "1200.00"),
                article("NM-3000", "Machine NM3", "1800.00"),
            ],
            "article_search" => {
                assert_eq!(arguments["sort"], "sales_price");
                assert_eq!(arguments["skus"], json!(["NM-1000", "NM-2000", "NM-3000"]));
                vec![article("NM-2000", "Machine NM2", "1200.00")]
            }
            "article_stock" => {
                assert_eq!(arguments["skus"], json!(["NM-1000", "NM-2000", "NM-3000"]));
                vec![
                    json!({"sku": "NM-1000", "on_hand": each("2"), "available": each("1")}),
                    json!({"sku": "NM-3000", "on_hand": each("5"), "available": each("5")}),
                ]
            }
            "article_prices" => vec![json!({
                "sku": "NM-MOTOR-48", "name": "Motor 48 V", "purchase_price": eur("85.00"),
                "supplier": "Synthetic Motors", "supplier_article_number": "SM-48",
                "lead_time_days": 10})],
            "open_po_lines" => vec![json!({
                "sku": "NM-MOTOR-48", "name": "Motor 48 V", "open_quantity": each("4"),
                "supplier": "Synthetic Motors S.r.l.", "due_date": "2026-12-24"})],
            "overdue_invoices" => vec![json!({
                "invoice_number": "INV-00000004", "customer": "Synthetic Customer",
                "remaining": {"amount": "595.00", "currency": "EUR"}, "due_date": "2026-12-22", "status": "overdue"})],
            _ => Vec::new(),
        };
        Reply::json(200, &table(tool, &arguments, rows))
    })
    .await
}

fn config(owner: &Mock) -> Value {
    json!({
        "master_data": owner.addr, "inventory": owner.addr, "procurement": owner.addr,
        "sales": owner.addr, "manufacturing": owner.addr
    })
}

async fn ask(gateway: &Gateway, text: &str, session: Option<&str>) -> Value {
    let mut goal = json!({"text": text, "mode": "assistant_v1", "allow_model": false});
    if let Some(session) = session {
        goal["session_id"] = json!(session);
    }
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    body
}

#[tokio::test]
async fn a_bill_of_materials_question_is_answered_without_one_and_with_several() {
    let owner = owners().await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;
    for (question, answer) in [
        (
            "Stückliste von NM-MOTOR-48",
            "Für NM-MOTOR-48 gibt es keine freigegebene Stückliste.",
        ),
        (
            "What is NM-1000 made of?",
            "Several released revisions of NM-1000 apply. Name one in the question, for example NM-1000/A.",
        ),
        (
            "Stückliste NM-1000/B",
            "NM-1000/B besteht aus NM-MOTOR-48 Motor 48 V, NM-FRAME Frame.",
        ),
    ] {
        let body = ask(&gateway, question, None).await;
        assert_eq!(body["answer"], answer, "{body}");
    }
}

const TODAY: &str = "/v1/workspace/attention-today";
const COUNTS: &str = "/v1/procurement/order-purchase-orders/attention-today";
const BUYER: [&str; 1] = ["procurement.purchase-order.read"];

async fn today(gateway: &Gateway, path: &str, tenant: Uuid, organization: Uuid) -> (u16, Value) {
    get(
        gateway.addr,
        path,
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &tenant.to_string()),
            ("x-nabs-organization", &organization.to_string()),
        ],
    )
    .await
}

#[tokio::test]
async fn attention_today_uses_one_scoped_owner_read_for_each_entry_point() {
    let source = owner(vec![(
        COUNTS,
        200,
        json!({"overdue": 0, "unconfirmed": 501}),
    )])
    .await;
    let gateway = Gateway::start_with_config(&BUYER, config(&source), None).await;
    let (status, body) = today(&gateway, TODAY, TENANT, ORGANIZATION).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({"items": [
            {"key": "overdue_purchase_orders", "count": 0, "filter": {"overdue": true}},
            {"key": "unconfirmed_purchase_orders", "count": 501, "filter": {"unconfirmed": true}}
        ]})
    );
    assert_eq!(source.count(), 1);
    let read = &source.requests()[0];
    assert_eq!((read.method.as_str(), read.path.as_str()), ("GET", COUNTS));
    assert_eq!(read.headers["authorization"], BEARER);
    assert_eq!(read.headers["x-nabs-tenant"], TENANT.to_string());
    assert_eq!(
        read.headers["x-nabs-organization"],
        ORGANIZATION.to_string()
    );
}

#[tokio::test]
async fn what_is_to_do_today_is_the_persons_start_page() {
    let order = Uuid::from_u128(71);
    let source = owner(vec![
        (
            "/v1/procurement/order-purchase-orders?state=issued",
            200,
            json!({"items": [
                {"purchase_order_id": Uuid::from_u128(70), "purchase_order_number": "PO-00000008",
                 "state": "issued", "supplier": {"name": "Synthetic Supply"}, "confirmation": null,
                 "overdue": false, "due_date": "2099-01-01"},
                {"purchase_order_id": order, "purchase_order_number": "PO-00000007",
                 "state": "issued", "supplier": {"name": "Synthetic Supply"}, "confirmation": null,
                 "overdue": true, "due_date": "2026-01-02"}
            ], "next_cursor": null}),
        ),
        (
            "/v1/procurement/order-purchase-orders?state=partly_received",
            200,
            json!({"items": [], "next_cursor": null}),
        ),
    ])
    .await;
    let gateway = Gateway::start_with_config(&BUYER, config(&source), None).await;
    let answer = ask(&gateway, "Was steht heute an?", Some(SESSION)).await;
    assert_eq!(answer["source"], "deterministic");
    let text = answer["answer"].as_str().unwrap();
    assert!(
        text.starts_with(
            "Das steht heute an, das Wichtigste zuerst:\n\
             1. Bestellung PO-00000007 bei Synthetic Supply ist überfällig\n\
             2. Bestellung PO-00000008 ist von Synthetic Supply nicht bestätigt"
        ),
        "{text}"
    );
    // The number opens the purchase order.
    assert_eq!(answer["sources"][0]["label"], "PO-00000007", "{answer}");
    assert_eq!(answer["sources"][0]["id"], order.to_string());
    let answer = ask(&gateway, "What needs my attention today?", None).await;
    assert!(
        answer["answer"]
            .as_str()
            .unwrap()
            .contains("1. Purchase order PO-00000007 from Synthetic Supply is overdue"),
        "{answer}"
    );
}

#[tokio::test]
async fn attention_today_serves_a_burst_of_parallel_sessions() {
    // Several people with a few tabs each come back to the workspace at once.
    let source = serve(|_| {
        Reply::json(200, &json!({"overdue": 1, "unconfirmed": 2})).after(Duration::from_millis(150))
    })
    .await;
    let gateway = Gateway::start_with_config(&BUYER, config(&source), None).await;
    let reads = (0..12).map(|_| today(&gateway, TODAY, TENANT, ORGANIZATION));
    for (status, body) in futures_util::future::join_all(reads).await {
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(source.count(), 12);
}

#[tokio::test]
async fn attention_today_is_also_a_typed_model_tool() {
    let source = owner(vec![(COUNTS, 200, json!({"overdue": 2, "unconfirmed": 3}))]).await;
    let model = scripted(vec![
        tool("attention_today", &json!({})),
        done("2 purchase orders are overdue."),
    ])
    .await;
    let mut config = config(&source);
    config["model"] = Setup::new().model(model.addr);
    let gateway = Gateway::start_with_config(&BUYER, config, None).await;
    let (status, answer) = gateway
        .ask("Which buying tasks should I check first?")
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["source"], "model", "{answer}");
    assert_eq!(answer["result"]["query"]["tool"], "attention_today");
    assert_eq!(answer["result"]["rows"][0]["overdue_purchase_orders"], 2);
    assert_eq!(source.count(), 1);
    assert_eq!(source.requests()[0].path, COUNTS);
}

#[tokio::test]
async fn attention_today_rejects_foreign_scope_missing_grant_and_query_overrides() {
    let source = owner(Vec::new()).await;
    let denied = Gateway::start_with_config(&PERMISSIONS, config(&source), None).await;
    assert_eq!(today(&denied, TODAY, TENANT, ORGANIZATION).await.0, 403);
    let gateway = Gateway::start_with_config(&BUYER, config(&source), None).await;
    let other = Uuid::from_u128(77);
    assert_eq!(today(&gateway, TODAY, TENANT, other).await.0, 403);
    assert_eq!(today(&gateway, TODAY, other, ORGANIZATION).await.0, 403);
    let path = format!("{TODAY}?tenant_id={other}");
    assert_eq!(today(&gateway, &path, TENANT, ORGANIZATION).await.0, 400);
    assert_eq!(source.count(), 0);
}

#[tokio::test]
async fn attention_today_requires_a_configured_procurement_owner() {
    let source = owner(Vec::new()).await;
    let mut config = config(&source);
    config["procurement"] = Value::Null;
    let gateway = Gateway::start_with_config(&BUYER, config, None).await;
    assert_eq!(today(&gateway, TODAY, TENANT, ORGANIZATION).await.0, 503);
    assert_eq!(source.count(), 0);
}

#[tokio::test]
async fn attention_today_never_turns_denial_or_partial_data_into_counts() {
    for (status, response, expected) in [
        (401, json!({}), 401),
        (403, json!({}), 403),
        (404, json!({}), 503),
        (503, json!({}), 503),
        (200, json!({"overdue": 2}), 503),
        (200, json!({"overdue": 2, "unconfirmed": -1}), 503),
        (
            200,
            json!({"overdue": 2, "unconfirmed": 4, "truncated": true}),
            503,
        ),
    ] {
        let source = owner(vec![(COUNTS, status, response)]).await;
        let gateway = Gateway::start_with_config(&BUYER, config(&source), None).await;
        assert_eq!(
            today(&gateway, TODAY, TENANT, ORGANIZATION).await.0,
            expected
        );
    }
}

#[tokio::test]
async fn the_done_when_questions_are_answered_and_followed_up_without_a_model() {
    let owner = owners().await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;

    let reader = Gateway::start_with_config(
        &[
            "inventory.warehouse.read",
            "inventory.warehouse-stock.directory.read",
        ],
        config(&owner),
        None,
    )
    .await;
    let bins = ask(&reader, "Do we still have room in the warehouse?", None).await;
    assert_eq!(bins["result"]["query"]["tool"], "bin_usage");
    assert_eq!(
        bins["answer"],
        "Bins shown with room left: 1 of 2 with known capacity. No capacity set: 1."
    );

    let used = ask(
        &gateway,
        "Welche Artikel enthalten NM2-AUT-00003?",
        Some(SESSION),
    )
    .await;
    assert_eq!(used["kind"], "assistant_answer", "{used}");
    let answer = &used;
    assert_eq!(
        answer["answer"],
        "3 Artikel enthalten NM2-AUT-00003: NM-1000 Machine NM, NM-2000 Machine NM2, NM-3000 Machine NM3."
    );
    let result = &answer["result"];
    assert_eq!(result["kind"], "articles", "{answer}");
    assert_eq!(result["total"], 3);
    assert_eq!(result["query"]["service"], "master-data");
    assert_eq!(result["query"]["tool"], "bom_where_used");
    assert_eq!(
        result["query"]["arguments"],
        json!({"sku": "NM2-AUT-00003"})
    );

    let revisions = ask(&gateway, "Wo wird NM-FRAME verwendet?", None).await;
    assert_eq!(
        revisions["answer"], "1 Artikel enthält NM-FRAME: NM-1000 Machine NM.",
        "{revisions}"
    );

    let cheapest = ask(&gateway, "welcher ist der billigste?", Some(SESSION)).await;
    assert_eq!(
        cheapest["answer"], "Am günstigsten ist NM-2000 Machine NM2 mit 1.200,00 €/EA.",
        "{cheapest}"
    );

    // "Only those in stock" still narrows the list from the first question.
    let stocked = ask(&gateway, "nur die mit Bestand", Some(SESSION)).await;
    let answer = &stocked;
    assert_eq!(
        answer["answer"],
        "2 davon haben Bestand: NM-1000 Machine NM (2 Stück), NM-3000 Machine NM3 (5 Stück).",
        "{stocked}"
    );
    let rows = answer["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["on_hand"], each("5"));
    assert_eq!(rows[1]["sales_price"], eur("1800.00"));

    let prices = ask(
        &gateway,
        "Was kostet NM-MOTOR-48 bei welchem Lieferanten?",
        None,
    )
    .await;
    let answer = &prices;
    assert!(
        answer["answer"]
            .as_str()
            .unwrap()
            .starts_with("NM-MOTOR-48 Motor 48 V kostet bei Synthetic Motors 85,00 €/EA"),
        "{prices}"
    );
    assert_eq!(answer["result"]["kind"], "prices");

    // Without a conversation nothing is kept: a follow-up names what the assistant can do.
    let lost = ask(&gateway, "nur die mit Bestand", None).await;
    assert_eq!(lost["kind"], "clarification", "{lost}");
    assert_eq!(lost["reason"], "follow_up");
    assert_eq!(
        lost["examples"],
        json!(["Welche Artikel enthalten NM-1000?"]),
        "{lost}"
    );
}

#[tokio::test]
async fn dates_read_in_the_language_of_the_answer_and_a_sentence_ends_once() {
    let owner = owners().await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;
    for (question, answer) in [
        (
            "Was kommt morgen?",
            "Morgen fällig: NM-MOTOR-48 Motor 48 V: 4 Stück von Synthetic Motors S.r.l.",
        ),
        (
            "Wann kommen die Motoren?",
            "Noch offen: NM-MOTOR-48 Motor 48 V: 4 Stück von Synthetic Motors S.r.l. am 24.12.2026.",
        ),
        (
            "Überfällige Rechnungen",
            "Überfällige Rechnungen: 1. INV-00000004 · Synthetic Customer: 595,00 €, überfällig, \
             fällig am 22.12.2026.",
        ),
    ] {
        let body = ask(&gateway, question, None).await;
        assert_eq!(body["answer"], answer, "{body}");
    }
}

#[tokio::test]
async fn a_reached_limit_still_answers_with_the_last_owner_table() {
    let owner = owners().await;
    let read = || tool("bom_where_used", &json!({"sku": "NM2-AUT-00003"}));
    let model = scripted(vec![read(), read()]).await;
    let setup = Setup::new().limits(json!({"max_tool_calls": 1}));
    let mut config = config(&owner);
    config["model"] = setup.model(model.addr);
    let gateway = Gateway::start_with_config(&PERMISSIONS, config, None).await;
    let (status, body) = gateway
        .ask("In which machines do we use the automation part NM2-AUT-00003?")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["kind"], "assistant_answer", "{body}");
    assert_eq!(
        body["answer"],
        "I could not finish answering the question. The last result I read has 3 entries; \
         they are in the table."
    );
    assert_eq!(body["result"]["query"]["tool"], "bom_where_used");
    assert_eq!((model.count(), owner.count()), (2, 1));
}

#[tokio::test]
async fn the_model_runs_an_owner_tool_and_answers_with_its_typed_result() {
    let owner = owners().await;
    let model = scripted(vec![
        tool("bom_where_used", &json!({"sku": "NM2-AUT-00003"})),
        done("Three machines contain NM2-AUT-00003."),
    ])
    .await;
    let setup = Setup::new();
    let mut config = config(&owner);
    config["model"] = setup.model(model.addr);
    let gateway = Gateway::start_with_config(&PERMISSIONS, config, None).await;
    let goal = json!({"text": "In which machines do we use the automation part NM2-AUT-00003?",
                      "mode": "assistant_v1", "allow_model": true, "session_id": SESSION});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "model", "{body}");
    assert_eq!(body["answer"], "Three machines contain NM2-AUT-00003.");
    assert_eq!(body["result"]["query"]["tool"], "bom_where_used");
    assert_eq!(body["result"]["total"], 3);
    let request: Value = serde_json::from_str(&model.requests()[0].body).unwrap();
    let tools = request["tools"].to_string();
    // The model and follow-ups share the owner's article schema.
    for name in ["bom_where_used", "article_prices", "article_search"] {
        assert!(tools.contains(name), "{name}");
    }
    assert!(tools.contains("Synthetic article_search."), "{tools}");
}

#[tokio::test]
async fn my_tasks_come_from_the_owners_lists_with_the_callers_token() {
    let order = json!({
        "purchase_order_id": "00000000-0000-4000-8000-000000000011",
        "purchase_order_number": "PO-00000011",
        "state": "issued",
        "supplier": {"id": "00000000-0000-4000-8000-000000000099", "code": "S-1", "name": "Synthetic Parts"},
        "expected_date": "2999-01-01",
        "overdue": false,
        "confirmation": null
    });
    let source = owner(vec![
        (
            "/v1/procurement/order-purchase-orders?state=issued",
            200,
            json!({"items": [order], "next_cursor": null}),
        ),
        (
            "/v1/procurement/order-purchase-orders?state=partly_received",
            200,
            json!({"items": [], "next_cursor": null}),
        ),
        ("/v1/procurement/supplier-invoices", 403, json!({})),
    ])
    .await;
    let permissions = [
        "procurement.purchase-order.read",
        "procurement.purchase-order.confirmation.write",
        "procurement.supplier-invoice.read",
        "procurement.supplier-invoice.approve",
    ];
    let gateway = Gateway::start_with_config(&permissions, config(&source), None).await;
    let (status, body) = today(&gateway, "/v1/workspace/tasks", TENANT, ORGANIZATION).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["mine"].as_array().unwrap().len(), 1, "{body}");
    let item = &body["mine"][0];
    assert_eq!(item["kind"], "purchase-order-unconfirmed");
    assert_eq!(item["record"]["number"], "PO-00000011");
    assert_eq!(item["area"], "purchasing");
    assert_eq!(item["shared"], false);
    assert_eq!(body["unowned"], json!([]));
    assert_eq!(body["shared"], false);
    assert_eq!(body["me"], json!({"absent": false, "until": null}));
    // A denied list is not part of this person's work; it is not reported as missing.
    assert_eq!(body["incomplete"], json!([]));
    for read in source.requests() {
        assert_eq!(read.headers["authorization"], BEARER);
        assert_eq!(read.headers["x-nabs-tenant"], TENANT.to_string());
    }
    // Nothing to take over alone; without a store taking over is unavailable.
    let id = item["id"].as_str().unwrap();
    let (status, _) = super::support::exchange(
        gateway.addr,
        "POST",
        &format!("/v1/workspace/tasks/{id}/take-over"),
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &TENANT.to_string()),
            ("x-nabs-organization", &ORGANIZATION.to_string()),
        ],
        None,
    )
    .await;
    assert_eq!(status, 503);
    let (status, _) = today(&gateway, "/v1/workspace/tasks?x=1", TENANT, ORGANIZATION).await;
    assert_eq!(status, 400);
}

const SALES_OPEN: &str = "/v1/sales/invoices/open-items";
const SUPPLIER_OPEN: &str = "/v1/procurement/supplier-invoices/open-items";
const INVOICE_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const SUPPLIER_INVOICE_ID: &str = "00000000-0000-4000-8000-0000000000a2";

fn open_item(id: &str, number: &str, partner: &str, due: &str, days: u64, status: &str) -> Value {
    let amount = json!({"amount": "595.00", "currency": "EUR"});
    json!({"invoice_id": id, "direction": "receivable", "document_number": number,
           "partner_name": partner, "invoice_date": "2026-10-01", "due_date": due,
           "overdue_days": days, "total": amount, "open_amount": amount,
           "status": status})
}

async fn open_items() -> Mock {
    owner(vec![
        (
            SALES_OPEN,
            200,
            json!({"items": [open_item(INVOICE_ID, "INV-00000012", "Synthetic Customer",
                                       "2026-11-30", 1, "overdue")]}),
        ),
        (
            SUPPLIER_OPEN,
            200,
            json!({"items": [open_item(SUPPLIER_INVOICE_ID, "R-77", "Synthetic Supplier",
                                       "2026-12-01", 0, "open")]}),
        ),
    ])
    .await
}

#[tokio::test]
async fn what_is_overdue_reads_both_sides_the_caller_may_read() {
    let source = open_items().await;
    let gateway = Gateway::start_with_config(
        &[
            BUYER[0],
            "sales.invoice.read",
            "procurement.supplier-invoice.read",
        ],
        config(&source),
        None,
    )
    .await;
    let answer = ask(&gateway, "What is overdue?", None).await;
    assert_eq!(answer["source"], "deterministic", "{answer}");
    assert_eq!(answer["result"]["query"]["tool"], "overdue_items");
    assert_eq!(answer["result"]["query"]["service"], "registry");
    assert_eq!(answer["result"]["total"], 2);
    assert_eq!(answer["result"]["rows"][0]["kind"], "customer_invoice");
    assert_eq!(answer["result"]["rows"][1]["partner"], "Synthetic Supplier");
    assert_eq!(
        answer["answer"],
        "Overdue customer invoices: 1. INV-00000012 (Synthetic Customer, EUR 595.00, due \
         2026-11-30, 1 day overdue). Supplier invoices overdue or due within 7 days: 1. R-77 \
         (Synthetic Supplier, EUR 595.00, due 2026-12-01)."
    );
    assert_eq!(
        answer["sources"][0]["api"],
        format!("/v1/sales/invoices/{INVOICE_ID}")
    );
    assert_eq!(
        answer["sources"][1]["api"],
        format!("/v1/procurement/supplier-invoices/{SUPPLIER_INVOICE_ID}")
    );
    let reads = source.requests();
    assert_eq!(reads[0].path, format!("{SALES_OPEN}?overdue=true"));
    assert!(
        reads[1]
            .path
            .starts_with(&format!("{SUPPLIER_OPEN}?due_until="))
    );
    assert!(
        reads
            .iter()
            .all(|read| read.headers["authorization"] == BEARER)
    );

    // A buyer without Sales invoices reads only the supplier side; German in German.
    let buyer = Gateway::start_with_config(
        &[BUYER[0], "procurement.supplier-invoice.read"],
        config(&source),
        None,
    )
    .await;
    let answer = ask(&buyer, "Was ist überfällig?", None).await;
    assert_eq!(answer["result"]["total"], 1, "{answer}");
    assert!(
        answer["answer"]
            .as_str()
            .unwrap()
            .starts_with("Lieferantenrechnungen überfällig oder in 7 Tagen fällig: 1. R-77"),
        "{answer}"
    );
    assert_eq!(source.count(), 3);
    assert!(source.requests()[2].path.starts_with(SUPPLIER_OPEN));

    // Without either read the question is not offered and nothing is read.
    let other = Gateway::start_with_config(&BUYER, config(&source), None).await;
    let answer = ask(&other, "What is overdue?", None).await;
    assert_eq!(answer["kind"], "clarification", "{answer}");
    assert_eq!(source.count(), 3);
}

#[tokio::test]
async fn preparing_the_export_names_the_period_and_the_downloads_or_how_to_start() {
    let run = "00000000-0000-4000-8000-0000000000b1";
    let source = owner(vec![
        (
            "/v1/sales/invoice-exports",
            200,
            json!({"items": [{"id": run, "from": "2025-11-01", "to": "2025-11-30",
                              "created_at": "2025-12-02T09:30:00Z", "invoice_count": 14}]}),
        ),
        (
            "/v1/procurement/supplier-invoice-exports",
            200,
            json!({"items": []}),
        ),
    ])
    .await;
    let exporter = [
        BUYER[0],
        "sales.invoice.read",
        "sales.invoice.export",
        "procurement.supplier-invoice.read",
        "procurement.supplier-invoice.export",
    ];
    let gateway = Gateway::start_with_config(&exporter, config(&source), None).await;
    let answer = ask(&gateway, "Prepare the export for November 2025", None).await;
    assert_eq!(
        answer["result"]["query"]["tool"], "invoice_export",
        "{answer}"
    );
    assert_eq!(
        answer["result"]["query"]["arguments"],
        json!({"month": 11, "year": 2025})
    );
    assert_eq!(
        answer["answer"],
        format!(
            "Export for the tax advisor, 2025-11-01 to 2025-11-30. Customer invoices: exported \
             on 2025-12-02 (14 invoices); booking batch /v1/sales/invoice-exports/{run}/booking-batch, \
             documents /v1/sales/invoice-exports/{run}/archive. Supplier invoices: not exported \
             yet; start the export with POST /v1/procurement/supplier-invoice-exports."
        )
    );
    let reads: Vec<String> = source
        .requests()
        .into_iter()
        .map(|read| read.path)
        .collect();
    assert_eq!(
        reads,
        [
            "/v1/sales/invoice-exports?limit=50",
            "/v1/procurement/supplier-invoice-exports?limit=50"
        ]
    );

    // Without a year the latest November that has begun; the German sentence works too.
    let answer = ask(&gateway, "Bereite den Export für November vor", None).await;
    let year = answer["result"]["query"]["arguments"]["year"]
        .as_u64()
        .unwrap();
    assert!(year >= 2026, "{answer}");
    assert!(
        answer["answer"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Export für den Steuerberater, {year}-11-01 bis ")),
        "{answer}"
    );

    // Reading invoices is not enough to see or start an export.
    let reader = Gateway::start_with_config(
        &[
            BUYER[0],
            "sales.invoice.read",
            "procurement.supplier-invoice.read",
        ],
        config(&source),
        None,
    )
    .await;
    let answer = ask(&reader, "Prepare the export for November", None).await;
    assert_eq!(answer["kind"], "clarification", "{answer}");
    assert_eq!(source.count(), 4);
}

#[tokio::test]
async fn an_export_names_its_scope_and_size_and_only_the_count_is_read() {
    let source = serve(|request| {
        let path = request.path.as_str();
        if path.starts_with("/v1/manufacturing/explosions?sku=MCH-1002") {
            let revision = ["A", "B"]
                .into_iter()
                .find(|revision| path.contains(&format!("revision={revision}")));
            match revision {
                Some(revision) => Reply::json(200, &json!({"root": {"revision": revision}})),
                None => Reply::json(409, &json!({})),
            }
        } else if path.starts_with("/v1/manufacturing/boms?sku=MCH-1002") {
            Reply::json(
                200,
                &json!({"items": [{"revision": "A"}, {"revision": "B"}]}),
            )
        } else if path.starts_with("/v1/manufacturing/explosions?sku=MCH-1001") {
            Reply::json(200, &json!({"root": {"sku": "MCH-1001", "revision": "B"}}))
        } else if path.ends_with("&count=true") {
            Reply::rows(if path.contains("open=true") { 14 } else { 3 })
        } else {
            Reply::json(404, &json!({}))
        }
    })
    .await;
    let seller = [
        "sales.order.read",
        "procurement.purchase-order.read",
        "manufacturing.plan.read",
    ];
    let gateway = Gateway::start_with_config(&seller, config(&source), None).await;
    let answer = ask(&gateway, "Exportiere alle offenen Aufträge als Excel", None).await;
    assert_eq!(
        answer["answer"],
        "Aufträge, nur offene: 14 Zeilen als Excel. Lade die Datei hier herunter.",
        "{answer}"
    );
    assert_eq!(
        answer["result"]["rows"][0]["file"],
        "/v1/sales/order-directory/combined/export?open=true&format=xlsx"
    );
    let answer = ask(
        &gateway,
        "Gib mir die fehlenden Teile für 2 MCH-1001 als CSV",
        None,
    )
    .await;
    assert_eq!(
        answer["answer"],
        "Fehlende Teile für 2 × MCH-1001/B: 3 Zeilen als CSV. Lade die Datei hier herunter.",
        "{answer}"
    );
    assert_eq!(
        answer["result"]["rows"][0]["file"],
        "/v1/procurement/material-needs/export?sku=MCH-1001&product_revision=B&quantity=2&format=csv"
    );
    // Several valid revisions are one file each, to choose from.
    let answer = ask(&gateway, "Exportiere die Stückliste von MCH-1002", None).await;
    assert_eq!(
        answer["answer"],
        "Stückliste MCH-1002: Es gibt mehrere gültige Revisionen: MCH-1002/A (3 Zeilen), MCH-1002/B (3 Zeilen). Wähle die Excel-Datei.",
        "{answer}"
    );
    assert_eq!(
        answer["result"]["rows"][1]["file"],
        "/v1/manufacturing/explosions/export?sku=MCH-1002&revision=B&quantity=1&view=full&format=xlsx"
    );
    let exports: Vec<String> = source
        .requests()
        .into_iter()
        .map(|read| read.path)
        .filter(|path| path.contains("/export"))
        .collect();
    assert!(exports.iter().all(|path| path.ends_with("&count=true")));
    assert_eq!(exports.len(), 4);

    // Who may not read a list is not offered its export, and nothing is read.
    let reads = source.count();
    let answer = ask(&gateway, "Exportiere alle Rechnungen", None).await;
    assert_ne!(answer["kind"], "answer", "{answer}");
    let more = &source.requests()[reads..];
    assert!(!more.iter().any(|read| read.path.contains("/export")));
}

#[tokio::test]
async fn a_list_too_long_for_its_owner_is_said_in_plain_words() {
    let source = serve(|request| {
        let status = if request.path.starts_with("/v1/articles:catalog/export?") {
            422
        } else {
            404
        };
        Reply::json(status, &json!({}))
    })
    .await;
    let gateway =
        Gateway::start_with_config(&["master-data.article.read"], config(&source), None).await;
    for (question, says) in [
        (
            "Wie viele Artikel haben wir?",
            "Artikel: Das sind mehr als 10.000 Zeilen",
        ),
        (
            "Which articles are blocked?",
            "Articles: more than 10,000 rows",
        ),
    ] {
        let answer = ask(&gateway, question, None).await;
        let text = answer["answer"].as_str().unwrap_or_default();
        assert!(text.starts_with(says), "{answer}");
        assert!(answer["result"].is_null(), "{answer}");
    }
}
