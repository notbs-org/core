//! New records from a file and tags on many records, through the real gateway: the proposal
//! names what the file says, and only the confirmation writes, as the owners' own commands.
use super::support::{Reply, completion, exchange, model, serve};
use super::{BEARER, Gateway, ORGANIZATION, Setup, TENANT};
use serde_json::{Value, json};

const DOCUMENT_ID: &str = "00000000-0000-4000-8000-0000000000e1";
const ARTICLE_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const NEW_ID: &str = "00000000-0000-4000-8000-0000000000a9";
const SUPPLIER_ID: &str = "00000000-0000-4000-8000-0000000000b9";
const REQUEST_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const INVOICE_REQUEST_ID: &str = "00000000-0000-4000-8000-0000000000c2";
const PICTURE_ID: &str = "00000000-0000-4000-8000-0000000000e2";
const PERMISSIONS: [&str; 7] = [
    "master-data.article.read",
    "master-data.article.register",
    "master-data.partner.read",
    "master-data.tag.read",
    "master-data.tag.assign",
    "documents.document.read",
    "documents.version.read",
];
const QUOTATION: &str = "Beispielantriebe GmbH\nWerkstraße 5\n12345 Beispielstadt\n\
    Angebot 4711\nBezeichnung: Servoantrieb SA-200\nArtikelnummer: SA 200\n\
    Einzelpreis: 412,50 € je Stück\nLieferzeit: 3 Wochen\nNennleistung: 2 kW\n";
/// An invoice as its text comes out of a PDF: the sender first, then a table.
const INVOICE: &str = "Beispielantriebe GmbH\nWerkstraße 5\n12345 Beispielstadt\n\
    Rechnung 202600017\nPos Artikel Bezeichnung Menge Preis Gesamt\n\
    1 LS-B16 Leitungsschutzschalter B16 4 Stk 12,50 € 50,00 €\n\
    2 KL-25 Reihenklemme grau 100 Stk 0,85 € 85,00 €\nVersand 6,90 €\n";

fn owners() -> impl Fn(&super::support::Seen) -> Reply + Send + Sync + 'static {
    |seen| {
        let body: Value = serde_json::from_str(&seen.body).unwrap_or(Value::Null);
        let (status, answer) = match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", path) if path == format!("/v1/documents/{DOCUMENT_ID}/text") => (
                200,
                json!({"title": "Angebot Beispielantriebe", "file_name": "angebot.pdf",
                       "text": QUOTATION}),
            ),
            ("GET", path) if path == format!("/v1/documents/{DOCUMENT_ID}") => {
                (200, json!({"id": DOCUMENT_ID, "revision": 4}))
            }
            ("GET", path) if path == format!("/v1/documents/{PICTURE_ID}") => {
                (200, json!({"id": PICTURE_ID, "revision": 1}))
            }
            ("GET", path) if path == format!("/v1/documents/assistant/requests/{REQUEST_ID}") => (
                200,
                json!({"subject": "Lege Artikel SM-48 Servomotor an", "text": "",
                       "from": "boss@example.test",
                       "attachments_text": [{"file_name": "servo.jpg", "media_type": "image/jpeg",
                                             "text": null, "document_id": PICTURE_ID}]}),
            ),
            ("GET", path)
                if path == format!("/v1/documents/assistant/requests/{INVOICE_REQUEST_ID}") =>
            {
                (
                    200,
                    json!({"subject": "Fwd: Rechnung 202600017",
                           "text": "Bitte die Artikel anlegen\n\nVon: rechnung@example.test\nRechnung anbei",
                           "from": "boss@example.test",
                           "attachments_text": [{"file_name": "rechnung.pdf",
                                                 "media_type": "application/pdf",
                                                 "text": INVOICE, "document_id": DOCUMENT_ID}]}),
                )
            }
            ("GET", "/v1/tags") => (
                200,
                json!({"items": [{"name": "Antrieb", "color": "blue"},
                                 {"name": "Pumpe", "color": null}]}),
            ),
            // The attribute of the file stands on the second page.
            ("GET", "/v1/classification/attributes?limit=50") => (
                200,
                json!({"items": [{"name": "Farbe"}], "next_after": ARTICLE_ID}),
            ),
            ("GET", path) if path.starts_with("/v1/classification/attributes?limit=50&after=") => (
                200,
                json!({"items": [{"name": "Nennleistung", "constraint": {"type": "text"}}],
                       "next_after": null}),
            ),
            ("GET", path) if path.starts_with("/v1/partners?role=customer") => (
                200,
                json!({"items": [{"code": "K-10001"}, {"code": "K-10009"}, {"code": "KL-30004"}],
                       "next_after": null}),
            ),
            ("POST", "/v1/partners:search") => (
                200,
                json!({"matches": [{"id": SUPPLIER_ID, "code": "L-10001",
                    "name": "Beispielantriebe GmbH", "roles": ["supplier"]}], "truncated": false}),
            ),
            ("POST", "/v1/articles:search") if body["query"] == "Servoantriebe" => (
                200,
                json!({"matches": [
                    {"article_id": ARTICLE_ID, "sku": "SA-100", "name": "Servoantrieb SA-100"}],
                    "truncated": false}),
            ),
            ("POST", "/v1/articles:search") => (200, json!({"matches": [], "truncated": false})),
            ("POST", "/v1/articles:register") => (
                201,
                json!({"id": NEW_ID, "sku": body["sku"], "name": body["name"], "revision": 1}),
            ),
            ("POST", path) if path.ends_with("/set-commercial") || path.ends_with(":tag") => {
                (200, json!({"ok": true}))
            }
            ("POST", path) if path.ends_with("/links") => (200, json!({"ok": true})),
            _ => (404, json!({})),
        };
        Reply::json(status, &answer)
    }
}

