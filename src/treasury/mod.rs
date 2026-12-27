//! Embedded treasury with encrypted sync and explicit durable transaction operations.
pub mod actor;
mod balances;
pub(crate) use balances::SnapshotBalances;
pub mod birthday;
mod coverage;
pub(crate) mod diagnostics;
mod expiry;
mod fee_preview;
pub(crate) use fee_preview::{FeePreview, FeePreviewUnavailable, FeeTarget};
mod inputs;
#[cfg(all(test, feature = "zcash-testutils"))]
mod lifecycle_tests;
mod notes;
mod observation;
pub(crate) use notes::inspect_notes;
mod pending_sources;
mod prover;
mod publication;
mod reconstruction;
pub mod recovery;
mod refunds;
pub(crate) use refunds::DirectRefundObservation;
#[cfg(all(test, feature = "zcash-regtest"))]
mod regtest;
mod send;
pub(crate) use send::native_recipient;
mod server;
mod sync_reuse;
use crate::rotation::store::TreasuryNetwork;
impl TreasuryNetwork {
    pub(crate) fn chain(self) -> zingolib::config::ChainType {
        match self {
            Self::Mainnet => zingolib::config::ChainType::Mainnet,
            #[cfg(all(test, feature = "zcash-testutils"))]
            Self::Synthetic => {
                zingolib::config::ChainType::Regtest(zingolib::testutils::mock_activation_heights())
            }
            #[cfg(all(test, feature = "zcash-regtest"))]
            Self::Regtest => zingolib::config::ChainType::Regtest(regtest::heights()),
        }
    }
}
pub mod submission;
use crate::rotation::{
    base::now,
    store::{
        Status, Store, StoreHandle, SyncObservation, SyncPhase, TreasuryObservationDemand,
        TreasurySyncReason,
    },
};
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;
use zingolib::{
    config::{ClientConfig, WalletConfig},
    lightclient::LightClient,
    wallet::{WalletSettings, keys::unified::ReceiverSelection},
};

pub struct Treasury {
    network: TreasuryNetwork,
    _scratch: crate::private_fs::TempDir,
    client: Option<LightClient>,
    store: StoreHandle,
    worker: tokio::task::JoinHandle<()>,
    revision: i64,
    healthy: bool,
    running: Option<tokio::task::JoinHandle<publication::CalculationReturn>>,
    #[cfg(test)]
    calculation_control: Option<tokio::sync::Mutex<publication::CalculationControl>>,
    #[cfg(test)]
    publication_retry: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(test)]
    publication_retry_wait: Option<tokio::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    sync_settings: Option<SyncSettings>,
    reusable_sync_revision: Option<i64>,
    // Scheduling only; never used to date or authorize spending evidence.
    last_completed_sync_revision: Option<i64>,
    post_scan_maintenance_due: Option<tokio::time::Instant>,
    observation: observation::Schedule,
    confirmed_source_rechecks: observation::ConfirmedSourceRechecks,
    funding_groups: Vec<String>,
    maintain_managed_sources: bool,
    foreign_receive_observer: Option<CancellationToken>,
    bootstrap_policy: Option<crate::rotation::assignment::BootstrapPolicy>,
    startup_discovery: bool,
}
/// Shared state remains exclusively owned when only SDK reconstruction fails.
/// Serving can use that authenticated store independently of the SDK capability.
pub(crate) enum OpenedTreasury {
    Ready(Box<Treasury>),
    SnapshotUnavailable(Box<Store>),
}
#[derive(Debug)]
pub(crate) struct SnapshotUnavailable;
impl std::fmt::Display for SnapshotUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("corrupt or incompatible treasury snapshot")
    }
}
impl std::error::Error for SnapshotUnavailable {}

/// Endpoint is intentionally excluded from Debug/serialization and status output.
#[derive(Clone)]
pub struct SyncSettings {
    endpoint: String,
    confirmations: NonZeroU32,
}
impl SyncSettings {
    pub fn new(endpoint: String, confirmations: u64) -> Result<Self> {
        crate::rotation::base::secure_endpoint(&endpoint)?;
        let confirmations = NonZeroU32::new(u32::try_from(confirmations)?)
            .context("confirmations must be positive")?;
        Ok(Self {
            endpoint,
            confirmations,
        })
    }
}
fn config(dir: &Path, wallet: WalletConfig, network: TreasuryNetwork) -> Result<ClientConfig> {
    ClientConfig::builder()
        .set_chain_type(network.chain())
        .set_wallet_dir(dir.to_path_buf())
        .set_wallet_config(wallet)
        .build()
        .map_err(|_| anyhow::anyhow!("invalid offline wallet configuration"))
}
async fn snapshot(client: &LightClient) -> Result<Zeroizing<Vec<u8>>> {
    Ok(snapshot_with_height(client).await?.0)
}
async fn snapshot_with_height(client: &LightClient) -> Result<(Zeroizing<Vec<u8>>, Option<u64>)> {
    let wallet = client.wallet();
    let mut wallet = wallet.write().await;
    snapshot_wallet(&mut wallet)
}
fn snapshot_wallet(
    wallet: &mut zingolib::wallet::LightWallet,
) -> Result<(Zeroizing<Vec<u8>>, Option<u64>)> {
    wallet.mark_dirty();
    let height = wallet.sync_state.fully_scanned_height().map(u64::from);
    let bytes = Zeroizing::new(
        wallet
            .save()?
            .context("wallet did not produce a snapshot")?,
    );
    Ok((bytes, height))
}
fn disable_transparent_discovery(settings: &mut WalletSettings) {
    settings.sync_config.transparent_address_discovery =
        pepper_sync::config::TransparentAddressDiscovery::disabled();
}

