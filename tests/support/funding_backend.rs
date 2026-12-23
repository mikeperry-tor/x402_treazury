use super::credit_tests::observed_credit;
use super::*;
use crate::rotation::{config::WalletConfig, store::Store, transaction::TransactionFacts};
use crate::treasury::actor::{self, ObservedCommand};
use serde_json::json;

#[tokio::test]
async fn concrete_backend_validates_persisted_bindings_before_command_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut store,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    let (store, worker) = StoreHandle::spawn(store);
    let (treasury, mut commands) = actor::channel();
    let policy = || {
        serde_json::from_value::<WalletConfig>(json!({"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"5"}},"max_api_payment_usdc":"1"})).unwrap()
    };
    let mut backend = Backend {
        treasury,
        store: store.clone(),
        near: super::super::near::NearClient::new(None).unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: std::collections::BTreeMap::from([("pool".into(), policy())]),
        funding: serde_json::from_value(
            json!({"base_rpc_url_env":"BASE","confidentiality":"public"}),
        )
        .unwrap(),
    };
    let request = super::super::near::request(
        &super::super::near::Assets {
            origin: "nep141:zec.omft.near".into(),
            destination: "nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near".into(),
        },
        &job.recipient,
        crate::rotation::near::PUBLIC_REFUND_UA,
        &job.target,
        "public",
        100,
        now().unwrap() + 1000,
        false,
    )
    .unwrap();
    let response = json!({"quoteRequest":request,"quote":{"amountIn":"100000","amountOut":job.target,"amountInUsd":"5.25","depositAddress":"t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F","deadline":request["deadline"]}});
    let quote = Quote {
        sizing_preview: None,
        request,
        response,
        input: 100000,
        deadline: now().unwrap() + 1000,
        deposit: Some("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into()),
    };
    let original_job = job.clone();
    let original_quote = serde_json::to_vec(&quote).unwrap();
    store
        .call(move |s| s.save_fixture_quote(&original_job, &original_quote))
        .await
        .unwrap();
    // Reopening configuration under a new lookup name must resume the original
    // accepted quote and select sizing using the renamed group's current profile.
    let job_id = job.id.clone();
    let pool_id = job.pool_id.clone();
    let job = store
        .call(move |s| {
            assert_eq!(s.rename_capacity_group("pool", "renamed")?, pool_id);
            s.funding_job(&job_id)?
                .context("renamed funding job missing")
        })
        .await
        .unwrap();
    backend.wallets = std::collections::BTreeMap::from([("renamed".into(), policy())]);
    assert_eq!(
        backend.sizing_policy(&job).await.unwrap().minimum(),
        5_000_000
    );
    let before = serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap();
    for field in [
        "recipient",
        "amount",
        "confidentiality",
        "input",
        "deposit",
        "deadline",
        "request",
        "response",
    ] {
        let mut bad = quote.clone();
        match field {
            "recipient" | "amount" | "confidentiality" => {
                let value = match field {
                    "recipient" => json!(format!("0x{:040x}", 9)),
                    "amount" => json!("4000000"),
                    _ => json!("basic"),
                };
                bad.request[field] = value.clone();
                bad.response["quoteRequest"][field] = value;
                if field == "amount" {
                    bad.response["quote"]["amountOut"] = json!("4000000");
                    bad.response["quote"]["amountInUsd"] = json!("4");
                }
            }
            "input" => {
                bad.input = 90_000;
                bad.response["quote"]["amountIn"] = json!("90000");
            }
            "deposit" => {
                bad.deposit = Some("t1different-deposit".into());
                bad.response["quote"]["depositAddress"] = json!("t1different-deposit");
            }
            "deadline" => {
                bad.deadline += 1;
                bad.response["quote"]["deadline"] = json!(
                    chrono::DateTime::from_timestamp(bad.deadline as i64, 0)
                        .unwrap()
                        .to_rfc3339()
                );
            }
            "request" => {
                bad.request["opaque"] = json!("changed");
                bad.response["quoteRequest"] = bad.request.clone();
            }
            "response" => bad.response["opaque"] = json!("changed"),
            _ => unreachable!(),
        }
        let error = backend.prepare(&job, &bad).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("persisted funding quote mismatch"),
            "{field}: {error}"
        );
        assert!(commands.test_is_empty(), "{field} dispatched a command");
    }
    let (result, observed) = tokio::join!(backend.prepare(&job, &quote), commands.test_observe());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("fixture command observed")
    );
    let ObservedCommand::Prepare(prepared) = observed else {
        panic!("wrong command")
    };
    assert_eq!(prepared.operation_id, job.operation_id);
    assert_eq!(prepared.pool_id, Some(job.pool_id.clone()));
    assert_eq!(prepared.recipient, quote.deposit.clone().unwrap());
    assert_eq!(prepared.amount_zatoshis, 100000);
    assert_eq!(
        before,
        serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap()
    );
    // Model a quote crossing its returned deadline after the scheduler commits PREPARING.
    // The concrete adapter must prove no treasury command was dispatched, so the
    // store can defer and refresh without creating source transaction work.
    let other = store
        .call(|s| Ok(s.funding_jobs()?.remove(1)))
        .await
        .unwrap();
    let mut expired = quote.clone();
    expired.request["recipient"] = json!(other.recipient);
    expired.response["quoteRequest"] = expired.request.clone();
    expired.deadline = now().unwrap() - 1;
    expired.response["quote"]["deadline"] = json!(
        chrono::DateTime::from_timestamp(expired.deadline as i64, 0)
            .unwrap()
            .to_rfc3339()
    );
    let j = other.clone();
    let encoded = serde_json::to_vec(&expired).unwrap();
    store
        .call(move |s| s.save_fixture_quote(&j, &encoded))
        .await
        .unwrap();
    let error = backend.prepare(&other, &expired).await.unwrap_err();
    assert!(error.is::<crate::rotation::transaction::PreparationDeferred>());
    assert!(commands.test_is_empty());
    let archived_quote = serde_json::to_vec(&expired).unwrap();
    let refreshed = other.clone();
    store
        .call(move |s| {
            s.require_unstarted_preparation(&refreshed.operation_id)?;
            s.refresh_unprepared_quote_for_operation(&refreshed.id, &refreshed.operation_id)?;
            assert_eq!(
                s.funding_status_quote(&refreshed.id, &refreshed.operation_id)?
                    .as_slice(),
                archived_quote
            );
            s.require_unstarted_preparation(&refreshed.operation_id)?;
            assert!(!s.operation_pending(&refreshed.operation_id)?);
            let replacement = s.funding_job(&refreshed.id)?.unwrap();
            assert_ne!(replacement.operation_id, refreshed.operation_id);
            s.require_unstarted_preparation(&replacement.operation_id)?;
            Ok(())
        })
        .await
        .unwrap();
    let j = job.clone();
    let bytes = serde_json::to_vec(&quote).unwrap();
    store
        .call(move |s| {
            s.save_fixture_quote(&j, &bytes)?;
            s.accept_preparation(&j.operation_id, Some(&j.pool_id), 110000, None)?;
            let revision = s.snapshot()?.0;
            s.prepare_with_facts(
                &j.operation_id,
                revision,
                b"next",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(TransactionFacts {
                    txid: crate::rotation::store::test_support::transaction_txid(100),
                    expiry_height: 100,
                    amount_zatoshis: 100000,
                    fee_zatoshis: 10000,
                    deadline: Some(u64::MAX),
                }),
            )?;
            Ok(())
        })
        .await
        .unwrap();
    backend.funding.confidentiality = "basic".into();
    assert!(
        backend
            .submit(&job)
            .await
            .unwrap_err()
            .to_string()
            .contains("funding mode changed")
    );
    backend.funding.confidentiality = "public".into();
    // A later configuration edit has no per-quote ZEC budget to re-veto accepted
    // work. Submission reaches the treasury owner under the prepared caps.
    let (submitted, observed) = tokio::join!(backend.submit(&job), commands.test_observe());
    assert!(matches!(observed, ObservedCommand::Submit(_, _)));
    assert!(
        submitted
            .unwrap_err()
            .to_string()
            .contains("fixture command observed")
    );
    assert!(commands.test_is_empty());
    backend.wallets.insert("renamed".into(), policy());
    let (result, observed) = tokio::join!(backend.submit(&job), commands.test_observe());
    assert!(result.is_err());
    let ObservedCommand::Submit(id, retry) = observed else {
        panic!("wrong command")
    };
    assert_eq!(id, job.operation_id);
    // A stale FundingJob cannot read a successor operation's quote during submit.
    let replacement = store
        .call({
            let id = other.id.clone();
            move |s| Ok(s.funding_job(&id)?.unwrap())
        })
        .await
        .unwrap();
    let mut replacement_quote = quote.clone();
    replacement_quote.request["amount"] = json!(replacement.target);
    replacement_quote.request["recipient"] = json!(replacement.recipient);
    replacement_quote.response["quoteRequest"] = replacement_quote.request.clone();
    let replacement_bytes = serde_json::to_vec(&replacement_quote).unwrap();
    store
        .call(move |s| s.save_fixture_quote(&replacement, &replacement_bytes))
        .await
        .unwrap();
    let stale_error = backend.submit(&other).await.unwrap_err();
    assert!(
        stale_error
            .to_string()
            .contains("funding operation binding changed"),
        "{stale_error:#}"
    );
    assert!(commands.test_is_empty());
    assert!(!retry);
    let (recovered, observed) = tokio::join!(
        backend.recover_with_policy(&job, true),
        commands.test_observe()
    );
    assert!(matches!(
        recovered.unwrap().map(|result| result.outcome),
        Some(crate::treasury::recovery::RecoveryOutcome::Waiting(
            "waiting_for_transaction_expiry"
        ))
    ));
    let ObservedCommand::RecoverFunding(id, allowed) = observed else {
        panic!("wrong recovery command")
    };
    assert_eq!(id, job.id);
    assert_eq!(allowed, backend.funding.auto_fund);
    backend.funding.auto_fund = false;
    assert!(
        backend
            .submit(&job)
            .await
            .unwrap_err()
            .to_string()
            .contains("funding_disabled")
    );
    assert!(commands.test_is_empty());
    let (recovered, observed) = tokio::join!(
        backend.recover_with_policy(&job, true),
        commands.test_observe()
    );
    assert!(recovered.unwrap().is_some());
    assert!(matches!(
        observed,
        ObservedCommand::RecoverFunding(_, false)
    ));
    let (result, observed) = tokio::join!(backend.reconcile(&job), commands.test_observe());
    assert!(result.is_err());
    let ObservedCommand::Reconcile(id) = observed else {
        panic!("wrong command")
    };
    assert_eq!(id, job.operation_id);
    // Count actual commands crossing the production backend/treasury boundary.
    // The fixture rejects ordinary reconciliation; recovery reports an owned
    // observation. Diagnostic timeout alone cannot authorize recovery; buried
    // signed expiry under canonical SDK coverage selects the one proof owner.
    // A duplicate command either violates the match or times out.
    let (id, operation) = (job.id.clone(), job.operation_id.clone());
    store
        .call(move |s| {
            s.request_broadcast(&operation, now()?, 1, false)?;
            s.finish_funding_if_proven(&id, &operation).map(|_| ())
        })
        .await
        .unwrap();
    let coordinator = FundingWorker::new(store.clone(), backend, 60);
    for (timed_out, proof_due) in [(false, false), (true, false), (false, true)] {
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        let current = store
            .call(move |s| {
                if timed_out {
                    s.mark_funding_operation_timeout(&id, &operation)?;
                }
                if proof_due {
                    let revision = s.snapshot()?.0;
                    s.save_sync_snapshot(
                        revision,
                        b"canonical proof coverage",
                        Some(crate::rotation::store::SyncObservation {
                            phase: crate::rotation::store::SyncPhase::Ready,
                            last_error: None,
                            snapshot_revision: revision,
                            started_snapshot_revision: None,
                            checked_at: Some(1),
                            checkpoint_at: 1,
                            scanned_blocks: 102,
                            target_height: Some(102),
                            observed_tip_height: Some(102),
                            height: Some(102),
                            confirmations: 2,
                            confirmed_pool_balances_zatoshis: None,
                            confirmed_shielded_zatoshis: 0,
                            spendable_shielded_zatoshis: 0,
                        }),
                    )?;
                }
                s.funding_job(&id)?.context("fixture job missing")
            })
            .await
            .unwrap();
        let clock = TickClock {
            epoch: now().unwrap(),
            started: tokio::time::Instant::now(),
        };
        let (result, observed) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                coordinator.source_step(&current, &clock, true),
                commands.test_observe()
            )
        })
        .await
        .unwrap();
        match observed {
            ObservedCommand::Reconcile(id) if !proof_due => {
                assert_eq!(id, job.operation_id);
                assert!(result.is_err());
            }
            ObservedCommand::RecoverFunding(id, false) if proof_due => {
                assert_eq!(id, job.id);
                assert!(matches!(result.unwrap(), Observation::None));
            }
            _ => panic!("wrong source command or duplicate ordinary observation"),
        }
        assert!(commands.test_is_empty());
        let operation = job.operation_id.clone();
        assert_eq!(
            store
                .call(move |s| Ok(s.operation(&operation)?.attempts))
                .await
                .unwrap(),
            1
        );
    }
    let FundingWorker {
        backend: owned_backend,
        store: owned_store,
        ..
    } = coordinator;
    drop(owned_store);
    backend = std::sync::Arc::try_unwrap(owned_backend)
        .ok()
        .unwrap()
        .into_inner();
    let id = job.operation_id.clone();
    store.call(move |s| s.confirm_spend(&id)).await.unwrap();
    assert!(backend.reconcile(&job).await.unwrap());
    assert!(commands.test_is_empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let timestamp = now().unwrap();
    let rpc = move |axum::Json(v): axum::Json<serde_json::Value>| async move {
        let result = match v["method"].as_str().unwrap() {
            "eth_chainId" => json!("0x2105"),
            "eth_getBlockByNumber" => {
                let height = if matches!(v["params"][0].as_str(), Some("latest" | "finalized")) {
                    100
                } else {
                    u64::from_str_radix(
                        v["params"][0].as_str().unwrap().trim_start_matches("0x"),
                        16,
                    )
                    .unwrap()
                };
                json!({"number":format!("0x{height:x}"),"hash":format!("0x{height:064x}"),"timestamp":format!("0x{timestamp:x}")})
            }
            "eth_call" => json!(format!("0x{:064x}", 5000000)),
            _ => panic!("unexpected RPC"),
        };
        axum::Json(json!({"jsonrpc":"2.0","id":1,"result":result}))
    };
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = requests.clone();
    let server = tokio::spawn(async move {
        let app = axum::Router::new()
            .route("/", axum::routing::post(rpc))
            .route(
                "/forbidden",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::FORBIDDEN, "secret upstream body")
                }),
            )
            .route(
                "/limited",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        "secret upstream body",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        next.run(request).await
                    }
                },
            ));
        axum::serve(listener, app).await.unwrap();
    });
    // Keep blocking Store publication from auto-advancing the paused clock;
    // each intended new acquisition explicitly advances its actual due time.
    let active = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    tokio::time::pause();
    let mut expected = serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap();
    let address = expected["pools"][0]["addresses"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["id"] == job.wallet_id)
        .unwrap();
    address["balance_refresh_error"] = json!("observation_unavailable");
    for (path, code) in [("forbidden", "403"), ("limited", "429")] {
        let due = store.balance_due(&job.wallet_id).await;
        tokio::time::advance(due.saturating_duration_since(tokio::time::Instant::now())).await;
        backend.base = super::super::base::BaseRpc::new(&format!("{url}/{path}")).unwrap();
        let error = observed_credit(&backend.observations(), job.clone())
            .await
            .unwrap_err()
            .context("base_credit_unverified");
        let category = safe_error(&error, FundingStep::Credit);
        assert!(category.contains(code), "{category}");
        assert!(category.contains("retaining reservations"));
        assert!(!category.contains("secret"));
        let count = requests.load(std::sync::atomic::Ordering::SeqCst);
        let cached = observed_credit(&backend.observations(), job.clone())
            .await
            .unwrap_err();
        assert_eq!(safe_error(&cached, FundingStep::Credit), category);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            count,
            "cached failure must not issue another RPC"
        );
        assert_eq!(
            expected,
            serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap(),
            "only the explicit advisory failure field may change"
        );
    }
    backend.base = super::super::base::BaseRpc::new(&url).unwrap();
    let due = store.balance_due(&job.wallet_id).await;
    tokio::time::advance(due.saturating_duration_since(tokio::time::Instant::now())).await;
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_credit BEFORE UPDATE OF readiness_requirement ON funding_jobs BEGIN SELECT RAISE(ABORT,'private sqlite path'); END;").unwrap();
    let before = serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap();
    let failure = observed_credit(&backend.observations(), job.clone())
        .await
        .unwrap_err();
    let category = safe_error(&failure, FundingStep::Credit);
    assert!(
        category.contains("local credit state could not be committed"),
        "{category}"
    );
    for forbidden in ["RPC access", "rate limits", "private", "secret"] {
        assert!(!category.contains(forbidden), "{category}");
    }
    let count = requests.load(std::sync::atomic::Ordering::SeqCst);
    db.execute_batch("DROP TRIGGER reject_credit;").unwrap();
    drop(db);
    let cached = observed_credit(&backend.observations(), job.clone())
        .await
        .unwrap_err();
    assert_eq!(safe_error(&cached, FundingStep::Credit), category);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), count);
    assert_eq!(
        before,
        serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap()
    );
    let mut missing = job.clone();
    missing.wallet_id = "not-a-candidate".into();
    assert!(
        observed_credit(&backend.observations(), missing.clone())
            .await
            .unwrap_err()
            .is::<crate::rotation::store::balances::AdvisoryIdentityUnavailable>()
    );
    assert_eq!(
        before,
        serde_json::to_value(store.call(|s| s.status()).await.unwrap()).unwrap()
    );
    let due = store.balance_due(&job.wallet_id).await;
    tokio::time::advance(due.saturating_duration_since(tokio::time::Instant::now())).await;
    observed_credit(&backend.observations(), job.clone())
        .await
        .unwrap();
    // Advisory credit publication does not acquire the payment group's lock.
    let gate = store.group_gate(&job.pool_id).unwrap();
    let guard = gate.lock().await;
    observed_credit(&backend.observations(), job.clone())
        .await
        .unwrap();
    drop(guard);
    assert!(commands.test_is_empty());
    server.abort();
    drop(backend);
    drop(store);
    worker.await.unwrap();
    active.abort();
}