fn config(owner: &super::support::Mock) -> Value {
    json!({"master_data": owner.addr, "inventory": owner.addr, "documents": owner.addr})
}

async fn confirm(gateway: &Gateway, path: &str) -> (u16, Value) {
    let (tenant, organization) = (TENANT.to_string(), ORGANIZATION.to_string());
    exchange(
        gateway.addr,
        "POST",
        path,
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &tenant),
            ("x-nabs-organization", &organization),
        ],
        None,
    )
    .await
}

fn writes(owner: &super::support::Mock) -> Vec<(String, Value)> {
    owner
        .requests()
        .into_iter()
        .filter(|seen| {
            seen.method == "POST" && !seen.path.ends_with(":search")
                || seen.path.ends_with("/links")
        })
        .map(|seen| {
            (
                seen.path,
                serde_json::from_str(&seen.body).unwrap_or(Value::Null),
            )
        })
        .collect()
}

#[tokio::test]
async fn without_the_right_to_purchase_prices_the_price_in_the_file_is_left_out() {
    let owner = serve(owners()).await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;
    let goal = json!({"text": "Leg damit einen Artikel an", "mode": "assistant_v1",
                      "allow_model": false, "document_id": DOCUMENT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.contains("Einkaufspreise nicht sehen oder setzen"),
        "{answer}"
    );
    let commercial = &body["proposal"]["details"]["commercial"];
    assert!(commercial.get("purchase_price").is_none(), "{commercial}");
    assert_eq!(commercial["preferred_supplier"]["lead_time_days"], 21);
}

#[tokio::test]
async fn a_supplier_quotation_becomes_an_article_with_price_supplier_tags_and_its_file() {
    let owner = serve(owners()).await;
    let mut permissions = PERMISSIONS.to_vec();
    permissions.push("master-data.purchase-price.read");
    let gateway = Gateway::start_with_config(&permissions, config(&owner), None).await;
    let goal = json!({"text": "Leg damit einen Artikel an", "mode": "assistant_v1",
                      "allow_model": false, "document_id": DOCUMENT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.contains("Artikel SA-200 „Servoantrieb SA-200“ als Entwurf anlegen"),
        "{answer}"
    );
    assert!(
        answer.contains("Einkaufspreis 412,50 € je Stück"),
        "{answer}"
    );
    assert!(
        answer.contains("L-10001 (Beispielantriebe GmbH) mit 21 Tagen Lieferzeit"),
        "{answer}"
    );
    assert!(
        answer.contains("Merkmale in der Datei: Nennleistung 2 kW"),
        "{answer}"
    );
    assert!(answer.contains("Vorgeschlagene Tags: Antrieb"), "{answer}");
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "article_registration");
    assert_eq!(proposal["details"]["tags"], json!(["Antrieb"]));
    assert_eq!(
        proposal["details"]["commercial"],
        json!({"kind": "bought_in_part",
               "purchase_price": {"amount": "412.5", "currency": "EUR",
                                  "per": {"value": "1", "unit": "EA"}},
               "preferred_supplier": {"partner_id": SUPPLIER_ID, "lead_time_days": 21,
                                      "supplier_article_number": "SA 200"}})
    );
    // Proposing only reads.
    assert!(writes(&owner).is_empty(), "{:?}", writes(&owner));

    let (status, result) = confirm(&gateway, proposal["confirm"].as_str().unwrap()).await;
    assert_eq!(status, 201, "{result}");
    assert!(result["result"].get("incomplete").is_none(), "{result}");
    let written = writes(&owner);
    let paths: Vec<&str> = written.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/articles:register".to_owned(),
            format!("/v1/articles/{NEW_ID}/set-commercial"),
            "/v1/articles:tag".to_owned(),
            format!("/v1/documents/{DOCUMENT_ID}/links"),
        ]
    );
    assert_eq!(written[1].1["expected_revision"], 1);
    assert_eq!(written[2].1, json!({"ids": [NEW_ID], "add": ["Antrieb"]}));
    assert_eq!(
        written[3].1,
        json!({"expected_revision": 4, "reference": {"kind": "article", "id": NEW_ID}})
    );
}

