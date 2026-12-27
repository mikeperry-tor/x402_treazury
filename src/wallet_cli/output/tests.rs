use super::*;
use crate::rotation::{
    store::{AddressStatus, Store},
    transaction::{OperationStatus, TransactionFacts},
};

fn wallet_fixture(address: &str, role: &str, balance: &str) -> AddressStatus {
    AddressStatus {
        id: format!("id-{address}"),
        address: address.into(),
        role: role.into(),
        target: "2000000".into(),
        confirmed_balance: balance.into(),
        low_balance: false,
        balance_refresh_error: None,
        confirmed_height: None,
        confirmed_hash: None,
        signed_exposure_atomic: None,
        financial_repair: None,
        destination_recorded: true,
        destination_disputed: None,
        retirement: None,
        runtime_balance_evidence: None,
    }
}

#[test]
fn saved_status_summarizes_sync_balances_active_swaps_and_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let mut saved = store.status().unwrap();
    // The persisted observation format remains unchanged.
    saved.sync = Some(
        serde_json::from_value(serde_json::json!({
            "phase":"ready", "last_error":null,"snapshot_revision":1,
            "checked_at":1000,"checkpoint_at":1005,"scanned_blocks":1,
            "target_height":100,"height":100,"confirmations":1,
            "confirmed_shielded_zatoshis":0,"spendable_shielded_zatoshis":0
        }))
        .unwrap(),
    );
    saved.sync_complete = true;
    let text = status(&saved, None, StatusView::Compact);
    assert!(text.contains("0.00000000 ZEC spendable | 0.00000000 ZEC confirmed | unknown pending"));
    assert!(text.contains("from last saved sync at height 100; snapshot balances unavailable"));
    assert!(text.contains("Last synced: 1970-01-01 00:16:40 UTC"));
    // Healthy Ready sync with checkpoint_at > checked_at must not imply a failed retry.
    assert!(!text.contains("Last attempt:"));
    assert!(!text.contains("These SDK balances exclude reserved inputs"));

    let balances = crate::treasury::SnapshotBalances {
        confirmed_shielded: Some(0),
        pending_shielded: Some(900_000),
        spendable_shielded: Some(0),
    };
    saved.outgoing_pending = true;
    saved
        .funding_jobs
        .push(crate::rotation::store::funding::FundingJob {
            id: "job".into(),
            pool_id: "pool".into(),
            pool_name: "example".into(),
            wallet_id: "wallet".into(),
            recipient: "recipient".into(),
            target: "5000000".into(),
            selected_output: Some("4500000".into()),
            accepted_output: Some("4500000".into()),
            quoted: true,
            source_status: Some("CONFIRMED".into()),
            credit_recorded: false,
            complete: false,
            operation_id: "original".into(),
            attempts: 1,
            started_at: Some(1000),
            error_streak: 0,
            timed_out: true,
            next_poll: 0,
            last_error: Some(
                "swap_timeout; local wait threshold exceeded; reconciliation continues".into(),
            ),
            provider_outcome: Some("REFUNDED".into()),
            provider_observed_at: Some(1120),
        });
    let text = status(&saved, Some(&balances), StatusView::Compact);
    assert!(text.contains("Ironwood shielded (height 100, 1 confirmation)"));
    assert!(text.contains("0.00900000 ZEC pending"));
    assert!(text.contains("Outgoing: pending transaction (overlaps with balances above)"));
    assert!(text.contains("Active swaps (1):"));
    assert!(
        text.contains(
            "example (op original): deposit CONFIRMED, swap REFUNDED, Base credit pending"
        )
    );
    assert!(text.contains(
        "Amounts: target 5.000000 USDC | selected 4.500000 USDC | accepted 4.500000 USDC"
    ));
    assert!(text.contains(
        "NEAR outcome: REFUNDED (provider report; check ZEC balance for refund) | last check: 1970-01-01 00:18:40 UTC"
    ));
    assert!(text.contains("Timed out waiting; still reconciling."));
    assert!(!text.contains("not proof of a Zcash refund receipt"));
    assert!(!text.contains("This does not establish NEAR's current status"));
    assert!(text.contains("Diagnostic: swap_timeout; local wait threshold exceeded"));

    saved.funding_jobs[0].provider_observed_at = None;
    assert!(status(&saved, Some(&balances), StatusView::Compact).contains("last check: unknown"));
    let mut historical = serde_json::to_value(&saved.funding_jobs[0]).unwrap();
    historical
        .as_object_mut()
        .unwrap()
        .remove("provider_observed_at");
    assert_eq!(
        serde_json::from_value::<crate::rotation::store::funding::FundingJob>(historical)
            .unwrap()
            .provider_observed_at,
        None
    );

    saved.treasury_operations.push(OperationStatus {
        operation_id: "original".into(),
        submission: "BROADCAST".into(),
        attempts: 1,
        facts: TransactionFacts {
            txid: "original-tx".into(),
            expiry_height: 200,
            amount_zatoshis: 50_000,
            fee_zatoshis: 10_000,
            deadline: None,
        },
    });
    let text = status(&saved, Some(&balances), StatusView::Compact);
    assert!(text.contains("Pending ZEC transactions (1):"));
    assert!(text.contains(
        "original: 0.00050000 ZEC (fee 0.00010000 ZEC) -- broadcast, awaiting confirmation"
    ));

    // A completed but uncredited job is historical (not an active swap), while its
    // still-unsettled ZEC transaction remains visible under Pending ZEC transactions.
    saved.funding_jobs[0].complete = true;
    let uncredited = status(&saved, Some(&balances), StatusView::Compact);
    assert!(!uncredited.contains("Active swaps"));
    assert!(uncredited.contains("History: 1 completed swap (1 uncredited)"));
    assert!(uncredited.contains("Pending ZEC transactions (1):"));
    assert!(uncredited.contains("(swap uncredited)"));
    let uncredited_all = status(&saved, Some(&balances), StatusView::All);
    assert!(uncredited_all.contains("Completed swaps (1):"));
    assert!(
        uncredited_all
            .contains("example (op original): uncredited (REFUNDED), target 5.000000 USDC")
    );
    assert!(uncredited_all.contains("Diagnostic: swap_timeout; local wait threshold exceeded"));

    // A completed and credited swap settles its ZEC operation even if local Zcash
    // confirmation was never recorded after NEAR SUCCESS resolved outgoing work.
    saved.funding_jobs[0].credit_recorded = true;
    saved.funding_jobs[0].provider_outcome = Some("SUCCESS".into());
    saved.outgoing_pending = false;
    let broadcast_complete = status(&saved, Some(&balances), StatusView::Compact);
    assert!(!broadcast_complete.contains("Active swaps"));
    assert!(!broadcast_complete.contains("Pending ZEC transactions"));
    assert!(!broadcast_complete.contains("Outgoing:"));
    assert!(broadcast_complete.contains(
        "History: 1 completed swap, 1 settled ZEC transaction (pass --all or --json for details)"
    ));
    let broadcast_complete_all = status(&saved, Some(&balances), StatusView::All);
    assert!(broadcast_complete_all.contains("Settled ZEC transactions (1):"));
    assert!(broadcast_complete_all.contains("-- broadcast (swap complete)"));
    assert!(!broadcast_complete_all.contains("awaiting confirmation"));

    // Locally confirmed operations also collapse in compact views and expand with All.
    saved.treasury_operations[0].submission = "CONFIRMED".into();
    let compact = status(&saved, Some(&balances), StatusView::Compact);
    assert!(!compact.contains("Active swaps"));
    assert!(!compact.contains("Pending ZEC transactions"));
    assert!(compact.contains(
        "History: 1 completed swap, 1 settled ZEC transaction (pass --all or --json for details)"
    ));
    let no_flag = status(&saved, Some(&balances), StatusView::CompactNoFlag);
    assert!(no_flag.contains("run wallet status --all or --json for details"));
    let expanded = status(&saved, Some(&balances), StatusView::All);
    assert!(expanded.contains("Completed swaps (1):"));
    assert!(expanded.contains("Settled ZEC transactions (1):"));
    assert!(expanded.contains("-- confirmed"));
    assert!(!expanded.contains("check ZEC balance for refund"));

    // Outgoing pending with no sync avoids referencing nonexistent balances above.
    saved.sync = None;
    saved.outgoing_pending = true;
    saved.funding_jobs[0].complete = false;
    saved.funding_jobs[0].credit_recorded = false;
    saved.treasury_operations[0].submission = "PREPARED".into();
    let unsynced = status(&saved, Some(&balances), StatusView::Compact);
    assert!(unsynced.contains("Sync:     not yet synced"));
    assert!(unsynced.contains("Balance:  unknown (no completed sync)"));
    assert!(unsynced.contains("Outgoing: pending transaction\n"));
    assert!(!unsynced.contains("overlaps with balances above"));
    assert!(unsynced.contains("-- prepared"));
}

