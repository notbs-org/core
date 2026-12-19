use nabs_manufacturing::*;
use nabs_owner_http::{Method, Request, ResponseMetadata, ResponseWithMetadata, Uuid};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    future::{Future, Ready, ready},
    pin::pin,
    task::{Context, Poll, Waker},
};

const SCOPE: Scope = Scope {
    tenant_id: Uuid::from_u128(1),
    organization_id: Uuid::from_u128(2),
};
const RUN: Uuid = Uuid::from_u128(8);

fn complete<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("fixture must complete without I/O"),
    }
}

fn response(status: u16, body: Value) -> ResponseWithMetadata {
    ResponseWithMetadata {
        response: Response {
            status,
            location: None,
            body: serde_json::to_vec(&body).unwrap(),
        },
        metadata: ResponseMetadata {
            content_type: vec![b"application/json".to_vec()],
            cache_control: vec![b"no-store".to_vec()],
        },
    }
}

type Reply = Ready<Result<ResponseWithMetadata, ()>>;

fn exchange(
    inspect: impl Fn(Request),
    reply: Result<ResponseWithMetadata, ()>,
) -> AsyncClient<impl Fn(Scope, Request, usize) -> Reply> {
    exchange_bounded(inspect, reply, 8192)
}

fn exchange_bounded(
    inspect: impl Fn(Request),
    reply: Result<ResponseWithMetadata, ()>,
    expected_cap: usize,
) -> AsyncClient<impl Fn(Scope, Request, usize) -> Reply> {
    let reply = Cell::new(Some(reply));
    AsyncClient::with_transport(AsyncScopedTransport::new(
        SCOPE,
        move |scope, request, cap| {
            assert_eq!(scope, SCOPE);
            assert_eq!(cap, expected_cap);
            inspect(request);
            ready(reply.take().expect("only one exchange"))
        },
    ))
}

const MEASURED_CAP: usize = 32 * 1024;
const DEFINITION_PATH: &str = "/v2/manufacturing/measured-definitions/KG-BOARD/A";

fn kg(value: &str) -> Value {
    json!({"value": value, "unit": "KG"})
}

fn measured_definition() -> MeasuredDefinition {
    serde_json::from_value(json!({
        "sku": "KG-BOARD", "revision": "A", "released_by": Uuid::from_u128(3),
        "materials": [
            {"item": {"sku": "KG-RAW", "revision": null}, "role": "input",
             "article_id": Uuid::from_u128(4), "unit_roles_revision": 1,
             "stock_increment": kg("0.125")},
            {"item": {"sku": "KG-BOARD", "revision": "A"}, "role": "good_output",
             "article_id": Uuid::from_u128(5), "unit_roles_revision": 1,
             "stock_increment": kg("0.000001")}
        ]
    }))
    .unwrap()
}

#[test]
fn planned_yield_put_requires_an_exact_acknowledgment_and_never_retries() {
    for value in ["1", "0.7", "0.000001", "0.999999"] {
        let intent = PlannedYield::parse(value).unwrap();
        assert_eq!(serde_json::to_value(intent).unwrap(), json!(value));
    }
    for value in ["0", "0.70", "0.0000001", "1.01", "-0.1", "7e-1", " 0.7"] {
        assert_eq!(PlannedYield::parse(value), Err(InputError::PlannedYield));
    }
    assert!(serde_json::from_value::<PlannedYield>(json!(0.7)).is_err());
    let intent = PlannedYield::parse("0.7").unwrap();
    let body = json!({"planned_yield": "0.7"});
    let client = exchange_bounded(
        |request| {
            assert_eq!(request.method, Method::Put);
            assert_eq!(request.path, format!("{DEFINITION_PATH}/planned-yield"));
            assert_eq!(request.body, Some(body.clone()));
            assert!(request.query.is_none());
        },
        Ok(response(201, body.clone())),
        MEASURED_CAP,
    );
    assert_eq!(
        complete(client.set_measured_planned_yield("KG-BOARD", "A", intent)).unwrap(),
        RunWriteOutcome::Created(intent)
    );

    let client = exchange_bounded(
        |_| (),
        Ok(response(200, json!({"planned_yield": "0.8"}))),
        MEASURED_CAP,
    );
    assert!(matches!(
        complete(client.set_measured_planned_yield("KG-BOARD", "A", intent)),
        Err(RunError::Uncertain(Error::InvalidResponse))
    ));
    let client = exchange_bounded(|_| (), Err(()), MEASURED_CAP);
    assert!(matches!(
        complete(client.set_measured_planned_yield("KG-BOARD", "A", intent)),
        Err(RunError::Uncertain(Error::Transport(())))
    ));
}

