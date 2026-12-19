use nabs_owner_http::{ResponseMetadata, ResponseWithMetadata};
use nabs_sales::{
    AsyncClient, AsyncScopedTransport, COMBINED_DIRECTORY_MAX_BYTES, COMBINED_DIRECTORY_PATH,
    CombinedDirectoryEntry, CombinedDirectoryQuery, DirectoryFilter, Error, Method, OrderState,
    PartialOrderState, Request, Response, Scope, ValidationError,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    future::{Future, Ready, ready},
    task::{Context, Poll, Waker},
};
use uuid::{Uuid, uuid};

const ORDER: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const CUSTOMER: Uuid = uuid!("11000000-0000-4000-8000-000000000002");
const SCOPE: Scope = Scope {
    tenant_id: uuid!("185bc77b-cc34-4fc6-aba6-737feeeb6207"),
    organization_id: uuid!("338b86d2-6687-4e42-90e7-5e00b2347003"),
};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/sales-order-directory-v1.json")).unwrap()
}

fn reply(status: u16, body: &Value) -> ResponseWithMetadata {
    ResponseWithMetadata {
        response: Response {
            status,
            location: None,
            body: serde_json::to_vec(body).unwrap(),
        },
        metadata: ResponseMetadata {
            cache_control: vec![b"no-store".to_vec()],
            content_type: vec![b"application/json".to_vec()],
        },
    }
}

fn complete<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("test adapter must complete immediately"),
    }
}

fn client(
    exchanges: Vec<(Value, ResponseWithMetadata)>,
) -> AsyncClient<impl Fn(Scope, Request, usize) -> Ready<Result<ResponseWithMetadata, ()>>> {
    let remaining = RefCell::new(exchanges.into_iter());
    AsyncClient::with_transport(AsyncScopedTransport::new(
        SCOPE,
        move |scope, request: Request, cap| {
            let (query, reply) = remaining.borrow_mut().next().expect("unexpected exchange");
            assert_eq!(scope, SCOPE);
            assert_eq!(cap, COMBINED_DIRECTORY_MAX_BYTES);
            assert_eq!(request.method, Method::Get);
            assert_eq!(request.path, COMBINED_DIRECTORY_PATH);
            assert_eq!(request.query, Some(query));
            assert_eq!(request.body, None);
            ready(Ok(reply))
        },
    ))
}

#[test]
fn overlapping_uuids_paginate_with_the_same_scope_filter_and_limit() {
    let fixture = fixture();
    let mixed = &fixture["mixed"]["items"];
    let cursor = &fixture["next_after_legacy"];
    let first = json!({"items": [mixed[0]], "next_after": cursor});
    let second = json!({"items": [mixed[1]], "next_after": null});
    let client = client(vec![
        (json!({"order_id": ORDER, "limit": 1}), reply(200, &first)),
        (
            json!({"order_id": ORDER, "limit": 1, "after": cursor}),
            reply(200, &second),
        ),
    ]);
    let query =
        CombinedDirectoryQuery::new(Some(DirectoryFilter::OrderId(ORDER)), Some(1)).unwrap();
    let page = complete(client.combined_directory(&query)).unwrap();
    assert_eq!(page.next_after(), cursor.as_str());
    let [
        CombinedDirectoryEntry::Legacy {
            order_number,
            order,
        },
    ] = page.items()
    else {
        panic!("expected unnumbered legacy confirmation");
    };
    assert_eq!(*order_number, None);
    assert!(matches!(order.state, OrderState::Confirmed { .. }));
    assert_eq!(order.id, ORDER);
    assert_eq!(order.total.as_str(), "12.50");

    for foreign in [
        Scope {
            tenant_id: CUSTOMER,
            ..SCOPE
        },
        Scope {
            organization_id: CUSTOMER,
            ..SCOPE
        },
    ] {
        let foreign = AsyncClient::with_transport(AsyncScopedTransport::new(
            foreign,
            |_, _, _| -> Ready<Result<_, ()>> { panic!("foreign continuation must not send") },
        ));
        assert!(matches!(
            complete(foreign.next_combined_page(&page)),
            Err(Error::InvalidInput(ValidationError::Scope))
        ));
    }
    let page = complete(client.next_combined_page(&page)).unwrap().unwrap();
    let [
        CombinedDirectoryEntry::PartialDelivery {
            order_number,
            order,
        },
    ] = page.items()
    else {
        panic!("expected partial-delivery confirmation");
    };
    assert_eq!(order_number.as_ref().unwrap().as_str(), "SO-00000001");
    assert!(matches!(&order.state, PartialOrderState::Confirmed { .. }));
    assert_eq!(order.id, ORDER);
    assert_eq!(order.lines[1].sku, "FIXTURE-2");
    assert_eq!(order.total.as_str(), "20.00");
    assert!(
        complete(client.next_combined_page(&page))
            .unwrap()
            .is_none()
    );
}