fn enforce_ironwood_wallet(wallet: &mut zingolib::wallet::LightWallet) -> Result<()> {
    use pepper_sync::wallet::traits::SyncWallet;
    disable_transparent_discovery(&mut wallet.wallet_settings);
    let keys = wallet.get_unified_full_viewing_keys()?;
    *wallet.get_transparent_address_book_mut()? =
        zl_common::address_book::TransparentAddressBook::new(
            keys,
            pepper_sync::config::TransparentAddressDiscovery::disabled(),
            [],
        )
        .map_err(|_| anyhow::anyhow!("transparent address book reset failed"))?;
    Ok(())
}

impl Treasury {
    pub async fn create(
        dir: PathBuf,
        key: PathBuf,
        birthday: u32,
        mnemonic: Option<Zeroizing<String>>,
    ) -> Result<Self> {
        Self::create_with_network(dir, key, birthday, mnemonic, TreasuryNetwork::Mainnet).await
    }
    async fn create_with_network(
        dir: PathBuf,
        key: PathBuf,
        birthday: u32,
        mnemonic: Option<Zeroizing<String>>,
        network: TreasuryNetwork,
    ) -> Result<Self> {
        ensure!(birthday > 0, "birthday must be positive");
        ensure!(
            !dir.exists() && !key.exists(),
            "refusing to overwrite treasury state or key"
        );
        tracing::info!(
            import = mnemonic.is_some(),
            "wallet init: creating offline wallet"
        );
        let mut settings = WalletSettings::default();
        disable_transparent_discovery(&mut settings);
        let wallet = match mnemonic {
            Some(seed) => WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seed.trim().to_owned(),
                no_of_accounts: NonZeroU32::new(1).unwrap(),
                birthday,
                wallet_settings: settings,
            },
            None => WalletConfig::NewSeed {
                no_of_accounts: NonZeroU32::new(1).unwrap(),
                chain_height: birthday,
                wallet_settings: settings,
            },
        };
        let scratch = crate::private_fs::tempdir()?;
        let mut client = LightClient::new(config(scratch.path(), wallet, network)?, false)
            .await
            .map_err(|_| anyhow::anyhow!("offline treasury initialization failed"))?;
        ensure!(
            !client.is_online() && client.connected_indexer_uri().is_none(),
            "offline treasury must not connect to an indexer"
        );
        enforce_ironwood_wallet(&mut *client.wallet().write().await)?;
        tracing::info!("wallet init: offline wallet created; deriving shielded receive address");
        client
            .generate_unified_address(ReceiverSelection::orchard_only(), zip32::AccountId::ZERO)
            .await
            .map_err(|_| anyhow::anyhow!("address derivation failed"))?;
        tracing::info!("wallet init: receive address derived; serializing wallet");
        let bytes = snapshot(&client).await?;
        tracing::info!("wallet init: wallet serialized; writing encrypted state and key");
        let store = tokio::task::spawn_blocking(move || {
            Store::create_with_network(&dir, &key, birthday, &bytes, network)
        })
        .await??;
        tracing::info!("wallet init: encrypted state and key saved; initialization completed");
        let (store, worker) = StoreHandle::spawn(store);
        Ok(Self {
            network,
            _scratch: scratch,
            client: Some(client),
            store,
            worker,
            revision: 1,
            healthy: true,
            running: None,
            #[cfg(test)]
            calculation_control: None,
            #[cfg(test)]
            publication_retry: None,
            #[cfg(test)]
            publication_retry_wait: None,
            sync_settings: None,
            reusable_sync_revision: None,
            last_completed_sync_revision: None,
            post_scan_maintenance_due: None,
            observation: Default::default(),
            confirmed_source_rechecks: Default::default(),
            funding_groups: Vec::new(),
            maintain_managed_sources: false,
            foreign_receive_observer: None,
            bootstrap_policy: None,
            startup_discovery: true,
        })
    }
    pub async fn open(dir: PathBuf, key: PathBuf, id: String) -> Result<Self> {
        Self::open_with_network(dir, key, id, TreasuryNetwork::Mainnet).await
    }
    pub(crate) async fn open_with_network(
        dir: PathBuf,
        key: PathBuf,
        id: String,
        network: TreasuryNetwork,
    ) -> Result<Self> {
        let store = Self::open_shared_state(dir, key, id, network).await?;
        match Self::reconstruct(store).await? {
            OpenedTreasury::Ready(owner) => Ok(*owner),
            OpenedTreasury::SnapshotUnavailable(store) => {
                drop(store);
                Err(SnapshotUnavailable.into())
            }
        }
    }
    /// Shared identity, schema, key, snapshot authentication and exclusive owner
    /// validation precede any capability-local connection/preparation fallback.
    pub(crate) async fn open_shared_state(
        dir: PathBuf,
        key: PathBuf,
        id: String,
        network: TreasuryNetwork,
    ) -> Result<Store> {
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open_with_network(&dir, &key, &id, network)?;
            store.set_sync_phase(SyncPhase::Offline)?;
            Ok(store)
        })
        .await?
    }
    /// SQL/decryption/configuration failures remain outer errors. Only the SDK's
    /// inability to reconstruct authenticated bytes yields the retained store.
    pub(crate) async fn reconstruct(store: Store) -> Result<OpenedTreasury> {
        let network = store.network();
        let (store, revision, bytes) = tokio::task::spawn_blocking(move || {
            let (revision, bytes) = store.snapshot()?;
            Ok::<_, anyhow::Error>((store, revision, bytes))
        })
        .await??;
        let scratch = crate::private_fs::tempdir()?;
        // Borrow a zeroizing buffer instead of handing an unzeroized Vec to upstream.
        let client = match LightClient::from_reader(
            bytes.as_slice(),
            config(scratch.path(), WalletConfig::Read, network)?,
        )
        .await
        {
            Ok(client) => client,
            Err(_) => return Ok(OpenedTreasury::SnapshotUnavailable(Box::new(store))),
        };
        ensure!(
            !client.is_online() && client.connected_indexer_uri().is_none(),
            "offline treasury must not connect to an indexer"
        );
        enforce_ironwood_wallet(&mut *client.wallet().write().await)?;
        // No prior SDK capability or completed publisher exists here. A missing
        // outgoing AND factual operation is proof no result could be disclosed.
        let store = tokio::task::spawn_blocking(move || {
            let mut store = store;
            store.close_unpublished_preparations()?;
            Ok::<_, anyhow::Error>(store)
        })
        .await??;
        let (store, worker) = StoreHandle::spawn(store);
        Ok(OpenedTreasury::Ready(Box::new(Self {
            network,
            _scratch: scratch,
            client: Some(client),
            store,
            worker,
            revision,
            healthy: true,
            running: None,
            #[cfg(test)]
            calculation_control: None,
            #[cfg(test)]
            publication_retry: None,
            #[cfg(test)]
            publication_retry_wait: None,
            sync_settings: None,
            reusable_sync_revision: None,
            last_completed_sync_revision: None,
            post_scan_maintenance_due: None,
            observation: Default::default(),
            confirmed_source_rechecks: Default::default(),
            funding_groups: Vec::new(),
            maintain_managed_sources: false,
            foreign_receive_observer: None,
            bootstrap_policy: None,
            startup_discovery: true,
        })))
    }
    pub(crate) fn store_handle(&self) -> StoreHandle {
        self.store.clone()
    }
    pub async fn status(&self) -> Result<Status> {
        self.store.call(|s| s.status()).await
    }
    pub async fn addresses(&self) -> Result<serde_json::Value> {
        address_info(
            self.client
                .as_ref()
                .context("treasury SDK view unavailable")?,
        )
        .await
    }
    /// Inspect an encrypted snapshot without changing its revision or sync readiness.
    pub async fn inspect_addresses(
        dir: PathBuf,
        key: PathBuf,
        expected_id: Option<String>,
    ) -> Result<serde_json::Value> {
        let (state, addresses, _) = Self::inspect_status(dir, key, expected_id)
            .await?
            .context("wallet key file is missing")?;
        Ok(serde_json::json!({"state": state, "receive_addresses": addresses}))
    }
    /// Read saved status and receive addresses from one authenticated, offline snapshot.
    pub(crate) async fn inspect_status(
        dir: PathBuf,
        key: PathBuf,
        expected_id: Option<String>,
    ) -> Result<Option<(Status, serde_json::Value, Option<SnapshotBalances>)>> {
        let Some((state, bytes)) = tokio::task::spawn_blocking(move || -> Result<_> {
            crate::rotation::store::inspect_wallet_snapshot(&dir, &key, expected_id.as_deref())
        })
        .await??
        else {
            return Ok(None);
        };
        let scratch = crate::private_fs::tempdir()?;
        let client = LightClient::from_reader(
            bytes.as_slice(),
            config(scratch.path(), WalletConfig::Read, TreasuryNetwork::Mainnet)?,
        )
        .await
        .map_err(|_| anyhow::anyhow!("corrupt or incompatible treasury snapshot"))?;
        ensure!(
            !client.is_online() && client.connected_indexer_uri().is_none(),
            "offline treasury must not connect to an indexer"
        );
        let balances = SnapshotBalances::read(&*client.wallet().read().await);
        Ok(Some((state, address_info(&client).await?, Some(balances))))
    }
    pub(crate) async fn snapshot_balances(&self) -> Result<SnapshotBalances> {
        ensure!(self.healthy, "saved treasury snapshot unavailable");
        let client = self.client.as_ref().context("treasury unavailable")?;
        Ok(SnapshotBalances::read(&*client.wallet().read().await))
    }
    fn address_snapshot_saved(&mut self, expected: i64) {
        if self.post_scan_maintenance_due.is_some() && self.reusable_sync_revision == Some(expected)
        {
            self.reusable_sync_revision = Some(self.revision);
        }
        self.healthy = true;
    }
    pub async fn derive_address(&mut self) -> Result<serde_json::Value> {
        self.drain_calculation().await;
        ensure!(
            self.healthy,
            "treasury requires reopen after failed persistence"
        );
        self.healthy = false;
        self.client
            .as_mut()
            .context("treasury SDK view unavailable")?
            .generate_unified_address(ReceiverSelection::orchard_only(), zip32::AccountId::ZERO)
            .await
            .map_err(|_| anyhow::anyhow!("address derivation failed"))?;
        let bytes = snapshot(
            self.client
                .as_ref()
                .context("treasury SDK view unavailable")?,
        )
        .await?;
        let expected = self.revision;
        self.revision = self
            .store
            .call(move |s| s.save_derived_address_snapshot(expected, &bytes))
            .await?;
        self.address_snapshot_saved(expected);
        self.addresses().await
    }
    /// Persist a shielded receive address and its job binding before a quote
    /// can expose it. Stored bindings are preserved but transparent reuse is rejected.
    pub async fn refund_address(&mut self, job: String) -> Result<String> {
        let lookup = job.clone();
        self.derive_and_save_shielded_address(
            move |s| s.refund_address(&lookup),
            move |s, saved, expected, bytes| s.save_refund_address(&job, saved, expected, bytes),
            "refund derivation failed",
        )
        .await
    }
    /// Persist a shielded receive address and its direct-operation binding before a quote
    /// can expose it. Stored bindings are preserved but transparent reuse is rejected.
    pub async fn direct_address(&mut self, id: String) -> Result<String> {
        let lookup = id.clone();
        self.derive_and_save_shielded_address(
            move |s| s.direct_address(&lookup),
            move |s, saved, expected, bytes| s.save_direct_address(&id, saved, expected, bytes),
            "direct address derivation failed",
        )
        .await
    }
    async fn derive_and_save_shielded_address(
        &mut self,
        lookup: impl FnOnce(&mut Store) -> Result<Option<String>> + Send + 'static,
        save: impl FnOnce(&mut Store, &str, i64, &[u8]) -> Result<i64> + Send + 'static,
        derivation_error: &'static str,
    ) -> Result<String> {
        self.drain_calculation().await;
        if let Some(address) = self.store.call(lookup).await? {
            crate::rotation::near::require_shielded_refund(&self.network.chain(), &address)?;
            return Ok(address);
        }
        ensure!(self.healthy, "treasury requires reopen");
        self.healthy = false;
        let client = self
            .client
            .as_mut()
            .context("treasury client unavailable")?;
        let (_, address) = client
            .generate_unified_address(ReceiverSelection::orchard_only(), zip32::AccountId::ZERO)
            .await
            .map_err(|_| anyhow::anyhow!(derivation_error))?;
        let address = address.encode(&self.network.chain());
        let bytes = snapshot(client).await?;
        let expected = self.revision;
        let saved = address.clone();
        self.revision = self
            .store
            .call(move |s| save(s, &saved, expected, &bytes))
            .await?;
        self.address_snapshot_saved(expected);
        Ok(address)
    }
    /// Existing receiver only: dry previews never derive addresses or save state.
    pub async fn preview_address(&self) -> Result<String> {
        ensure!(self.healthy, "treasury requires reopen");
        let client = self.client.as_ref().context("treasury unavailable")?;
        let addresses: serde_json::Value =
            crate::strict_json::from_str(&client.unified_addresses_json().await.to_string())?;
        for entry in addresses
            .as_array()
            .context("invalid treasury address list")?
        {
            if let Some(address) = entry
                .get("encoded_address")
                .and_then(serde_json::Value::as_str)
                && crate::rotation::near::require_shielded_refund(&self.network.chain(), address)
                    .is_ok()
            {
                return Ok(address.to_owned());
            }
        }
        anyhow::bail!("treasury has no existing shielded preview receiver")
    }
    pub async fn native_receipt(&mut self, id: String) -> Result<serde_json::Value> {
        self.drain_calculation().await;
        ensure!(self.healthy, "treasury requires reopen");
        let address = self
            .store
            .call(move |s| s.native_receive_binding(&id))
            .await?;
        let client = self.client.as_ref().context("treasury unavailable")?;
        let wallet = client.wallet().read().await;
        Ok(serde_json::to_value(notes::native_receipt(
            &wallet,
            &address,
            self.revision,
        )?)?)
    }
    /// Declare configured capacity without allocating wallets or funding work.
    pub async fn ensure_capacity_group(
        &self,
        name: String,
        reserves: crate::rotation::config::ReservesConfig,
        cap: Option<alloy_primitives::U256>,
        retirement_atomic: u64,
    ) -> Result<String> {
        self.store
            .call(move |s| s.ensure_capacity_group(&name, &reserves, cap, retirement_atomic))
            .await
    }
    /// Allocate one exact vacancy under current funding authority.
    pub async fn allocate_capacity_kind(
        &self,
        pool: String,
        kind: crate::rotation::store::AllocationKind,
        auto_fund: bool,
    ) -> Result<Option<String>> {
        self.store
            .call(move |s| s.allocate_capacity_kind(&pool, kind, auto_fund))
            .await
    }
    pub fn configure_sync(&mut self, settings: SyncSettings) {
        self.reusable_sync_revision = None;
        self.last_completed_sync_revision = None;
        self.post_scan_maintenance_due = None;
        self.sync_settings = Some(settings);
    }
    async fn checkpoint(&mut self, observation: SyncObservation) -> Result<()> {
        let bytes = snapshot(
            self.client
                .as_ref()
                .context("treasury SDK view unavailable")?,
        )
        .await?;
        let expected = self.revision;
        self.revision = self
            .store
            .call(move |s| s.save_sync_status(expected, &bytes, Some(observation)))
            .await?;
        Ok(())
    }
    /// Cancellation must be requested through `stop`, then this future awaited.
    /// Adapter errors are sanitized; endpoints are not persisted in status.
    pub async fn sync_once(&mut self, stop: &CancellationToken) -> Result<()> {
        self.sync_once_with_context(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::RequestedSync),
        )
        .await
    }
    pub(crate) async fn sync_once_with_context(
        &mut self,
        stop: &CancellationToken,
        context: TreasuryObservationDemand,
    ) -> Result<()> {
        self.drain_calculation().await;
        let previously_failed = self.observation.failed();
        let result = self.scan_once(stop, context).await;
        self.observation.complete(result.is_ok());
        if !previously_failed
            && !stop.is_cancelled()
            && let Err(error) = &result
        {
            diagnostics::report_sync_unavailable(error);
        }
        result
    }
    async fn scan_once(
        &mut self,
        stop: &CancellationToken,
        context: TreasuryObservationDemand,
    ) -> Result<()> {
        self.reusable_sync_revision = None;
        ensure!(
            self.healthy,
            "treasury requires reopen after failed persistence"
        );
        let settings = self
            .sync_settings
            .clone()
            .context("sync endpoint not configured")?;
        // The new attempt can replace the SDK's chain view even on failure.
        // Passive checks resume from the next completed scan.
        self.post_scan_maintenance_due = None;
        self.healthy = false;
        {
            let wallet = self
                .client
                .as_mut()
                .context("treasury SDK view unavailable")?
                .wallet();
            let mut wallet = wallet.write().await;
            wallet.wallet_settings.min_confirmations = settings.confirmations;
            // Treasury observations are one-pass scans regardless of the sync
            // settings in the current saved snapshot.
            wallet.wallet_settings.sync_config.shutdown_on_completion = true;
        }
        let mut observation = self
            .store
            .call(|s| s.treasury_sync_state())
            .await?
            .sync
            .unwrap_or(SyncObservation {
                phase: SyncPhase::Syncing,
                last_error: None,
                snapshot_revision: self.revision,
                started_snapshot_revision: None,
                checked_at: None,
                checkpoint_at: 0,
                scanned_blocks: 0,
                target_height: None,
                observed_tip_height: None,
                height: None,
                confirmations: settings.confirmations.get(),
                confirmed_pool_balances_zatoshis: None,
                confirmed_shielded_zatoshis: 0,
                spendable_shielded_zatoshis: 0,
            });
        observation.phase = SyncPhase::Syncing;
        observation.started_snapshot_revision = Some(
            self.revision
                .checked_add(1)
                .context("snapshot revision overflow")?,
        );
        observation.confirmations = settings.confirmations.get();
        tracing::debug!("Synchronizing Zcash treasury wallet");
        self.checkpoint(observation.clone()).await?;
        let session = SyncSession {
            identity: crate::network::IsolationId::treasury(
                &self.store.call(|s| Ok(s.id().to_owned())).await?,
            ),
            network: self.network,
            client: self
                .client
                .take()
                .context("treasury SDK view unavailable")?,
            store: self.store.clone(),
            revision: self.revision,
            context: context.clone(),
        };
        let cancelled = stop.child_token();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        // Upstream sync launches detached fetch/mempool tasks. Isolate each cycle
        // so cancellation/error cannot leave those tasks connected on the MCP runtime.
        let (session, mut observation, outcome) =
            tokio::task::spawn_blocking(move || session.run(settings, observation, cancelled))
                .await
                .map_err(|_| anyhow::anyhow!("treasury sync worker failed"))??;
        // Runtime teardown has cancelled network tasks and joined scan workers.
        // The SDK client stays offline throughout the session.
        self.revision = session.revision;
        self.client = Some(session.client);
        observation.phase = if stop.is_cancelled() {
            SyncPhase::Offline
        } else if outcome.is_ok() {
            SyncPhase::Ready
        } else {
            SyncPhase::Failed
        };
        observation.last_error = outcome.as_ref().err().map(|error| {
            if error.is::<diagnostics::SyncProgress>() {
                diagnostics::sync_detail(error).unwrap_or_else(|| error.to_string())
            } else {
                error.to_string()
            }
        });
        tracing::debug!("treasury sync: saving final wallet checkpoint");
        let height = observation.height;
        let bytes = snapshot(self.client.as_ref().context("treasury unavailable")?).await?;
        let expected = self.revision;
        self.revision = self
            .store
            .call(move |s| s.save_sync_snapshot(expected, &bytes, Some(observation)))
            .await?;
        self.healthy = true;
        if outcome.is_ok() && !stop.is_cancelled() {
            self.reusable_sync_revision = Some(self.revision);
            self.last_completed_sync_revision = Some(self.revision);
            self.maintain_after_scan(stop).await;
            if stop.is_cancelled() {
                self.reusable_sync_revision = None;
            }
            log_sync_progress(height, &context, true);
        } else {
            tracing::debug!("treasury sync: wallet checkpoint saved after interruption or failure");
        }
        outcome?;
        height.context("successful scan has no scanned height")?;
        Ok(())
    }

    async fn maintain_after_scan(&mut self, stop: &CancellationToken) {
        self.post_scan_maintenance_due = None;
        self.confirmed_source_rechecks.invalidate();
        if stop.is_cancelled() || self.reusable_sync_revision.is_none() {
            return;
        }
        let expiry = if self.reusable_sync_revision == Some(self.revision) {
            self.observe_expiry_sources_after_scan(stop).await
        } else {
            Ok(())
        };
        // Local address saves advance the revision while preserving scanned notes.
        let refunds = self.observe_funding_refunds(stop, true).await;
        for result in [expiry, refunds] {
            if let Err(error) = result {
                if crate::rotation::store::database_busy(&error) {
                    diagnostics::report_local_retry(&error, "post-scan reconciliation");
                    self.post_scan_maintenance_due = Some(
                        tokio::time::Instant::now()
                            + Duration::from_secs(publication::MAINTENANCE_SECONDS),
                    );
                } else {
                    diagnostics::report_pending_source_failure(&error, None);
                }
            }
        }
    }

    pub async fn close(self) -> Result<()> {
        // A response waiter cannot abandon accepted local publication.
        tokio::spawn(self.close_owned())
            .await
            .context("treasury close owner stopped")?
    }
    async fn close_owned(mut self) -> Result<()> {
        #[cfg(test)]
        self.release_publication_retry();
        let projection_error = if self.running.is_some() {
            self.finish_calculation().await.err().filter(|error| {
                !error.is::<crate::rotation::transaction::PreparationAlreadyFulfilled>()
                    && !error.is::<crate::rotation::transaction::PreparationDeferred>()
            })
        } else {
            None
        };
        // Serving can keep the serialized store alive for Base admission after
        // funding stops. Release the poisoned wallet before waiting for it.
        drop(self.client.take());
        let result = self
            .store
            .call(|s| s.set_sync_phase(SyncPhase::Offline))
            .await;
        drop(self.store);
        self.worker.await.context("store worker failed")?;
        result?;
        match projection_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct SyncSession {
    identity: crate::network::IsolationId,
    network: TreasuryNetwork,
    client: LightClient,
    store: StoreHandle,
    revision: i64,
    context: TreasuryObservationDemand,
}

fn log_sync_progress(height: Option<u64>, context: &TreasuryObservationDemand, completed: bool) {
    let reason = context.reason_codes();
    let wallets = context.formatted_wallets();
    let summary = context.summary();
    let stage = if completed {
        "Zcash wallet synchronized"
    } else {
        "Zcash wallet syncing; progress saved"
    };
    if summary.is_empty() {
        tracing::info!(height, wallets = wallets.as_deref(), "{stage}");
    } else if context.is_degraded() {
        tracing::warn!(
            height,
            reason = reason.as_str(),
            wallets = wallets.as_deref(),
            "{stage}; {summary}"
        );
    } else {
        tracing::info!(
            height,
            reason = reason.as_str(),
            wallets = wallets.as_deref(),
            "{stage}; {summary}"
        );
    }
}
impl SyncSession {
    fn run(
        mut self,
        settings: SyncSettings,
        mut observation: SyncObservation,
        cancelled: CancellationToken,
    ) -> Result<(Self, SyncObservation, Result<()>)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let outcome = runtime.block_on(async {
            let outcome = tokio::select! {
                biased;
                _ = cancelled.cancelled() => Err(anyhow::anyhow!("treasury sync cancelled")),
                result = self.sync_inner(&settings, &mut observation) => result,
            };
            crate::network::global().release_grpc(&self.identity).await;
            outcome
        });
        // Join blocking workers and tear down detached async tasks before the
        // owner reads the final snapshot, including on unwind from an SDK panic.
        drop(runtime);
        Ok((self, observation, outcome))
    }
    async fn checkpoint(&mut self, observation: &mut SyncObservation) -> Result<()> {
        let (bytes, height) = snapshot_with_height(&self.client).await?;
        observation.height = height;
        let observation = observation.clone();
        let expected = self.revision;
        self.revision = self
            .store
            .call(move |s| s.save_sync_snapshot(expected, &bytes, Some(observation)))
            .await?;
        Ok(())
    }
    async fn sync_inner(
        &mut self,
        settings: &SyncSettings,
        observation: &mut SyncObservation,
    ) -> Result<()> {
        tracing::debug!("treasury sync: connecting to indexer");
        let mut indexer = crate::network::global()
            .grpc(&self.identity, &settings.endpoint)
            .await
            .context("indexer connection failed")?;
        tracing::debug!("treasury sync: indexer connected; checking network and chain tip");
        let info = indexer
            .get_lightd_info(zingolib::lightclient::DEFAULT_REQUEST_TIMEOUT)
            .await
            .map_err(|status| diagnostics::tip_failure(status, "starting_tip"))?;
        ensure!(
            info.chain_name == self.network.rpc_name(),
            "indexer is not on mainnet"
        );
        let target_height = info.block_height;
        let checked_at = now().ok();
        let started = std::time::Instant::now();
        tracing::debug!(
            target_height,
            "treasury sync: network and chain tip verified; checking indexer capabilities"
        );
        observation.target_height = Some(target_height);
        observation.observed_tip_height = None;
        server::check_endpoint(
            &settings.endpoint,
            &self.identity,
            &self.network.chain(),
            info.block_height,
        )
        .await?;
        tracing::debug!(
            target_height,
            "treasury sync: indexer checks completed; scanning wallet history"
        );
        let chain = self.network.chain();
        let wallet = self.client.wallet().clone();
        let config = wallet.read().await.wallet_settings.sync_config.clone();
        let mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
            pepper_sync::wallet::SyncMode::NotRunning as u8,
        ));
        let (progress_sender, progress) = tokio::sync::watch::channel(None);
        let engine_indexer = indexer.clone();
        let mut engine = tokio::spawn(async move {
            pepper_sync::sync_with_client(
                engine_indexer,
                &chain,
                wallet,
                mode,
                progress_sender,
                config,
            )
            .await
        });
        let result = loop {
            tokio::select! {
                result = &mut engine => break result.map_err(|_| anyhow::anyhow!("treasury sync worker failed"))?.map_err(|error| {
                    diagnostics::client_failure(
                        zingolib::lightclient::error::LightClientError::SyncError(error),
                    ).context(diagnostics::SyncProgress {
                        phase: "scan",
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        target_height,
                        scanned_blocks: progress.borrow().as_ref().map_or(0, |p| u64::from(p.total_blocks_scanned)),
                    })
                })?,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    if let Some(progress) = progress.borrow().as_ref() {
                        observation.scanned_blocks = progress.total_blocks_scanned;
                    }
                    self.checkpoint(observation).await?;
                    log_sync_progress(observation.height, &self.context, false);
                }
            }
        };
        self.client
            .capture_migration_witnesses()
            .await
            .map_err(diagnostics::client_failure)?;
        observation.scanned_blocks = progress
            .borrow()
            .as_ref()
            .map_or(result.blocks_scanned, |progress| {
                progress.total_blocks_scanned
            });
        tracing::debug!(
            scanned_blocks = observation.scanned_blocks,
            "treasury sync: scan completed; verifying final chain tip"
        );
        let info = indexer
            .get_lightd_info(zingolib::lightclient::DEFAULT_REQUEST_TIMEOUT)
            .await
            .map_err(|status| diagnostics::tip_failure(status, "final_tip"))?;
        let height = u64::from(u32::from(result.sync_end_height));
        ensure!(
            info.chain_name == self.network.rpc_name(),
            "indexer is not on mainnet"
        );
        observation.observed_tip_height = Some(info.block_height);
        ensure!(
            height >= target_height,
            "treasury sync did not reach its observed target"
        );
        ensure!(
            info.block_height >= height,
            "indexer tip regressed below scanned height"
        );
        server::check_endpoint(
            &settings.endpoint,
            &self.identity,
            &self.network.chain(),
            height,
        )
        .await?;
        // SDK state is usable without replaying historical monetary accounting.
        let wallet = self.client.wallet();
        let wallet = wallet.read().await;
        let balance = wallet
            .confirmed_balance::<pepper_sync::wallet::IronwoodNote>(zip32::AccountId::ZERO)
            .map_err(|_| anyhow::anyhow!("treasury balance unavailable"))?;
        observation.confirmed_pool_balances_zatoshis = Some(crate::rotation::store::PoolBalances {
            ironwood: Some(balance.into_u64()),
        });
        observation.confirmed_shielded_zatoshis = balance.into_u64();
        observation.spendable_shielded_zatoshis = wallet
            .spendable_balance::<pepper_sync::wallet::IronwoodNote>(zip32::AccountId::ZERO, false)
            .map_err(|_| anyhow::anyhow!("treasury spendable balance unavailable"))?
            .into_u64();
        drop(wallet);
        observation.checked_at = checked_at;
        observation.height = Some(height);
        Ok(())
    }
}

