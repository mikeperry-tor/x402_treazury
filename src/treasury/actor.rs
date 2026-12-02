//! Bounded command queue for the single mutable wallet owner. Executing commands
//! retain their durable results when reply receivers disappear. Shutdown discards
//! queued work and cancels interruptible sync/submission according to their contracts.
use super::Treasury;
use crate::rotation::transaction::{
    PrepareRequest, PreparedTransaction, SubmissionOutcome, TransactionPresence,
    TransactionSubmission,
};
use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

enum Command {
    #[cfg(test)]
    Interrupt(oneshot::Sender<()>, oneshot::Receiver<()>),
    RecoverFunding(
        String,
        bool,
        oneshot::Sender<Result<super::recovery::RecoveryObservation>>,
    ),
    Refund(String, oneshot::Sender<Result<String>>),
    DirectAddress(String, oneshot::Sender<Result<String>>),
    PreviewAddress(oneshot::Sender<Result<String>>),
    PreviewFee(
        super::FeeTarget,
        u64,
        oneshot::Sender<Result<super::FeePreview>>,
    ),
    NativeReceipt(String, oneshot::Sender<Result<serde_json::Value>>),
    DirectRefundReceipt(
        String,
        String,
        oneshot::Sender<Result<Option<super::DirectRefundObservation>>>,
    ),
    NativeSource(String, oneshot::Sender<Result<(i64, Option<u64>)>>),
    Sync(oneshot::Sender<Result<()>>),
    Prepare(
        Box<PrepareRequest>,
        oneshot::Sender<Result<PreparedTransaction>>,
    ),
    Submit(String, bool, oneshot::Sender<Result<SubmissionOutcome>>),
    Reconcile(String, oneshot::Sender<Result<TransactionPresence>>),
}
#[derive(Clone)]
pub struct TreasuryHandle {
    sender: mpsc::Sender<Command>,
}
pub struct TreasuryCommands {
    receiver: mpsc::Receiver<Command>,
    #[cfg(test)]
    recovery_wait: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}
pub fn channel() -> (TreasuryHandle, TreasuryCommands) {
    let (sender, receiver) = mpsc::channel(8);
    (
        TreasuryHandle { sender },
        TreasuryCommands {
            receiver,
            #[cfg(test)]
            recovery_wait: None,
        },
    )
}
impl TreasuryHandle {
    pub async fn recover_funding(
        &self,
        id: String,
        allow_new_attempt: bool,
    ) -> Result<super::recovery::RecoveryObservation> {
        self.call(|reply| Command::RecoverFunding(id, allow_new_attempt, reply))
            .await
    }