#[tokio::test]
async fn a_mailed_picture_is_filed_at_the_article_made_with_it() {
    let owner = serve(owners()).await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;
    let goal = json!({"text": "Mail an den Assistenten", "mode": "assistant_v1",
                      "allow_model": false, "request_id": REQUEST_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "article_registration", "{body}");
    assert_eq!(
        proposal["details"]["source"],
        json!({"kind": "document", "id": PICTURE_ID, "label": "Lege Artikel SM-48 Servomotor an"})
    );
    assert!(writes(&owner).is_empty());
    let (status, result) = confirm(&gateway, proposal["confirm"].as_str().unwrap()).await;
    assert_eq!(status, 201, "{result}");
    let written = writes(&owner);
    assert_eq!(
        written.last(),
        Some(&(
            format!("/v1/documents/{PICTURE_ID}/links"),
            json!({"expected_revision": 1, "reference": {"kind": "article", "id": NEW_ID}})
        ))
    );
}

#[tokio::test]
async fn a_new_customer_continues_the_most_used_numbering() {
    let owner = serve(owners()).await;
    let gateway = Gateway::start_with_config(
        &["master-data.partner.read", "master-data.partner.register"],
        config(&owner),
        None,
    )
    .await;
    let goal = json!({"text": "Lege Kunde Muster GmbH an", "mode": "assistant_v1",
                      "allow_model": false});
    let (_, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(
        body["proposal"]["request"]["body"]["code"], "K-10010",
        "{body}"
    );
}

#[tokio::test]
async fn records_found_by_words_are_tagged_only_after_confirmation() {
    let owner = serve(owners()).await;
    let gateway = Gateway::start_with_config(&PERMISSIONS, config(&owner), None).await;
    let goal = json!({"text": "Tagge die Servoantriebe mit #antrieb", "mode": "assistant_v1",
                      "allow_model": false});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "1 mit „Antrieb“ taggen: SA-100 (Servoantrieb SA-100)."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "record_tagging");
    assert_eq!(proposal["permission"], "master-data.tag.assign");
    assert_eq!(proposal["request"]["path"], "/v1/articles:tag");
    assert_eq!(
        proposal["request"]["body"],
        json!({"ids": [ARTICLE_ID], "add": ["Antrieb"]})
    );
    assert_eq!(proposal["details"]["new_tag"], false);
    assert!(writes(&owner).is_empty());
    let (status, _) = confirm(&gateway, proposal["confirm"].as_str().unwrap()).await;
    assert_eq!(status, 200);
    assert_eq!(writes(&owner).len(), 1);

    // A tag nobody used yet is named as new.
    let goal = json!({"text": "Tagge die Servoantriebe mit #Servo", "mode": "assistant_v1",
                      "allow_model": false});
    let (_, body) = gateway.send(TENANT, &goal).await;
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("„Servo“ steht nicht in der Tag-Liste"),
        "{body}"
    );
}