#[test]
fn lookup_distinguishes_one_absent_ambiguous_and_owner_failures() {
    let fixture = fixture();
    let number = "SO-00000001".parse().unwrap();
    let partial = &fixture["mixed"]["items"][1];
    let page = json!({"items": [partial], "next_after": null});
    let query = json!({"order_number": "SO-00000001", "limit": 1});
    let client = client(vec![
        (query.clone(), reply(200, &page)),
        (query.clone(), reply(200, &fixture["empty"])),
        (query.clone(), reply(409, &fixture["ambiguous"])),
        (query.clone(), reply(401, &Value::Null)),
        (query.clone(), reply(403, &Value::Null)),
        (query.clone(), reply(503, &Value::Null)),
        (query.clone(), reply(409, &json!({"code": "conflict"}))),
        (query.clone(), reply(200, &fixture["mixed"])),
        (
            query,
            reply(
                200,
                &json!({"items": [fixture["mixed"]["items"][0]], "next_after": null}),
            ),
        ),
    ]);
    let lookup = || complete(client.lookup_order_number(&number));
    assert!(matches!(
        lookup().unwrap(),
        Some(CombinedDirectoryEntry::PartialDelivery { .. })
    ));
    assert_eq!(lookup().unwrap(), None);
    assert!(matches!(lookup(), Err(Error::AmbiguousOrderNumber)));
    assert!(matches!(lookup(), Err(Error::Unauthorized)));
    assert!(matches!(lookup(), Err(Error::Forbidden)));
    assert!(matches!(lookup(), Err(Error::Unavailable)));
    for _ in 0..3 {
        assert!(matches!(lookup(), Err(Error::InvalidResponse)));
    }
}

#[test]
fn rejects_duplicate_rows_noncanonical_cursors_and_repeated_continuations() {
    let fixture = fixture();
    let items = &fixture["mixed"]["items"];
    let cursor = &fixture["next_after_legacy"];
    let limit_two = CombinedDirectoryQuery::new(None, Some(2)).unwrap();
    let limit_one = CombinedDirectoryQuery::new(None, Some(1)).unwrap();
    let first = json!({"items": [items[0]], "next_after": cursor});
    let client = client(vec![
        (
            json!({"limit": 2}),
            reply(
                200,
                &json!({"items": [items[0], items[0]], "next_after": null}),
            ),
        ),
        (
            json!({"limit": 2}),
            reply(
                200,
                &json!({"items": [items[1], items[0]], "next_after": null}),
            ),
        ),
        (json!({"limit": 2}), reply(200, &first)),
        (
            json!({"limit": 1}),
            reply(
                200,
                &json!({"items": [items[0]], "next_after": format!("{ORDER}:partial-delivery")}),
            ),
        ),
        (
            json!({"limit": 1}),
            reply(
                200,
                &json!({"items": [items[0]], "next_after": cursor.as_str().unwrap().to_uppercase()}),
            ),
        ),
        (json!({"limit": 1}), reply(200, &first)),
        (json!({"limit": 1, "after": cursor}), reply(200, &first)),
    ]);
    for query in [&limit_two, &limit_two, &limit_two, &limit_one, &limit_one] {
        assert!(matches!(
            complete(client.combined_directory(query)),
            Err(Error::InvalidResponse)
        ));
    }
    let page = complete(client.combined_directory(&limit_one)).unwrap();
    assert!(matches!(
        complete(client.next_combined_page(&page)),
        Err(Error::InvalidResponse)
    ));
}

