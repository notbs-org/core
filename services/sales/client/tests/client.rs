use nabs_sales::{
    Client, ConfirmOrder, ConvertQuotation, CreateDraft, DIRECTORY_PATH, DirectoryFilter,
    DirectoryQuery, Error, Method, ORDERS_PATH, Order, OrderNumber, OrderState, QUOTATIONS_PATH,
    QuotationNumber, QuotationQuery, Request, Response, SalesResponse, Scope, ScopedTransport,
    ValidationError,
};
use serde_json::{Value, json};
use std::num::NonZeroU32;
use uuid::Uuid;

const ORDER: Uuid = Uuid::from_u128(10);
const CUSTOMER: Uuid = Uuid::from_u128(20);
const LINE: Uuid = Uuid::from_u128(30);
const EVENT: Uuid = Uuid::from_u128(40);
const SCOPE: Scope = Scope {
    tenant_id: Uuid::from_u128(1),
    organization_id: Uuid::from_u128(2),
};
const NUMBER: &str = "SO-00000001";
const QUOTE: Uuid = Uuid::from_u128(60);
const SQ: &str = "SQ-00000001";

fn draft(id: Uuid) -> Value {
    let address =
        json!({"street":"Fixture 1","postal_code":"00000","city":"Example","country":"DE"});
    json!({
        "id": id, "status": "draft", "revision": 1, "created_at": "2026-12-11T09:00:00Z",
        "customer": {"id":CUSTOMER, "revision":5, "code":"CUS-FIXTURE", "name":"Fixture",
            "profile": {"contact":"Fixture", "payment_days":30, "currency":"EUR", "language":"de",
                "address":address, "delivery_address":address}},
        "line":{"id":LINE, "sku":"SKU-1", "product_revision":"A", "name":"Fixture part",
            "unit":"EA", "pieces":"10", "unit_price":"100.01"},
        "currency":"EUR", "total":"1000.10"
    })
}

fn confirmed() -> Value {
    let mut order = draft(ORDER);
    order["status"] = json!("confirmed");
    order["revision"] = json!(2);
    order["confirmed_at"] = json!("2026-12-11T10:00:00.123Z");
    order["confirmation_event_id"] = json!(EVENT);
    order
}

fn reply(status: u16, body: Value, headers: &[&[u8]]) -> SalesResponse {
    SalesResponse {
        response: Response {
            status,
            location: None,
            body: serde_json::to_vec(&body).unwrap(),
        },
        order_number_headers: headers.iter().map(|value| value.to_vec()).collect(),
    }
}

fn confirm_command() -> ConfirmOrder {
    ConfirmOrder {
        command_id: Uuid::from_u128(50),
        expected_revision: NonZeroU32::MIN,
    }
}

fn converted() -> Value {
    let mut order = confirmed();
    order["source_quotation"] = json!({"id":QUOTE,"quotation_number":SQ,"accepted_revision":3});
    order
}

fn quotation(id: Uuid) -> Value {
    let order = draft(ORDER);
    json!({
        "id":id,"status":"accepted","revision":4,
        "created_at":"2026-12-11T09:00:00Z","updated_at":"2026-12-11T10:01:00Z",
        "offer":{
            "customer":order["customer"],"line":order["line"],"currency":"EUR","total":"1000.10"
        },
        "quotation_number":SQ,"issued_at":"2026-12-11T09:30:00Z","issued_by":CUSTOMER,
        "valid_until":"2026-12-12T00:00:00Z","issued_revision":2,
        "decision":{"outcome":"accepted","decided_at":"2026-12-11T10:00:00Z","recorded_by":CUSTOMER,"revision":3},
        "conversion":{"order_id":ORDER,"converted_at":"2026-12-11T10:01:00Z","converted_by":CUSTOMER}
    })
}

