//! Questions of a working day through the real gateway, in German and English and as
//! follow-ups: whether parts of an order are reserved, when an article comes, whether some
//! packages can be shipped, the last invoice, the difference of a supplier invoice, revenue
//! per customer and which supplier to call. No model answers them.
use super::support::{Mock, Reply, serve};
use super::{Gateway, Setup, TENANT, done, scripted, tool};
use serde_json::{Value, json};

const SESSION: &str = "00000000-0000-4000-8000-0000000000e7";
const ORDER_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const ASSEMBLY_ID: &str = "00000000-0000-4000-8000-0000000000b1";
const GRANTS: [&str; 9] = [
    "sales.order.read",
    "sales.invoice.read",
    "procurement.purchase-order.read",
    "procurement.supplier-invoice.read",
    "inventory.reservation.read",
    "inventory.warehouse-stock.directory.read",
    "master-data.article.read",
    "master-data.partner.read",
    "manufacturing.assembly.read",
];

fn each(value: &str) -> Value {
    json!({"value": value, "unit": "EA"})
}

fn eur(amount: &str) -> Value {
    json!({"amount": amount, "currency": "EUR"})
}

fn spec(name: &str, parameters: &[(&str, &str)], columns: &[(&str, &str)]) -> Value {
    let parameters: Vec<Value> = parameters
        .iter()
        .map(|(name, kind)| {
            let mut parameter =
                json!({"name": name, "description": "Given.", "type": kind, "required": false});
            if *kind == "integer" {
                parameter["maximum"] = json!(50);
            }
            if *name == "period" {
                parameter["choices"] = json!(["this_year", "last_year"]);
            }
            parameter
        })
        .collect();
    let columns: Vec<Value> = columns
        .iter()
        .map(|(key, kind)| json!({"key": key, "label": key, "type": kind}))
        .collect();
    json!({"name": name, "description": format!("Synthetic {name}."), "permission": if name == "article_search" { "master-data.article.read" } else { "synthetic.read" },
           "kind": "rows", "parameters": parameters, "columns": columns})
}

/// Each owner offers its own tools, as the real ones do.
fn specs() -> Vec<Value> {
    vec![
        spec(
            "article_search",
            &[
                ("skus", "texts"),
                ("name_contains", "text"),
                ("text", "text"),
                ("limit", "integer"),
            ],
            &[("sku", "text"), ("name", "text")],
        ),
        spec(
            "article_stock",
            &[("skus", "texts")],
            &[
                ("sku", "text"),
                ("on_hand", "quantity"),
                ("available", "quantity"),
            ],
        ),
        spec(
            "open_po_lines",
            &[("text", "text"), ("limit", "integer")],
            &[
                ("sku", "text"),
                ("name", "text"),
                ("open_quantity", "quantity"),
                ("supplier", "text"),
                ("due_date", "date"),
                ("date_basis", "text"),
            ],
        ),
        spec(
            "supplier_invoice_by_number",
            &[("number", "text")],
            &[
                ("invoice_number", "text"),
                ("supplier", "text"),
                ("purchase_order_number", "text"),
                ("deviations", "text"),
                ("net_difference", "money"),
                ("price_differences", "text"),
            ],
        ),
        spec(
            "open_invoices",
            &[("customer", "text")],
            &[("invoice_number", "text"), ("remaining", "money")],
        ),
        spec(
            "top_customers",
            &[],
            &[("customer", "text"), ("order_value", "money")],
        ),
        spec(
            "top_customers_by_revenue",
            &[("period", "choice")],
            &[("customer", "text"), ("revenue", "money")],
        ),
    ]
}

/// Article number and name of everything Master Data knows here.
const ARTICLES: &[(&str, &str)] = &[
    ("BG-4002", "Antriebseinheit"),
    ("PRT-3170", "Magnetventil 24 V"),
    ("PRT-3007", "Lagerbock"),
    ("PRT-9000", "Druckregler"),
    ("CW-BUCH", "Campingwahnsinn"),
    ("CW-DISPLAY", "Thekendisplay"),
];