#[test]
fn credit_persistence_diagnostics_do_not_misidentify_local_failures_as_rpc_errors() {
    for (reason, expected) in [
        (
            "insufficient confirmed credit",
            "no positive confirmed credit yet",
        ),
        (
            "credit verification requires an allocated candidate",
            "candidate role changed during verification",
        ),
        (
            "secret sqlite path and private wallet identifier",
            "local credit state could not be committed",
        ),
    ] {
        let error = anyhow::anyhow!(reason)
            .context(super::super::base::VerificationStage(
                "funding credit persistence",
            ))
            .context("base_credit_unverified");
        let public = safe_error(&error, FundingStep::Credit);
        assert!(public.contains(expected), "{public}");
        assert!(public.contains("retaining reservations"));
        assert!(!public.contains("RPC"));
        assert!(!public.contains("secret"));
        assert!(!public.contains("private"));
    }
}

#[test]
fn near_diagnostics_preserve_stage_and_safe_categories_only() {
    for (reason, expected) in [
        ("near_http_503", "HTTP 503"),
        ("near_http_429", "HTTP 429"),
        ("near_unavailable: timeout", "request timeout"),
        ("near_unavailable: connect", "connection failure"),
        ("near_unavailable: transport", "request transport failure"),
        (
            "near_response_failed: body transport",
            "response body transport failure",
        ),
        ("invalid NEAR JSON", "invalid JSON response"),
        (
            "near_bridge_minimum_atomic:400000",
            "bridge minimum below offer",
        ),
        ("quote output mismatch", "output target mismatch"),
        (
            "quote binding mismatch: secret-recipient",
            "quote binding mismatch",
        ),
        ("near_http_503 secret-token", "validation or internal error"),
    ] {
        let error = anyhow::anyhow!(reason).context(NearStage("quote"));
        let public = safe_error(&error, FundingStep::Quote);
        assert!(
            public.contains(expected) && public.contains("NEAR quote"),
            "{public}"
        );
        assert!(!public.contains("secret"), "{public}");
    }
    let error = anyhow::anyhow!("invalid token catalog").context(NearStage("asset catalog"));
    assert!(
        safe_error(&error, FundingStep::Quote)
            .contains("NEAR asset catalog: invalid asset catalog")
    );
}