#[tokio::test]
async fn a_contact_without_an_address_is_named_for_later() {
    let owner = serve(owners()).await;
    let gateway = Gateway::start_with_config(
        &["master-data.partner.read", "master-data.partner.register"],
        config(&owner),
        None,
    )
    .await;
    let goal = json!({"text": "Lege Kunde Muster GmbH info@muster.example an",
                      "mode": "assistant_v1", "allow_model": false});
    let (_, body) = gateway.send(TENANT, &goal).await;
    let answer = body["answer"].as_str().unwrap_or_default();
    assert!(
        answer.contains(
            "Die Adresse und den Kontakt info@muster.example trägst du nach dem Bestätigen am \
             Partner nach"
        ),
        "{body}"
    );
    assert_eq!(body["proposal"]["request"]["body"]["name"], "Muster GmbH");
}

#[tokio::test]
async fn a_new_company_address_is_saved_with_the_rest_of_the_profile() {
    const PROFILE: &str = "/v1/company-profile";
    let details = json!({
        "legal_name": "Example Machines GmbH", "vat_id": "DE123456789",
        "contact_lines": ["info@example.test"],
    });
    let mut stored = details.clone();
    stored["id"] = json!(NEW_ID);
    stored["revision"] = json!(3);
    stored["updated_at"] = json!("2026-12-01T08:00:00Z");
    stored["updated_by"] = json!(NEW_ID);
    stored["address"] = json!({"street": "Beispielweg 12", "postal_code": "70173",
                               "city": "Stuttgart", "country": "DE"});
    stored["logo"] = json!({"document_id": DOCUMENT_ID, "version": 2, "media_type": "image/png",
                            "width": 300, "height": 90, "sha256": "0".repeat(64)});
    let owner = serve(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET" | "PUT", PROFILE) => Reply::json(200, &stored),
            _ => Reply::json(404, &json!({})),
        },
    )
    .await;
    let goal = json!({"text": "Unsere Adresse ist jetzt Musterstraße 5, 01067 Dresden.",
                      "mode": "assistant_v1", "allow_model": false});
    let reader = Gateway::start_with_config(
        &[
            "master-data.article.read",
            "master-data.company-profile.read",
        ],
        config(&owner),
        None,
    )
    .await;
    let (_, body) = reader.send(TENANT, &goal).await;
    assert!(body.get("proposal").is_none(), "{body}");
    assert_eq!(
        body["missing_permissions"],
        json!(["master-data.company-profile.write"])
    );

    let gateway = Gateway::start_with_config(
        &[
            "master-data.company-profile.read",
            "master-data.company-profile.write",
        ],
        config(&owner),
        None,
    )
    .await;
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Firmenadresse von Beispielweg 12, 70173 Stuttgart auf Musterstraße 5, 01067 Dresden \
         ändern. Neue Belege zeigen die neue Adresse; der Rest des Firmenprofils bleibt."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "company_profile");
    assert_eq!(proposal["request"]["method"], "PUT");
    let mut wanted = details;
    wanted["expected_revision"] = json!(3);
    wanted["address"] = json!({"street": "Musterstraße 5", "postal_code": "01067",
                               "city": "Dresden", "country": "DE"});
    wanted["logo"] = json!({"document_id": DOCUMENT_ID, "version": 2});
    assert_eq!(proposal["request"]["body"], wanted);
    assert!(owner.requests().iter().all(|seen| seen.method == "GET"));

    let (status, body) = confirm(&gateway, proposal["confirm"].as_str().unwrap()).await;
    assert_eq!(status, 200, "{body}");
    let sent = owner.requests().pop().unwrap();
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("PUT", PROFILE));
    assert_eq!(serde_json::from_str::<Value>(&sent.body).unwrap(), wanted);
}