#[test]
fn checks_bounded_query_metadata_and_explicit_nulls() {
    for limit in [0, 51] {
        assert!(matches!(
            CombinedDirectoryQuery::new(None, Some(limit)),
            Err(ValidationError::Limit)
        ));
    }
    for (filter, error) in [
        (DirectoryFilter::OrderId(Uuid::nil()), ValidationError::Id),
        (
            DirectoryFilter::CustomerCode("X".repeat(33)),
            ValidationError::CustomerCode,
        ),
        (
            DirectoryFilter::Sku("fixture-1".into()),
            ValidationError::Sku,
        ),
        (DirectoryFilter::Sku("X".repeat(65)), ValidationError::Sku),
    ] {
        assert!(matches!(CombinedDirectoryQuery::new(Some(filter), None), Err(e) if e == error));
    }

    let fixture = fixture();
    let empty = &fixture["empty"];
    let mut bad_metadata = reply(200, empty);
    bad_metadata
        .metadata
        .cache_control
        .push(b"no-store".to_vec());
    let mut too_large = reply(200, empty);
    too_large
        .response
        .body
        .resize(COMBINED_DIRECTORY_MAX_BYTES + 1, b' ');
    let mut missing_number = fixture["mixed"].clone();
    missing_number["items"][0]
        .as_object_mut()
        .unwrap()
        .remove("order_number");
    let mut mismatched_number = fixture["mixed"].clone();
    mismatched_number["items"][1]["order_number"] = json!("SO-00000002");
    let mut draft = fixture["mixed"]["items"][1].clone();
    draft["order_number"] = Value::Null;
    let body = draft["order"].as_object_mut().unwrap();
    body.remove("order_number");
    body.remove("confirmed_at");
    body.insert("status".into(), json!("draft"));
    body.insert("revision".into(), json!(1));
    let client = client(vec![
        (json!({}), bad_metadata),
        (json!({}), too_large),
        (json!({}), reply(200, &json!({"items": []}))),
        (json!({}), reply(200, &missing_number)),
        (json!({}), reply(200, &mismatched_number)),
        (
            json!({"sku": "FIXTURE-2", "limit": 50}),
            reply(200, &json!({"items": [draft], "next_after": null})),
        ),
        (
            json!({"customer_id": CUSTOMER}),
            reply(200, &fixture["mixed"]),
        ),
    ]);
    let query = CombinedDirectoryQuery::new(None, None).unwrap();
    assert!(matches!(
        complete(client.combined_directory(&query)),
        Err(Error::ResponseMetadata(_))
    ));
    for _ in 0..4 {
        assert!(matches!(
            complete(client.combined_directory(&query)),
            Err(Error::InvalidResponse)
        ));
    }
    let sku = CombinedDirectoryQuery::new(Some(DirectoryFilter::Sku("FIXTURE-2".into())), Some(50))
        .unwrap();
    let partial = complete(client.combined_directory(&sku)).unwrap();
    assert!(
        matches!(partial.items(), [CombinedDirectoryEntry::PartialDelivery { order_number: None, order }]
        if order.state == PartialOrderState::Draft)
    );
    let customer =
        CombinedDirectoryQuery::new(Some(DirectoryFilter::CustomerId(CUSTOMER)), None).unwrap();
    assert_eq!(
        complete(client.combined_directory(&customer))
            .unwrap()
            .items()
            .len(),
        2
    );
}