fn rows(tool: &str, arguments: &Value) -> Vec<Value> {
    let asked = |key: &str| arguments[key].as_str().unwrap_or_default().to_lowercase();
    match tool {
        "article_search" => ARTICLES
            .iter()
            .filter(|(sku, name)| match arguments["skus"].as_array() {
                Some(skus) => skus.contains(&json!(sku)),
                None => name.to_lowercase().contains(&asked("name_contains")),
            })
            .map(|(sku, name)| json!({"sku": sku, "name": name}))
            .collect(),
        "article_stock" => vec![
            json!({"sku": "CW-BUCH", "on_hand": each("25"), "available": each("25")}),
            json!({"sku": "CW-DISPLAY", "on_hand": each("3"), "available": each("2")}),
        ],
        "open_po_lines" => [
            ("PRT-3170", "Magnetventil 24 V", "4"),
            ("PRT-3171", "Magnetventil 12 V", "2"),
        ]
        .iter()
        .filter(|(_, name, _)| name.to_lowercase().contains(&asked("text")))
        .map(|(sku, name, open)| {
            json!({"sku": sku, "name": name, "open_quantity": each(open),
                   "supplier": "Synthetic Valves", "due_date": "2027-02-18",
                   "date_basis": "confirmed"})
        })
        .collect(),
        "supplier_invoice_by_number" if asked("number") == "4712" => vec![json!({
            "invoice_number": "4712", "supplier": "Synthetic Valves",
            "purchase_order_number": "PO-00000030", "deviations": "Price differs",
            "net_difference": eur("89.75"), "price_differences": "PRT-3170: 25 × 3.59 = 89.75"})],
        "open_invoices" => {
            vec![json!({"invoice_number": "INV-00000002", "remaining": eur("50.00")})]
        }
        "top_customers" => vec![json!({"customer": "Zarwenko", "order_value": eur("900.00")})],
        "top_customers_by_revenue" => vec![
            json!({"customer": "Zarwenko", "revenue": eur("1200.50")}),
            json!({"customer": "Pelmenta", "revenue": eur("80.00")}),
        ],
        _ => Vec::new(),
    }
}

fn late(number: &str, supplier: (&str, &str), sku: &str) -> Value {
    json!({"purchase_order_id": ASSEMBLY_ID, "purchase_order_number": number, "state": "issued",
           "supplier": {"id": supplier.0, "code": "L-1", "name": supplier.1},
           "due_date": "2026-12-01", "due_date_source": "expected", "overdue": true,
           "lines": [{"sku": sku, "name": "Part", "quantity": each("5"), "received": each("1")}]})
}

fn stage() -> Value {
    json!({"stages": [{"id": "shipment", "key": "sales-order.stage.shipment", "text": "Shipment"}],
           "incomplete": [], "item": {
               "record": {"kind": "sales-order", "id": ORDER_ID, "number": "SO-00000015"},
               "stage": "shipment", "severity": "ok", "reasons": [],
               "next_step": {"key": "sales-order.next.ship", "params": {},
                             "text": "Ship the order: every part is there"}}})
}