#[test]
fn sync_summary_handles_lag_reorg_incomplete_snapshot_and_no_completed_sync() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let mut saved = store.status().unwrap();
    saved.sync = Some(
        serde_json::from_value(serde_json::json!({
            "phase":"failed",
            "last_error":"sync_scan_failed: reason=indexer_invalid_transaction",
            "snapshot_revision":2,
            "checked_at":1000,
            "checkpoint_at":2000,
            "scanned_blocks":100,
            "target_height":3721429,
            "height":3670694,
            "confirmations":3,
            "confirmed_shielded_zatoshis":745637,
            "spendable_shielded_zatoshis":744243
        }))
        .unwrap(),
    );
    let text = status(&saved, None, StatusView::Compact);
    assert!(text.contains("FAILED -- 50,735 blocks behind (height 3,670,694 / 3,721,429)"));
    assert!(
        text.contains(
            "Last synced: 1970-01-01 00:16:40 UTC | Last attempt: 1970-01-01 00:33:20 UTC"
        )
    );
    assert!(text.contains("Error: sync_scan_failed: reason=indexer_invalid_transaction"));

    // Singular block lag.
    saved.sync.as_mut().unwrap().target_height = Some(3_670_695);
    assert!(status(&saved, None, StatusView::Compact).contains("1 block behind"));

    // Observed tip behind scanned height (chain-tip regression / reorg).
    saved.sync.as_mut().unwrap().observed_tip_height = Some(3_670_690);
    assert!(
        status(&saved, None, StatusView::Compact)
            .contains("observed tip behind scanned height (height 3,670,694 / tip 3,670,690)")
    );

    // Incomplete sync when height == tip and when tip is absent.
    saved.sync.as_mut().unwrap().observed_tip_height = Some(3_670_694);
    saved.sync_complete = false;
    assert!(
        status(&saved, None, StatusView::Compact)
            .contains("sync pending for latest snapshot (height 3,670,694 / 3,670,694)")
    );
    saved.sync.as_mut().unwrap().observed_tip_height = None;
    saved.sync.as_mut().unwrap().target_height = None;
    assert!(
        status(&saved, None, StatusView::Compact)
            .contains("sync pending for latest snapshot (height 3,670,694)")
    );

    // No completed sync yet.
    saved.sync.as_mut().unwrap().checked_at = None;
    saved.sync.as_mut().unwrap().height = None;
    let uncompleted = status(&saved, None, StatusView::Compact);
    assert!(uncompleted.contains("Last attempt: 1970-01-01 00:33:20 UTC (no completed sync yet)"));
    assert!(uncompleted.contains("Balance:  unknown (no completed sync)"));
}