#[test]
fn uncertain_conversion_sends_once_and_can_read_back_or_replay_the_same_command() {
    let body = json!({"expected_revision":3,"command_id":EVENT,"order_id":ORDER});
    let command: ConvertQuotation = serde_json::from_value(body.clone()).unwrap();
    let mut statuses = [Err("lost reply"), Ok(200)].into_iter();
    let mut client = Client::new(SCOPE, |scope, request| {
        assert_eq!(scope, SCOPE);
        match request.method {
            Method::Post => {
                assert_eq!(
                    request.path,
                    format!("{QUOTATIONS_PATH}/{QUOTE}/conversion")
                );
                assert_eq!(request.body.as_ref(), Some(&body));
                Ok::<_, &str>(reply(statuses.next().unwrap()?, converted(), &[]))
            }
            Method::Get if request.path == format!("{QUOTATIONS_PATH}/{QUOTE}") => {
                Ok(reply(200, quotation(QUOTE), &[]))
            }
            Method::Get => {
                assert_eq!(request.path, format!("{ORDERS_PATH}/{ORDER}"));
                let mut order = confirmed();
                order["source_quotation"] = converted()["source_quotation"].clone();
                Ok(reply(200, order, &[]))
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });
    assert!(matches!(
        client.convert_quotation(QUOTE, &command),
        Err(Error::Transport(_))
    ));
    let quote = client.quotation(QUOTE).unwrap();
    assert_eq!(serde_json::to_value(&quote).unwrap(), quotation(QUOTE));
    let nabs_sales::QuotationState::Accepted {
        conversion: Some(conversion),
        ..
    } = quote.state
    else {
        panic!("missing conversion evidence");
    };
    let current = client.order(conversion.order_id).unwrap();
    assert!(matches!(current.state, OrderState::Confirmed { .. }));
    let replay = client.convert_quotation(QUOTE, &command).unwrap();
    assert_eq!(replay.source_quotation, current.source_quotation);
    assert_eq!(serde_json::to_value(replay).unwrap(), converted());
    assert!(statuses.next().is_none());
}

#[test]
fn rejects_conversion_replies_without_matching_draft_and_source() {
    let command: ConvertQuotation =
        serde_json::from_value(json!({"expected_revision":3,"command_id":EVENT,"order_id":ORDER}))
            .unwrap();
    let mut wrong_source = converted();
    wrong_source["source_quotation"]["accepted_revision"] = json!(4);
    let mut malformed_source = converted();
    malformed_source["source_quotation"]["quotation_number"] = json!("SO-00000001");
    for (response, headers) in [
        (draft(ORDER), vec![]),
        (wrong_source, vec![]),
        (malformed_source, vec![]),
    ] {
        let mut client = Client::new(SCOPE, |_, _| {
            Ok::<_, ()>(reply(201, response.clone(), &headers))
        });
        assert!(matches!(
            client.convert_quotation(QUOTE, &command),
            Err(Error::InvalidResponse)
        ));
    }
}

#[test]
fn quotation_pages_bind_scope_and_exclusive_uuid_cursor() {
    let query = QuotationQuery::new(Some(1)).unwrap();
    let mut calls = 0;
    let mut client = Client::new(SCOPE, |_, request| {
        assert_eq!(request.method, Method::Get);
        assert_eq!(request.path, QUOTATIONS_PATH);
        calls += 1;
        if calls == 1 {
            assert_eq!(request.query, Some(json!({"limit":1})));
            return Ok::<_, ()>(reply(
                200,
                json!({"items":[quotation(QUOTE)],"next_after":QUOTE}),
                &[],
            ));
        }
        assert_eq!(request.query, Some(json!({"limit":1,"after":QUOTE})));
        Ok(reply(
            200,
            json!({"items":[quotation(QUOTE)],"next_after":null}),
            &[],
        ))
    });
    let page = client.quotations(&query).unwrap();
    assert_eq!(page.next_after(), Some(QUOTE));
    let mut foreign = Client::new(
        Scope {
            organization_id: CUSTOMER,
            ..SCOPE
        },
        |_, _| -> Result<SalesResponse, ()> { panic!("a foreign page must not send") },
    );
    assert!(matches!(
        foreign.next_quotation_page(&page),
        Err(Error::InvalidInput(ValidationError::Scope))
    ));
    assert!(matches!(
        client.next_quotation_page(&page),
        Err(Error::InvalidResponse)
    ));
    assert!(QuotationQuery::new(Some(51)).is_err());
}

#[test]
fn rejects_inconsistent_decision_evidence_and_invalid_sq_numbers() {
    let mut invalid = quotation(QUOTE);
    invalid["decision"]["outcome"] = json!("declined");
    let mut client = Client::new(SCOPE, |_, _| Ok::<_, ()>(reply(200, invalid.clone(), &[])));
    assert!(matches!(
        client.quotation(QUOTE),
        Err(Error::InvalidResponse)
    ));
    for number in [NUMBER, "SQ-00000000", "SQ-000000001", "SQ-00000001\n"] {
        assert!(number.parse::<QuotationNumber>().is_err(), "{number:?}");
    }
    assert_eq!(
        "SQ-100000000".parse::<QuotationNumber>().unwrap().as_str(),
        "SQ-100000000"
    );
}

#[test]
fn create_replay_uses_the_same_body_and_preserves_exact_snapshot() {
    let body = json!({"id":ORDER,"customer_id":CUSTOMER,"sku":"SKU-1","product_revision":"A","pieces":"10"});
    let command: CreateDraft = serde_json::from_value(body.clone()).unwrap();
    let mut statuses = [201, 200].into_iter();
    let mut transport = ScopedTransport::with_requests(SCOPE, |scope, request: Request| {
        assert_eq!(scope, SCOPE);
        assert_eq!(scope.headers()[0].1, SCOPE.tenant_id.to_string());
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.path, ORDERS_PATH);
        assert!(request.query.is_none());
        assert_eq!(request.body.as_ref(), Some(&body));
        Ok::<_, ()>(reply(statuses.next().unwrap(), draft(ORDER), &[]))
    });
    let mut client = Client::with_transport(&mut transport);
    let first = client.create_draft(&command).unwrap();
    assert_eq!(client.create_draft(&command).unwrap(), first);
    assert_eq!(first.state, OrderState::Draft);
    assert_eq!(first.line.unit_price.as_str(), "100.01");
    assert_eq!(first.total.as_str(), "1000.10");
    assert_eq!(serde_json::to_value(first).unwrap(), draft(ORDER));
}

#[test]
fn confirm_sends_once_on_uncertain_result_and_preserves_header_and_event_on_replay() {
    let mut calls = 0;
    let command = confirm_command();
    let confirm_body = json!({"command_id":command.command_id,"expected_revision":1});
    let mut client = Client::new(SCOPE, |scope, request| {
        assert_eq!(scope, SCOPE);
        assert_eq!(request.path, format!("{ORDERS_PATH}/{ORDER}/confirmation"));
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.body.as_ref(), Some(&confirm_body));
        calls += 1;
        if calls == 1 {
            return Err("unavailable reply");
        }
        Ok(reply(200, confirmed(), &[NUMBER.as_bytes()]))
    });
    assert!(matches!(
        client.confirm(ORDER, &command),
        Err(Error::Transport(_))
    ));
    let result = client.confirm(ORDER, &command).unwrap();
    assert_eq!(result.order_number.unwrap().as_str(), NUMBER);
    assert_eq!(
        result.order.state,
        OrderState::Confirmed {
            confirmed_at: "2026-12-11T10:00:00.123Z".into(),
            confirmation_event_id: EVENT,
        }
    );
    assert_eq!(serde_json::to_value(result.order).unwrap(), confirmed());
    assert_eq!(calls, 2);
}

