use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nabs-usage-{}-{name}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("ledger.json")
}

/// A provisioned ledger path, as the operator prepares it once before a paid start.
fn provisioned(name: &str, clock: impl Fn() -> u64) -> PathBuf {
    let path = temp(name);
    Ledger::provision_with_clock(&path, clock).unwrap();
    path
}

fn cleanup(path: &Path) {
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

fn charge_worst_case(ledger: &Ledger, amount: u64) {
    let reservation = ledger.reserve(amount).unwrap();
    ledger.settle(reservation, Settlement::Unreported).unwrap();
}

#[test]
fn calendar_months_follow_utc_including_leap_days_and_year_ends() {
    assert_eq!(month_label(0), "1970-01");
    assert_eq!(month_label(951_782_400), "2000-02"); // 2000-02-29
    assert_eq!(month_label(951_868_800), "2000-03"); // 2000-03-01
    assert_eq!(month_label(1_767_225_599), "2025-12"); // 2025-12-31T23:59:59Z
    assert_eq!(month_label(1_767_225_600), "2026-01");
}

#[test]
fn costs_round_up_and_free_profiles_charge_nothing() {
    let cost = Cost::Metered {
        input_micro_eur_per_million: 1_000_000,
        output_micro_eur_per_million: 2_000_000,
    };
    assert_eq!(cost.charge(1, 0), Some(1));
    assert_eq!(cost.charge(1_000_000, 500_000), Some(2_000_000));
    assert_eq!(Cost::Free.charge(u32::MAX, u32::MAX), Some(0));
}

#[test]
fn reservations_are_hard_limited_and_only_known_usage_refunds() {
    let ledger = Ledger::open(100, None).unwrap();
    let first = ledger.reserve(60).unwrap();
    assert_eq!(ledger.reserve(41).err(), Some(Denied::Budget));
    let second = ledger.reserve(40).unwrap();
    assert_eq!(ledger.reserve(1).err(), Some(Denied::Budget));
    // Unknown usage keeps the worst case charged; usage above the reservation is
    // charged in addition, so the cap closes instead of under-counting.
    ledger.settle(first, Settlement::Unreported).unwrap();
    assert_eq!(ledger.reserved(), 100);
    ledger.settle(second, Settlement::Measured(500)).unwrap();
    assert_eq!(ledger.reserved(), 560);
    assert_eq!(ledger.reserve(1).err(), Some(Denied::LedgerUnavailable));
}

#[test]
fn refund_applies_only_the_unused_part() {
    let ledger = Ledger::open(100, None).unwrap();
    let reservation = ledger.reserve(70).unwrap();
    ledger
        .settle(reservation, Settlement::Measured(20))
        .unwrap();
    assert_eq!(ledger.reserved(), 20);
}

#[test]
fn concurrent_reservations_never_exceed_the_limit() {
    let ledger = Arc::new(Ledger::open(1000, None).unwrap());
    let granted = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..32)
        .map(|_| {
            let ledger = ledger.clone();
            let granted = granted.clone();
            std::thread::spawn(move || {
                for _ in 0..10 {
                    if let Ok(reservation) = ledger.reserve(7) {
                        granted.fetch_add(7, Ordering::SeqCst);
                        ledger.settle(reservation, Settlement::Unreported).unwrap();
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(granted.load(Ordering::SeqCst), 994);
    assert_eq!(ledger.reserved(), 994);
}

#[test]
fn spend_survives_restart_and_resets_in_a_new_month() {
    let now = Arc::new(AtomicU64::new(1_767_225_000)); // 2025-12
    let clock = {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    };
    let path = provisioned("restart", clock.clone());
    let ledger = Ledger::open_with_clock(100, Some(&path), clock.clone()).unwrap();
    charge_worst_case(&ledger, 90);
    drop(ledger);
    let restarted = Ledger::open_with_clock(100, Some(&path), clock.clone()).unwrap();
    assert_eq!(restarted.reserved(), 90);
    assert_eq!(restarted.reserve(11).err(), Some(Denied::Budget));
    now.store(1_767_225_600, Ordering::SeqCst); // 2026-01
    charge_worst_case(&restarted, 100);
    drop(restarted);
    let january = Ledger::open_with_clock(100, Some(&path), clock).unwrap();
    assert_eq!(january.reserved(), 100);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn monthly_balance_distinguishes_outstanding_and_settled_charges_at_rollover() {
    let now = Arc::new(AtomicU64::new(1_767_225_599)); // Last second of 2025-12.
    let clock = {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    };
    let path = provisioned("balance", clock.clone());
    let ledger = Ledger::open_with_clock(100, Some(&path), clock.clone()).unwrap();
    charge_worst_case(&ledger, 39);
    let first = ledger.reserve(40).unwrap();
    let balance = ledger.monthly_balance().unwrap();
    assert_eq!(
        (balance.spent, balance.reserved, balance.available),
        (39, 40, 21)
    );
    assert!(!balance.warning);
    let second = ledger.reserve(1).unwrap();
    assert!(ledger.monthly_balance().unwrap().warning);
    ledger.settle(first, Settlement::Measured(11)).unwrap();
    let balance = ledger.monthly_balance().unwrap();
    assert_eq!(
        (balance.spent, balance.reserved, balance.available),
        (50, 1, 49)
    );
    now.store(1_767_225_600, Ordering::SeqCst);
    assert_eq!(
        ledger.monthly_balance().err(),
        Some(BalanceUnknown::MonthRolloverPending)
    );
    assert_eq!(ledger.reserve(1).err(), Some(Denied::Budget));
    ledger.settle(second, Settlement::Unreported).unwrap();
    let balance = ledger.monthly_balance().unwrap();
    assert_eq!(balance.month, "2026-01");
    assert_eq!(
        (balance.spent, balance.reserved, balance.available),
        (0, 0, 100)
    );
    assert_eq!(read_ledger(&path).unwrap().month, "2025-12"); // Read-only.
    now.store(1_767_225_599, Ordering::SeqCst);
    drop(ledger);
    let restarted = Ledger::open_with_clock(100, Some(&path), clock).unwrap();
    let balance = restarted.monthly_balance().unwrap();
    assert_eq!(
        (balance.spent, balance.reserved, balance.available),
        (51, 0, 49)
    );
    cleanup(&path);
}

#[test]
fn unreadable_ledgers_fail_closed() {
    let path = temp("corrupt");
    std::fs::write(&path, b"{not json").unwrap();
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerUnavailable)
    );
    std::fs::write(&path, vec![b' '; 4096]).unwrap();
    assert!(Ledger::open(100, Some(&path)).is_err());
    // A directory in place of the file is not a ledger either.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerUnavailable)
    );
    std::fs::remove_dir(&path).unwrap();
    cleanup(&path);
}

#[test]
fn provisioning_is_explicit_and_never_overwrites_recorded_spend() {
    let path = provisioned("provision", unix_now);
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    charge_worst_case(&ledger, 60);
    drop(ledger);
    let error = Ledger::provision(&path).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(Ledger::open(100, Some(&path)).unwrap().reserved(), 60);
    cleanup(&path);
}

#[test]
fn only_one_writer_may_hold_a_ledger() {
    let path = provisioned("writer", unix_now);
    let first = Ledger::open(100, Some(&path)).unwrap();
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerLocked)
    );
    assert!(Ledger::provision_with_clock(&path, unix_now).is_err());
    // Racing starts: while the first writer lives, none succeeds; afterwards exactly one.
    let outcomes = |path: &PathBuf| {
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let ledger = Ledger::open(100, Some(&path)).ok();
                    std::thread::sleep(Duration::from_millis(100));
                    ledger
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().unwrap())
            .count()
    };
    assert_eq!(outcomes(&path), 0);
    drop(first);
    assert_eq!(outcomes(&path), 1);
    cleanup(&path);
}

#[test]
fn a_reservation_is_durable_before_it_is_admitted() {
    let path = provisioned("durable", unix_now);
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    let reservation = ledger.reserve(40).unwrap();
    let stored = read_ledger(&path).unwrap();
    assert_eq!(stored.reserved_micro_eur, 40);
    assert_eq!(stored.pending, 1);
    ledger
        .settle(reservation, Settlement::Measured(10))
        .unwrap();
    let stored = read_ledger(&path).unwrap();
    assert_eq!(stored.reserved_micro_eur, 10);
    assert_eq!(stored.pending, 0);
    cleanup(&path);
}

#[test]
fn a_failed_directory_sync_denies_the_reservation_and_every_later_paid_call() {
    let path = provisioned("sync", unix_now);
    let broken = Arc::new(AtomicBool::new(true));
    let ledger = Ledger::open(100, Some(&path))
        .unwrap()
        .with_directory_sync({
            let broken = broken.clone();
            move |_| {
                if broken.load(Ordering::SeqCst) {
                    Err(io::Error::other("injected"))
                } else {
                    Ok(())
                }
            }
        });
    assert_eq!(ledger.reserve(30).err(), Some(Denied::LedgerUnavailable));
    // The storage recovering does not restore trust in the accounting.
    broken.store(false, Ordering::SeqCst);
    assert_eq!(ledger.reserve(1).err(), Some(Denied::LedgerUnavailable));
    // Free routes reserve nothing and are unaffected.
    assert!(ledger.reserve(0).is_ok());
    drop(ledger);
    // The rename was visible but not confirmed durable. If it survived, the
    // pending marker conservatively denies on restart, even though no call ran.
    assert_eq!(read_ledger(&path).unwrap().reserved_micro_eur, 30);
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerUnsettled)
    );
    cleanup(&path);
}