    async fn call<T>(&self, make: impl FnOnce(oneshot::Sender<Result<T>>) -> Command) -> Result<T> {
        let (send, recv) = oneshot::channel();
        crate::limits::send_capacity(&self.sender, make(send), "treasury_queue_full", 8)
            .await
            .map_err(|_| anyhow::anyhow!("treasury owner stopped"))?;
        recv.await
            .context("treasury command interrupted; accepted work remains owned")?
    }
    pub async fn refund_address(&self, job: String) -> Result<String> {
        self.call(|reply| Command::Refund(job, reply)).await
    }
    pub async fn direct_address(&self, id: String) -> Result<String> {
        self.call(|reply| Command::DirectAddress(id, reply)).await
    }
    pub async fn preview_address(&self) -> Result<String> {
        self.call(Command::PreviewAddress).await
    }
    pub(crate) async fn preview_fee(
        &self,
        target: super::FeeTarget,
        amount: u64,
    ) -> Result<super::FeePreview> {
        self.call(|reply| Command::PreviewFee(target, amount, reply))
            .await
    }
    pub async fn native_receipt(&self, id: String) -> Result<serde_json::Value> {
        self.call(|reply| Command::NativeReceipt(id, reply)).await
    }
    pub(crate) async fn direct_refund_receipt(
        &self,
        owner: String,
        id: String,
    ) -> Result<Option<super::DirectRefundObservation>> {
        self.call(|reply| Command::DirectRefundReceipt(owner, id, reply))
            .await
    }
    pub(crate) async fn native_source_confirmation(
        &self,
        id: String,
    ) -> Result<(i64, Option<u64>)> {
        self.call(|reply| Command::NativeSource(id, reply)).await
    }
    pub async fn sync(&self) -> Result<()> {
        self.call(Command::Sync).await
    }
    pub async fn prepare(&self, request: PrepareRequest) -> Result<PreparedTransaction> {
        self.call(|reply| Command::Prepare(Box::new(request), reply))
            .await
    }
    pub async fn submit(&self, id: String, retry: bool) -> Result<SubmissionOutcome> {
        self.call(|reply| Command::Submit(id, retry, reply)).await
    }
    pub async fn reconcile(&self, id: String) -> Result<TransactionPresence> {
        self.call(|reply| Command::Reconcile(id, reply)).await
    }
}
impl Treasury {
    pub async fn run_commands(
        self,
        commands: TreasuryCommands,
        submission: impl TransactionSubmission + Send + 'static,
        stop: CancellationToken,
    ) -> Result<()> {
        self.run_commands_with_funding_stop(commands, submission, stop, None)
            .await
    }
    pub(crate) async fn run_commands_with_funding_stop(
        self,
        commands: TreasuryCommands,
        submission: impl TransactionSubmission + Send + 'static,
        stop: CancellationToken,
        funding_stop: Option<CancellationToken>,
    ) -> Result<()> {
        tokio::spawn(self.run_commands_owned(commands, submission, stop, funding_stop))
            .await
            .context("treasury command driver stopped")?
    }
    async fn run_commands_owned(
        mut self,
        mut commands: TreasuryCommands,
        mut submission: impl TransactionSubmission,
        stop: CancellationToken,
        funding_stop: Option<CancellationToken>,
    ) -> Result<()> {
        use futures_util::FutureExt;
        let result = loop {
            let store = self.store.clone();
            let outcome = {
                let command_loop = std::panic::AssertUnwindSafe(self.command_loop(
                    &mut commands,
                    &mut submission,
                    &stop,
                    funding_stop.as_ref(),
                ))
                .catch_unwind();
                tokio::pin!(command_loop);
                tokio::select! {
                    failure = store.stopped() => {
                        stop.cancel();
                        // Sync and submission own cancellation cleanup. Request
                        // their stop and join rather than dropping accepted work.
                        let _ = command_loop.await;
                        Ok(Err(failure.into()))
                    },
                    outcome = &mut command_loop => outcome,
                }
            };
            match outcome {
                Ok(result) => break result,
                Err(_) => {
                    self.healthy = false;
                    tracing::warn!(
                        category = "treasury_command_interrupted",
                        "treasury command interrupted; failed command will not replay; accepted work retained"
                    );
                    if stop.is_cancelled() {
                        break Ok(());
                    }
                    // An interrupted SDK must not turn reconstruction into a
                    // busy loop. Reuse the existing maintenance retry cadence.
                    let retry = tokio::time::sleep(std::time::Duration::from_secs(
                        super::publication::MAINTENANCE_SECONDS,
                    ));
                    tokio::pin!(retry);
                    #[cfg(test)]
                    if let Some((registered, resume)) = commands.recovery_wait.take() {
                        std::future::poll_fn(|cx| {
                            assert!(std::future::Future::poll(retry.as_mut(), cx).is_pending());
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = registered.send(());
                        resume.await.unwrap();
                    }
                    tokio::select! {
                        _=stop.cancelled()=>break Ok(()),
                        _=&mut retry=>{},
                    }
                }
            }
        };
        commands.receiver.close();
        drop(commands);
        // Fatal shared-state errors stop their dependants. SDK-local failures
        // reconstruct inside command_loop without cancelling this shutdown token.
        if result.is_err() {
            stop.cancel();
        }
        let closed = self.close().await;
        result.and(closed)
    }
    async fn command_loop(
        &mut self,
        commands: &mut TreasuryCommands,
        submission: &mut impl TransactionSubmission,
        stop: &CancellationToken,
        funding_stop: Option<&CancellationToken>,
    ) -> Result<()> {
        let changed = self.store.treasury_changes();
        let mut observed_sync = None;
        let network = crate::network::global();
        let mut startup_ready = false;
        let mut commands_open = true;
        let mut refunds_dirty = true;
        let mut refunds_observed_revision = None;
        loop {
            if self.running.is_some() {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    result = self.finish_calculation() => {
                        if result.is_err() && !self.healthy {
                            tracing::debug!(
                                category = "treasury_preparation_recovery_needed",
                                "Zcash preparation finished; reloading saved wallet state before further work"
                            );
                        }
                    }
                }
            }
            if stop.is_cancelled() {
                break;
            }
            if !self.healthy {
                match self.reconstruct_sdk(stop).await {
                    Ok(()) => {}
                    Err(_) if stop.is_cancelled() => break,
                    Err(error) if super::reconstruction::retryable(&error) => {
                        super::diagnostics::report_local_retry(&error, "SDK reconstruction");
                        tokio::select! { _=stop.cancelled()=>break, _=tokio::time::sleep(std::time::Duration::from_secs(super::publication::MAINTENANCE_SECONDS))=>{} }
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            if !self.maintain_managed_sources
                && funding_stop.is_some_and(CancellationToken::is_cancelled)
            {
                self.funding_groups.clear();
                self.configure_managed_source_maintenance();
                observed_sync = None;
            }
            if self.last_completed_sync_revision.is_some() {
                self.startup_discovery = false;
                if self.last_completed_sync_revision != observed_sync {
                    match self.maintain_pending_sources(submission, stop).await {
                        Ok(()) => observed_sync = self.last_completed_sync_revision,
                        Err(error) if !stop.is_cancelled() => {
                            super::diagnostics::report_pending_source_failure(&error, None);
                        }
                        Err(_) => {}
                    }
                    if !self.healthy {
                        continue;
                    }
                }
            }
            let active_funding = funding_stop.filter(|_| !self.maintain_managed_sources);
            if self
                .post_scan_maintenance_due
                .is_some_and(|due| due <= tokio::time::Instant::now())
            {
                self.maintain_after_scan(stop).await;
            }
            let maintenance_due = self.post_scan_maintenance_due;
            let active_foreign_receive_observer = self
                .foreign_receive_observer
                .as_ref()
                .filter(|observer| !observer.is_cancelled())
                .cloned();
            let foreign_receive_observer_running = active_foreign_receive_observer.is_some();
            let refunds_available =
                if refunds_dirty || refunds_observed_revision != Some(self.revision) {
                    let ok = crate::rotation::store::inventory::read_result(
                        self.observe_funding_refunds(stop, false).await,
                        &mut None,
                    )?
                    .is_some();
                    if ok {
                        refunds_dirty = false;
                        refunds_observed_revision = Some(self.revision);
                    }
                    ok
                } else {
                    true
                };
            let observation_wake = self
                .next_serving_observation(startup_ready, foreign_receive_observer_running)
                .await?;
            // Poll wait_for_startup_socks inline inside select! so tokio drops
            // its OnceCell initializer before any winning branch body runs
            // (demanded sync, command, or startup_discovery clearing) rather
            // than deadlocking sibling waiters such as deferred catalog loads.
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = async {
                    if let Some(worker) = active_funding {
                        worker.cancelled().await;
                    }
                }, if active_funding.is_some() => {},
                _ = network.wait_for_startup_socks(), if self.startup_discovery && !startup_ready => {
                    startup_ready = true;
                }
                _ = async {
                    if let Some(observer) = active_foreign_receive_observer {
                        observer.cancelled().await;
                    }
                }, if foreign_receive_observer_running => {},
                _ = async {
                    if let Some(due) = maintenance_due {
                        tokio::time::sleep_until(due).await;
                    }
                }, if maintenance_due.is_some() => {},
                _ = async {
                    if let Some(wake) = observation_wake.as_ref().filter(|wake| wake.at > tokio::time::Instant::now()) {
                        tokio::time::sleep_until(wake.at).await;
                    }
                }, if observation_wake.is_some() => {
                    if let Some(context) = observation_wake.and_then(|wake| wake.demand) {
                        // Ordinary demanded work can satisfy startup discovery while
                        // its local connectivity observation is still pending.
                        self.startup_discovery &= !startup_ready;
                        if let Err(error) = self.sync_for_observation(stop, context).await
                            && !stop.is_cancelled() {
                                super::diagnostics::report_sync_failure(
                                    &error,
                                    Some(self.observation.due().saturating_duration_since(tokio::time::Instant::now())),
                                );
                        }
                    }
                }
                command = commands.receiver.recv(), if commands_open => {
                    let Some(command) = command else {
                        if funding_stop.is_none() {
                            break;
                        }
                        // Serving still owns signed sources after its last
                        // funding command sender disappears.
                        commands_open = false;
                        continue;
                    };
                    match command {
                        #[cfg(test)]
                        Command::Interrupt(entered, release) => { let _ = entered.send(()); release.await.unwrap(); },
                        Command::RecoverFunding(id, allow_new_attempt, reply) => { let _ = reply.send(self.recover_funding_observed(id, allow_new_attempt, submission, stop, true).await); }

                        Command::Refund(job, reply) => { let _ = reply.send(self.refund_address(job).await); }
                        Command::DirectAddress(id, reply) => { let _ = reply.send(self.direct_address(id).await); }
                        Command::PreviewAddress(reply) => { let _ = reply.send(self.preview_address().await); }
                        Command::PreviewFee(target, amount, reply) => { let _ = reply.send(self.preview_fee(target, amount).await); }
                        Command::NativeReceipt(id, reply) => { let _ = reply.send(self.native_receipt(id).await); }
                        Command::DirectRefundReceipt(owner, id, reply) => {
                            if !reply.is_closed() {
                                let _ = reply.send(self.direct_refund_receipt(owner, id).await);
                            }
                        }
                        Command::NativeSource(id, reply) => { let _ = reply.send(self.native_source_confirmation(id).await); }
                        Command::Sync(reply) => {
                            let _ = reply.send(self.sync_once(stop).await);
                        }
                        Command::Prepare(request, reply) => {
                            let operation = request.operation_id.clone();
                            let context = crate::rotation::store::TreasuryObservationDemand::from_reason(
                                crate::rotation::store::TreasurySyncReason::PrepareTransaction,
                            );
                            let result = match self.sync_for_observation(stop, context).await {
                                Err(error) if !self.healthy => Err(error),
                                _ if stop.is_cancelled() => Err(anyhow::anyhow!("treasury stopping")),
                                // A missing reusable scan is not a new readiness
                                // gate: local SDK selection may establish valid
                                // work, whose canonical action checks stay immediate.
                                _ => self.prepare_with_observation(*request, Some(stop)).await,
                            };
                            let result = match result {
                                Err(error) if self.healthy && !error.is::<crate::rotation::transaction::PreparationDeferred>() => {
                                    // Healthy SDK state alone cannot prove that
                                    // this operation has no earlier accepted owner.
                                    if self.store.call(move |s| s.require_unstarted_preparation(&operation)).await.is_ok() {
                                        Err(error.context(crate::rotation::transaction::PreparationDeferred))
                                    } else { Err(error) }
                                }
                                result => result,
                            };
                            let _ = reply.send(result);
                        }
                        Command::Submit(id, retry, reply) => { let _ = reply.send(self.submit_prepared(id, submission, retry, stop).await); }
                        Command::Reconcile(id, reply) => { let _ = reply.send(self.reconcile_for_observation(id, submission, stop).await); }
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(super::publication::MAINTENANCE_SECONDS)),
                    if !refunds_available => refunds_dirty = true,
                // Capacity traffic must not starve an already-due scan.
                _ = changed.notified() => {
                    self.confirmed_source_rechecks.invalidate();
                    refunds_dirty = true;
                }
            }
        }
        Ok(())
    }
}

// Observe the real command boundary without substituting a fake FundingBackend.
#[cfg(test)]
pub(crate) enum ObservedCommand {
    PreviewFee(super::FeeTarget, u64),
    NativeReceipt(String),
    RecoverFunding(String, bool),
    Prepare(PrepareRequest),
    Submit(String, bool),
    Reconcile(String),
}
#[cfg(test)]
impl TreasuryCommands {
    pub(crate) fn test_is_empty(&self) -> bool {
        self.receiver.is_empty()
    }
    pub(crate) async fn test_observe(&mut self) -> ObservedCommand {
        match self.receiver.recv().await.expect("command channel closed") {
            Command::PreviewFee(target, amount, reply) => {
                let _ = reply.send(Err(super::FeePreviewUnavailable::Unavailable.into()));
                ObservedCommand::PreviewFee(target, amount)
            }
            Command::NativeReceipt(id, reply) => {
                let _ = reply.send(Err(anyhow::anyhow!("fixture command observed")));
                ObservedCommand::NativeReceipt(id)
            }
            Command::RecoverFunding(id, allow_new_attempt, reply) => {
                let _ = reply.send(Ok(super::recovery::RecoveryObservation {
                    outcome: super::recovery::RecoveryOutcome::Waiting(
                        "waiting_for_transaction_expiry",
                    ),
                    source_observed: true,
                    confirmation: None,
                }));
                ObservedCommand::RecoverFunding(id, allow_new_attempt)
            }
            Command::Prepare(request, reply) => {
                let _ = reply.send(Err(anyhow::anyhow!("fixture command observed")));
                ObservedCommand::Prepare(*request)
            }
            Command::Submit(id, retry, reply) => {
                let _ = reply.send(Err(anyhow::anyhow!("fixture command observed")));
                ObservedCommand::Submit(id, retry)
            }
            Command::Reconcile(id, reply) => {
                let _ = reply.send(Err(anyhow::anyhow!("fixture command observed")));
                ObservedCommand::Reconcile(id)
            }
            _ => panic!("unexpected treasury command"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_shielded_refund(encoded: &str) {
        let zcash_keys::address::Address::Unified(receivers) =
            zcash_keys::address::Address::decode(
                &zcash_protocol::consensus::Network::MainNetwork,
                encoded,
            )
            .unwrap()
        else {
            panic!("refund must be a unified address");
        };
        assert!(receivers.orchard().is_some() && receivers.sapling().is_none());
        assert!(receivers.transparent().is_none());
    }

    #[tokio::test]
    async fn startup_socks_preserves_commands_and_failed_scan_cooldown() {
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .kill_on_drop(true)
                .env_clear()
                .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
                .args([
                    "--ignored",
                    "--exact",
                    "treasury::actor::tests::startup_socks_commands_child",
                    "--nocapture",
                ])
                .output(),
        )
        .await
        .expect("treasury startup child exceeded its test deadline")
        .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[tokio::test]
    #[ignore = "isolated Tor policy; invoked by parent"]
    async fn startup_socks_commands_child() {
        use std::{
            collections::BTreeMap,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };
        let log = tempfile::NamedTempFile::new().unwrap();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .init();
        let endpoint = crate::test_ports::non_ephemeral_address().await;
        crate::network::install(crate::network::NetworkPolicy {
            mode: crate::network::Mode::Tor,
            socks_endpoint: Some(endpoint.into()),
            connect_timeout_seconds: Some(1),
            cover_traffic_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "application/grpc"), ("grpc-status", "14")],
                    Vec::<u8>::new(),
                )
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        owner.configure_sync(
            super::super::SyncSettings::new(format!("http://{origin}"), 3).unwrap(),
        );
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let (handle, mut commands) = channel();
        // Return the actual owner so the test can inspect its retained schedule.
        let running = tokio::spawn(async move {
            owner
                .command_loop(&mut commands, &mut NoSubmission, &stopped, None)
                .await
                .unwrap();
            owner
        });
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                handle.recover_funding("missing".into(), false)
            )
            .await
            .unwrap()
            .is_err()
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(log.path())
            .unwrap()
            .contains("tor_socks_unreachable")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "startup did not report the absent SOCKS endpoint"
            );
            tokio::task::yield_now().await;
        }
        tokio::time::pause();
        let failed_at = tokio::time::Instant::now();
        let runnable = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        let sync = handle.sync();
        tokio::pin!(sync);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "explicit sync was blocked by absent startup SOCKS"
            );
            tokio::select! {
                biased;
                result = &mut sync => { assert!(result.is_err()); break; },
                _ = tokio::task::yield_now() => {},
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let socks = crate::test_socks::Socks::start_on(
            tokio::net::TcpListener::bind(endpoint).await.unwrap(),
            BTreeMap::from([("127.0.0.1".into(), origin)]),
            crate::test_socks::Fault::None,
        )
        .await;
        // Exercise real sockets and the retained probe's existing timer on the
        // running clock; pause again only for the financial cooldown boundary.
        runnable.abort();
        tokio::time::resume();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(7),
                crate::network::global().wait_for_startup_socks()
            )
            .await
            .is_ok(),
            "SOCKS recovery was not observed: {}",
            std::fs::read_to_string(log.path()).unwrap()
        );
        tokio::time::pause();
        let runnable = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        assert!(
            handle
                .recover_funding("missing".into(), false)
                .await
                .is_err()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "SOCKS recovery cannot reset failed scan cooldown"
        );
        assert!(tokio::time::Instant::now() < failed_at + Duration::from_secs(89));
        tokio::time::advance(
            (failed_at + Duration::from_secs(89)).duration_since(tokio::time::Instant::now()),
        )
        .await;
        assert!(
            handle
                .recover_funding("missing".into(), false)
                .await
                .is_err()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "commands cannot shorten scan cooldown"
        );
        tokio::time::advance(
            (failed_at + Duration::from_secs(91)).duration_since(tokio::time::Instant::now()),
        )
        .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "pending startup scan never resumed after cooldown"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            handle
                .recover_funding("missing".into(), false)
                .await
                .is_err()
        );
        stop.cancel();
        let owner = running.await.unwrap();
        assert!(owner.observation.failed());
        assert!(owner.observation.due() > failed_at + Duration::from_secs(91));
        assert!(!owner.startup_discovery);
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(
            text.matches("category=\"treasury_sync_unavailable\"")
                .count(),
            1,
            "command-first failure and periodic retry share one recovery transition: {text}"
        );
        let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        for table in ["outgoing", "treasury_operations", "funding_recovery"] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                count, 0,
                "startup recovery created financial work in {table}"
            );
        }
        drop(db);
        owner.close().await.unwrap();
        runnable.abort();
        tokio::time::resume();
        drop(socks);
        server.abort();
    }

    #[tokio::test]
    async fn demanded_sync_releases_startup_socks_initializer_for_sibling_waiters() {
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .kill_on_drop(true)
                .env_clear()
                .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
                .args([
                    "--ignored",
                    "--exact",
                    "treasury::actor::tests::demanded_sync_startup_socks_child",
                    "--nocapture",
                ])
                .output(),
        )
        .await
        .expect("treasury demanded-sync startup socks child exceeded deadline")
        .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[tokio::test]
    #[ignore = "isolated Tor policy; invoked by parent"]
    async fn demanded_sync_startup_socks_child() {
        use std::time::Duration;
        let log = tempfile::NamedTempFile::new().unwrap();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .init();
        let endpoint = crate::test_ports::non_ephemeral_address().await;
        crate::network::install(crate::network::NetworkPolicy {
            mode: crate::network::Mode::Tor,
            socks_endpoint: Some(endpoint.into()),
            connect_timeout_seconds: Some(1),
            cover_traffic_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let (handle, mut commands) = channel();
        let running = tokio::spawn(async move {
            owner
                .command_loop(&mut commands, &mut NoSubmission, &stopped, None)
                .await
                .unwrap();
            owner
        });
        // Wait until treasury::actor owns the startup_socks OnceCell initializer.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(log.path())
            .unwrap()
            .contains("tor_socks_unreachable")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "treasury actor did not start startup_socks probe"
            );
            tokio::task::yield_now().await;
        }
        // Queue a sibling waiter (modeling deferred catalog loads) behind the
        // treasury actor's startup_socks initializer.
        let mut sibling_wait = Box::pin(crate::network::global().wait_for_startup_socks());
        assert!(futures_util::poll!(&mut sibling_wait).is_pending());

        // Park treasury::actor outside select! (via Command::Interrupt) so it
        // cannot poll its own socks future again. Because socks is scoped to
        // select!, exiting select! drops the OnceCell initializer and transfers
        // ownership to sibling_wait immediately.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        handle
            .sender
            .send(Command::Interrupt(entered_tx, release_rx))
            .await
            .unwrap();
        entered_rx.await.unwrap();
        let listener = tokio::net::TcpListener::bind(endpoint).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), &mut sibling_wait)
            .await
            .expect(
                "sibling wait_for_startup_socks deadlocked while treasury actor was parked outside select!",
            );
        let (_conn, _) = listener.accept().await.unwrap();
        let _ = release_tx.send(());
        stop.cancel();
        let owner = running.await.unwrap();
        owner.close().await.unwrap();
    }

    struct NoSubmission;
    impl TransactionSubmission for NoSubmission {
        async fn submit(
            &mut self,
            _: crate::rotation::transaction::BroadcastTransaction,
        ) -> Result<SubmissionOutcome> {
            panic!("unexpected submission")
        }
        async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
            panic!("unexpected lookup")
        }
    }

    #[tokio::test]
    async fn dead_store_stops_treasury_commands_and_close_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        let store = owner.store_handle();
        let error = store
            .call::<()>(|_| panic!("fixture treasury storage failure"))
            .await
            .unwrap_err();
        assert!(error.is::<crate::rotation::store::WorkerStopped>());
        store.stopped().await;
        let (handle, commands) = channel();
        let stop = CancellationToken::new();
        let result = owner
            .run_commands(commands, NoSubmission, stop.clone())
            .await;
        assert!(result.is_err() && stop.is_cancelled());
        assert!(handle.refund_address("unstarted".into()).await.is_err());
        drop(store);
    }

    #[tokio::test]
    async fn due_observation_precedes_ready_commands_and_capacity_notifications() {
        use futures_util::FutureExt;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(
            dir.path().join("state"),
            dir.path().join("key"),
            2_000_000,
            Some(zeroize::Zeroizing::new(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into(),
            )),
        )
        .await
        .unwrap();
        crate::rotation::test_capacity::treasury_pair(&owner, "notifications", "5", None, 0)
            .await
            .unwrap();
        owner.configure_funding_discovery(vec!["notifications".into()]);
        owner.startup_discovery = false;
        let changed = owner.store.treasury_changes();
        assert!(changed.notified().now_or_never().is_some());
        changed.notify_one();
        let pending_at_scan = Arc::new(AtomicBool::new(false));
        let recorded = pending_at_scan.clone();
        let stop = CancellationToken::new();
        let request_stop = stop.clone();
        let app = axum::Router::new().fallback(move || {
            let changed = changed.clone();
            let recorded = recorded.clone();
            let stop = request_stop.clone();
            async move {
                // Both branches were ready. The scan must start without first
                // consuming the permit that concurrent calls can keep refilling.
                recorded.store(
                    changed.notified().now_or_never().is_some(),
                    Ordering::SeqCst,
                );
                stop.cancel();
                (
                    [("content-type", "application/grpc"), ("grpc-status", "14")],
                    Vec::<u8>::new(),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        owner.configure_sync(
            super::super::SyncSettings::new(
                format!("http://{}", listener.local_addr().unwrap()),
                3,
            )
            .unwrap(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (handle, commands) = channel();
        let (reply, mut command) = oneshot::channel();
        assert!(
            handle
                .sender
                .try_send(Command::PreviewAddress(reply))
                .is_ok()
        );
        owner
            .run_commands(commands, NoSubmission, stop)
            .await
            .unwrap();
        drop(handle);
        server.abort();
        assert!(matches!(
            command.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(
            pending_at_scan.load(Ordering::SeqCst),
            "capacity notifications must not run ahead of an already-due observation"
        );
    }

    #[tokio::test]
    async fn busy_demand_inventory_keeps_commands_and_accepted_input_ownership_live() {
        use crate::rotation::store::inventory::Read;
        for (read, code) in [
            (Read::TreasuryDemand, rusqlite::ffi::SQLITE_BUSY),
            (Read::TreasuryDemand, rusqlite::ffi::SQLITE_LOCKED),
            (Read::FundingRefundPage, rusqlite::ffi::SQLITE_BUSY),
            (Read::FundingRefundPage, rusqlite::ffi::SQLITE_LOCKED),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut owner = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000, Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
            owner.startup_discovery = false;
            owner.observation.complete(true);
            owner.configure_sync(
                super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
            );
            let store = owner.store.clone();
            let revision = owner.revision;
            store
                .call(move |s| {
                    s.accept_preparation("retained", None, 60, None)?;
                    s.fail_next_inventory_read(read, code);
                    Ok(())
                })
                .await
                .unwrap();
            let (handle, commands) = channel();
            let stop = CancellationToken::new();
            let task = tokio::spawn(owner.run_commands(commands, NoSubmission, stop.clone()));
            while store
                .call(|s| Ok(s.inventory_fault_pending()))
                .await
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
            assert!(
                handle
                    .recover_funding("missing".into(), false)
                    .await
                    .is_err()
            );
            assert!(!stop.is_cancelled() && !task.is_finished());
            store
                .call(move |s| {
                    assert_eq!(
                        s.snapshot()?.0,
                        revision,
                        "unknown demand cannot authorize a scan"
                    );
                    assert!(s.require_unstarted_preparation("retained").is_err());
                    assert!(s.abandon_unprepared("retained").is_err());
                    Ok(())
                })
                .await
                .unwrap();
            stop.cancel();
            drop(handle);
            drop(store);
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn stopped_foreign_observer_releases_invoice_only_scan_demand() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        owner.startup_discovery = false;
        owner.configure_sync(
            super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
        );
        let store = owner.store_handle();
        let operation = store
            .call(|s| {
                Ok(s.reserve_direct(
                    "owner",
                    "receive",
                    "foreign",
                    serde_json::json!({"amount":"1"}),
                )?
                .0
                .id)
            })
            .await
            .unwrap();
        let address = owner.direct_address(operation.clone()).await.unwrap();
        let revision = store
            .call(move |s| {
                s.save_direct_quote(
                    &operation,
                    serde_json::json!({"deposit":"foreign","request":{"recipient":address}}),
                )?;
                assert!(!s.serving_treasury_demand(&[], None, true)?.is_empty());
                assert!(s.serving_treasury_demand(&[], None, false)?.is_empty());
                Ok(s.snapshot()?.0)
            })
            .await
            .unwrap();

        let observer = CancellationToken::new();
        owner.configure_foreign_receive_observer(Some(observer.clone()));
        tokio::time::pause();
        owner.observation.complete(true);
        let (handle, commands) = channel();
        let stop = CancellationToken::new();
        let task = tokio::spawn(owner.run_commands(commands, NoSubmission, stop.clone()));
        handle.preview_address().await.unwrap();
        observer.cancel();
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        handle.preview_address().await.unwrap();
        store
            .call(move |s| {
                assert_eq!(s.snapshot()?.0, revision);
                Ok(())
            })
            .await
            .unwrap();
        stop.cancel();
        drop(store);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_receive_address_survives_dropped_reply_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let treasury = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        let treasury_id = treasury.status().await.unwrap().treasury_id;
        let operation = treasury
            .store
            .call(|s| {
                Ok(s.reserve_direct(
                    "owner",
                    "receive",
                    "invoice",
                    serde_json::json!({"amount":"100"}),
                )?
                .0
                .id)
            })
            .await
            .unwrap();
        let before = treasury.store.call(|s| Ok(s.snapshot()?.0)).await.unwrap();
        let (handle, commands) = channel();
        let (send, abandoned) = oneshot::channel();
        handle
            .sender
            .send(Command::DirectAddress(operation.clone(), send))
            .await
            .unwrap();
        drop(abandoned);
        let stop = CancellationToken::new();
        let task = tokio::spawn(treasury.run_commands(commands, NoSubmission, stop.clone()));
        let preview = handle.preview_address().await.unwrap();
        assert_shielded_refund(&preview);
        let address = handle.direct_address(operation.clone()).await.unwrap();
        assert_shielded_refund(&address);
        stop.cancel();
        task.await.unwrap().unwrap();
        drop(handle);
        let mut restored = Treasury::open(
            dir.path().join("state"),
            dir.path().join("key"),
            treasury_id,
        )
        .await
        .unwrap();
        assert_eq!(restored.direct_address(operation).await.unwrap(), address);
        assert_eq!(
            restored.store.call(|s| Ok(s.snapshot()?.0)).await.unwrap(),
            before + 1
        );
        assert!(
            restored
                .status()
                .await
                .unwrap()
                .treasury_operations
                .is_empty()
        );
        assert!(restored.status().await.unwrap().funding_jobs.is_empty());
    }

    #[tokio::test]
    async fn dropped_receivers_preserve_mutations_but_shutdown_discards_queued_work() {
        for stopped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut treasury=Treasury::create(dir.path().join("state"),dir.path().join("key"),2_000_000,Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
            crate::rotation::test_capacity::treasury_pair(
                &treasury,
                "actor",
                "5",
                Some(alloy_primitives::U256::from(1_000_000u64)),
                0,
            )
            .await
            .unwrap();
            let status = treasury.status().await.unwrap();
            let id = status.treasury_id;
            let job = status.funding_jobs[0].id.clone();
            treasury.configure_sync(
                super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
            );
            let (handle, commands) = channel();
            let stop = CancellationToken::new();
            let (send, recv) = oneshot::channel();
            handle
                .sender
                .send(Command::Refund(job.clone(), send))
                .await
                .unwrap();
            drop(recv);
            let (send, reply) = oneshot::channel();
            handle
                .sender
                .send(Command::Refund(job.clone(), send))
                .await
                .unwrap();
            if stopped {
                stop.cancel();
            }
            let task = tokio::spawn(treasury.run_commands(commands, NoSubmission, stop.clone()));
            let address = tokio::time::timeout(std::time::Duration::from_secs(5), reply)
                .await
                .unwrap();
            if stopped {
                assert!(address.is_err());
            } else {
                assert_shielded_refund(&address.unwrap().unwrap());
            }
            stop.cancel();
            task.await.unwrap().unwrap();
            assert!(handle.refund_address(job.clone()).await.is_err());
            let restored = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
                .await
                .unwrap();
            let saved = restored
                .store
                .call(move |s| s.refund_address(&job))
                .await
                .unwrap();
            assert_eq!(saved.is_some(), !stopped);
            assert!(
                restored
                    .status()
                    .await
                    .unwrap()
                    .treasury_operations
                    .is_empty()
            );
            restored.close().await.unwrap();
        }
    }
    #[tokio::test]
    async fn interrupted_command_retains_queue_claim_and_owner_after_driver_waiter_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        crate::rotation::test_capacity::treasury_pair(&owner, "actor_recovery", "5", None, 0)
            .await
            .unwrap();
        let status = owner.status().await.unwrap();
        let identity = status.treasury_id;
        let job = status.funding_jobs[0].id.clone();
        let store = owner.store_handle();
        fn test_inputs(index: u32) -> crate::rotation::store::preparation::CalculationInputs {
            crate::rotation::store::preparation::CalculationInputs {
                destination: "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into(),
                inputs: vec![crate::rotation::store::preparation::OwnedInput {
                    pool: crate::rotation::store::preparation::InputPool::Ironwood,
                    txid: format!("{:064x}", 1u8),
                    output_index: index,
                }],
            }
        }
        store
            .call(|s| s.accept_preparation("uncertain", None, 100, Some(test_inputs(0))))
            .await
            .unwrap();
        owner.configure_sync(
            super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
        );
        let (handle, mut commands) = channel();
        let (sleep_registered, wait_for_sleep) = oneshot::channel();
        let (resume_recovery, recovery_resumed) = oneshot::channel();
        commands.recovery_wait = Some((sleep_registered, recovery_resumed));
        let (entered, ready) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        handle
            .sender
            .send(Command::Interrupt(entered, wait))
            .await
            .unwrap();
        let (send, reply) = oneshot::channel();
        handle
            .sender
            .send(Command::Refund(job.clone(), send))
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let driver = tokio::spawn(owner.run_commands(commands, NoSubmission, stop.clone()));
        ready.await.unwrap();
        // The spawned cleanup owner outlives this caller, including its panic recovery.
        driver.abort();
        let _ = driver.await;
        drop(release);
        // Advance only the registered retry sleep, then restore real time before
        // releasing offline SDK/Store reconstruction and the queued command.
        wait_for_sleep.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(
            super::super::publication::MAINTENANCE_SECONDS,
        ))
        .await;
        tokio::time::resume();
        resume_recovery.send(()).unwrap();
        let address = tokio::time::timeout(std::time::Duration::from_secs(75), reply)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_shielded_refund(&address);
        store
            .call(move |s| {
                assert_eq!(s.refund_address(&job)?.as_deref(), Some(address.as_str()));
                assert!(s.require_unstarted_preparation("uncertain").is_err());
                assert!(s.accept_preparation("uncertain", None, 101, None).is_err());
                s.require_preparation_available()?;
                s.accept_preparation("fresh", None, 100, None)?;
                assert!(s.require_unstarted_preparation("fresh").is_err());
                assert!(s.prepared_bytes("uncertain").is_err());
                assert!(s.prepared_bytes("fresh").is_err());
                assert!(s.require_unstarted_preparation("uncertain").is_err());
                Ok(())
            })
            .await
            .unwrap();
        stop.cancel();
        // Channel closure acknowledges that the retained owner has reached its drain.
        handle.sender.closed().await;
        drop(handle);
        drop(store);
        // The exclusive Store lock must eventually be released by that owner.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(restored) = Treasury::open(
                    dir.path().join("state"),
                    dir.path().join("key"),
                    identity.clone(),
                )
                .await
                {
                    restored.close().await.unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_sync_returns_typed_unstarted_response_without_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let mut treasury = Treasury::create(
            dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))
        ).await.unwrap();
        treasury.configure_sync(
            super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
        );
        let id = treasury.status().await.unwrap().treasury_id;
        let (handle, commands) = channel();
        let stop = CancellationToken::new();
        let request = PrepareRequest {
            managed_funding: None,

            operation_id: uuid::Uuid::new_v4().to_string(),
            pool_id: None,

            deadline: Some(u64::MAX),
            recipient: "not-used-before-sync".into(),
            amount_zatoshis: 1,
        };
        let (send, reply) = oneshot::channel();
        handle
            .sender
            .send(Command::Prepare(Box::new(request), send))
            .await
            .unwrap();
        let task = tokio::spawn(treasury.run_commands(commands, NoSubmission, stop.clone()));
        let result = reply.await.unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .is::<crate::rotation::transaction::PreparationDeferred>()
        );
        stop.cancel();
        task.await.unwrap().unwrap();
        let restored = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
            .await
            .unwrap();
        assert!(
            restored
                .status()
                .await
                .unwrap()
                .treasury_operations
                .is_empty()
        );
        restored.close().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_accepted_preparation_never_reports_unstarted_or_releases_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000, Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        owner.startup_discovery = false;
        owner.observation.complete(true);
        owner.configure_sync(
            super::super::SyncSettings::new("http://127.0.0.1:1".into(), 3).unwrap(),
        );
        crate::rotation::test_capacity::treasury_pair(
            &owner,
            "accepted",
            "5",
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0,
        )
        .await
        .unwrap();
        let job = owner.status().await.unwrap().funding_jobs.remove(0);
        let retained = job.clone();
        let store = owner.store.clone();
        store
            .call(move |s| {
                s.accept_preparation(
                    &retained.operation_id,
                    Some(&retained.pool_id),
                    60,
                    Some(crate::rotation::store::preparation::CalculationInputs {
                        destination: "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into(),
                        inputs: vec![crate::rotation::store::preparation::OwnedInput {
                            pool: crate::rotation::store::preparation::InputPool::Ironwood,
                            txid: format!("{:064x}", 2u8),
                            output_index: 0,
                        }],
                    }),
                )
            })
            .await
            .unwrap();
        let (handle, commands) = channel();
        let stop = CancellationToken::new();
        let task = tokio::spawn(owner.run_commands(commands, NoSubmission, stop.clone()));
        for (recipient, pool, auto_fund) in [
            ("invalid", job.pool_id.clone(), true),
            (
                "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F",
                "wrong-pool".into(),
                true,
            ),
            (
                "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F",
                job.pool_id.clone(),
                false,
            ),
        ] {
            let error = handle
                .prepare(PrepareRequest {
                    managed_funding: Some(crate::rotation::transaction::ManagedFundingAuthority {
                        job_id: job.id.clone(),
                        auto_fund,
                    }),
                    operation_id: job.operation_id.clone(),
                    pool_id: Some(pool),
                    deadline: Some(u64::MAX),
                    recipient: recipient.into(),
                    amount_zatoshis: 1,
                })
                .await
                .err()
                .unwrap();
            assert!(
                !error.is::<crate::rotation::transaction::PreparationDeferred>(),
                "{error:#}"
            );
        }
        store
            .call(move |s| {
                assert!(s.require_unstarted_preparation(&job.operation_id).is_err());
                assert!(s.abandon_unprepared(&job.operation_id).is_err());
                s.require_preparation_available()?;
                assert!(s.status()?.treasury_operations.is_empty());
                Ok(())
            })
            .await
            .unwrap();
        stop.cancel();
        drop(handle);
        drop(store);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancellation_before_queue_admission_leaves_no_command() {
        let (handle, commands) = channel();
        for _ in 0..8 {
            let (send, _) = oneshot::channel();
            handle.sender.send(Command::Sync(send)).await.unwrap();
        }
        let mut pending = Box::pin(handle.sync());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        drop(pending);
        assert_eq!(commands.receiver.len(), 8);
    }

    #[tokio::test]
    async fn committed_projection_failure_is_debug_and_does_not_retry_publication() {
        if crate::test_log_capture::run_in_child(
            "treasury::actor::tests::committed_projection_failure_is_debug_and_does_not_retry_publication",
        ) {
            return;
        }
        // Cancel only on the existing postcommit event. This proves that the
        // actual publisher finished and prevents the actor's next reconstruction
        // pass from hiding the unhealthy state this scenario needs to inspect.
        struct StopAfterProjection {
            file: std::fs::File,
            event: Vec<u8>,
            stop: CancellationToken,
        }
        impl std::io::Write for StopAfterProjection {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                std::io::Write::write_all(&mut self.file, bytes)?;
                self.event.extend_from_slice(bytes);
                if self
                    .event
                    .windows(b"treasury_preparation_recovery_needed".len())
                    .any(|part| part == b"treasury_preparation_recovery_needed")
                {
                    self.stop.cancel();
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                std::io::Write::flush(&mut self.file)
            }
        }
        let stop = CancellationToken::new();
        let event_stop = stop.clone();
        let log = tempfile::NamedTempFile::new().unwrap();
        let writer = log.reopen().unwrap();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || StopAfterProjection {
                file: writer.try_clone().unwrap(),
                event: Vec::new(),
                stop: event_stop.clone(),
            })
            .init();
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        owner
            .store
            .call(|s| s.accept_preparation("projection", None, 60, None))
            .await
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        db.execute_batch("CREATE TRIGGER reject_projection BEFORE INSERT ON outgoing BEGIN SELECT RAISE(ABORT,'fixture initial publication failure'); END;").unwrap();
        let facts = crate::rotation::transaction::TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(100),
            expiry_height: 100,
            amount_zatoshis: 50,
            fee_zatoshis: 10,
            deadline: None,
        };
        let expected_snapshot = super::super::snapshot(owner.client.as_ref().unwrap())
            .await
            .unwrap();
        assert!(
            owner
                .retain_calculation(
                    "projection".into(),
                    zeroize::Zeroizing::new(crate::rotation::store::test_support::transaction_raw(
                        100
                    )),
                    Ok(facts.clone())
                )
                .await
                .is_err()
        );
        db.execute_batch("DROP TRIGGER reject_projection; CREATE TRIGGER corrupt_projection AFTER INSERT ON treasury_operations BEGIN UPDATE treasury_operations SET facts='not-json' WHERE id=NEW.id; END;").unwrap();
        owner.release_publication_retry();
        let store = owner.store.clone();
        let (_handle, mut commands) = channel();
        let mut submission = NoSubmission;
        {
            let actor = Box::pin(owner.command_loop(&mut commands, &mut submission, &stop, None));
            // Real time prevents paused auto-advance from racing the blocking
            // Store worker. Only the actual postcommit event selects shutdown.
            tokio::time::timeout(std::time::Duration::from_secs(2), actor)
                .await
                .expect("actor must acknowledge the committed publication")
                .unwrap();
        }
        assert!(owner.running.is_none() && !owner.healthy);
        // The event selects shutdown, while independent durable evidence proves
        // the original result was saved without disclosure or replay.
        db.execute_batch("DROP TRIGGER corrupt_projection;")
            .unwrap();
        db.execute(
            "UPDATE treasury_operations SET facts=?1 WHERE id='projection'",
            [serde_json::to_string(&facts).unwrap()],
        )
        .unwrap();
        store
            .call(move |s| {
                assert_eq!(
                    s.prepared_bytes("projection")?.as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100)
                );
                assert_eq!(
                    s.prepared_snapshot("projection")?.as_slice(),
                    expected_snapshot.as_slice()
                );
                let original = s.operation("projection")?;
                assert_eq!(original.facts, facts);
                assert_eq!(original.attempts, 0);
                assert_eq!(original.submission, "PREPARED");
                assert!(s.operation_pending("projection")?);
                Ok(())
            })
            .await
            .unwrap();
        let logs = std::fs::read_to_string(log.path()).unwrap();
        let event = logs
            .lines()
            .find(|line| line.contains("treasury_preparation_recovery_needed"))
            .unwrap();
        assert!(
            event.contains("DEBUG") && !event.contains("WARN") && !event.contains("ERROR"),
            "{event}"
        );
        assert_eq!(
            logs.matches("signed_transaction_publication_blocked")
                .count(),
            1,
            "only the initial actual commit failure reports blocked publication"
        );
        assert_eq!(
            logs.matches("local retry will continue").count(),
            0,
            "post-commit projection failure must not retry publication"
        );
        drop(store);
        owner.close().await.unwrap();
    }
}