#[tokio::test]
async fn an_uploaded_picture_becomes_the_company_logo_and_is_filed_there() {
    const PROFILE: &str = "/v1/company-profile";
    let details = json!({
        "legal_name": "Example Machines GmbH", "contact_lines": ["info@example.test"],
        "address": {"street": "Beispielweg 12", "postal_code": "70173",
                    "city": "Stuttgart", "country": "DE"},
    });
    let mut stored = details.clone();
    stored["id"] = json!(NEW_ID);
    stored["revision"] = json!(3);
    stored["updated_at"] = json!("2026-12-01T08:00:00Z");
    stored["updated_by"] = json!(NEW_ID);
    let file = format!("/v1/documents/{DOCUMENT_ID}");
    let owner = serve(move |seen| {
        let (method, path) = (seen.method.as_str(), seen.path.as_str());
        match (method, path.strip_prefix(&file)) {
            ("GET", Some("/text")) => Reply::json(
                200,
                &json!({"document_id": DOCUMENT_ID, "version": 2, "title": "logo",
                        "file_name": "logo.png", "media_type": "image/png", "text": null,
                        "truncated": false}),
            ),
            ("GET", Some("")) => Reply::json(200, &json!({"revision": 4})),
            ("POST", Some("/links")) => Reply::json(200, &json!({})),
            ("GET" | "PUT", None) if path == PROFILE => Reply::json(200, &stored),
            _ => Reply::json(404, &json!({})),
        }
    })
    .await;
    let config = json!({"master_data": owner.addr, "inventory": owner.addr,
                        "documents": owner.addr});
    let gateway = Gateway::start_with_config(
        &[
            "master-data.company-profile.read",
            "master-data.company-profile.write",
        ],
        config,
        None,
    )
    .await;
    let mut goal =
        json!({"text": "Das ist unser neues Logo", "mode": "assistant_v1", "allow_model": false});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("proposal").is_none(), "{body}");
    assert_eq!(
        body["answer"],
        "Häng das Logo als PNG-, JPEG- oder SVG-Datei an und frag noch einmal."
    );

    goal["document_id"] = json!(DOCUMENT_ID);
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "logo.png als Firmenlogo verwenden. Neue Belege zeigen das neue Logo; der Rest des \
         Firmenprofils bleibt."
    );
    let mut wanted = details;
    wanted["expected_revision"] = json!(3);
    wanted["logo"] = json!({"document_id": DOCUMENT_ID, "version": 2});
    assert_eq!(body["proposal"]["request"]["body"], wanted);
    assert!(owner.requests().iter().all(|seen| seen.method == "GET"));

    let (status, body) = confirm(&gateway, body["proposal"]["confirm"].as_str().unwrap()).await;
    assert_eq!(status, 200, "{body}");
    let sent: Vec<_> = owner
        .requests()
        .into_iter()
        .filter(|seen| seen.method != "GET")
        .map(|seen| {
            (
                seen.path,
                serde_json::from_str::<Value>(&seen.body).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (PROFILE.to_owned(), wanted),
            (
                format!("/v1/documents/{DOCUMENT_ID}/links"),
                json!({"expected_revision": 4,
                       "reference": {"kind": "company-profile", "id": NEW_ID}}),
            ),
        ]
    );
}