#[test]
fn rejects_invalid_confirmation_responses_and_supports_legacy_header_absence() {
    for (body, headers) in [
        (draft(ORDER), vec![]),
        (confirmed(), vec![b"SO-00000000".as_slice()]),
        (confirmed(), vec![b"\xff".as_slice()]),
        (confirmed(), vec![NUMBER.as_bytes(), NUMBER.as_bytes()]),
        (confirmed(), vec![b"SO-00000001, SO-00000002".as_slice()]),
    ] {
        let mut client = Client::new(SCOPE, |_, _| {
            Ok::<_, ()>(reply(200, body.clone(), &headers))
        });
        assert!(matches!(
            client.confirm(ORDER, &confirm_command()),
            Err(Error::InvalidResponse)
        ));
    }
    let mut client = Client::new(SCOPE, |_, _| Ok::<_, ()>(reply(200, confirmed(), &[])));
    assert!(
        client
            .confirm(ORDER, &confirm_command())
            .unwrap()
            .order_number
            .is_none()
    );
    assert!(matches!(
        client.confirm(LINE, &confirm_command()),
        Err(Error::InvalidResponse)
    ));
    assert!(matches!(client.order(LINE), Err(Error::InvalidResponse)));
}

#[test]
fn directory_holds_filter_scope_and_exclusive_position() {
    let mut queries = [
        json!({"customer_code":"CUS-FIXTURE","limit":1}),
        json!({"customer_code":"CUS-FIXTURE","limit":1,"after":ORDER}),
    ]
    .into_iter();
    let mut pages = [
        json!({"items":[{"order":confirmed(),"order_number":NUMBER}], "next_after":ORDER}),
        json!({"items":[{"order":draft(LINE),"order_number":null}], "next_after":null}),
    ]
    .into_iter();
    let mut client = Client::new(SCOPE, |scope, request| {
        assert_eq!(scope, SCOPE);
        assert_eq!(request.method, Method::Get);
        assert_eq!(request.path, DIRECTORY_PATH);
        assert!(request.body.is_none());
        assert_eq!(request.query, queries.next());
        Ok::<_, ()>(reply(200, pages.next().unwrap(), &[]))
    });
    let query = DirectoryQuery::new(
        Some(DirectoryFilter::CustomerCode("CUS-FIXTURE".into())),
        Some(1),
    )
    .unwrap();
    let page = client.directory(&query).unwrap();
    assert_eq!(
        page.items()[0].order_number.as_ref().unwrap().as_str(),
        NUMBER
    );
    assert_eq!(page.next_after(), Some(ORDER));

    let mut foreign = Client::new(
        Scope {
            organization_id: LINE,
            ..SCOPE
        },
        |_, _| -> Result<_, ()> { panic!("different scope must not be sent") },
    );
    assert!(matches!(
        foreign.next_page(&page),
        Err(Error::InvalidInput(ValidationError::Scope))
    ));
    let page = client.next_page(&page).unwrap().unwrap();
    assert_eq!(page.items()[0].order.state, OrderState::Draft);
    assert_eq!(page.items()[0].order_number, None);
    assert!(client.next_page(&page).unwrap().is_none());
}