/// `reserved` of the four valves the assembly of the order needs.
async fn owners(reserved: &'static str) -> Mock {
    serve(move |seen| {
        let path = seen.path.as_str();
        if path == "/v1/assistant/tools" {
            return Reply::json(200, &json!({"tools": specs()}));
        }
        if let Some(tool) = path.strip_prefix("/v1/assistant/tools/") {
            let mut arguments: Value = serde_json::from_str(&seen.body).unwrap();
            let rows = rows(tool, &arguments);
            if tool.starts_with("top_customers") {
                arguments["from"] = json!("2026-01-01");
                arguments["until"] = json!("2026-12-24");
            }
            let spec = specs().into_iter().find(|spec| spec["name"] == tool).unwrap();
            return Reply::json(
                200,
                &json!({"kind": "rows", "columns": spec["columns"], "total": rows.len(),
                        "rows": rows, "query": {"tool": tool, "arguments": arguments}}),
            );
        }
        let missing = if reserved == "4" { "0" } else { "4" };
        let body = if path.starts_with("/v1/sales/order-directory/combined?") {
            json!({"items": [{"kind": "legacy", "order_number": "SO-00000015", "order": {
                "id": ORDER_ID, "status": "confirmed", "revision": 1,
                "lines": [{"id": ASSEMBLY_ID, "sku": "MCH-1", "name": "Maschine", "quantity": each("1")}],
                "fulfillment": {"status": "not_shipped", "shipments": [], "lines": []}}}],
                "next_after": null})
        } else if path.ends_with("/availability") {
            json!({"sales_order_id": ORDER_ID, "blocked": false, "parts": [
                {"sku": "BG-4002", "product_revision": "A", "needed": each("2"), "reserved": each("2"),
                 "drafted": each("0"), "ordered": each("0"), "missing": each("0")},
                {"sku": "PRT-3170", "product_revision": null, "needed": each("4"),
                 "reserved": each(reserved), "drafted": each("0"), "ordered": each(missing),
                 "missing": each("0")}]})
        } else if path.contains("order-purchase-orders?overdue=true") {
            let valves = ("00000000-0000-4000-8000-0000000000d1", "Synthetic Valves");
            let steel = ("00000000-0000-4000-8000-0000000000d2", "Synthetic Steel");
            json!({"items": [late("PO-00000003", steel, "PRT-1"), late("PO-00000004", valves, "PRT-2"),
                             late("PO-00000005", valves, "PRT-3")], "next_cursor": null})
        } else if path.starts_with("/v1/procurement/order-purchase-orders?") {
            json!({"items": [{
                "purchase_order_id": ASSEMBLY_ID, "purchase_order_number": "PO-00000030",
                "sales_order_id": ORDER_ID, "state": "issued",
                "supplier": {"id": ASSEMBLY_ID, "code": "L-1", "name": "Synthetic Valves"},
                "expected_date": "2026-12-30", "due_date": "2027-02-18",
                "due_date_source": "confirmed", "overdue": false,
                "lines": [{"sku": "PRT-3170", "name": "Magnetventil 24 V", "quantity": each("4"),
                           "received": each("0"), "due_date": "2027-02-18"}]}], "next_cursor": null})
        } else if path.starts_with("/v1/sales/stage/") {
            stage()
        } else if path.starts_with("/v1/manufacturing/assembly-orders?") {
            json!({"items": [{"id": ASSEMBLY_ID, "assembly_order_number": "AO-00000001",
                "sales_order_number": "SO-00000015", "state": "open", "sku": "MCH-1",
                "bom_revision": "A", "quantity": each("2"), "completed": each("0"), "open": each("2")}],
                "next_cursor": null})
        } else if path.starts_with("/v1/inventory/assembly-orders/") {
            json!({"assembly_order_id": ASSEMBLY_ID, "components": [{"sku": "PRT-3170",
                "per_unit": each("2"), "reserved": each("2"), "outstanding": each("2")}]})
        } else if path.starts_with("/v1/partners/export?") {
            json!({"total": 1, "sums": [], "columns": [
                {"key": "code", "label": "Code", "type": "text"},
                {"key": "name", "label": "Name", "type": "text"}],
                "rows": [{"code": "K-10001", "name": "Zarwenko"}]})
        } else if path.starts_with("/v1/sales/invoices/export?") {
            if path.contains("unpaid=true") {
                return Reply::json(200, &json!({"total": 0, "sums": [], "columns": [], "rows": []}));
            }
            assert!(path.contains("contains=Zarwenko") && path.contains("first=newest"), "{path}");
            let invoice = |number: &str, customer: &str, remaining: &str| {
                json!({"number": number, "customer": customer, "number_3": "2026-12-20",
                       "due": "2027-01-19", "total": eur("100.00"), "total_2": eur("119.00"),
                       "remaining": eur(remaining), "status": "Bezahlt"})
            };
            json!({"total": 3, "sums": [], "columns": [
                {"key": "number", "label": "Rechnung", "type": "text"}],
                "rows": [invoice("INV-00000006", "Zarwenko Nord", "119.00"),
                         invoice("INV-00000005", "Zarwenko", "0.00"),
                         invoice("INV-00000002", "Zarwenko", "50.00")]})
        } else {
            return Reply::json(404, &json!({"title": "Not Found", "status": 404}));
        };
        Reply::json(200, &body)
    })
    .await
}

