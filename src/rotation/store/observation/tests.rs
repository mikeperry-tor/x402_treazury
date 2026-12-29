use super::*;

fn cached(failures: u32) -> Owner {
    Arc::new(tokio::sync::Mutex::new(Observation {
        due: Some(Instant::now() + CADENCE),
        failures,
        outcome: if failures == 0 {
            Outcome::Value(U256::ZERO)
        } else {
            Outcome::Unavailable
        },
    }))
}

fn fixture() -> (
    tempfile::TempDir,
    StoreHandle,
    tokio::task::JoinHandle<()>,
    Vec<String>,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::test_capacity::declare_and_allocate!(
        state,
        "pool",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(U256::from(100)),
        0
    )
    .unwrap();
    let wallets = state
        .funding_jobs()
        .unwrap()
        .into_iter()
        .map(|job| job.wallet_id)
        .collect();
    let (store, worker) = StoreHandle::spawn(state);
    (dir, store, worker, wallets)
}

#[tokio::test(start_paused = true)]
async fn expired_metadata_reclaims_successes_and_retired_failures_but_keeps_live_backoff() {
    let (_dir, store, worker, wallets) = fixture();
    let (live, retired) = (wallets[0].clone(), wallets[1].clone());
    let id = retired.clone();
    store
        .call(move |s| {
            s.db.execute("UPDATE wallets SET role='RETIRED' WHERE id=?1", [id])?;
            Ok(())
        })
        .await
        .unwrap();
    {
        let mut owners = store.balance_observers.lock().unwrap();
        owners.insert("success".into(), cached(0));
        owners.insert(live.clone(), cached(3));
        owners.insert(retired.clone(), cached(3));
    }
    tokio::time::advance(CADENCE - Duration::from_secs(1)).await;
    drop(store.balance_acquisition_owner("new").await);
    assert_eq!(store.balance_observers.lock().unwrap().len(), 4);
    tokio::time::advance(Duration::from_secs(1)).await;
    drop(store.balance_acquisition_owner("new").await);
    let owner = {
        let owners = store.balance_observers.lock().unwrap();
        assert!(!owners.contains_key("success"));
        assert!(!owners.contains_key(&retired));
        owners[&live].clone()
    };
    assert_eq!(owner.lock().await.failures, 3);
    assert!(Arc::ptr_eq(
        &owner,
        &store.balance_acquisition_owner(&live).await
    ));
    drop(owner);
    drop(store);
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn expired_metadata_keeps_active_and_waiting_owners() {
    let (_dir, store, worker, _wallets) = fixture();
    let active = cached(0);
    let waiting = cached(0);
    {
        let mut owners = store.balance_observers.lock().unwrap();
        owners.insert("active".into(), active.clone());
        owners.insert("waiting".into(), waiting.clone());
    }
    let guard = active.lock_owned().await;
    tokio::time::advance(CADENCE).await;
    drop(store.balance_acquisition_owner("new").await);
    assert!(
        store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key("active")
    );
    assert!(Arc::ptr_eq(&waiting, &store.balance_owner("waiting")));
    drop(guard);
    drop(waiting);
    drop(store.balance_acquisition_owner("new").await);
    assert!(
        !store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key("active")
    );
    assert!(
        !store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key("waiting")
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn retirement_cleanup_rechecks_owners_acquired_during_the_store_read() {
    let (_dir, store, worker, wallets) = fixture();
    let retired = wallets[0].clone();
    let id = retired.clone();
    store
        .call(move |s| {
            s.db.execute("UPDATE wallets SET role='RETIRED' WHERE id=?1", [id])?;
            Ok(())
        })
        .await
        .unwrap();
    let owner = cached(2);
    owner.lock().await.due = Some(Instant::now());
    store
        .balance_observers
        .lock()
        .unwrap()
        .insert(retired.clone(), owner);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked_store = store.clone();
    let blocker = tokio::spawn(async move {
        blocked_store
            .call(move |_| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    let acquired = {
        let cleanup = store.balance_acquisition_owner("new");
        tokio::pin!(cleanup);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        let acquired = store.balance_owner(&retired);
        release.send(()).unwrap();
        drop(cleanup.await);
        acquired
    };
    blocker.await.unwrap();
    assert!(Arc::ptr_eq(&acquired, &store.balance_owner(&retired)));
    drop(acquired);
    drop(store.balance_acquisition_owner("new").await);
    assert!(
        !store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key(&retired)
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn cancelled_cleanup_leaves_no_permanent_unused_owner() {
    let (_dir, store, worker, wallets) = fixture();
    let failure = cached(1);
    failure.lock().await.due = Some(Instant::now());
    store
        .balance_observers
        .lock()
        .unwrap()
        .insert(wallets[0].clone(), failure);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked_store = store.clone();
    let blocker = tokio::spawn(async move {
        blocked_store
            .call(move |_| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    {
        let cleanup = store.balance_acquisition_owner("cancelled");
        tokio::pin!(cleanup);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
    }
    assert!(
        store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key("cancelled")
    );
    release.send(()).unwrap();
    blocker.await.unwrap();
    drop(store.balance_acquisition_owner("new").await);
    assert!(
        !store
            .balance_observers
            .lock()
            .unwrap()
            .contains_key("cancelled")
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn stopping_while_begin_is_queued_drains_the_write_and_preserves_refresh_demand() {
    let (_dir, store, worker, wallets) = fixture();
    let wallet = wallets[0].clone();
    let demand = wallet.clone();
    let pool = store
        .call(move |s| {
            let pool = s.funding_jobs()?.remove(0).pool_id;
            s.low_balance(&pool, &demand)?;
            Ok(pool)
        })
        .await
        .unwrap();

    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked_store = store.clone();
    let blocker = tokio::spawn(async move {
        blocked_store
            .call(move |_| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    let capacity = store.sender.capacity();
    let stop = CancellationToken::new();
    let (caller, group, id, stopped) = (store.clone(), pool.clone(), wallet.clone(), stop.clone());
    let observation = tokio::spawn(async move {
        let base = crate::rotation::base::BaseRpc::new("http://127.0.0.1:1").unwrap();
        caller
            .observe_managed_balance(group, id, base, &stopped)
            .await
    });
    while store.sender.capacity() == capacity {
        tokio::task::yield_now().await;
    }
    stop.cancel();
    tokio::task::yield_now().await;
    assert!(!observation.is_finished());
    release.send(()).unwrap();
    blocker.await.unwrap();
    assert!(observation.await.unwrap().is_none());
    store
        .call(move |s| {
            let pending: bool = s.db.query_row(
                "SELECT refresh_pending OR low_balance FROM wallets WHERE id=?1",
                [&wallet],
                |r| r.get(0),
            )?;
            assert!(pending);
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn dropping_a_reserve_probe_releases_the_store_during_a_held_base_read() {
    let (_dir, store, worker, wallets) = fixture();
    let wallet = wallets[0].clone();
    let id = wallet.clone();
    let pool = store
        .call(move |s| {
            let pool = s.funding_jobs()?.remove(0).pool_id;
            s.finish_balance(&pool, &id, Some(U256::ONE))?;
            s.reconcile_refill_with_recovery(
                "pool",
                1,
                crate::rotation::store::ReserveRecoveryPolicy {
                    timeout: 60,
                    max_unresolved: 1,
                },
            )?;
            assert!(s.reserve_probe_query(&pool, &id, true)?.is_some());
            Ok(pool)
        })
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let entered = started.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move || {
            let entered = entered.clone();
            async move {
                entered.notify_one();
                std::future::pending::<axum::http::StatusCode>().await
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let caller = store.clone();
    let observation = tokio::spawn(async move {
        let base = crate::rotation::base::BaseRpc::new(&url).unwrap();
        caller
            .observe_reserve_balance(pool, wallet, base, true)
            .await
    });
    started.notified().await;
    observation.abort();
    assert!(observation.await.is_err_and(|error| error.is_cancelled()));
    drop(store);
    tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn local_base_capacity_rejection_does_not_cache_observation_backoff() {
    if crate::test_log_capture::run_in_child(
        "rotation::store::observation::tests::local_base_capacity_rejection_does_not_cache_observation_backoff",
    ) {
        return;
    }
    let (_dir, store, worker, wallets) = fixture();
    let wallet = wallets[0].clone();
    let pool = store
        .call(|s| Ok(s.funding_jobs()?.remove(0).pool_id))
        .await
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": format!("0x{:064x}", 1234u64)
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = crate::rotation::base::BaseRpc::new(&url).unwrap();

    let held = crate::rotation::base::drain_query_permits_for_test();
    let busy = store
        .observe_managed_balance(
            pool.clone(),
            wallet.clone(),
            base.clone(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        busy.result
            .unwrap_err()
            .is::<crate::rotation::base::LocalCapacityUnavailable>()
    );
    assert!(busy.next_due.is_none());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    {
        let owner = store.balance_owner(&wallet);
        let state = owner.lock().await;
        assert_eq!(state.failures, 0);
        assert!(state.due.is_none());
    }
    let check_wallet = wallet.clone();
    store
        .call(move |s| {
            let err: Option<String> = s.db.query_row(
                "SELECT balance_refresh_error FROM wallets WHERE id=?1",
                [&check_wallet],
                |r| r.get(0),
            )?;
            assert!(err.is_none());
            Ok(())
        })
        .await
        .unwrap();

    drop(held);
    let ok = store
        .observe_managed_balance(pool, wallet, base, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(ok.result.unwrap(), U256::from(1234u64));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    drop(store);
    worker.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn transient_sqlite_busy_does_not_cache_observation_backoff() {
    let (dir, store, worker, wallets) = fixture();
    let wallet = wallets[0].clone();
    let pool = store
        .call(|s| {
            s.db.busy_timeout(Duration::ZERO)?;
            Ok(s.funding_jobs()?.remove(0).pool_id)
        })
        .await
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let lock_on_rpc = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lock_db_path = dir.path().join("state/state.sqlite");
    let held_post_rpc = Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
    let seen = calls.clone();
    let trigger = lock_on_rpc.clone();
    let post_holder = held_post_rpc.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move || {
            let seen = seen.clone();
            let trigger = trigger.clone();
            let post_holder = post_holder.clone();
            let lock_db_path = lock_db_path.clone();
            async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if trigger.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let conn = rusqlite::Connection::open(&lock_db_path).unwrap();
                    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                    *post_holder.lock().unwrap() = Some(conn);
                }
                axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": format!("0x{:064x}", 5678u64)
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = crate::rotation::base::BaseRpc::new(&url).unwrap();

    let competing = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    competing.execute_batch("BEGIN IMMEDIATE").unwrap();
    let busy = store
        .observe_managed_balance(
            pool.clone(),
            wallet.clone(),
            base.clone(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let err = busy.result.unwrap_err();
    assert!(err.is::<BalanceStoreUnavailable>());
    assert!(super::database_busy(&err));
    assert!(busy.next_due.is_none());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    {
        let owner = store.balance_owner(&wallet);
        let state = owner.lock().await;
        assert_eq!(state.failures, 0);
        assert!(state.due.is_none());
    }

    competing.execute_batch("ROLLBACK").unwrap();
    let ok = store
        .observe_managed_balance(
            pool.clone(),
            wallet,
            base.clone(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(ok.result.unwrap(), U256::from(5678u64));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Post-RPC finish_balance SQLITE_BUSY must preserve the 60s Base observation
    // floor so subsequent callers do not repeat completed RPC calls immediately.
    let second_wallet = wallets[1].clone();
    lock_on_rpc.store(true, std::sync::atomic::Ordering::SeqCst);
    let post_busy = store
        .observe_managed_balance(
            pool.clone(),
            second_wallet.clone(),
            base.clone(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let post_err = post_busy.result.unwrap_err();
    assert!(post_err.is::<BalanceStoreUnavailable>());
    assert!(super::database_busy(&post_err));
    assert!(
        post_busy.next_due.is_some(),
        "post-RPC SQLite busy must preserve Base observation cooldown"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    if let Some(conn) = held_post_rpc.lock().unwrap().take() {
        conn.execute_batch("ROLLBACK").unwrap();
    }
    let cooled = store
        .observe_managed_balance(pool, second_wallet, base, &CancellationToken::new())
        .await
        .unwrap();
    assert!(cooled.result.unwrap_err().is::<BalanceStoreUnavailable>());
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "cached post-RPC cooldown must prevent immediate repeat RPC"
    );

    drop(store);
    worker.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn post_rpc_reserve_probe_sqlite_busy_preserves_observation_cooldown() {
    let (dir, store, worker, wallets) = fixture();
    let wallet = wallets[0].clone();
    let id = wallet.clone();
    let pool = store
        .call(move |s| {
            s.db.busy_timeout(Duration::ZERO)?;
            let pool = s.funding_jobs()?.remove(0).pool_id;
            s.finish_balance(&pool, &id, Some(U256::ONE))?;
            s.reconcile_refill_with_recovery(
                "pool",
                1,
                crate::rotation::store::ReserveRecoveryPolicy {
                    timeout: 60,
                    max_unresolved: 1,
                },
            )?;
            assert!(s.reserve_probe_query(&pool, &id, true)?.is_some());
            Ok(pool)
        })
        .await
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let lock_db_path = dir.path().join("state/state.sqlite");
    let held_post_rpc = Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
    let seen = calls.clone();
    let post_holder = held_post_rpc.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move || {
            let seen = seen.clone();
            let post_holder = post_holder.clone();
            let lock_db_path = lock_db_path.clone();
            async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut slot = post_holder.lock().unwrap();
                if slot.is_none() {
                    let conn = rusqlite::Connection::open(&lock_db_path).unwrap();
                    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                    *slot = Some(conn);
                }
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = crate::rotation::base::BaseRpc::new(&url).unwrap();

    let post_busy = store
        .observe_reserve_balance(pool.clone(), wallet.clone(), base.clone(), true)
        .await;
    let err = post_busy.result.unwrap_err();
    assert!(err.is::<BalanceStoreUnavailable>());
    assert!(super::database_busy(&err));
    assert!(
        post_busy.next_due.is_some(),
        "post-RPC reserve_probe SQLite busy inside acquire_balance must keep 60s cooldown"
    );
    let after_first = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(after_first >= 1);
    if let Some(conn) = held_post_rpc.lock().unwrap().take() {
        conn.execute_batch("ROLLBACK").unwrap();
    }
    let cooled = store
        .observe_reserve_balance(pool, wallet, base, true)
        .await;
    assert!(cooled.result.unwrap_err().is::<BalanceStoreUnavailable>());
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        after_first,
        "cached post-RPC cooldown must prevent repeating reserve_probe RPC"
    );

    drop(store);
    worker.await.unwrap();
    server.abort();
}