#[test]
fn a_write_failure_fails_closed_and_leaves_the_recorded_spend_intact() {
    let path = provisioned("write", unix_now);
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    charge_worst_case(&ledger, 20);
    // A directory occupying the temporary name makes every write fail.
    let temporary = temporary_path(&path);
    std::fs::create_dir(&temporary).unwrap();
    assert_eq!(ledger.reserve(5).err(), Some(Denied::LedgerUnavailable));
    std::fs::remove_dir(&temporary).unwrap();
    assert_eq!(ledger.reserve(5).err(), Some(Denied::LedgerUnavailable));
    assert_eq!(ledger.reserved(), 20);
    drop(ledger);
    assert_eq!(read_ledger(&path).unwrap().reserved_micro_eur, 20);

    // The final rename failing is the same: no admission, no further paid calls.
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(ledger.reserve(5).err(), Some(Denied::LedgerUnavailable));
    std::fs::remove_dir(&path).unwrap();
    cleanup(&path);
}

#[test]
fn a_failed_settlement_write_keeps_the_higher_amount_and_stops_paid_calls() {
    for (actual, expected) in [(10, 40), (90, 90)] {
        let path = provisioned("settle", unix_now);
        let broken = Arc::new(AtomicBool::new(false));
        let ledger = Ledger::open(100, Some(&path))
            .unwrap()
            .with_directory_sync({
                let broken = broken.clone();
                move |_| {
                    if broken.load(Ordering::SeqCst) {
                        Err(io::Error::other("injected"))
                    } else {
                        Ok(())
                    }
                }
            });
        let reservation = ledger.reserve(40).unwrap();
        broken.store(true, Ordering::SeqCst);
        assert_eq!(
            ledger.settle(reservation, Settlement::Measured(actual)),
            Err(Denied::LedgerUnavailable)
        );
        // A refund that was not recorded and an overage that was not recorded both
        // leave the safer, higher amount; the accounting is no longer trusted.
        assert_eq!(ledger.reserved(), expected);
        broken.store(false, Ordering::SeqCst);
        assert_eq!(ledger.reserve(1).err(), Some(Denied::LedgerUnavailable));
        assert!(ledger.reserve(0).is_ok());
        cleanup(&path);
    }
}

