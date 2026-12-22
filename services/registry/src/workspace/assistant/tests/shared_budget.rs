//! One cost ledger admits every model route: the legacy fast intent classifier and
//! the assistant draw on the same monthly cap, and no route runs unbudgeted.
use super::*;

// Worst case of one fast call at the metered test price: 2048 input and 256 output tokens.
const FAST_WORST: u64 = 2048 + 2 * 256;
const LEGACY_QUESTION: &str = "Could you pull up SKU NM-1000 for me?";

fn fast_reply(usage: Option<(u32, u32)>) -> Reply {
    completion(r#"{"intent":"article_sku","sku":"NM-1000"}"#, usage)
}

async fn legacy(gateway: &Gateway) -> (u16, Value) {
    gateway
        .send(
            TENANT,
            &json!({"text": LEGACY_QUESTION, "allow_model": true}),
        )
        .await
}

fn kind(body: &Value) -> &str {
    body["reason"]
        .as_str()
        .unwrap_or_else(|| body["kind"].as_str().unwrap())
}

fn fast_build(setup: &Setup) -> Result<(), ConfigError> {
    let config: model::Config =
        serde_json::from_value(setup.model("127.0.0.1:9".parse().unwrap())).unwrap();
    config.build().fast.map(|_| ())
}

#[tokio::test]
async fn fast_and_assistant_requests_draw_on_one_cap_and_an_exhausted_cap_stops_both() {
    let directory = temp();
    let mut setup = Setup::new().metered(FAST_WORST + WORST, &directory);
    setup.fast = true;
    let owner = default_owner().await;
    // Neither reply reports usage, so each call keeps its worst case charged.
    let model = scripted(vec![
        fast_reply(None),
        unsupported(None),
        fast_reply(None),
        unsupported(None),
    ])
    .await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(kind(&legacy(&gateway).await.1), "answer");
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "unsupported");
    assert_eq!(model.count(), 2);

    // The cap is exactly used up: both routes are refused before the provider is reached.
    assert_eq!(reason(&legacy(&gateway).await.1), "model_budget");
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_budget");
    assert_eq!(model.count(), 2);

    // The shared spend survives a restart.
    gateway.stop().await;
    let restarted = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&legacy(&restarted).await.1), "model_budget");
    assert_eq!(reason(&restarted.ask(QUESTION).await.1), "model_budget");
    assert_eq!(model.count(), 2);
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_assistant_alone_exhausting_the_cap_also_stops_fast_routing() {
    let directory = temp();
    let mut setup = Setup::new().metered(WORST + FAST_WORST - 1, &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(vec![unsupported(None), fast_reply(None)]).await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "unsupported");
    assert_eq!(reason(&legacy(&gateway).await.1), "model_budget");
    assert_eq!(model.count(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn concurrent_mixed_requests_never_exceed_the_cap() {
    let directory = temp();
    let mut setup = Setup::new().metered(FAST_WORST + WORST, &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(
        (0..8)
            .map(|index| {
                if index % 2 == 0 {
                    fast_reply(None).after(Duration::from_millis(200))
                } else {
                    unsupported(None).after(Duration::from_millis(200))
                }
            })
            .collect(),
    )
    .await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    let outcomes = tokio::join!(
        legacy(&gateway),
        legacy(&gateway),
        legacy(&gateway),
        gateway.ask(QUESTION),
        gateway.ask(QUESTION),
        gateway.ask(QUESTION),
    );
    let kinds = [
        &outcomes.0,
        &outcomes.1,
        &outcomes.2,
        &outcomes.3,
        &outcomes.4,
        &outcomes.5,
    ]
    .map(|(_, body)| kind(body).to_owned());
    // The cap holds one worst-case call of each kind at most; the provider saw no more.
    assert!(model.count() <= 2, "{kinds:?}");
    assert!(
        kinds
            .iter()
            .filter(|kind| ["model_budget", "model_busy"].contains(&kind.as_str()))
            .count()
            >= 4,
        "{kinds:?}"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn an_invalid_assistant_section_cannot_open_an_unbudgeted_fast_route() {
    let directory = temp();
    let mut setup = Setup::new()
        .metered(FAST_WORST - 1, &directory)
        .limits(json!({"max_model_calls": 0}));
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(vec![fast_reply(None)]).await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(build(&setup), Some(Err(ConfigError::InvalidLimits)));
    // The fast route is still metered by the same ledger and refuses what the cap cannot pay.
    assert_eq!(reason(&legacy(&gateway).await.1), "model_budget");
    assert_eq!(model.count(), 0);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn every_route_is_rejected_unless_it_is_priced_and_capped() {
    let directory = temp();
    let setup = |monthly| {
        let mut setup = Setup::new().metered(monthly, &directory);
        setup.fast = true;
        setup
    };
    assert_eq!(fast_build(&setup(5_000_000)), Ok(()));

    // A paid fast route without a durable ledger would run outside any cap.
    let mut no_ledger = setup(5_000_000);
    no_ledger.ledger = None;
    assert_eq!(fast_build(&no_ledger), Err(ConfigError::InvalidBudget));
    let mut no_budget = Setup::new();
    no_budget.fast = true;
    no_budget.assistant = false;
    no_budget.cost = metered_cost();
    assert_eq!(fast_build(&no_budget), Err(ConfigError::InvalidBudget));

    // The local cap does not enforce billed cost, so public demo refuses even
    // a metered loopback alias with a valid ledger and ceiling.
    let mut demo = setup(20_000_001);
    demo.public_demo = true;
    assert_eq!(fast_build(&demo), Err(ConfigError::InvalidBudget));
    demo.monthly = 20_000_000;
    assert_eq!(fast_build(&demo), Err(ConfigError::PublicDemoPaidDisabled));
    let mut free_demo = Setup::new();
    free_demo.public_demo = true;
    assert_eq!(build(&free_demo), Some(Ok(())));
    let mut relative = setup(5_000_000);
    relative.ledger = Some("ledger.json".into());
    assert_eq!(fast_build(&relative), Err(ConfigError::InvalidBudget));
    let mut unwritable = setup(5_000_000);
    unwritable.ledger = Some(directory.join("missing").join("ledger.json"));
    assert_eq!(fast_build(&unwritable), Err(ConfigError::InvalidBudget));
    assert_eq!(build(&unwritable), Some(Err(ConfigError::InvalidBudget)));

    // With a budget section, an unknown price is never assumed free.
    let mut unknown = setup(5_000_000);
    unknown.cost = Value::Null;
    assert_eq!(fast_build(&unknown), Err(ConfigError::UnknownCost));

    // A zero price cannot make paid calls look free.
    for zero in [(0, 5), (5, 0), (0, 0)] {
        let mut priced = setup(5_000_000);
        priced.cost = json!({"metered": {
            "input_micro_eur_per_million": zero.0, "output_micro_eur_per_million": zero.1
        }});
        assert_eq!(
            fast_build(&priced),
            Err(ConfigError::InvalidPrice),
            "{zero:?}"
        );
        assert_eq!(
            build(&priced),
            Some(Err(ConfigError::InvalidPrice)),
            "{zero:?}"
        );
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_loopback_fast_route_without_a_budget_section_stays_valid_and_free() {
    let mut legacy = Setup::new();
    legacy.fast = true;
    legacy.assistant = false;
    legacy.cost = Value::Null;
    assert_eq!(fast_build(&legacy), Ok(()));
}

#[tokio::test]
async fn the_health_response_keeps_its_legacy_shape_unless_the_assistant_is_enabled() {
    let owner = default_owner().await;
    let legacy_shape = |fast: &str, chat: Value| {
        json!({
            "fast": fast, "last_observation": null, "configuration_error": null,
            "capabilities": {"chat": chat}
        })
    };

    // No model section: the AI-disabled response is exactly the pre-assistant one.
    let off = Setup::new();
    let gateway = Gateway::start(&off, None, &owner).await;
    let disabled_chat = json!({"configured": false, "usable": false, "reason": "disabled"});
    let (status, body) = gateway.health().await;
    assert_eq!(
        (status, body),
        (200, legacy_shape("disabled", disabled_chat))
    );

    // A fast-only configuration without an assistant section is also unchanged.
    let mut fast_only = Setup::new();
    fast_only.assistant = false;
    fast_only.fast = true;
    fast_only.cost = Value::Null;
    let model = scripted(vec![]).await;
    let gateway = Gateway::start(&fast_only, Some(&model), &owner).await;
    let (status, body) = gateway.health().await;
    assert_eq!(status, 200);
    assert!(body.get("assistant").is_none(), "{body}");
    assert!(body["capabilities"].get("assistant").is_none(), "{body}");
    assert_eq!(body["fast"], "configured");

    // The opt-in adds the assistant status without changing the existing fields.
    let on = Setup::new();
    let gateway = Gateway::start(&on, Some(&model), &owner).await;
    let (_, body) = gateway.health().await;
    assert_eq!(body["capabilities"]["assistant"]["usable"], true, "{body}");
    assert_eq!(body["assistant"]["standard"], true, "{body}");
    for key in ["fast", "last_observation", "configuration_error"] {
        assert!(body.get(key).is_some(), "{key}");
    }
}

fn build_error(setup: &Setup) -> (Result<(), ConfigError>, Option<Result<(), ConfigError>>) {
    let config: model::Config =
        serde_json::from_value(setup.model("127.0.0.1:9".parse().unwrap())).unwrap();
    let configuration = config.build();
    (
        configuration.fast.map(|_| ()),
        configuration
            .assistant
            .map(|assistant| assistant.map(|_| ())),
    )
}

#[tokio::test]
async fn a_lost_ledger_disables_every_paid_route_but_not_deterministic_search() {
    let directory = temp();
    let mut setup = Setup::new().metered(FAST_WORST + WORST, &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(vec![unsupported(None), fast_reply(None)]).await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "unsupported");
    gateway.stop().await;

    // Deleting the file, or mounting an empty volume, must not reset the cap.
    fs::remove_file(directory.join("ledger.json")).unwrap();
    setup.provision = false;
    assert_eq!(
        build_error(&setup),
        (
            Err(ConfigError::MissingLedger),
            Some(Err(ConfigError::MissingLedger))
        )
    );
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_disabled");
    assert_eq!(reason(&legacy(&gateway).await.1), "model_disabled");
    assert_eq!(model.count(), 1);
    assert!(!directory.join("ledger.json").exists());
    let (status, health) = gateway.health().await;
    assert_eq!(status, 200);
    assert_eq!(health["configuration_error"], "missing_ledger");

    // Exact SKU lookup is deterministic and never needed a model.
    let (status, body) = gateway
        .send(
            TENANT,
            &json!({"text": "Find article with SKU NM-1000", "allow_model": true}),
        )
        .await;
    assert_eq!((status, kind(&body)), (200, "answer"));
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn a_second_registry_cannot_share_a_ledger_and_a_provisioned_restart_works() {
    let directory = temp();
    let mut setup = Setup::new().metered(FAST_WORST + WORST, &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(vec![unsupported(None)]).await;
    let first = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(
        build_error(&setup),
        (
            Err(ConfigError::LedgerLocked),
            Some(Err(ConfigError::LedgerLocked))
        )
    );
    let second = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&second.ask(QUESTION).await.1), "model_disabled");
    assert_eq!(model.count(), 0);
    second.stop().await;
    assert_eq!(reason(&first.ask(QUESTION).await.1), "unsupported");
    first.stop().await;
    assert_eq!(build_error(&setup), (Ok(()), Some(Ok(()))));
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn a_storage_failure_stops_paid_calls_before_the_provider_is_reached() {
    let directory = temp();
    let mut setup = Setup::new().metered(10 * (FAST_WORST + WORST), &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let model = scripted(vec![unsupported(None), fast_reply(None)]).await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "unsupported");
    // The durable write can no longer happen: neither route may reach the provider.
    let ledger = directory.join("ledger.json");
    fs::remove_file(&ledger).unwrap();
    fs::create_dir(&ledger).unwrap();
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_budget");
    assert_eq!(reason(&legacy(&gateway).await.1), "model_budget");
    fs::remove_dir(&ledger).unwrap();
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_budget");
    assert_eq!(model.count(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn an_unwritten_provider_overage_disables_both_routes_after_restart() {
    let directory = temp();
    let mut setup = Setup::new().metered(10 * (FAST_WORST + WORST), &directory);
    setup.fast = true;
    let owner = default_owner().await;
    let temporary = directory.join("ledger.json.tmp");
    let model = support::serve({
        let temporary = temporary.clone();
        move |_| {
            // The reservation already reached disk before this request arrived.
            // Fail the next write, after the provider reports an out-of-bound charge.
            fs::create_dir(&temporary).unwrap();
            unsupported(Some((100_000, 512)))
        }
    })
    .await;
    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_budget");
    fs::remove_dir(&temporary).unwrap();
    assert_eq!(reason(&legacy(&gateway).await.1), "model_budget");
    gateway.stop().await;

    let gateway = Gateway::start(&setup, Some(&model), &owner).await;
    assert_eq!(
        gateway.health().await.1["configuration_error"],
        "ledger_unsettled"
    );
    assert_eq!(reason(&gateway.ask(QUESTION).await.1), "model_disabled");
    assert_eq!(reason(&legacy(&gateway).await.1), "model_disabled");
    assert_eq!(model.count(), 1);
    let (status, body) = gateway.ask("Find article with SKU NM-1000").await;
    assert_eq!(
        (status, body["source"].as_str()),
        (200, Some("deterministic"))
    );
    gateway.stop().await;
    fs::remove_dir_all(directory).unwrap();
}
