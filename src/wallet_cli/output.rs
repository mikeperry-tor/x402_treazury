//! Human-readable summaries of saved observations; no wallet or network access.
#[cfg(test)]
mod tests;
use crate::rotation::store::{
    AddressStatus, PoolStatus, Status, SyncObservation, SyncPhase, funding::FundingJob,
};
use crate::rotation::transaction::OperationStatus;
use alloy_primitives::U256;
use std::collections::HashMap;
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusView {
    Compact,
    CompactNoFlag,
    All,
}

fn zec(zatoshis: u64) -> String {
    format!(
        "{}.{:08} ZEC",
        zatoshis / 100_000_000,
        zatoshis % 100_000_000
    )
}

fn opt_zec(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".into(), zec)
}

fn number(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn parse_usdc(value: &str) -> Option<U256> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    U256::from_str_radix(value, 10).ok()
}

fn has_positive_usdc(value: &str) -> bool {
    parse_usdc(value).is_some_and(|amount| amount > U256::ZERO)
}

fn format_usdc_atomic(value: U256) -> String {
    alloy_primitives::utils::format_units(value, 6).map_or_else(
        |_| "unknown".into(),
        |formatted| format!("{formatted} USDC"),
    )
}

fn usdc(value: &str) -> String {
    parse_usdc(value).map_or_else(|| "unknown".into(), format_usdc_atomic)
}

fn usdc_total(wallets: &[&AddressStatus]) -> String {
    if wallets.is_empty() {
        return format_usdc_atomic(U256::ZERO);
    }
    let mut total = U256::ZERO;
    let mut known = 0usize;
    let mut unobserved = 0usize;
    for wallet in wallets {
        if wallet.confirmed_balance.is_empty() {
            unobserved += 1;
            continue;
        }
        let Some(amount) = parse_usdc(&wallet.confirmed_balance) else {
            return "unknown".into();
        };
        let Some(next) = total.checked_add(amount) else {
            return "unknown".into();
        };
        total = next;
        known += 1;
    }
    if known == 0 {
        return "unknown".into();
    }
    if unobserved > 0 {
        format!("{} (+{unobserved} unobserved)", format_usdc_atomic(total))
    } else {
        format_usdc_atomic(total)
    }
}

fn timestamp(value: Option<u64>) -> String {
    value
        .and_then(|v| i64::try_from(v).ok())
        .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
        .map_or_else(
            || "unknown".into(),
            |v| v.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        )
}

fn submission_label(submission: &str) -> &'static str {
    match submission {
        "PREPARED" => "prepared",
        "BROADCAST_REQUESTED" => "broadcast requested, outcome unrecorded",
        "BROADCAST" => "broadcast, awaiting confirmation",
        "UNKNOWN" => "broadcast outcome unknown",
        "CONFIRMED" => "confirmed",
        "EXPIRED" => "expired",
        _ => "unknown (inspect --json)",
    }
}

fn is_settled_operation(op: &OperationStatus, jobs_by_op: &HashMap<&str, &FundingJob>) -> bool {
    matches!(op.submission.as_str(), "CONFIRMED" | "EXPIRED")
        || jobs_by_op
            .get(op.operation_id.as_str())
            .copied()
            .is_some_and(is_completed_credited_job)
}

fn settled_submission_label(
    op: &OperationStatus,
    jobs_by_op: &HashMap<&str, &FundingJob>,
) -> &'static str {
    if matches!(op.submission.as_str(), "CONFIRMED" | "EXPIRED") {
        return submission_label(&op.submission);
    }
    if jobs_by_op
        .get(op.operation_id.as_str())
        .copied()
        .is_some_and(is_completed_credited_job)
    {
        return match op.submission.as_str() {
            "BROADCAST" => "broadcast (swap complete)",
            "BROADCAST_REQUESTED" => "broadcast requested (swap complete)",
            "UNKNOWN" => "broadcast outcome unknown (swap complete)",
            "PREPARED" => "prepared (swap complete)",
            _ => "unknown (swap complete; inspect --json)",
        };
    }
    submission_label(&op.submission)
}

fn is_completed_credited_job(job: &FundingJob) -> bool {
    job.complete && job.credit_recorded
}