#[test]
fn failed_overage_before_rename_stays_unsettled_after_restart_and_rollover() {
    let december = 1_767_225_000;
    let path = provisioned("failed-overage", || december);
    let ledger = Ledger::open_with_clock(100, Some(&path), move || december).unwrap();
    let overage = ledger.reserve(40).unwrap();
    let concurrent = ledger.reserve(10).unwrap();
    let temporary = temporary_path(&path);
    std::fs::create_dir(&temporary).unwrap();
    assert_eq!(
        ledger.settle(overage, Settlement::Measured(110)),
        Err(Denied::LedgerUnavailable)
    );
    std::fs::remove_dir(&temporary).unwrap();
    assert_eq!(
        ledger.settle(concurrent, Settlement::Measured(5)),
        Err(Denied::LedgerUnavailable)
    );
    assert_eq!(ledger.reserved(), 120);
    assert_eq!(ledger.reserve(1).err(), Some(Denied::LedgerUnavailable));
    drop(ledger);
    let stored = read_ledger(&path).unwrap();
    assert_eq!(stored.reserved_micro_eur, 50); // the overage never reached disk
    assert_eq!(stored.pending, 2);
    for now in [december, 1_767_225_600] {
        assert_eq!(
            Ledger::open_with_clock(100, Some(&path), move || now).err(),
            Some(Denied::LedgerUnsettled)
        );
    }
    cleanup(&path);
}