#[test]
fn preview_checks_the_untruncated_ceiling_frozen_pin_and_read_boundary() {
    let mut definition = measured_definition();
    // At 99.9999% yield, one microunit needs more than one microunit.
    // Rounding to microunits before applying the frozen increment would lose it.
    definition.materials[0].stock_increment = KgQuantity::parse("0.000001").unwrap();
    let target = KgQuantity::parse("0.000001").unwrap();
    let body = json!({
        "definition_sku": "KG-BOARD", "definition_revision": "A", "planned_yield": "0.999999",
        "target_output": kg("0.000001"), "input": definition.materials[0],
        "gross_input": kg("0.000002"), "rounded_up": true
    });
    let client = exchange_bounded(
        |request| {
            assert_eq!(request.method, Method::Post);
            assert_eq!(
                request.path,
                format!("{DEFINITION_PATH}/requirements:preview")
            );
            assert_eq!(request.body, Some(json!({"target_output": kg("0.000001")})));
            assert!(request.query.is_none());
        },
        Ok(response(200, body.clone())),
        MEASURED_CAP,
    );
    assert_eq!(
        complete(client.preview_measured_requirements(&definition, target))
            .unwrap()
            .gross_input
            .microunits(),
        2
    );

    for (field, invalid) in [
        ("definition_revision", json!("B")),
        ("target_output", kg("0.000002")),
        ("gross_input", kg("0.000001")),
        ("rounded_up", json!(false)),
        ("planned_yield", json!("1")),
    ] {
        let mut malformed = body.clone();
        malformed[field] = invalid;
        let client = exchange_bounded(|_| (), Ok(response(200, malformed)), MEASURED_CAP);
        assert!(matches!(
            complete(client.preview_measured_requirements(&definition, target)),
            Err(Error::InvalidResponse)
        ));
    }
    let mut wrong_pin = body.clone();
    wrong_pin["input"]["unit_roles_revision"] = json!(2);
    let client = exchange_bounded(|_| (), Ok(response(200, wrong_pin)), MEASURED_CAP);
    assert!(matches!(
        complete(client.preview_measured_requirements(&definition, target)),
        Err(Error::InvalidResponse)
    ));
    let mut uncached = response(200, body.clone());
    uncached.metadata.cache_control.clear();
    let client = exchange_bounded(|_| (), Ok(uncached), MEASURED_CAP);
    assert!(matches!(
        complete(client.preview_measured_requirements(&definition, target)),
        Err(Error::InvalidResponse)
    ));
    let mut oversized = response(200, body);
    oversized.response.body.resize(MEASURED_CAP + 1, b' ');
    let client = exchange_bounded(|_| (), Ok(oversized), MEASURED_CAP);
    assert!(matches!(
        complete(client.preview_measured_requirements(&definition, target)),
        Err(Error::ResponseTooLarge)
    ));
}

fn standalone_completion() -> Value {
    json!({
        "run_id": RUN, "tenant_id": SCOPE.tenant_id, "organization_id": SCOPE.organization_id,
        "recorded_by": Uuid::from_u128(3), "sku": "CUT-BLANK", "revision": "A", "bom_version": 2,
        "warehouse_id": Uuid::from_u128(4), "location_id": Uuid::from_u128(5),
        "unit": "EA", "planned_output": "10", "good_output": "7", "unexplained_shortfall": "3",
        "inputs": [{"sku": "RAW", "revision": null, "quantity": "10"},
                   {"sku": "SUB", "revision": "02", "quantity": "10"}],
        "unit_role_pins": [
            {"sku": "RAW", "article_id": Uuid::from_u128(20), "unit_roles_revision": 1},
            {"sku": "SUB", "article_id": Uuid::from_u128(21), "unit_roles_revision": 2},
            {"sku": "CUT-BLANK", "article_id": Uuid::from_u128(22), "unit_roles_revision": 3}
        ]
    })
}