fn config(owner: &Mock) -> Value {
    json!({"master_data": owner.addr, "inventory": owner.addr, "procurement": owner.addr,
           "sales": owner.addr, "manufacturing": owner.addr})
}

async fn start(owner: &Mock) -> Gateway {
    Gateway::start_with_config(&GRANTS, config(owner), None).await
}

/// The exact answer in the conversation, which no model gave.
async fn answer(gateway: &Gateway, text: &str) -> String {
    let goal = json!({"text": text, "mode": "assistant_v1", "allow_model": false,
                      "session_id": SESSION});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{text}: {body}");
    assert_eq!(body["source"], "deterministic", "{text}: {body}");
    body["answer"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn parts_of_an_order_are_reserved_or_not_and_the_supplier_promised_a_day() {
    let german = "Nein, davon ist für Auftrag SO-00000015 noch nichts reserviert. \
                  PRT-3170 Magnetventil 24 V: 4 Stück benötigt, 0 reserviert, 4 fehlen; \
                  4 bestellt mit PO-00000030 bei Synthetic Valves, vom Lieferanten bestätigt \
                  für den 18.02.2027.";
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    for text in [
        "Prüfe für SO-00000015, ob die Ventile bereits reserviert sind. Ohne Buchung.",
        "Sind die Ventile für SO-15 reserviert?",
        "Ist PRT-3170 bei SO-00000015 reserviert und was hat der Lieferant zugesagt?",
        // The conversation is about the order now.
        "ob die Ventile reserviert sind",
    ] {
        assert_eq!(answer(&gateway, text).await, german, "{text}");
    }
    assert_eq!(
        answer(&gateway, "Is PRT-3170 reserved for order 15?").await,
        "No, nothing of this is reserved for order SO-00000015 yet. PRT-3170 Magnetventil 24 V: \
         4 pcs needed, 0 reserved, 4 missing; 4 on order with PO-00000030 from Synthetic Valves, \
         the supplier confirmed 2027-02-18."
    );
    let none = answer(&gateway, "Sind die Motoren für SO-00000015 reserviert?").await;
    assert_eq!(
        none,
        "Kein offenes Teil von Auftrag SO-00000015 passt zu „Motoren“. Seine Teile: \
         BG-4002 A Antriebseinheit, PRT-3170 Magnetventil 24 V."
    );
    for (reserved, start_de) in [
        ("1", "Nur teilweise: Für Auftrag SO-00000015"),
        (
            "4",
            "Ja, das ist für Auftrag SO-00000015 vollständig reserviert.",
        ),
    ] {
        let owner = owners(reserved).await;
        let gateway = start(&owner).await;
        let said = answer(&gateway, "Sind die Ventile für SO-00000015 reserviert?").await;
        assert!(said.starts_with(start_de), "{said}");
    }
}

#[tokio::test]
async fn a_plural_finds_what_is_on_order_and_names_articles_that_are_not() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    assert_eq!(
        answer(&gateway, "Wann kommen die Magnetventile?").await,
        "Noch offen: PRT-3170 Magnetventil 24 V: 4 Stück von Synthetic Valves am 18.02.2027 \
         (bestätigt); PRT-3171 Magnetventil 12 V: 2 Stück von Synthetic Valves am 18.02.2027 \
         (bestätigt)."
    );
    assert_eq!(
        answer(&gateway, "Wann kommen die Druckregler?").await,
        "Zu „druckregler“ ist nichts bestellt. Artikel dieses Namens (1): PRT-9000 Druckregler."
    );
    assert_eq!(
        answer(&gateway, "When do the Lagerbocks arrive?").await,
        "Nothing is on order for “lagerbocks”. Articles of that name (1): PRT-3007 Lagerbock."
    );
}

#[tokio::test]
async fn packages_are_calculated_and_corrected() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    assert_eq!(
        answer(
            &gateway,
            "Können wir drei Pakete mit je zehn CW-BUCH und einem CW-DISPLAY verschicken?"
        )
        .await,
        "Nein, der freie Bestand reicht nicht für 3 Pakete. CW-BUCH: 30 benötigt, 25 frei, \
         5 fehlen; CW-DISPLAY: 3 benötigt, 2 frei (von 3 auf Lager), 1 fehlen. Jetzt möglich \
         sind vollständige Pakete: 2."
    );
    assert_eq!(
        answer(&gateway, "Korrektur: nur zwei Pakete.").await,
        "Ja, der freie Bestand reicht für 2 Pakete. CW-BUCH: 20 benötigt, 25 frei, 5 bleiben \
         übrig; CW-DISPLAY: 2 benötigt, 2 frei (von 3 auf Lager), 0 bleiben übrig."
    );
    let english = answer(
        &gateway,
        "Can we ship one package with ten CW-BUCH and one CW-DISPLAY each?",
    )
    .await;
    assert!(
        english.starts_with("Yes, the free stock is enough for 1 package. CW-BUCH: 10 needed"),
        "{english}"
    );
    assert_eq!(
        answer(&gateway, "Reicht es für zwei Pakete mit je 3 CW-NIX?").await,
        "Es gibt keinen Artikel CW-NIX; ich habe nichts berechnet."
    );
}