fn pool_needs_attention(pool: &PoolStatus) -> bool {
    pool.funding_degraded
        || pool
            .reserve_claims
            .iter()
            .any(|claim| claim.blocked_funding_job_id.is_some())
        || pool.addresses.iter().any(|wallet| {
            wallet.role != "RETIRED"
                && (wallet.balance_refresh_error.is_some()
                    || wallet.financial_repair.is_some()
                    || wallet.destination_disputed.is_some()
                    || has_positive_usdc(&wallet.confirmed_balance))
        })
}

fn format_sync_summary(sync: &SyncObservation, sync_complete: bool) -> String {
    let phase = match sync.phase {
        SyncPhase::Syncing => "syncing",
        SyncPhase::Preparing => "preparing",
        SyncPhase::Ready => "ready",
        SyncPhase::Failed => "FAILED",
        SyncPhase::Offline => "offline",
    };
    let tip = sync.observed_tip_height.or(sync.target_height);
    match (sync.height, tip) {
        (Some(height), Some(tip)) if tip > height => {
            let behind = tip - height;
            let unit = if behind == 1 { "block" } else { "blocks" };
            format!(
                "{phase} -- {} {unit} behind (height {} / {})",
                number(behind),
                number(height),
                number(tip)
            )
        }
        (Some(height), Some(tip)) if tip < height => format!(
            "{phase} -- observed tip behind scanned height (height {} / tip {})",
            number(height),
            number(tip)
        ),
        (Some(height), Some(tip)) if !sync_complete => format!(
            "{phase} -- sync pending for latest snapshot (height {} / {})",
            number(height),
            number(tip)
        ),
        (Some(height), None) if !sync_complete => format!(
            "{phase} -- sync pending for latest snapshot (height {})",
            number(height)
        ),
        (Some(height), _) => format!("{phase} (height {})", number(height)),
        (None, Some(tip)) => format!("{phase} (not yet scanned, target {})", number(tip)),
        (None, None) => phase.to_owned(),
    }
}

fn write_treasury_header(
    text: &mut String,
    status: &Status,
    balances: Option<&crate::treasury::SnapshotBalances>,
) {
    writeln!(text, "Zcash wallet status ({})", status.treasury_id).unwrap();
    writeln!(
        text,
        "  Birthday: {} | Snapshot rev: {}",
        number(u64::from(status.birthday)),
        status.snapshot_revision
    )
    .unwrap();
    let Some(sync) = &status.sync else {
        writeln!(text, "  Sync:     not yet synced").unwrap();
        writeln!(text, "  Balance:  unknown (no completed sync)").unwrap();
        if status.outgoing_pending {
            writeln!(text, "  Outgoing: pending transaction").unwrap();
        }
        return;
    };

    writeln!(
        text,
        "  Sync:     {}",
        format_sync_summary(sync, status.sync_complete)
    )
    .unwrap();
    let show_attempt =
        (sync.phase != SyncPhase::Ready || !status.sync_complete) && sync.checkpoint_at > 0;
    match (sync.checked_at, show_attempt) {
        (Some(checked), true) => writeln!(
            text,
            "            Last synced: {} | Last attempt: {}",
            timestamp(Some(checked)),
            timestamp(Some(sync.checkpoint_at))
        )
        .unwrap(),
        (Some(checked), false) => writeln!(
            text,
            "            Last synced: {}",
            timestamp(Some(checked))
        )
        .unwrap(),
        (None, true) => writeln!(
            text,
            "            Last attempt: {} (no completed sync yet)",
            timestamp(Some(sync.checkpoint_at))
        )
        .unwrap(),
        (None, false) => writeln!(text, "            No completed sync yet").unwrap(),
    }
    if let Some(error) = &sync.last_error {
        writeln!(text, "            Error: {error}").unwrap();
    }

    let has_balances = if let (Some(_), Some(height)) = (sync.checked_at, sync.height) {
        let spendable = balances.map_or(Some(sync.spendable_shielded_zatoshis), |b| {
            b.spendable_shielded
        });
        let confirmed = balances.map_or(Some(sync.confirmed_shielded_zatoshis), |b| {
            b.confirmed_shielded
        });
        let pending = balances.and_then(|b| b.pending_shielded);
        writeln!(
            text,
            "  Balance:  {} spendable | {} confirmed | {} pending",
            opt_zec(spendable),
            opt_zec(confirmed),
            opt_zec(pending)
        )
        .unwrap();
        let conf_unit = if sync.confirmations == 1 {
            "confirmation"
        } else {
            "confirmations"
        };
        if balances.is_some() {
            writeln!(
                text,
                "            Ironwood shielded (height {}, {} {conf_unit})",
                number(height),
                sync.confirmations
            )
            .unwrap();
        } else {
            writeln!(
                text,
                "            Ironwood shielded (from last saved sync at height {}; snapshot balances unavailable)",
                number(height)
            )
            .unwrap();
        }
        true
    } else {
        writeln!(text, "  Balance:  unknown (no completed sync)").unwrap();
        false
    };

    if status.outgoing_pending {
        if has_balances {
            writeln!(
                text,
                "  Outgoing: pending transaction (overlaps with balances above)"
            )
            .unwrap();
        } else {
            writeln!(text, "  Outgoing: pending transaction").unwrap();
        }
    }
}

