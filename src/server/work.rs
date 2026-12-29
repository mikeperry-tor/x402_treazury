//! Ownership of accepted calls is independent of MCP response delivery.
use std::sync::{Arc, Mutex};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{Instrument, instrument::WithSubscriber};

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkDraining(pub(crate) &'static str);
impl std::fmt::Display for WorkDraining {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for WorkDraining {}

#[derive(Clone, Default)]
pub struct Work {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    closed: Mutex<bool>,
    closing: CancellationToken,
    tasks: TaskTracker,
}

tokio::task_local! {
    static OWNERS: Vec<Arc<Inner>>;
}

/// Reports whether any enclosing `Work` owner has started draining.
pub(crate) fn is_draining() -> bool {
    OWNERS
        .try_with(|owners| owners.iter().any(|owner| owner.closing.is_cancelled()))
        .unwrap_or(false)
}

/// Resolves once any enclosing `Work` owner begins draining; stays pending
/// outside `Work::run` so independent background tasks are unaffected.
pub(crate) async fn shutdown_cancelled() {
    let owners = OWNERS.try_with(Clone::clone).unwrap_or_default();
    if owners.is_empty() {
        return std::future::pending::<()>().await;
    }
    futures_util::future::select_all(
        owners
            .iter()
            .map(|owner| Box::pin(owner.closing.cancelled())),
    )
    .await;
}

impl Work {
    pub fn run<T: Send + 'static>(
        &self,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> impl std::future::Future<Output = anyhow::Result<T>> + Send + '_ {
        let work = Box::pin(work);
        async move {
            let mut owners = OWNERS.try_with(Clone::clone).unwrap_or_default();
            if owners.iter().any(|owner| Arc::ptr_eq(owner, &self.inner)) {
                // This workflow already holds admission and tracking for this
                // owner. Closing admission cannot reject its remaining steps.
                return Ok(work.await);
            }
            let nested = !owners.is_empty();
            owners.push(self.inner.clone());
            if nested {
                let _tracked = {
                    let closed = self.inner.closed.lock().expect("work admission lock");
                    if *closed {
                        anyhow::bail!(WorkDraining(
                            "work owner is draining; new calls are refused"
                        ));
                    }
                    self.inner.tasks.token()
                };
                return Ok(OWNERS.scope(owners, work).await);
            }
            let handle = {
                let closed = self.inner.closed.lock().expect("work admission lock");
                if *closed {
                    anyhow::bail!(WorkDraining("listener is draining; new calls are refused"));
                }
                // Spawn and close are serialized. Dropping a response waiter does
                // not drop the task's ownership or its durable qualification claim.
                self.inner.tasks.spawn(
                    OWNERS
                        .scope(owners, work)
                        .in_current_span()
                        .with_current_subscriber(),
                )
            };
            Ok(handle.await?)
        }
    }

    pub fn close(&self) {
        *self.inner.closed.lock().expect("work admission lock") = true;
        self.inner.closing.cancel();
        self.inner.tasks.close();
    }

    pub async fn drain(&self) {
        self.close();
        let started = std::time::Instant::now();
        loop {
            tokio::select! {
                _ = self.inner.tasks.wait() => return,
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                    tracing::info!(stage = "accepted_mcp_calls", calls = self.inner.tasks.len(), elapsed_seconds = started.elapsed().as_secs(), "Waiting for accepted work to drain");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{RetryAfter, sleep_retry_after};
    use std::time::Duration;

    #[tokio::test]
    async fn outer_work_drain_cancels_nested_beyond_clock_retry_after() {
        let listener = Work::default();
        let payer = Work::default();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_task = entered.clone();
        let listener_task = listener.clone();
        let payer_task = payer.clone();
        let call = tokio::spawn(async move {
            listener_task
                .run(async move {
                    payer_task
                        .run(async move {
                            entered_task.notify_one();
                            sleep_retry_after(Some(RetryAfter::BeyondClock)).await
                        })
                        .await
                        .unwrap()
                })
                .await
                .unwrap()
        });
        entered.notified().await;
        tokio::time::timeout(Duration::from_secs(2), listener.drain())
            .await
            .expect("drain must not deadlock on BeyondClock Retry-After");
        assert!(!call.await.unwrap());
    }
}