#[tokio::test]
async fn a_remark_and_a_follow_up_keep_the_question_about_an_assembly_order() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    let said = "Montageauftrag AO-00000001 für Auftrag SO-00000015: 0 von 2 × MCH-1 A fertig. \
                Die reservierten Komponenten reichen jetzt für 1 von 2 offenen. Es fehlen noch: \
                2 PRT-3170.";
    for text in [
        "Kann ich ein Stück fertigmelden? (AO-00000001) Bitte nur prüfen.",
        "Kann ich davon schon ein Stück fertigmelden?",
        "Kann ich davon schon ein Stück fertigmelden? Nur hier im Chat.",
    ] {
        assert_eq!(answer(&gateway, text).await, said, "{text}");
    }
}

#[tokio::test]
async fn the_last_invoice_is_the_one_issued_last_paid_or_not() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    answer(&gateway, "Offene Rechnungen von K-10001").await;
    assert_eq!(
        answer(&gateway, "Ich meine nur die letzte Rechnung: noch offen?").await,
        "Geprüft: die zuletzt an Zarwenko ausgestellte Rechnung, ob bezahlt oder nicht. \
         INV-00000005 vom 20.12.2026 über 119,00 €: bezahlt, nichts mehr offen. Ältere \
         Rechnungen, die noch offen sind: INV-00000002."
    );
    assert_eq!(
        answer(&gateway, "Is the last invoice of K-10001 paid?").await,
        "Checked: the last invoice issued to Zarwenko, paid or not. INV-00000005 of 2026-12-20 \
         over EUR 119.00: paid, nothing is open. Older invoices still open: INV-00000002."
    );
}

#[tokio::test]
async fn the_difference_of_a_supplier_invoice_is_an_amount() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    assert_eq!(
        answer(&gateway, "Wie hoch ist die Nettodifferenz zu 4712?").await,
        "Lieferantenrechnung 4712 von Synthetic Valves: Nettodifferenz zu PO-00000030 89,75 € \
         (PRT-3170: 25 × 3,59 = 89,75)."
    );
    assert_eq!(
        answer(&gateway, "What is the net difference of invoice 4712?").await,
        "Supplier invoice 4712 from Synthetic Valves: net difference to PO-00000030 EUR 89.75 \
         (PRT-3170: 25 × 3.59 = 89.75)."
    );
}