#[test]
fn rejects_malformed_filtered_pages() {
    let entry = json!({"order":draft(ORDER),"order_number":null});
    let second = json!({"order":draft(LINE),"order_number":null});
    let query = DirectoryQuery::new(Some(DirectoryFilter::Sku("SKU-1".into())), Some(2)).unwrap();
    for body in [
        json!({"items":[entry]}),
        json!({"items":[{"order":draft(ORDER)}],"next_after":null}),
        json!({"items":[{"order":draft(ORDER),"order_number":NUMBER}],"next_after":null}),
        json!({"items":[entry,entry],"next_after":null}),
        json!({"items":[second,entry],"next_after":null}),
        json!({"items":[entry,second],"next_after":ORDER}),
        json!({"items":[entry],"next_after":ORDER}),
        json!({"items":[],"next_after":Uuid::nil()}),
        json!({"items":[entry,second,second],"next_after":null}),
        json!({"items":[entry,{"order": { "line": null },"order_number":null}], "next_after":null}),
    ] {
        let mut client = Client::new(SCOPE, |_, _| Ok::<_, ()>(reply(200, body.clone(), &[])));
        assert!(matches!(
            client.directory(&query),
            Err(Error::InvalidResponse)
        ));
    }
    let body = json!({"items":[entry],"next_after":null});
    let mut client = Client::new(SCOPE, |_, _| Ok::<_, ()>(reply(200, body.clone(), &[])));
    let wrong = DirectoryQuery::new(Some(DirectoryFilter::Sku("WRONG".into())), None).unwrap();
    assert!(matches!(
        client.directory(&wrong),
        Err(Error::InvalidResponse)
    ));
}