fn format_active_job(text: &mut String, job: &FundingJob) {
    let mut parts = Vec::new();
    if let Some(source) = &job.source_status {
        parts.push(format!("deposit {source}"));
    } else if job.quoted {
        parts.push("quoted".to_owned());
    } else {
        parts.push("awaiting quote".to_owned());
    }
    if let Some(outcome) = &job.provider_outcome {
        parts.push(format!("swap {outcome}"));
    }
    if job.credit_recorded {
        parts.push("Base credit recorded".to_owned());
    } else if job.source_status.is_some() || job.provider_outcome.is_some() {
        parts.push("Base credit pending".to_owned());
    }
    writeln!(
        text,
        "  {} (op {}): {}",
        job.pool_name,
        job.operation_id,
        parts.join(", ")
    )
    .unwrap();

    let mut amounts = vec![format!("target {}", usdc(&job.target))];
    if let Some(selected) = &job.selected_output {
        amounts.push(format!("selected {}", usdc(selected)));
    }
    if let Some(accepted) = &job.accepted_output {
        amounts.push(format!("accepted {}", usdc(accepted)));
    }
    writeln!(text, "    Amounts: {}", amounts.join(" | ")).unwrap();

    if let Some(outcome) = &job.provider_outcome {
        let note = if outcome == "REFUNDED" {
            " (provider report; check ZEC balance for refund)"
        } else {
            ""
        };
        writeln!(
            text,
            "    NEAR outcome: {outcome}{note} | last check: {}",
            timestamp(job.provider_observed_at)
        )
        .unwrap();
    } else if job.provider_observed_at.is_some() {
        writeln!(
            text,
            "    Last NEAR check: {}",
            timestamp(job.provider_observed_at)
        )
        .unwrap();
    }
    if job.timed_out {
        writeln!(text, "    Timed out waiting; still reconciling.").unwrap();
    }
    if let Some(error) = &job.last_error {
        writeln!(text, "    Diagnostic: {error}").unwrap();
    }
}

fn write_active_work(text: &mut String, status: &Status, jobs_by_op: &HashMap<&str, &FundingJob>) {
    let active_jobs: Vec<&FundingJob> = status
        .funding_jobs
        .iter()
        .filter(|job| !job.complete)
        .collect();
    if !active_jobs.is_empty() {
        writeln!(text, "\nActive swaps ({}):", active_jobs.len()).unwrap();
        for job in active_jobs {
            format_active_job(text, job);
        }
    }

    let pending_ops: Vec<&OperationStatus> = status
        .treasury_operations
        .iter()
        .filter(|op| !is_settled_operation(op, jobs_by_op))
        .collect();
    if !pending_ops.is_empty() {
        writeln!(text, "\nPending ZEC transactions ({}):", pending_ops.len()).unwrap();
        for op in pending_ops {
            let swap_note = match jobs_by_op.get(op.operation_id.as_str()) {
                Some(job) if job.complete && !job.credit_recorded => " (swap uncredited)",
                _ => "",
            };
            writeln!(
                text,
                "  {}: {} (fee {}) -- {}{swap_note}",
                op.operation_id,
                zec(op.facts.amount_zatoshis),
                zec(op.facts.fee_zatoshis),
                submission_label(&op.submission)
            )
            .unwrap();
        }
    }

    if !status.reserve_releases.is_empty() {
        writeln!(
            text,
            "\nReserve releases ({}):",
            status.reserve_releases.len()
        )
        .unwrap();
        for release in &status.reserve_releases {
            writeln!(
                text,
                "  {}: op {}, job {}",
                release.kind, release.operation_id, release.job_id
            )
            .unwrap();
        }
    }
}