#[tokio::test]
async fn customers_rank_by_revenue_or_order_value_and_the_answer_says_which() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    for (text, said) in [
        (
            "Top Kunden nach Umsatz",
            "Nach fakturiertem Umsatz (netto, vom 01.01.2026 bis 24.12.2026 ausgestellte \
             Rechnungen abzüglich Stornos): 1. Zarwenko 1.200,50 €, 2. Pelmenta 80,00 €.",
        ),
        (
            "Top customers by revenue",
            "By invoiced revenue (net, invoices issued from 2026-01-01 to 2026-12-24, less \
             cancelled ones): 1. Zarwenko EUR 1,200.50, 2. Pelmenta EUR 80.00.",
        ),
        (
            "Wer sind unsere besten Kunden?",
            "Nach Auftragswert (netto, vom 01.01.2026 bis 24.12.2026 bestätigte Aufträge, nicht \
             fakturierter Umsatz): 1. Zarwenko 900,00 €.",
        ),
    ] {
        assert_eq!(answer(&gateway, text).await, said, "{text}");
    }
}

#[tokio::test]
async fn late_purchase_orders_are_grouped_by_the_supplier_to_call() {
    let owner = owners("0").await;
    let gateway = start(&owner).await;
    assert_eq!(
        answer(
            &gateway,
            "Bei welchem Lieferanten kann ich mit einem Anruf gleich zwei überfällige \
             Bestellungen klären? Gib mir einen Spickzettel fürs Telefon."
        )
        .await,
        "Bei einem Lieferanten klärst du mit einem Anruf mehrere überfällige Bestellungen. \
         Synthetic Valves (2): PO-00000004, fällig 01.12.2026, offen 4 Stück PRT-2; PO-00000005, \
         fällig 01.12.2026, offen 4 Stück PRT-3. Synthetic Steel (1): PO-00000003, fällig \
         01.12.2026, offen 4 Stück PRT-1."
    );
    let english = answer(&gateway, "Which suppliers have overdue purchase orders?").await;
    assert!(
        english.starts_with("One call settles several late purchase orders at one supplier. Synthetic Valves (2): PO-00000004, due 2026-12-01, open 4 pcs PRT-2;"),
        "{english}"
    );
}

#[tokio::test]
async fn a_german_reader_gets_a_sentence_for_an_unproven_answer() {
    let owner = owners("0").await;
    let model = scripted(vec![
        tool("sales_order_by_number", &json!({"order_number": "15"})),
        done("Der Auftrag SO-00000015 hat 777 Teile."),
        done("Es sind 777 Teile."),
        done("777 Teile."),
    ])
    .await;
    let setup = Setup::new();
    let mut config = config(&owner);
    config["model"] = setup.model(model.addr);
    let gateway = Gateway::start_with_config(&GRANTS, config, None).await;
    let (_, body) = gateway
        .ask("Erzähl mir bitte etwas über den Auftrag 15, was denkst du?")
        .await;
    assert_eq!(body["grounding"], "withheld", "{body}");
    let said = body["answer"].as_str().unwrap();
    assert!(
        said.starts_with("Nicht alles davon steht in euren Daten, bitte prüfen: 777."),
        "{said}"
    );
}

/// The list of many articles and the detail of one are two tools; neither hides the other.
#[tokio::test]
async fn the_stock_of_many_articles_is_one_call_and_one_article_has_its_detail() {
    let owner = owners("0").await;
    let model = scripted(vec![done("Ja.")]).await;
    let setup = Setup::new();
    let mut config = config(&owner);
    config["model"] = setup.model(model.addr);
    let gateway = Gateway::start_with_config(&GRANTS, config, None).await;
    gateway
        .send(
            TENANT,
            &json!({"text": "Haben wir Motoren auf Lager?", "mode": "assistant_v1",
                    "allow_model": true, "session_id": SESSION}),
        )
        .await;
    let request: Value = serde_json::from_str(&model.requests()[0].body).unwrap();
    let parameters = |name: &str| {
        let tool = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == name);
        tool.unwrap_or_else(|| panic!("{name}"))["function"]["parameters"]["properties"].clone()
    };
    assert!(parameters("article_stock")["skus"].is_object());
    assert!(parameters("article_stock_detail")["sku"].is_object());
}
