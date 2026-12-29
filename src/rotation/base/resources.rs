//! Shared bounds protect query memory, active sockets and queued RPC callers.
//! They never expire useful work or confer financial authority.
use anyhow::{Context, Result};
use tokio::sync::{Semaphore, SemaphorePermit};

#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalCapacityUnavailable(pub(crate) &'static str);
impl std::fmt::Display for LocalCapacityUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for LocalCapacityUnavailable {}

static QUERIES: Semaphore = Semaphore::const_new(64);
static RPC_CALLERS: Semaphore = Semaphore::const_new(128);
static ACTIVE_RPCS: Semaphore = Semaphore::const_new(32);

pub(super) fn query() -> Result<SemaphorePermit<'static>> {
    crate::limits::try_capacity(&QUERIES, "base_query_busy", 64)
        .context(LocalCapacityUnavailable("Base query capacity unavailable"))
}

pub(super) fn rpc_caller() -> Result<SemaphorePermit<'static>> {
    // Admission precedes waiting, preventing an unbounded semaphore waiter list.
    crate::limits::try_capacity(&RPC_CALLERS, "base_rpc_callers_busy", 128).context(
        LocalCapacityUnavailable("Base RPC queue capacity unavailable"),
    )
}

pub(super) async fn active_rpc() -> Result<SemaphorePermit<'static>> {
    crate::limits::acquire_capacity(&ACTIVE_RPCS, "base_active_rpcs_busy", Some(32), "hardcoded")
        .await
        .context("Base RPC owner closed")
}

#[cfg(test)]
pub(crate) fn drain_query_permits_for_test() -> Vec<SemaphorePermit<'static>> {
    std::iter::from_fn(|| QUERIES.try_acquire().ok()).collect()
}