#[test]
fn permit_denial_remains_actionable_without_leaking_registry_errors() {
    let error = anyhow::anyhow!("private registry path and database detail")
        .context(crate::rotation::error::AdmissionError::FundingPermitDenied);
    let message = super::safe_error(&error, super::FundingStep::Prepare);
    assert!(message.contains("qualification_funding_denied"));
    assert!(message.contains("inspect qualification registry"));
    assert!(!message.contains("private registry path"));
}

#[test]
fn only_typed_confirmation_waits_are_classified_as_progress() {
    let credit = |reason| {
        anyhow::anyhow!("{}", reason)
            .context(super::super::base::VerificationStage(
                "funding credit persistence",
            ))
            .context("base_credit_unverified")
    };
    assert_eq!(
        waiting_reason(&credit("insufficient confirmed credit")),
        None
    );
    for reason in [
        "disk failure",
        "candidate role changed",
        "confirmation disagrees with wallet sync",
        "treasury_sync_stale",
    ] {
        assert_eq!(waiting_reason(&credit(reason)), None);
        assert_eq!(waiting_reason(&anyhow::anyhow!("{}", reason)), None);
    }
    assert_eq!(
        waiting_reason(&anyhow::anyhow!("insufficient confirmed credit")),
        None
    );
    assert!(
        waiting_reason(&anyhow::Error::new(
            crate::rotation::transaction::RecoveryEvidenceError::ConfirmationPending,
        ))
        .is_some()
    );
}