fn pool_badge(pool: &PoolStatus) -> &'static str {
    if !pool.enabled {
        if pool.funding_degraded {
            "disabled, funding degraded"
        } else {
            "disabled"
        }
    } else if pool.funding_degraded {
        if pool.serving_ready {
            "serving, funding degraded"
        } else {
            "not ready, funding degraded"
        }
    } else if pool.serving_ready && pool.inventory_ready {
        "ready"
    } else if pool.serving_ready {
        "serving (reserve pending)"
    } else {
        "not ready"
    }
}

fn write_pool(text: &mut String, pool: &PoolStatus) {
    let non_retired: Vec<&AddressStatus> = pool
        .addresses
        .iter()
        .filter(|wallet| wallet.role != "RETIRED")
        .collect();
    let retired = pool.addresses.len() - non_retired.len();
    if non_retired.is_empty() && retired == 0 {
        writeln!(
            text,
            "  {}  [{}]  (no wallets)",
            pool.name,
            pool_badge(pool)
        )
        .unwrap();
    } else {
        writeln!(
            text,
            "  {}  [{}]  {}  ({} {}, {} retired)",
            pool.name,
            pool_badge(pool),
            usdc_total(&non_retired),
            non_retired.len(),
            plural(non_retired.len(), "wallet", "wallets"),
            retired
        )
        .unwrap();
    }
    for claim in &pool.reserve_claims {
        if let Some(job) = &claim.blocked_funding_job_id {
            writeln!(
                text,
                "    ! {} reserve blocked by uncredited funding job {job} (waiting for replacement check)",
                claim.slot
            )
            .unwrap();
        }
    }
    for wallet in non_retired {
        let mut tags = Vec::new();
        if wallet.role != "ACTIVE" {
            tags.push(wallet.role.to_ascii_lowercase());
        }
        if wallet.low_balance {
            tags.push("low balance".to_owned());
        }
        if let Some(err) = &wallet.balance_refresh_error {
            tags.push(format!("refresh error: {err}"));
        }
        if let Some(repair) = &wallet.financial_repair {
            tags.push(format!("repair: {repair}"));
        }
        if let Some(disputed) = &wallet.destination_disputed {
            tags.push(format!("disputed: {disputed}"));
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        writeln!(
            text,
            "    {}  {}{suffix}",
            wallet.address,
            usdc(&wallet.confirmed_balance)
        )
        .unwrap();
    }
}

fn write_pools(text: &mut String, status: &Status, view: StatusView) -> usize {
    if status.pools.is_empty() {
        writeln!(text, "\nWallet pools: none").unwrap();
        return 0;
    }
    let enabled: Vec<&PoolStatus> = status.pools.iter().filter(|p| p.enabled).collect();
    let disabled: Vec<&PoolStatus> = status.pools.iter().filter(|p| !p.enabled).collect();
    if disabled.is_empty() {
        writeln!(text, "\nWallet pools: {} enabled", enabled.len()).unwrap();
    } else {
        writeln!(
            text,
            "\nWallet pools: {} enabled, {} disabled",
            enabled.len(),
            disabled.len()
        )
        .unwrap();
    }
    for pool in enabled {
        write_pool(text, pool);
    }
    let mut hidden_disabled = 0usize;
    for pool in disabled {
        if view == StatusView::All || pool_needs_attention(pool) {
            write_pool(text, pool);
        } else {
            hidden_disabled += 1;
        }
    }
    hidden_disabled
}

fn write_history(
    text: &mut String,
    status: &Status,
    jobs_by_op: &HashMap<&str, &FundingJob>,
    view: StatusView,
    hidden_disabled: usize,
) {
    let completed_jobs: Vec<&FundingJob> = status
        .funding_jobs
        .iter()
        .filter(|job| job.complete)
        .collect();
    let uncredited_jobs = completed_jobs
        .iter()
        .filter(|job| !job.credit_recorded)
        .count();
    let settled_ops: Vec<&OperationStatus> = status
        .treasury_operations
        .iter()
        .filter(|op| is_settled_operation(op, jobs_by_op))
        .collect();

    if view != StatusView::All {
        let mut parts = Vec::new();
        if !completed_jobs.is_empty() {
            let suffix = if uncredited_jobs > 0 {
                format!(" ({uncredited_jobs} uncredited)")
            } else {
                String::new()
            };
            parts.push(format!(
                "{} completed {}{suffix}",
                completed_jobs.len(),
                plural(completed_jobs.len(), "swap", "swaps")
            ));
        }
        if !settled_ops.is_empty() {
            parts.push(format!(
                "{} settled ZEC {}",
                settled_ops.len(),
                plural(settled_ops.len(), "transaction", "transactions")
            ));
        }
        if hidden_disabled > 0 {
            parts.push(format!(
                "{hidden_disabled} empty disabled {}",
                plural(hidden_disabled, "pool", "pools")
            ));
        }
        if !parts.is_empty() {
            let hint = match view {
                StatusView::Compact => "pass --all or --json for details",
                StatusView::CompactNoFlag => "run wallet status --all or --json for details",
                StatusView::All => unreachable!(),
            };
            writeln!(text, "\nHistory: {} ({hint})", parts.join(", ")).unwrap();
        }
        return;
    }

    if !completed_jobs.is_empty() {
        writeln!(text, "\nCompleted swaps ({}):", completed_jobs.len()).unwrap();
        for job in completed_jobs {
            if job.credit_recorded {
                let outcome = job.provider_outcome.as_deref().unwrap_or("complete");
                let amount = job
                    .accepted_output
                    .as_deref()
                    .or(job.selected_output.as_deref())
                    .unwrap_or(&job.target);
                writeln!(
                    text,
                    "  {} (op {}): {outcome}, {} | {}",
                    job.pool_name,
                    job.operation_id,
                    usdc(amount),
                    timestamp(job.provider_observed_at)
                )
                .unwrap();
            } else {
                let detail = job
                    .provider_outcome
                    .as_deref()
                    .or(job.source_status.as_deref())
                    .unwrap_or(if job.quoted { "quoted" } else { "unquoted" });
                writeln!(
                    text,
                    "  {} (op {}): uncredited ({detail}), target {}",
                    job.pool_name,
                    job.operation_id,
                    usdc(&job.target)
                )
                .unwrap();
                if let Some(error) = &job.last_error {
                    writeln!(text, "    Diagnostic: {error}").unwrap();
                }
            }
        }
    }
    if !settled_ops.is_empty() {
        writeln!(text, "\nSettled ZEC transactions ({}):", settled_ops.len()).unwrap();
        for op in settled_ops {
            writeln!(
                text,
                "  {}: {} (fee {}) -- {}",
                op.operation_id,
                zec(op.facts.amount_zatoshis),
                zec(op.facts.fee_zatoshis),
                settled_submission_label(op, jobs_by_op)
            )
            .unwrap();
        }
    }
}

pub(super) fn status(
    status: &Status,
    balances: Option<&crate::treasury::SnapshotBalances>,
    view: StatusView,
) -> String {
    let jobs_by_op: HashMap<&str, &FundingJob> = status
        .funding_jobs
        .iter()
        .map(|job| (job.operation_id.as_str(), job))
        .collect();
    let mut text = String::new();
    write_treasury_header(&mut text, status, balances);
    write_active_work(&mut text, status, &jobs_by_op);
    let hidden_disabled = write_pools(&mut text, status, view);
    write_history(&mut text, status, &jobs_by_op, view, hidden_disabled);
    text
}

#[cfg(test)]
#[test]
fn formats_zec_without_rounding_and_preserves_unknown_values() {
    assert_eq!(zec(1), "0.00000001 ZEC");
    assert_eq!(zec(123_456_789), "1.23456789 ZEC");
    assert_eq!(zec(u64::MAX), "184467440737.09551615 ZEC");
    assert_eq!(number(0), "0");
    assert_eq!(number(999), "999");
    assert_eq!(number(1_000), "1,000");
    assert_eq!(number(3_670_694), "3,670,694");
    assert_eq!(timestamp(None), "unknown");
    assert_eq!(timestamp(Some(0)), "1970-01-01 00:00:00 UTC");
}

pub(super) fn bootstrap(summary: &crate::deployment::BootstrapSummary) -> String {
    let mut text =
        String::from("Wallet bootstrap completed.\n\nAdvisory wallet balance estimates (USDC):\n");
    for balance in &summary.balance_estimates {
        writeln!(
            text,
            "  {} ({}): {} USDC",
            balance.wallet_name, balance.wallet_type, balance.balance_estimate_usdc
        )
        .unwrap();
    }
    if summary.balance_estimates.is_empty() {
        text.push_str("  No enabled small/large wallets were captured.\n");
    }
    text
}