#[test]
fn pools_surface_attention_disabled_pools_disputes_and_partial_usdc_totals() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::config::ReservesConfig::default();
    for name in ["pool", "empty_disabled", "funded_disabled"] {
        store
            .ensure_capacity_group(name, &reserves, Some(U256::from(1)), 0)
            .unwrap();
    }
    let mut saved = store.status().unwrap();
    let pool = saved.pools.iter_mut().find(|p| p.name == "pool").unwrap();
    pool.serving_ready = true;
    pool.funding_degraded = true;
    pool.reserve_claims[0].blocked_funding_job_id = Some("completed-job".into());
    let mut active_wallet = wallet_fixture("0x1111", "ACTIVE", "2500000");
    active_wallet.destination_disputed = Some("reorg".into());
    pool.addresses = vec![active_wallet, wallet_fixture("0x2222", "ALLOCATED", "")];

    let empty = saved
        .pools
        .iter_mut()
        .find(|p| p.name == "empty_disabled")
        .unwrap();
    empty.enabled = false;
    let funded = saved
        .pools
        .iter_mut()
        .find(|p| p.name == "funded_disabled")
        .unwrap();
    funded.enabled = false;
    funded.addresses = vec![wallet_fixture("0x3333", "RETAINED", "1000000")];

    let compact = status(&saved, None, StatusView::Compact);
    assert!(compact.contains("Wallet pools: 1 enabled, 2 disabled"));
    assert!(compact.contains(
        "pool  [serving, funding degraded]  2.500000 USDC (+1 unobserved)  (2 wallets, 0 retired)"
    ));
    assert!(compact.contains("[disputed: reorg]"));
    assert!(compact.contains(
        "! small reserve blocked by uncredited funding job completed-job (waiting for replacement check)"
    ));
    // Disabled pool with non-retired balance stays visible; empty disabled pool collapses.
    assert!(compact.contains("funded_disabled  [disabled]  1.000000 USDC  (1 wallet, 0 retired)"));
    assert!(!compact.contains("empty_disabled"));
    assert!(compact.contains("1 empty disabled pool"));

    let expanded = status(&saved, None, StatusView::All);
    assert!(expanded.contains("empty_disabled  [disabled]"));

    // usdc_total edge cases: malformed and overflow return unknown.
    let bad = wallet_fixture("0xbad", "ACTIVE", "not-a-number");
    assert_eq!(usdc_total(&[&bad]), "unknown");
    let max_a = wallet_fixture("0xa", "ACTIVE", &U256::MAX.to_string());
    let max_b = wallet_fixture("0xb", "ACTIVE", "1");
    assert_eq!(usdc_total(&[&max_a, &max_b]), "unknown");
}