#[test]
fn rejects_nonadvancing_continuation_and_accepts_explicit_legacy_number_absence() {
    let body = json!({"items":[{"order":confirmed(),"order_number":null}],"next_after":ORDER});
    let mut client = Client::new(SCOPE, |_, _| Ok::<_, ()>(reply(200, body.clone(), &[])));
    let page = client
        .directory(&DirectoryQuery::new(None, Some(1)).unwrap())
        .unwrap();
    assert_eq!(page.items()[0].order_number, None);
    assert!(matches!(
        page.items()[0].order.state,
        OrderState::Confirmed { .. }
    ));
    assert!(matches!(
        client.next_page(&page),
        Err(Error::InvalidResponse)
    ));
}

#[test]
fn rejects_bad_inputs_and_snapshot_shape() {
    for invalid in [
        "SO-00000000",
        "SO-000000001",
        "so-00000001",
        "SO-00000001\n",
        "SO-12345678901234567890",
    ] {
        assert!(invalid.parse::<OrderNumber>().is_err(), "{invalid:?}");
    }
    for number in [
        NUMBER,
        "SO-99999999",
        "SO-100000000",
        "SO-9223372036854775807",
    ] {
        assert_eq!(number.parse::<OrderNumber>().unwrap().as_str(), number);
    }
    assert!(DirectoryQuery::new(None, Some(51)).is_err());
    assert!(DirectoryQuery::new(Some(DirectoryFilter::Sku("sku-1".into())), None).is_err());
    assert!(
        DirectoryQuery::new(Some(DirectoryFilter::CustomerCode("A".repeat(33))), None).is_err()
    );
    assert!(DirectoryQuery::new(Some(DirectoryFilter::OrderId(Uuid::nil())), None).is_err());

    let mut client = Client::new(
        Scope {
            tenant_id: Uuid::nil(),
            ..SCOPE
        },
        |_, _| -> Result<_, ()> { panic!("invalid scope must not be sent") },
    );
    assert!(matches!(
        client.order(ORDER),
        Err(Error::InvalidInput(ValidationError::Scope))
    ));
    assert!(matches!(
        client.order(Uuid::nil()),
        Err(Error::InvalidInput(ValidationError::Id))
    ));

    for (name, value) in [
        ("revision", json!(0)),
        ("confirmed_at", Value::Null),
        ("confirmation_event_id", json!(EVENT)),
        ("created_at", json!("2026-02-31T09:00:00Z")),
        ("total", json!(1000.10)),
        ("total", json!("1000.1")),
        ("total", json!("01000.10")),
        ("currency", json!("USD")),
    ] {
        let mut order = draft(ORDER);
        order[name] = value;
        assert!(serde_json::from_value::<Order>(order).is_err(), "{name}");
    }
}

#[test]
fn status_mapping_does_not_decode_or_log_owner_errors() {
    for (status, expected) in [
        (400, Error::MalformedRequest),
        (401, Error::Unauthorized),
        (403, Error::Forbidden),
        (404, Error::NotFound),
        (409, Error::Conflict),
        (413, Error::PayloadTooLarge),
        (415, Error::UnsupportedMediaType),
        (422, Error::Ineligible),
        (503, Error::Unavailable),
        (201, Error::UnexpectedStatus(201)),
        (500, Error::UnexpectedStatus(500)),
    ] {
        let expected: Error<()> = expected;
        let mut client = Client::new(SCOPE, |_, _| {
            Ok::<_, ()>(SalesResponse {
                response: Response {
                    status,
                    location: None,
                    body: b"synthetic sensitive text".to_vec(),
                },
                order_number_headers: vec![],
            })
        });
        let error = client.confirm(ORDER, &confirm_command()).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected)
        );
        assert_eq!(error.to_string(), expected.to_string());
    }
}