async fn address_info(client: &LightClient) -> Result<serde_json::Value> {
    let mut addresses: serde_json::Value =
        crate::strict_json::from_str(&client.unified_addresses_json().await.to_string())?;
    let chain = client.wallet().read().await.chain_type();
    let rows = addresses.as_array_mut().context("invalid address list")?;
    rows.retain(|address| {
        address["encoded_address"]
            .as_str()
            .is_some_and(|encoded| send::native_recipient(&chain, encoded).is_ok())
    });
    for address in rows {
        let address = address.as_object_mut().context("invalid address record")?;
        let orchard = address.remove("has_orchard").unwrap_or(false.into());
        address.remove("has_sapling");
        let transparent = address.remove("has_transparent").unwrap_or(false.into());
        address.insert(
            "receiver_capabilities".into(),
            serde_json::json!({
                "orchard_protocol": orchard,
                "ironwood": orchard,
                "transparent": transparent,
            }),
        );
        address.insert(
            "orchard_protocol_pools".into(),
            if orchard.as_bool() == Some(true) {
                serde_json::json!(["ironwood"])
            } else {
                serde_json::json!([])
            },
        );
    }
    Ok(addresses)
}

#[cfg(test)]
mod initialization_tests {
    use super::*;

    #[tokio::test]
    async fn status_balances_do_not_present_unpersisted_sdk_changes_as_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut treasury = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        let revision = treasury.status().await.unwrap().snapshot_revision;
        assert!(treasury.snapshot_balances().await.is_ok());
        // Failed publication leaves the SDK poisoned until reopened. Inspection
        // can still show saved metadata, but must not label the live SDK as saved.
        treasury.healthy = false;
        assert!(treasury.snapshot_balances().await.is_err());
        assert_eq!(treasury.status().await.unwrap().snapshot_revision, revision);
        treasury.close().await.unwrap();
    }

    #[tokio::test]
    async fn sdk_reconstruction_failure_retains_authenticated_store_and_exclusive_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let store = Store::create(&state, &key, 1, b"synthetic invalid SDK bytes").unwrap();
        let id = store.id().to_owned();
        drop(store);
        let store = Treasury::open_shared_state(
            state.clone(),
            key.clone(),
            id.clone(),
            TreasuryNetwork::Mainnet,
        )
        .await
        .unwrap();
        let before = store.snapshot().unwrap();
        let OpenedTreasury::SnapshotUnavailable(store) =
            Treasury::reconstruct(store).await.unwrap()
        else {
            panic!("invalid fixture reconstructed")
        };
        assert_eq!(store.snapshot().unwrap(), before);
        assert_eq!(store.id(), id);
        assert!(store.funding_jobs().unwrap().is_empty());
        assert!(Store::open(&state, &key, &id).is_err());
        drop(store);
        assert!(
            Treasury::open(state, key, id)
                .await
                .err()
                .unwrap()
                .is::<SnapshotUnavailable>()
        );
    }

    #[tokio::test]
    async fn shared_state_failures_cannot_become_sdk_unavailability() {
        for fault in ["schema", "key", "identity", "owner"] {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let key = dir.path().join("key");
            let store = Store::create(&state, &key, 1, b"synthetic invalid SDK bytes").unwrap();
            let mut id = store.id().to_owned();
            let owner = if fault == "owner" {
                Some(store)
            } else {
                drop(store);
                None
            };
            match fault {
                "schema" => {
                    let db = rusqlite::Connection::open(state.join("state.sqlite")).unwrap();
                    db.execute("PRAGMA user_version=15", []).unwrap();
                }
                "key" => std::fs::write(&key, [0u8; 32]).unwrap(),
                "identity" => id = uuid::Uuid::new_v4().to_string(),
                _ => {}
            }
            let error = Treasury::open_shared_state(state, key, id, TreasuryNetwork::Mainnet)
                .await
                .err()
                .unwrap();
            assert!(!error.is::<SnapshotUnavailable>());
            drop(owner);
        }
    }
}
