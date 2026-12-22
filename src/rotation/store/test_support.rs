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

#[path = "../../../tests/support/zcash_transaction.rs"]
mod zcash_transaction;
pub(crate) use zcash_transaction::{raw as transaction_raw, txid as transaction_txid};