#[test]
fn restart_with_a_pending_call_refuses_to_guess_its_spend() {
    let path = provisioned("pending", unix_now);
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    let _unsettled = ledger.reserve(30).unwrap();
    drop(ledger);
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerUnsettled)
    );
    cleanup(&path);
}

#[test]
fn legacy_ledger_without_pending_field_preserves_recorded_spend() {
    let path = temp("legacy");
    let january = 1_767_225_600;
    std::fs::write(&path, r#"{"month":"2026-01","reserved_micro_eur":95}"#).unwrap();
    let ledger = Ledger::open_with_clock(100, Some(&path), move || january).unwrap();
    assert_eq!(ledger.reserve(10).err(), Some(Denied::Budget));
    charge_worst_case(&ledger, 5);
    assert_eq!(read_ledger(&path).unwrap().reserved_micro_eur, 100);
    cleanup(&path);
}

#[test]
fn a_failed_month_rollover_write_does_not_forget_the_old_month() {
    let now = Arc::new(AtomicU64::new(1_767_225_000)); // 2025-12
    let clock = {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    };
    let path = provisioned("rollover", clock.clone());
    let ledger = Ledger::open_with_clock(100, Some(&path), clock).unwrap();
    let pending = ledger.reserve(95).unwrap();
    now.store(1_767_225_600, Ordering::SeqCst); // 2026-01
    assert_eq!(ledger.reserve(10).err(), Some(Denied::Budget));
    ledger.settle(pending, Settlement::Unreported).unwrap();
    std::fs::create_dir(temporary_path(&path)).unwrap();
    assert_eq!(ledger.reserve(10).err(), Some(Denied::LedgerUnavailable));
    assert_eq!(ledger.reserved(), 95);
    assert_eq!(read_ledger(&path).unwrap().month, "2025-12");
    std::fs::remove_dir(temporary_path(&path)).unwrap();
    cleanup(&path);
}

#[test]
fn sessions_are_bounded_per_person_and_company_and_refund_known_usage() {
    let sessions = Sessions::new(100);
    let session = Uuid::from_u128(3);
    let alice = Scope {
        actor: Uuid::from_u128(1),
        tenant: Uuid::from_u128(4),
        organization: Uuid::from_u128(5),
    };
    let bob = Scope {
        actor: Uuid::from_u128(2),
        ..alice
    };
    let alice_elsewhere = Scope {
        organization: Uuid::from_u128(6),
        ..alice
    };
    sessions.reserve(alice, session, 80).unwrap();
    assert_eq!(sessions.reserve(alice, session, 21), Err(Denied::Budget));
    sessions.reserve(bob, session, 100).unwrap();
    sessions.reserve(alice_elsewhere, session, 100).unwrap();
    sessions.refund(alice, session, 50);
    sessions.reserve(alice, session, 70).unwrap();
}

#[test]
fn a_clock_that_steps_back_never_resets_the_months_spend() {
    let now = Arc::new(AtomicU64::new(1_767_225_600)); // 2026-01
    let clock = {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    };
    let path = provisioned("rollback", clock.clone());
    let ledger = Ledger::open_with_clock(100, Some(&path), clock.clone()).unwrap();
    charge_worst_case(&ledger, 95);
    now.store(1_767_225_000, Ordering::SeqCst); // back to 2025-12
    assert_eq!(ledger.reserve(10).err(), Some(Denied::Budget));
    assert_eq!(ledger.reserved(), 95);
    drop(ledger);
    // A restart with the earlier clock reads the later stored month, not zero.
    let restarted = Ledger::open_with_clock(100, Some(&path), clock).unwrap();
    assert_eq!(restarted.reserved(), 95);
    assert_eq!(restarted.reserve(10).err(), Some(Denied::Budget));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn a_clock_that_rolls_back_after_open_keeps_spend_until_durable_rollover() {
    let december = 1_767_225_000;
    let now = Arc::new(AtomicU64::new(december));
    let clock = {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    };
    let path = provisioned("open-before-rollback", clock.clone());
    let ledger = Ledger::open_with_clock(100, Some(&path), clock.clone()).unwrap();
    charge_worst_case(&ledger, 95);
    drop(ledger);
    now.store(1_767_225_600, Ordering::SeqCst);
    let restarted = Ledger::open_with_clock(100, Some(&path), clock).unwrap();
    now.store(december, Ordering::SeqCst);
    assert_eq!(restarted.reserve(10).err(), Some(Denied::Budget));
    assert_eq!(read_ledger(&path).unwrap().reserved_micro_eur, 95);
    cleanup(&path);
}

#[test]
fn a_missing_ledger_is_never_recreated_by_a_normal_start() {
    let path = temp("missing");
    // First paid start without provisioning fails closed and creates no spend history.
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerMissing)
    );
    assert!(!path.exists());

    Ledger::provision(&path).unwrap();
    let ledger = Ledger::open(100, Some(&path)).unwrap();
    charge_worst_case(&ledger, 90);
    drop(ledger);

    // Losing the file (or mounting an empty volume) must not reset the month's cap.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        Ledger::open(100, Some(&path)).err(),
        Some(Denied::LedgerMissing)
    );
    // An absent directory is not creatable either.
    let parent = path.parent().unwrap().to_path_buf();
    assert_eq!(
        Ledger::open(100, Some(&parent.join("absent").join("ledger.json"))).err(),
        Some(Denied::LedgerUnavailable)
    );
    assert!(Ledger::provision(&parent.join("absent").join("ledger.json")).is_err());
    for bad in [
        r#"{"month":"2026-1","reserved_micro_eur":1}"#,
        r#"{"month":"abcd-ef","reserved_micro_eur":1}"#,
        r#"{"month":"2026-13","reserved_micro_eur":1}"#,
        r#"{"month":"2026-01","reserved_micro_eur":-1}"#,
        r#"{"month":"2026-01","reserved_micro_eur":1,"extra":true}"#,
        r#"["2026-01",1,0]"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        assert_eq!(
            Ledger::open(100, Some(&path)).err(),
            Some(Denied::LedgerUnavailable),
            "{bad}"
        );
    }
    std::fs::remove_dir_all(parent).unwrap();
}