#[tokio::test]
async fn quote_http_is_independent_only_after_the_owned_refund_prerequisite() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let dir = tempfile::tempdir().unwrap();
    let mut owner = crate::treasury::Treasury::create(
        dir.path().join("state"), dir.path().join("key"), 2_000_000,
        Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
    ).await.unwrap();
    owner.configure_sync(
        crate::treasury::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
    );
    let pool = owner
        .ensure_capacity_group(
            "pool".into(),
            crate::rotation::store::test_support::reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(
            pool.clone(),
            crate::rotation::store::AllocationKind::Small,
            true,
        )
        .await
        .unwrap();
    let store = owner.store_handle();
    let job = store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route("/v0/tokens", get({
        let calls = calls.clone();
        move || { let calls = calls.clone(); async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Json(serde_json::from_str::<serde_json::Value>(include_str!("../fixtures/near/tokens.json")).unwrap())
        }}
    })).route("/v0/quote", post({
        let calls = calls.clone();
        move |Json(request): Json<serde_json::Value>| { let calls = calls.clone(); async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let mut response = json!({"quoteRequest":request,"quote":{"amountIn":"100000","amountOut":"5000000","minAmountOut":"4875000","amountInUsd":"5.25"}});
            if request["dry"] == false {
                assert_eq!(request["swapType"], "EXACT_INPUT");
                assert_eq!(request["amount"], "100000");
                response["quote"]["depositAddress"] = json!("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F");
                response["quote"]["deadline"] = request["deadline"].clone();
            }
            Json(response)
        }}
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (treasury, commands) = actor::channel();
    let backend = Backend {
treasury, store: store.clone(), near: super::super::near::NearClient::test_at(&origin).unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: [("pool".into(), serde_json::from_value(json!({"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"5"}},"max_api_payment_usdc":"1"})).unwrap())].into(),
        funding: serde_json::from_value(json!({"base_rpc_url_env":"BASE","confidentiality":"public"})).unwrap(),
        };
    let expected = job.clone();
    let prerequisite = tokio::spawn(async move {
        let mut backend = backend;
        let request = backend.quote_prerequisite(&job).await.unwrap();
        (backend, request)
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while commands.test_is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!prerequisite.is_finished());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "quote cannot bypass its treasury prerequisite"
    );
    let stop = CancellationToken::new();
    let actor = tokio::spawn(
        owner.run_commands(
            commands,
            crate::treasury::submission::GrpcSubmission::new(
                "http://127.0.0.1:1".into(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
            stop.clone(),
        ),
    );
    let (backend, request) = prerequisite.await.unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "prerequisite has no unsigned HTTP work"
    );
    let observations = backend.observations();
    let backend = tokio::sync::Mutex::new(backend);
    let source_owner = backend.lock().await;
    let quote = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        observations.quote(request.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(quote.request["recipient"], expected.recipient);
    assert_eq!(quote.request["amount"], "100000");
    assert_eq!(
        quote.sizing_output_atomic().unwrap().to_string(),
        expected.target
    );
    assert_eq!(quote.output_atomic().unwrap().to_string(), expected.target);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "one asset read, dry sizing preview and executable quote while source backend remains owned"
    );
    let (id, operation) = (expected.id.clone(), expected.operation_id.clone());
    let encoded = serde_json::to_vec(&quote).unwrap();
    let target = expected.target.clone();
    store
        .call(move |s| s.save_funding_quote_for_operation(&id, &operation, &encoded, &target))
        .await
        .unwrap();
    assert!(
        observations.quote(request).await.is_err(),
        "completed prerequisite cannot replay quote acquisition after acceptance"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let status = store.call(|s| s.status()).await.unwrap();
    assert!(status.treasury_operations.is_empty());
    assert!(!status.outgoing_pending);
    let db = rusqlite::Connection::open_with_flags(
        dir.path().join("state/state.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM operation_network WHERE preparation IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    drop(source_owner);
    drop(backend);
    drop(observations);
    drop(store);
    stop.cancel();
    actor.await.unwrap().unwrap();
    server.abort();
}

#[test]
fn funding_preparation_diagnostics_distinguish_shortage_from_other_deferrals() {
    use crate::rotation::{error::FundingCondition, transaction::PreparationDeferred};

    let shortage = safe_error(
        &anyhow::Error::new(FundingCondition::InsufficientFunds),
        FundingStep::Prepare,
    );
    let wrapped_shortage = safe_error(
        &anyhow::Error::new(FundingCondition::InsufficientFunds)
            .context(PreparationDeferred)
            .context("private upstream prose"),
        FundingStep::Prepare,
    );
    assert_eq!(shortage, wrapped_shortage);
    assert!(shortage.starts_with("treasury_insufficient_spendable_funds;"));
    assert!(shortage.contains("treasury funds could not be assessed"));
    assert!(!shortage.contains("add ZEC"));
    assert!(shortage.contains("funding retry automatically"));
    assert!(shortage.contains("wallet status --config FILE"));
    for excluded in [
        "sync unavailable",
        "private upstream prose",
        "wallet init",
        "wallet address",
    ] {
        assert!(!shortage.contains(excluded), "{shortage}");
    }

    let deferred = safe_error(
        &anyhow::anyhow!("private proposal or sync failure").context(PreparationDeferred),
        FundingStep::Prepare,
    );
    assert!(deferred.starts_with("treasury_preparation_deferred;"));
    assert!(deferred.contains("checks will retry"));
    for excluded in [
        "sync unavailable",
        "no calculation started",
        "private proposal or sync failure",
        "insufficient",
    ] {
        assert!(!deferred.contains(excluded), "{deferred}");
    }
}

#[test]
fn startup_condition_classification_uses_producer_types_not_message_copies() {
    use crate::rotation::error::{AdmissionError, FundingCondition};
    for condition in [
        FundingCondition::Disabled,
        FundingCondition::CostLimit,
        FundingCondition::AmountLimit,
        FundingCondition::InsufficientFunds,
    ] {
        let text = condition.to_string();
        assert_eq!(super::funding_condition(&anyhow::anyhow!(text)), None);
        assert_eq!(
            super::funding_condition(
                &anyhow::Error::new(condition).context("arbitrary annotation")
            ),
            Some(condition)
        );
    }
    assert_eq!(
        super::funding_condition(&anyhow::Error::new(crate::rotation::near::HttpStatus(401))),
        Some(FundingCondition::AuthenticationRequired)
    );
    assert_eq!(
        super::funding_condition(&anyhow::anyhow!("near_http_401")),
        None
    );
    assert_eq!(
        super::funding_condition(&anyhow::Error::new(AdmissionError::FundingPermitDenied)),
        Some(FundingCondition::QualificationDenied)
    );
}

#[tokio::test]
async fn sizing_policy_resolves_the_job_slot_range() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::config::ReservesConfig {
        small: crate::rotation::config::ReserveConfig {
            funding_amount_usdc: None,
            min_funding_amount_usdc: Some("2".into()),
            max_funding_amount_usdc: Some("5".into()),
        },
        large: Some(crate::rotation::config::ReserveConfig {
            funding_amount_usdc: None,
            min_funding_amount_usdc: Some("10".into()),
            max_funding_amount_usdc: Some("25".into()),
        }),
    };
    let pool = store
        .ensure_capacity_group(
            "pool",
            &reserves,
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    store
        .allocate_capacity_kind(&pool, crate::rotation::store::AllocationKind::Small, true)
        .unwrap();
    store
        .allocate_capacity_kind(&pool, crate::rotation::store::AllocationKind::Large, true)
        .unwrap();
    let jobs = store.funding_jobs().unwrap();
    let small = jobs
        .iter()
        .find(|job| job.target == "2000000")
        .unwrap()
        .clone();
    let large = jobs
        .iter()
        .find(|job| job.target == "10000000")
        .unwrap()
        .clone();
    let (store, _owner) = StoreHandle::spawn(store);
    let (treasury, _commands) = actor::channel();
    let backend = Backend {
treasury,
        store,
        near: super::super::near::NearClient::new(None).unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: [(
            "pool".into(),
            serde_json::from_value(json!({"mode":"zcash_rotation","reserves":{"small":{"min_funding_amount_usdc":"2","max_funding_amount_usdc":"5"},"large":{"min_funding_amount_usdc":"10","max_funding_amount_usdc":"25"}},"max_api_payment_usdc":"1"})).unwrap(),
        )]
        .into(),
        funding: serde_json::from_value(json!({"base_rpc_url_env":"BASE","confidentiality":"public"})).unwrap(),
        };
    assert_eq!(
        backend.sizing_policy(&small).await.unwrap(),
        crate::rotation::config::SizingPolicy::Range {
            minimum: 2_000_000,
            maximum: 5_000_000,
        }
    );
    assert_eq!(
        backend.sizing_policy(&large).await.unwrap(),
        crate::rotation::config::SizingPolicy::Range {
            minimum: 10_000_000,
            maximum: 25_000_000,
        }
    );
}

#[tokio::test]
async fn quote_prerequisite_draws_and_persists_within_the_configured_slot_range() {
    use crate::rotation::config::ReservesConfig;
    use crate::rotation::store::AllocationKind;
    use tokio_util::sync::CancellationToken;

    let dir = tempfile::tempdir().unwrap();
    let mut owner = crate::treasury::Treasury::create(
        dir.path().join("state"),
        dir.path().join("key"),
        2_000_000,
        Some(zeroize::Zeroizing::new(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
                .into(),
        )),
    )
    .await
    .unwrap();
    owner.configure_sync(
        crate::treasury::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
    );
    let reserves = ReservesConfig {
        small: crate::rotation::config::ReserveConfig {
            funding_amount_usdc: None,
            min_funding_amount_usdc: Some("2".into()),
            max_funding_amount_usdc: Some("5".into()),
        },
        large: None,
    };
    let pool = owner
        .ensure_capacity_group(
            "pool".into(),
            reserves,
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    for (name, cap) in [
        ("higher", 2_000_000),
        ("lower", 100_000),
        ("expired", 100_000),
    ] {
        let group = owner
            .ensure_capacity_group(
                name.into(),
                ReservesConfig::default(),
                Some(alloy_primitives::U256::from(cap)),
                0,
            )
            .await
            .unwrap();
        owner
            .allocate_capacity_kind(group, AllocationKind::Small, true)
            .await
            .unwrap();
    }
    let store = owner.store_handle();
    let job = store
        .call(|s| {
            Ok(s.funding_jobs()?
                .into_iter()
                .find(|job| job.pool_name == "pool")
                .unwrap())
        })
        .await
        .unwrap();
    let (treasury, commands) = actor::channel();
    let mut backend = Backend {
treasury,
        store: store.clone(),
        near: super::super::near::NearClient::test_at("http://127.0.0.1:1").unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: [(
            "pool".into(),
            serde_json::from_value(json!({"mode":"zcash_rotation","reserves":{"small":{"min_funding_amount_usdc":"2","max_funding_amount_usdc":"5"}},"max_api_payment_usdc":"1"})).unwrap(),
        )]
        .into(),
        funding: serde_json::from_value(
            json!({"base_rpc_url_env":"BASE","confidentiality":"public"}),
        )
        .unwrap(),
        };
    for (name, cap) in [("higher", "2"), ("lower", "0.10"), ("expired", "0.10")] {
        backend.wallets.insert(
            name.into(),
            serde_json::from_value(json!({
                "mode":"zcash_rotation", "max_api_payment_usdc":cap
            }))
            .unwrap(),
        );
    }
    let stop = CancellationToken::new();
    let actor = tokio::spawn(
        owner.run_commands(
            commands,
            crate::treasury::submission::GrpcSubmission::new(
                "http://127.0.0.1:1".into(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
            stop.clone(),
        ),
    );
    let request = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        backend.quote_prerequisite(&job),
    )
    .await
    .expect("quote prerequisite completed")
    .unwrap();
    let target: u64 = request.target.parse().unwrap();
    assert!((2_000_000..=5_000_000).contains(&target));
    assert_eq!(request.limits.max_output, 5_000_000);
    let job_id = job.id.clone();
    let operation = job.operation_id.clone();
    let redrawn = store
        .call(move |s| s.reselect_quote_terms(&job_id, &operation, "4000000", "4500000"))
        .await
        .unwrap();
    let reused = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        backend.quote_prerequisite(&job),
    )
    .await
    .expect("redrawn prerequisite completed")
    .unwrap();
    assert_eq!(reused.target, redrawn.target.to_string());
    assert_eq!(reused.limits.max_output, 5_000_000);
    let id = job.id.clone();
    let saved = store
        .call(move |s| s.quote_terms_snapshot(&id))
        .await
        .unwrap();
    let jobs = store.call(|s| s.funding_jobs()).await.unwrap();
    let job = |name| jobs.iter().find(|job| job.pool_name == name).unwrap();
    for (group, range) in [
        ("higher", 2_000_000..=3_000_000),
        ("lower", 100_000..=200_000),
        ("expired", 100_000..=200_000),
    ] {
        let request = backend.quote_prerequisite(job(group)).await.unwrap();
        assert!(range.contains(&request.target.parse::<u64>().unwrap()));
    }
    drop(backend);
    drop(store);
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), actor)
        .await
        .expect("treasury actor shutdown")
        .unwrap()
        .unwrap();
    assert_eq!(saved, Some((redrawn.target.to_string(), "5000000".into())));
}

#[tokio::test]
async fn sizing_policy_uses_the_default_small_range_when_reserves_are_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::config::ReservesConfig::default(),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    store
        .allocate_capacity_kind(&pool, crate::rotation::store::AllocationKind::Small, true)
        .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    assert_eq!(job.target, "1000000");
    let (store, _owner) = StoreHandle::spawn(store);
    let (treasury, _commands) = actor::channel();
    let backend = Backend {
        treasury,
        store,
        near: super::super::near::NearClient::new(None).unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: [(
            "pool".into(),
            serde_json::from_value(json!({"mode":"zcash_rotation","max_api_payment_usdc":"1"}))
                .unwrap(),
        )]
        .into(),
        funding: serde_json::from_value(
            json!({"base_rpc_url_env":"BASE","confidentiality":"public"}),
        )
        .unwrap(),
    };
    assert_eq!(
        backend.sizing_policy(&job).await.unwrap(),
        crate::rotation::config::SizingPolicy::AutoSmall {
            seed: 1_000_000,
            maximum: 3_000_000,
        }
    );
}

#[tokio::test]
async fn sizing_policy_uses_the_default_large_range_for_an_empty_slot() {
    let config: WalletConfig = serde_json::from_value(
        json!({"mode":"zcash_rotation","reserves":{"large":{}},"max_api_payment_usdc":"1"}),
    )
    .unwrap();
    let WalletConfig::ZcashRotation { reserves, .. } = config.clone() else {
        panic!("managed config")
    };
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &reserves,
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    store
        .allocate_capacity_kind(&pool, crate::rotation::store::AllocationKind::Large, true)
        .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    let (store, _owner) = StoreHandle::spawn(store);
    let (treasury, _commands) = actor::channel();
    let backend = Backend {
        treasury,
        store,
        near: super::super::near::NearClient::new(None).unwrap(),
        base: super::super::base::BaseRpc::new("http://127.0.0.1:1").unwrap(),
        wallets: [("pool".into(), config)].into(),
        funding: serde_json::from_value(
            json!({"base_rpc_url_env":"BASE","confidentiality":"public"}),
        )
        .unwrap(),
    };
    assert_eq!(
        backend.sizing_policy(&job).await.unwrap(),
        crate::rotation::config::SizingPolicy::Range {
            minimum: 10_000_000,
            maximum: 25_000_000,
        }
    );
}
