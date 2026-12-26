//! Explicit unfunded fixture setup; no synthetic readiness or payment authority.
use super::*;
pub(crate) use crate::rotation::test_capacity::small_reserve as reserves;
use crate::rotation::test_capacity::{declare_and_allocate, two_reserves};

/// Two independent reserve operations for scheduler/concurrency fixtures.
pub(crate) fn declare_two_reserves(
    store: &mut Store,
    name: &str,
    target: &str,
    cap: Option<U256>,
    tolerance: u64,
) -> Result<String> {
    declare_and_allocate!(store, name, two_reserves(target), cap, tolerance)
}

pub(crate) fn fixture(snapshot: &[u8]) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        snapshot,
    )
    .unwrap();
    (dir, store)
}

#[cfg(feature = "zcash-testutils")]
pub(crate) fn replace_quote_refund_receiver(
    store: &mut Store,
    job: &funding::FundingJob,
    receiver: &str,
) -> Result<()> {
    let mut quote: crate::rotation::near::Quote =
        serde_json::from_slice(&store.funding_quote_for_operation(&job.id, &job.operation_id)?)?;
    quote.request["refundTo"] = receiver.into();
    let bytes = serde_json::to_vec(&quote)?;
    let aad = format!(
        "v1:{}:{}:funding:{}",
        store.id,
        store.network.name(),
        job.id
    );
    let encrypted = seal(&store.key, &aad, &bytes)?;
    store.db.execute(
        "UPDATE funding_progress SET quote=?3 WHERE job_id=?1 AND operation_id=?2",
        params![job.id, job.operation_id, encrypted],
    )?;
    assert_eq!(
        store
            .funding_status_quote(&job.id, &job.operation_id)?
            .as_slice(),
        bytes
    );
    Ok(())
}

#[path = "../../../tests/support/zcash_transaction.rs"]
mod zcash_transaction;
pub(crate) use zcash_transaction::{raw as transaction_raw, txid as transaction_txid};