#[test]
fn metered_prices_must_be_positive() {
    let price = |input, output| Cost::Metered {
        input_micro_eur_per_million: input,
        output_micro_eur_per_million: output,
    };
    assert!(price(1, 1).priced());
    assert!(!price(0, 1).priced());
    assert!(!price(1, 0).priced());
    assert!(Cost::Free.priced());
}

mod metered {
    use super::*;
    use nabs_model_adapter::v1::{ProviderOutput, TokenUsage};
    use std::sync::atomic::AtomicUsize;

    struct Provider {
        calls: AtomicUsize,
        usage: Option<TokenUsage>,
        fail: bool,
    }

    impl ModelProvider for Provider {
        fn descriptor(&self) -> ModelDescriptor<'_> {
            ModelDescriptor {
                model_id: "fixture",
                generation: true,
                structured_proposals: false,
                embedding_dimensions: None,
                embedding_any_size: false,
            }
        }

        async fn invoke(
            &self,
            request: ModelRequest<'_>,
            _budget: CallBudget,
        ) -> Result<ProviderResponse, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(ProviderError::Unavailable);
            }
            Ok(ProviderResponse {
                output: match request {
                    ModelRequest::Embed { .. } => ProviderOutput::Embedding(vec![0.0]),
                    _ => ProviderOutput::Generation("ok".into()),
                },
                usage: self.usage,
            })
        }
    }

    const BUDGET: CallBudget = CallBudget {
        max_input_bytes: 1000,
        max_output_bytes: 1000,
        max_input_tokens: 1000,
        max_output_tokens: 100,
    };
    // 1000 input and 100 output tokens at 1,000 and 10,000 micro-EUR per million.
    const WORST: u64 = 1 + 1;
    const COST: Cost = Cost::Metered {
        input_micro_eur_per_million: 1_000,
        output_micro_eur_per_million: 10_000,
    };

    fn provider(usage: Option<(u32, u32)>, fail: bool) -> Provider {
        Provider {
            calls: AtomicUsize::new(0),
            usage: usage.map(|(input_tokens, output_tokens)| TokenUsage {
                input_tokens,
                output_tokens,
            }),
            fail,
        }
    }

    async fn chat(metered: &Metered<Provider>) -> Result<ProviderResponse, ProviderError> {
        metered
            .invoke(
                ModelRequest::Chat {
                    system: "s",
                    user: "u",
                },
                BUDGET,
            )
            .await
    }

    #[tokio::test]
    async fn every_request_kind_is_admitted_by_the_same_ledger_and_denied_calls_never_reach_the_provider()
     {
        let ledger = Arc::new(Ledger::open(2 * WORST, None).unwrap());
        let metered = Metered::new(provider(None, false), ledger.clone(), COST);
        let generate = || ModelRequest::Generate { prompt: "p" };
        assert!(chat(&metered).await.is_ok());
        assert!(metered.invoke(generate(), BUDGET).await.is_ok());
        assert_eq!(ledger.reserved(), 2 * WORST);
        assert_eq!(
            chat(&metered).await.err(),
            Some(ProviderError::BudgetExceeded)
        );
        assert_eq!(
            metered
                .invoke(ModelRequest::Embed { text: "t" }, BUDGET)
                .await
                .err(),
            Some(ProviderError::BudgetExceeded)
        );
        assert_eq!(metered.inner.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reported_usage_refunds_while_unknown_usage_and_failures_stay_charged() {
        let ledger = Arc::new(Ledger::open(1_000, None).unwrap());
        let known = Metered::new(provider(Some((100, 10)), false), ledger.clone(), COST);
        chat(&known).await.unwrap();
        assert_eq!(ledger.reserved(), 1);
        let unknown = Metered::new(provider(None, false), ledger.clone(), COST);
        chat(&unknown).await.unwrap();
        assert_eq!(ledger.reserved(), 1 + WORST);
        let failing = Metered::new(provider(None, true), ledger.clone(), COST);
        assert!(chat(&failing).await.is_err());
        assert_eq!(ledger.reserved(), 1 + 2 * WORST);
    }

    #[tokio::test]
    async fn free_routes_cost_nothing_and_stay_available_when_the_ledger_is_full() {
        let ledger = Arc::new(Ledger::open(WORST, None).unwrap());
        charge_worst_case(&ledger, WORST);
        let free = Metered::new(provider(None, false), ledger.clone(), Cost::Free);
        chat(&free).await.unwrap();
        assert_eq!(ledger.reserved(), WORST);
        let paid = Metered::new(provider(None, false), ledger, COST);
        assert!(chat(&paid).await.is_err());
    }

    #[tokio::test]
    async fn concurrent_calls_on_two_routes_share_one_cap() {
        let ledger = Arc::new(Ledger::open(5 * WORST, None).unwrap());
        let fast = Arc::new(Metered::new(provider(None, false), ledger.clone(), COST));
        let assistant = Arc::new(Metered::new(provider(None, false), ledger.clone(), COST));
        let mut tasks = Vec::new();
        for index in 0..20 {
            let route = if index % 2 == 0 {
                fast.clone()
            } else {
                assistant.clone()
            };
            tasks.push(tokio::spawn(async move { chat(&route).await.is_ok() }));
        }
        let mut admitted = 0;
        for task in tasks {
            admitted += usize::from(task.await.unwrap());
        }
        assert_eq!(admitted, 5);
        let calls =
            fast.inner.calls.load(Ordering::SeqCst) + assistant.inner.calls.load(Ordering::SeqCst);
        assert_eq!(calls, 5);
    }
}