#[test]
fn standalone_completion_validates_scope_pins_and_echoed_actuals() {
    let saved = standalone_completion();
    let mut actuals: StockRunActuals = serde_json::from_value(saved.clone()).unwrap();
    let expected_body = serde_json::to_value(&actuals).unwrap();
    actuals.inputs.reverse();
    let replay = exchange(
        |request| {
            assert_eq!(request.method, Method::Post);
            assert_eq!(
                request.path,
                format!("/v1/manufacturing/stock-runs/{RUN}/completion")
            );
            assert_eq!(request.body, Some(expected_body.clone()));
            assert!(request.query.is_none());
        },
        Ok(response(200, saved.clone())),
    );
    assert!(matches!(
        complete(replay.record_stock_run_completion(RUN, &actuals)),
        Ok(RunWriteOutcome::Replayed(result)) if result.actuals.unexplained_shortfall.get() == 3
    ));

    for (field, invalid) in [
        ("run_id", json!(Uuid::from_u128(42))),
        ("organization_id", json!(Uuid::from_u128(42))),
        ("unit_role_pins", json!([])),
        ("good_output", json!("07")),
        ("unit", json!("KG")),
        ("unexplained_shortfall", json!("2")),
    ] {
        let mut bad = saved.clone();
        bad[field] = invalid;
        let read = exchange(
            |request| {
                assert_eq!(request.method, Method::Get);
                assert!(request.body.is_none() && request.query.is_none());
            },
            Ok(response(200, bad)),
        );
        assert!(matches!(
            complete(read.stock_run_completion(RUN)),
            Err(Error::InvalidResponse)
        ));
    }

    let mut changed = saved;
    changed["inputs"][0]["quantity"] = json!("11");
    let uncertain = exchange(|_| (), Ok(response(201, changed)));
    assert!(matches!(
        complete(uncertain.record_stock_run_completion(RUN, &actuals)),
        Err(RunError::Uncertain(Error::InvalidResponse))
    ));
}

#[test]
fn standalone_completion_rejects_bad_intent_before_io_and_never_retries() {
    let mut actuals: StockRunActuals = serde_json::from_value(standalone_completion()).unwrap();
    let no_io = exchange(|_| panic!("invalid intent reached transport"), Err(()));
    actuals.unexplained_shortfall = MeasuredPieces::new(0).unwrap();
    assert!(matches!(
        complete(no_io.record_stock_run_completion(RUN, &actuals)),
        Err(RunError::Request(Error::InvalidInput(InputError::Quantity)))
    ));
    actuals.unexplained_shortfall = MeasuredPieces::new(3).unwrap();
    actuals.inputs.push(actuals.inputs[0].clone());
    assert!(matches!(
        complete(no_io.record_stock_run_completion(RUN, &actuals)),
        Err(RunError::Request(Error::InvalidInput(
            InputError::RunInputs
        )))
    ));
    actuals.inputs.pop();
    let lost = exchange(|_| (), Err(()));
    assert!(matches!(
        complete(lost.record_stock_run_completion(RUN, &actuals)),
        Err(RunError::Uncertain(Error::Transport(())))
    ));

    let mut stale = response(
        409,
        json!({"status":409, "code":"bom_changed", "detail":"Expected BOM version differs"}),
    );
    stale.metadata.content_type = vec![b"application/problem+json".to_vec()];
    let rejected = exchange(|_| (), Ok(stale));
    assert!(matches!(
        complete(rejected.record_stock_run_completion(RUN, &actuals)),
        Err(RunError::Conflict(Some(RunConflict::BomChanged)))
    ));
}