#[tokio::test]
async fn an_inquiry_of_an_unknown_company_becomes_a_draft_without_a_customer() {
    let owner = serve(|seen| {
        let (status, answer) = match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", path) if path == format!("/v1/documents/{DOCUMENT_ID}/text") => (
                200,
                json!({"title": "Anfrage", "file_name": "anfrage.txt",
                       "text": "Neukunde Beispiel AG\n\nAnfrage\nBitte senden Sie uns ein Angebot für:\n5 x NM-1000\n"}),
            ),
            ("POST", "/v1/partners:search") => (200, json!({"matches": [], "truncated": false})),
            ("POST", "/v1/articles:search") => (
                200,
                json!({"matches": [{"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Motor"}],
                       "truncated": false}),
            ),
            ("GET", path) if path.starts_with("/v1/articles:find-by-sku") => (
                200,
                json!({"id": ARTICLE_ID, "sku": "NM-1000", "name": "Motor", "commercial": {
                    "sales_price": {"amount": "10", "currency": "EUR",
                                    "per": {"value": "1", "unit": "EA"}}}}),
            ),
            _ => (404, json!({})),
        };
        Reply::json(status, &answer)
    })
    .await;
    let mut permissions = PERMISSIONS.to_vec();
    permissions.push("sales.quotation.draft.write");
    let config = json!({"master_data": owner.addr, "inventory": owner.addr,
                        "documents": owner.addr, "sales": owner.addr});
    let gateway = Gateway::start_with_config(&permissions, config, None).await;
    let goal = json!({"text": "Mach daraus ein Angebot", "mode": "assistant_v1",
                      "allow_model": false, "document_id": DOCUMENT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let offer = &body["proposal"]["request"]["body"]["offer"];
    assert_eq!(offer["subject"], "Anfrage Neukunde Beispiel AG", "{body}");
    assert!(offer.get("customer_id").is_none(), "{offer}");
    assert_eq!(offer["lines"][0]["sku"], "NM-1000");
    let answer = body["answer"].as_str().unwrap();
    assert!(answer.contains("noch ohne Kunden"), "{answer}");
}

#[tokio::test]
async fn the_articles_of_a_mailed_invoice_are_read_by_the_model() {
    let owner = serve(owners()).await;
    let read = r#"{"supplier":"Beispielantriebe GmbH","articles":[
        {"name":"Leitungsschutzschalter B16","number":"LS-B16","price":"12,50 €","unit":"Stk"},
        {"name":"Reihenklemme grau","number":"KL-25","price":"0,85 €","unit":"Stk"}]}"#;
    let model = model(vec![completion(read, None)]).await;
    let mut config = config(&owner);
    config["model"] = Setup::new().model(model.addr);
    let mut permissions = PERMISSIONS.to_vec();
    permissions.push("master-data.purchase-price.read");
    let gateway = Gateway::start_with_config(&permissions, config, None).await;
    let goal = |allow: bool| {
        json!({"text": "Fwd: Rechnung 202600017", "mode": "assistant_v1", "allow_model": allow,
               "request_id": INVOICE_REQUEST_ID})
    };
    let (status, body) = gateway.send(TENANT, &goal(true)).await;
    assert_eq!(status, 200, "{body}");
    let answer = body["answer"].as_str().unwrap();
    for part in [
        "Register article LS-B16 \"Leitungsschutzschalter B16\" as a draft",
        "purchase price EUR 12.50 per piece",
        "Also in the file: KL-25 (Reihenklemme grau)",
    ] {
        assert!(answer.contains(part), "{part}: {answer}");
    }
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "article_registration");
    assert_eq!(
        proposal["details"]["source"],
        json!({"kind": "document", "id": DOCUMENT_ID, "label": "Fwd: Rechnung 202600017"})
    );
    assert!(writes(&owner).is_empty());
    // The model gets the person's own words and the file, not the mail below them.
    let sent = &model.requests()[0].body;
    assert!(sent.contains("Bitte die Artikel anlegen"), "{sent}");
    assert!(!sent.contains("Rechnung anbei"), "{sent}");

    // Without a model the sender's name is not taken for an article.
    let (_, body) = gateway.send(TENANT, &goal(false)).await;
    let answer = body["answer"].as_str().unwrap();
    assert!(!answer.contains("\"Beispielantriebe GmbH\""), "{answer}");
    assert!(body.get("proposal").is_none_or(Value::is_null), "{body}");
}
