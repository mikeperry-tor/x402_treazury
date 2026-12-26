//! Durable pool bookkeeping. No network, signing, or automatic funding occurs here.
mod backup;
pub(crate) mod balances;
mod bootstrap_demand;
mod capacity;
#[cfg(test)]
mod codec_compatibility_tests;
pub mod direct_swap;
#[cfg(test)]
mod io_failure_tests;
pub(crate) mod observation;
pub(crate) mod preflight;
#[cfg(test)]
mod query_tests;
mod refunds;
pub(crate) use refunds::{RefundProbe, RefundReceipt};
#[cfg(test)]
mod rename_tests;
pub(crate) mod retirement;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
pub(crate) mod test_vfs;
mod treasury_observation;
pub(crate) use direct_swap::direct_operation_owners;
pub use direct_swap::{
    DirectOperation, DirectRoute, DirectSendAction, DirectSendAuthority, DirectSendBinding,
    DirectSourceCondition,
};
pub(crate) use treasury_observation::{TreasuryObservationDemand, TreasurySyncReason};
mod treasury_reads;
#[cfg(test)]
mod worker_tests;
pub use capacity::AllocationKind;
mod evidence;
pub use evidence::BalanceSupport;
pub(crate) mod bootstrap;
mod early_rotation;
#[cfg(test)]
pub(crate) use early_rotation::RefillBalances;
pub(crate) use early_rotation::{RefillReconciliation, RefillTier};
mod group_health;
pub(crate) use group_health::{FundingService, HealthTrigger};
mod expiry;
pub mod funding;
mod health;
pub(crate) mod history;
pub(crate) mod inventory;
mod reporting;
mod reserve_replacement;
pub(crate) use reserve_replacement::ReserveRecoveryPolicy;
pub(crate) mod source_reconciliation;
pub use reporting::{BalancePointStatus, RetirementAccounting, RuntimeBalanceEvidence};
pub mod preparation;
pub(crate) mod scheduling;
pub(crate) mod selection;
use super::error::AdmissionError;
use super::transaction::{OperationStatus, TransactionFacts};
use crate::private_fs::sqlite::{self, ParentPolicy::*};
use crate::{payment::signer::EvmSigner, private_fs::ExclusiveLock};
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, Generate, Payload},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::Path,
};
use tracing::instrument::WithSubscriber;
use uuid::Uuid;
use zeroize::Zeroizing;

mod qualification;
pub use qualification::{qualification_state, qualification_state_owned};
pub use reserve_replacement::ReserveRelease;

const SCHEMA: &str = concat!(
    include_str!("store/schema.sql"),
    include_str!("store/extensions.sql")
);
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub schema_version: u32,
    pub state_schema_version: u32,
    pub treasury_id: String,
    pub birthday: u32,
    pub snapshot_revision: i64,
    pub pools: Vec<PoolStatus>,
    pub sync: Option<SyncObservation>,
    pub outgoing_pending: bool,
    pub sync_complete: bool,
    pub treasury_operations: Vec<OperationStatus>,
    pub funding_jobs: Vec<funding::FundingJob>,
    pub reserve_releases: Vec<ReserveRelease>,
}
/// Persisted observations, never an authorization to spend on their own.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(from = "RawSyncObservation")]
pub struct SyncObservation {
    pub phase: SyncPhase,
    pub last_error: Option<String>,
    pub snapshot_revision: i64,
    /// Initial checkpoint of this scan, retained through progress and completion.
    #[serde(default)]
    pub started_snapshot_revision: Option<i64>,
    pub checked_at: Option<u64>,
    pub checkpoint_at: u64,
    pub scanned_blocks: u32,
    pub target_height: Option<u64>,
    pub height: Option<u64>,
    /// Final indexer tip; absent in historical snapshots. Never a scanned height.
    #[serde(default)]
    pub observed_tip_height: Option<u64>,
    pub confirmations: u32,

    #[serde(default)]
    pub confirmed_pool_balances_zatoshis: Option<PoolBalances>,
    pub confirmed_shielded_zatoshis: u64,
    pub spendable_shielded_zatoshis: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSyncObservation {
    phase: SyncPhase,
    last_error: Option<String>,
    snapshot_revision: i64,
    #[serde(default)]
    started_snapshot_revision: Option<i64>,
    checked_at: Option<u64>,
    checkpoint_at: u64,
    scanned_blocks: u32,
    target_height: Option<u64>,
    height: Option<u64>,
    #[serde(default)]
    observed_tip_height: Option<u64>,
    confirmations: u32,
    #[serde(default)]
    confirmed_pool_balances_zatoshis: Option<PoolBalances>,
    confirmed_shielded_zatoshis: u64,
    spendable_shielded_zatoshis: u64,
    /// Older schema-23 SQLite rows stored `max_age_seconds`.
    #[serde(default)]
    #[allow(dead_code)]
    max_age_seconds: Option<serde::de::IgnoredAny>,
}

impl From<RawSyncObservation> for SyncObservation {
    fn from(raw: RawSyncObservation) -> Self {
        Self {
            phase: raw.phase,
            last_error: raw.last_error,
            snapshot_revision: raw.snapshot_revision,
            started_snapshot_revision: raw.started_snapshot_revision,
            checked_at: raw.checked_at,
            checkpoint_at: raw.checkpoint_at,
            scanned_blocks: raw.scanned_blocks,
            target_height: raw.target_height,
            height: raw.height,
            observed_tip_height: raw.observed_tip_height,
            confirmations: raw.confirmations,
            confirmed_pool_balances_zatoshis: raw.confirmed_pool_balances_zatoshis,
            confirmed_shielded_zatoshis: raw.confirmed_shielded_zatoshis,
            spendable_shielded_zatoshis: raw.spendable_shielded_zatoshis,
        }
    }
}

impl SyncObservation {
    pub(crate) fn is_ready_at(&self, revision: i64) -> bool {
        self.phase == SyncPhase::Ready && self.snapshot_revision == revision
    }

    pub(crate) fn is_current_tip_at(&self, revision: i64) -> bool {
        self.is_ready_at(revision)
            && self
                .height
                .zip(self.observed_tip_height)
                .is_some_and(|(height, tip)| height >= tip)
    }
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(from = "RawPoolBalances")]
pub struct PoolBalances {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ironwood: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawPoolBalances {
    ironwood: Option<u64>,
    /// Older schema-23 SQLite rows stored non-Ironwood shielded pool balances.
    #[allow(dead_code)]
    orchard: Option<serde::de::IgnoredAny>,
    #[allow(dead_code)]
    sapling: Option<serde::de::IgnoredAny>,
}

impl From<RawPoolBalances> for PoolBalances {
    fn from(raw: RawPoolBalances) -> Self {
        Self {
            ironwood: raw.ironwood,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPhase {
    Syncing,
    Preparing,
    Ready,
    Failed,
    Offline,
}
impl SyncObservation {
    pub(crate) fn at_observed_tip(&self) -> bool {
        self.height.is_some() && self.height == self.observed_tip_height
    }
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct PoolStatus {
    pub id: String,
    pub name: String,
    /// Legacy reporting metadata, not payment admission authority.
    pub generation: i64,
    pub enabled: bool,
    /// None is unconfigured; U256::MAX represents explicit unlimited authority.
    pub payment_limit_atomic: Option<String>,
    pub retirement_tolerance_atomic: Option<String>,
    pub retirement_accounting: RetirementAccounting,
    pub serving_ready: bool,
    pub inventory_ready: bool,
    pub reserve_claims: Vec<ReserveClaimStatus>,
    pub retained_wallets: usize,
    pub retired_wallets: usize,
    pub funding_degraded: bool,
    pub addresses: Vec<AddressStatus>,
}
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReserveClaimStatus {
    pub slot: String,
    pub enabled: bool,
    pub generation: i64,
    #[serde(deserialize_with = "crate::qualification::state::required_nullable")]
    pub wallet_id: Option<String>,
    /// Lower nominal sizing bound for the slot; not a credited-balance promise.
    pub target_atomic: String,
    /// Authorized nominal ceiling for this slot, including bridge-minimum headroom.
    pub maximum_output_atomic: String,
    pub destination_ready: bool,
    /// Completed initial funding still occupies an uncredited reserve slot.
    pub blocked_funding_job_id: Option<String>,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RetirementStatus {
    pub confirmed_amount: String,
    pub latest_amount: String,
    pub accepted_maximum: String,
    pub observed_bound: String,
    pub confirmed_height: i64,
    pub confirmed_hash: String,
    pub latest_height: i64,
    pub latest_hash: String,
    pub disputed: Option<String>,
    pub recorded_at: i64,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AddressStatus {
    pub id: String,
    pub address: String,
    pub role: String,
    /// Original immutable allocation floor, never current payment capacity.
    pub target: String,
    /// Last saved confirmed observation, not fresh admission authority.
    #[serde(rename = "balance_estimate_atomic")]
    pub confirmed_balance: String,
    pub low_balance: bool,
    pub balance_refresh_error: Option<String>,
    pub confirmed_height: Option<i64>,
    pub confirmed_hash: Option<String>,
    pub signed_exposure_atomic: Option<String>,
    pub financial_repair: Option<String>,
    pub destination_recorded: bool,
    #[serde(deserialize_with = "crate::qualification::state::required_nullable")]
    pub destination_disputed: Option<String>,
    pub retirement: Option<RetirementStatus>,
    /// None means this reader has no current-process evidence, not zero capacity.
    pub runtime_balance_evidence: Option<RuntimeBalanceEvidence>,
}
/// Production builds have exactly one treasury network. Synthetic and consensus
/// test chains are available only inside explicitly opted-in test binaries.
#[derive(Clone, Copy)]
pub(crate) enum TreasuryNetwork {
    Mainnet,
    #[cfg(all(test, feature = "zcash-testutils"))]
    Synthetic,
    #[cfg(all(test, feature = "zcash-regtest"))]
    Regtest,
}
impl TreasuryNetwork {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            #[cfg(all(test, feature = "zcash-testutils"))]
            Self::Synthetic => "synthetic",
            #[cfg(all(test, feature = "zcash-regtest"))]
            Self::Regtest => "regtest",
        }
    }
    pub(crate) fn rpc_name(self) -> &'static str {
        match self {
            Self::Mainnet => "main",
            #[cfg(all(test, feature = "zcash-testutils"))]
            Self::Synthetic => "regtest",
            #[cfg(all(test, feature = "zcash-regtest"))]
            Self::Regtest => "test",
        }
    }
}
pub struct Store {
    #[cfg(test)]
    inventory_failure: std::sync::Mutex<Option<(inventory::Read, i32)>>,
    funding_restriction: super::restriction::FundingRestriction,
    funding_permits: Option<std::sync::Arc<dyn super::restriction::FundingPermits>>,
    network: TreasuryNetwork,
    evidence_namespace: Uuid,
    evidence_cache: std::collections::BTreeMap<String, (u64, super::base::BalanceCertificate)>,
    evidence_order: u64,
    retirement_work: std::collections::BTreeMap<String, retirement::Demand>,
    // A completed scan can remove an SDK spend link before the journal is repaired.
    source_input_reconciliation: Option<std::collections::BTreeSet<String>>,
    // Diagnostic freshness only: never spending authority. Historical shortages
    // must be retried by this owner before they can obstruct startup.
    funding_conditions:
        std::collections::BTreeMap<String, (String, super::error::FundingCondition)>,
    bootstrap_selection: Option<std::collections::BTreeMap<String, Vec<bootstrap::StartupClaim>>>,
    group_health: group_health::HealthReports,
    refund_observations: std::collections::BTreeMap<String, refunds::RefundSnapshot>,
    reserve_recovery_policies: std::collections::BTreeMap<String, (String, ReserveRecoveryPolicy)>,
    group_gates: GroupGates,
    treasury_changes: std::sync::Arc<tokio::sync::Notify>,
    funding_changes: std::sync::Arc<tokio::sync::Notify>,
    pending_bootstrap_demand: std::collections::BTreeSet<String>,
    active_insufficient_funds: std::collections::BTreeMap<String, String>,
    deferred_balance_refreshes: std::collections::BTreeSet<String>,
    direct_changes: std::sync::Arc<tokio::sync::Notify>,
    db: Connection,
    // Keep ownership until SQLite has closed (fields drop in declaration order).
    _lock: std::sync::Arc<ExclusiveLock>,
    key: Zeroizing<[u8; 32]>,
    id: String,
}
fn private_file(path: &Path, create: bool) -> Result<File> {
    if create {
        crate::private_fs::create_file(path)
    } else {
        crate::private_fs::open_file(path, true)
    }
}
fn directory(path: &Path) -> Result<()> {
    crate::private_fs::directory(path).map_err(|error| {
        let missing = error.downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        let message = if missing {
            format!("wallet directory '{}' was not found; if this is the directory you intend to use for a new wallet, run `wallet init` with the same configuration", path.display())
        } else {
            format!("could not open private wallet directory '{}'", path.display())
        };
        error.context(message)
    })?;
    Ok(())
}
fn lock(path: &Path) -> Result<ExclusiveLock> {
    directory(path)?;
    let path = path.join("owner.lock");
    let file = private_file(&path, !path.exists())?;
    ExclusiveLock::acquire(file, "treasury").context("state_in_use")
}
fn configure(db: &Connection) -> Result<()> {
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    Ok(())
}
fn amount(s: &str) -> Result<U256> {
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "invalid atomic amount"
    );
    U256::from_str_radix(s, 10).context("invalid atomic amount")
}
fn seal(key: &[u8; 32], aad: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let nonce = Nonce::generate();
    let encrypted = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: bytes,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    let mut output = nonce.to_vec();
    output.extend(encrypted);
    Ok(output)
}
fn unseal(key: &[u8; 32], aad: &str, bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(bytes.len() >= 28, "invalid encrypted record");
    let cipher = ChaCha20Poly1305::new(key.into());
    Ok(Zeroizing::new(
        cipher
            .decrypt(
                &Nonce::from(<[u8; 12]>::try_from(&bytes[..12]).expect("checked nonce length")),
                Payload {
                    msg: &bytes[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("wrong encryption key or corrupt state"))?,
    ))
}
fn read_key(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    decode_key(crate::private_fs::open_file(path, false)?)
}
fn decode_key(mut file: File) -> Result<Zeroizing<[u8; 32]>> {
    use std::io::Read;
    let mut key = Zeroizing::new([0u8; 32]);
    file.read_exact(key.as_mut())?;
    let mut extra = [0u8; 1];
    ensure!(
        file.read(&mut extra)? == 0,
        "encryption key must be exactly 32 bytes"
    );
    Ok(key)
}
fn read_snapshot(
    db: &Connection,
    key: &[u8; 32],
    id: &str,
    network: TreasuryNetwork,
) -> Result<(i64, Zeroizing<Vec<u8>>)> {
    let (revision, bytes): (i64, Vec<u8>) = db.query_row(
        "SELECT revision,bytes FROM snapshots ORDER BY revision DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((
        revision,
        unseal(
            key,
            &format!("v1:{id}:{}:snapshot:{revision}", network.name()),
            &bytes,
        )?,
    ))
}
// Probe names in an empty private directory on the destination filesystem.
// Case folding and Unicode equivalence vary even between volumes on one host.
fn check_new_key(dir: &Path, key: &Path) -> Result<(File, Option<File>)> {
    let name = key.file_name().context("missing encryption key filename")?;
    ensure!(
        key.as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_encoded_bytes())
            && !key.is_symlink(),
        "key must be a new file"
    );
    let key = std::path::absolute(key)?;
    let parent = key.parent().context("missing key parent")?;
    let dir = std::path::absolute(dir)?;
    let base = dir
        .parent()
        .context("missing state parent")?
        .canonicalize()?;
    let state_parent = crate::private_fs::sync_directory_handle(&base)?;
    let state = dir.file_name().context("invalid state directory")?;
    let probe = crate::private_fs::tempdir_in(&base)?;
    private_file(&probe.path().join(state), true)?;
    if parent.is_dir() {
        let same_parent = parent.canonicalize()? == base;
        ensure!(
            !same_parent || !probe.path().join(name).try_exists()?,
            "key cannot be the state directory"
        );
        let key_parent = crate::private_fs::sync_directory_handle(parent)?;
        check_wallet_filename(parent, name)?;
        Ok((state_parent, Some(key_parent)))
    } else {
        ensure!(
            parent
                .parent()
                .and_then(|grandparent| grandparent.canonicalize().ok())
                .is_some_and(|canonical| canonical == base)
                && probe
                    .path()
                    .join(parent.file_name().context("invalid key directory")?)
                    .try_exists()?,
            "create the external key directory before initialization"
        );
        check_wallet_filename(&base, name)?;
        Ok((state_parent, None))
    }
}

// Reserve these names even outside state. An empty external directory
// may belong to a concurrent wallet or backup creator.
fn check_wallet_filename(base: &Path, name: &std::ffi::OsStr) -> Result<()> {
    let probe = crate::private_fs::tempdir_in(base)?;
    private_file(&probe.path().join(name), true)?;
    let databases = ["state.sqlite", "discovery-v1.sqlite", "registry.sqlite"];
    let files = ["owner.lock", "backup.json", "backup.json.tmp"];
    for reserved in files.into_iter().chain(databases) {
        ensure!(
            !probe.path().join(reserved).try_exists()?,
            "choose a different encryption key name: reserved wallet or backup filename"
        );
    }
    for db in databases {
        for suffix in sqlite::SIDECARS {
            ensure!(
                !sqlite::sibling(&probe.path().join(db), suffix).try_exists()?,
                "choose a different encryption key name: reserved SQLite sidecar"
            );
        }
    }
    Ok(())
}

impl Store {
    pub fn create(dir: &Path, key_file: &Path, birthday: u32, snapshot: &[u8]) -> Result<Self> {
        Self::create_with_network(dir, key_file, birthday, snapshot, TreasuryNetwork::Mainnet)
    }
    pub(crate) fn create_with_network(
        dir: &Path,
        key_file: &Path,
        birthday: u32,
        snapshot: &[u8],
        network: TreasuryNetwork,
    ) -> Result<Self> {
        ensure!(!snapshot.is_empty(), "treasury snapshot cannot be empty");
        ensure!(!dir.exists(), "refusing to overwrite state directory");
        ensure!(!key_file.exists(), "refusing to overwrite encryption key");
        let (state_parent, key_parent) = check_new_key(dir, key_file)?;
        crate::private_fs::create_dir(dir)?;
        let state_directory = crate::private_fs::sync_directory_handle(dir)?;
        let owner = lock(dir)?;
        let mut key = Zeroizing::new([0u8; 32]);
        rand::fill(key.as_mut());
        let mut file = private_file(key_file, true)?;
        use std::io::Write;
        file.write_all(key.as_ref())?;
        file.sync_all()?;
        key_parent.as_ref().unwrap_or(&state_directory).sync_all()?;
        private_file(&dir.join("state.sqlite"), true)?.sync_all()?;
        let mut db = sqlite::open_exclusive(&dir.join("state.sqlite"), StrictPrivateDir, &owner)?;
        configure(&db)?;
        let id = Uuid::new_v4().to_string();
        let encrypted = seal(
            &key,
            &format!("v1:{id}:{}:snapshot:1", network.name()),
            snapshot,
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(&SCHEMA.replace(
            "network='mainnet'",
            &format!("network='{}'", network.name()),
        ))?;
        tx.execute(
            "INSERT INTO instance VALUES (?1,1,?2,?3,0)",
            params![id, birthday, network.name()],
        )?;
        tx.execute("INSERT INTO snapshots VALUES (1,?1)", [encrypted])?;
        tx.commit()?;
        let store = Self::initialize(db, owner, key, id, network)?;
        state_directory.sync_all()?;
        state_parent.sync_all()?;
        Ok(store)
    }

    fn initialize(
        db: Connection,
        owner: ExclusiveLock,
        key: Zeroizing<[u8; 32]>,
        id: String,
        network: TreasuryNetwork,
    ) -> Result<Self> {
        // Store field order keeps ownership through SQLite close on setup errors too.
        let store = Self {
            funding_restriction: Default::default(),
            funding_permits: None,
            evidence_namespace: Uuid::new_v4(),
            evidence_cache: Default::default(),
            evidence_order: 0,
            source_input_reconciliation: Some(Default::default()),
            funding_conditions: Default::default(),
            bootstrap_selection: None,
            group_health: Default::default(),
            refund_observations: Default::default(),
            reserve_recovery_policies: Default::default(),
            retirement_work: Default::default(),
            #[cfg(test)]
            inventory_failure: Default::default(),
            group_gates: Default::default(),
            treasury_changes: Default::default(),
            funding_changes: Default::default(),
            pending_bootstrap_demand: Default::default(),
            active_insufficient_funds: Default::default(),
            deferred_balance_refreshes: Default::default(),
            direct_changes: Default::default(),
            db,
            _lock: std::sync::Arc::new(owner),
            key,
            id,
            network,
        };
        evidence::initialize_runtime(&store.db)?;
        reserve_replacement::initialize(&store.db)?;
        scheduling::initialize(&store.db)?;
        Ok(store)
    }
    pub(crate) fn network(&self) -> TreasuryNetwork {
        self.network
    }
    pub fn open(dir: &Path, key_file: &Path, expected_id: &str) -> Result<Self> {
        Self::open_with_network(dir, key_file, expected_id, TreasuryNetwork::Mainnet)
    }
    pub(crate) fn open_with_network(
        dir: &Path,
        key_file: &Path,
        expected_id: &str,
        expected_network: TreasuryNetwork,
    ) -> Result<Self> {
        directory(dir)?;
        let owner =
            ExclusiveLock::acquire(private_file(&dir.join("owner.lock"), false)?, "treasury")
                .context("state_in_use")?;
        let (id, key) = {
            let preflight = preflight::snapshot(dir)?;
            let id = read_identity(&preflight.db, expected_network)?;
            ensure!(
                id == expected_id,
                "treasury ID does not match this wallet; use the treasury_id from `wallet status --state-dir PATH` (it is a UUID, not an account number)"
            );
            let key = read_key(key_file)?;
            read_snapshot(&preflight.db, &key, &id, expected_network)?;
            (id, key)
        };
        let db = sqlite::open_exclusive(&dir.join("state.sqlite"), StrictPrivateDir, &owner)?;
        configure(&db)?;
        db.execute_batch(include_str!("store/extensions.sql"))?;
        let mut store = Self::initialize(db, owner, key, id, expected_network)?;
        if store.has_confirmed_source_for_reconciliation()? {
            store.record_source_input_reconciliation(None);
        }
        Ok(store)
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn snapshot(&self) -> Result<(i64, Zeroizing<Vec<u8>>)> {
        read_snapshot(&self.db, &self.key, &self.id, self.network)
    }
    pub fn save_snapshot(&mut self, expected: i64, bytes: &[u8]) -> Result<i64> {
        self.save_sync_snapshot(expected, bytes, None)
    }
    /// Address derivation preserves the scanned chain and wallet notes.
    pub(crate) fn save_derived_address_snapshot(
        &mut self,
        expected: i64,
        bytes: &[u8],
    ) -> Result<i64> {
        let observation = self.observation_before_address_save(expected)?;
        self.save_wallet_snapshot(expected, bytes, observation, None)
    }
    fn observation_before_address_save(&self, expected: i64) -> Result<Option<SyncObservation>> {
        match self.treasury_sync_state() {
            Ok(state) => Ok(state.sync.filter(|sync| {
                sync.phase == SyncPhase::Ready && sync.snapshot_revision == expected
            })),
            // A damaged scan projection does not prevent saving a new address.
            Err(error) if error.is::<serde_json::Error>() => Ok(None),
            Err(error) => Err(error),
        }
    }
    /// Commit encrypted wallet and its observation under the same revision CAS.
    pub(crate) fn save_sync_status(
        &mut self,
        expected: i64,
        bytes: &[u8],
        observation: Option<SyncObservation>,
    ) -> Result<i64> {
        self.save_wallet_snapshot(expected, bytes, observation, None)
    }
    pub fn save_sync_snapshot(
        &mut self,
        expected: i64,
        bytes: &[u8],
        observation: Option<SyncObservation>,
    ) -> Result<i64> {
        let reconcile_sources =
            observation.is_some() && self.has_confirmed_source_for_reconciliation()?;
        let revision = self.save_wallet_snapshot(expected, bytes, observation, None)?;
        if reconcile_sources {
            self.record_source_input_reconciliation(None);
        }
        Ok(revision)
    }
    fn save_wallet_snapshot(
        &mut self,
        expected: i64,
        bytes: &[u8],
        observation: Option<SyncObservation>,
        refund: Option<(&str, &str)>,
    ) -> Result<i64> {
        self.save_bound_snapshot(expected, bytes, observation, refund, None)
    }
    fn save_bound_snapshot(
        &mut self,
        expected: i64,
        bytes: &[u8],
        observation: Option<SyncObservation>,
        refund: Option<(&str, &str)>,
        direct: Option<(&str, Vec<u8>, bool)>,
    ) -> Result<i64> {
        let observation = if (refund.is_some() || direct.is_some()) && observation.is_none() {
            self.observation_before_address_save(expected)?
        } else {
            observation
        };
        ensure!(!bytes.is_empty(), "empty snapshot");
        let revision = expected
            .checked_add(1)
            .context("snapshot revision overflow")?;
        let encrypted = seal(
            &self.key,
            &format!("v1:{}:{}:snapshot:{revision}", self.id, self.network.name()),
            bytes,
        )?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row("SELECT MAX(revision) FROM snapshots", [], |r| r.get(0))?;
        ensure!(current == expected, "snapshot_revision_conflict");
        tx.execute(
            "INSERT INTO snapshots VALUES (?1,?2)",
            params![revision, encrypted],
        )?;
        if let Some((job, address)) = refund {
            let encrypted = seal(
                &self.key,
                &format!("v1:{}:{}:refund:{job}", self.id, self.network.name()),
                address.as_bytes(),
            )?;
            tx.execute(
                "INSERT INTO funding_refunds VALUES (?1,?2)",
                params![job, encrypted],
            )?;
        }
        if let Some((id, payload, observe_receive)) = direct {
            ensure!(
                tx.execute(
                    "UPDATE direct_operations SET payload=?2,observe_receive=?3 WHERE id=?1",
                    params![id, payload, observe_receive]
                )? == 1,
                "unknown direct operation"
            );
        }
        tx.execute("DELETE FROM snapshots WHERE revision < ?1 AND revision NOT IN (SELECT revision FROM outgoing UNION SELECT revision FROM expired_operations UNION SELECT revision FROM source_disposition_history WHERE revision IS NOT NULL)", [revision])?;
        if let Some(mut observation) = observation {
            observation.snapshot_revision = revision;
            observation.checkpoint_at =
                crate::rotation::base::now().unwrap_or(observation.checkpoint_at);
            tx.execute(
                "INSERT OR REPLACE INTO treasury_sync VALUES (1,?1)",
                [serde_json::to_string(&observation)?],
            )?;
        }
        tx.commit()?;
        Ok(revision)
    }
    pub fn set_sync_phase(&mut self, phase: SyncPhase) -> Result<()> {
        if let Some(mut observation) = treasury_reads::sync_observation(&self.db)? {
            observation.phase = phase;
            self.db.execute(
                "INSERT OR REPLACE INTO treasury_sync VALUES (1,?1)",
                [serde_json::to_string(&observation)?],
            )?;
        }
        Ok(())
    }
    /// Monotonic owner-local restriction for qualification and catalog warming.
    /// A supervised launch must install it again on reopen.
    /// No setter can restore ordinary funding on an already restricted owner.
    pub fn deny_new_funding(&mut self) {
        self.funding_restriction = super::restriction::FundingRestriction::DenyNewFunding;
        tracing::debug!(
            "New wallet funding disabled for this owner; existing payments and reconciliation remain available"
        );
    }
    /// Ordinary pause cannot weaken a previously installed qualification restriction.
    pub fn pause_new_funding(&mut self) {
        if self.funding_restriction != super::restriction::FundingRestriction::DenyNewFunding {
            self.funding_restriction = super::restriction::FundingRestriction::Paused;
        }
    }
    /// Install once, before pool setup. Reopening requires explicit reinstallation.
    pub fn install_funding_permits(
        &mut self,
        permits: std::sync::Arc<dyn super::restriction::FundingPermits>,
    ) -> Result<()> {
        ensure!(
            self.funding_permits.is_none(),
            "funding permits already installed"
        );
        permits.validate_treasury(&self.id)?;
        permits.validate_state(&self.qualification_state()?)?;
        self.funding_permits = Some(permits);
        Ok(())
    }
    pub fn check_job_permit(&self, job: &str) -> Result<()> {
        if let Some(permits) = &self.funding_permits {
            super::restriction::permit_result(
                permits.check_preparation(&self.id, job),
                "preparation",
            )?;
        }
        Ok(())
    }
    fn check_operation_permit(&self, operation: &str, input_with_fee: u64) -> Result<()> {
        if let Some(permits) = &self.funding_permits {
            let job: String = self
                .db
                .query_row(
                    "SELECT job_id FROM funding_progress WHERE operation_id=?1",
                    [operation],
                    |r| r.get(0),
                )
                .context("qualification_funding_denied: operation lacks a current funding job")?;
            // Recovery may have committed before the registry acknowledgement.
            // Only durable archived operations with no bytes or consumed funds
            // can release an old source reservation. Current operations cannot.
            let mut query = self.db.prepare("SELECT r.operation_id FROM funding_recovery r WHERE r.job_id=?1 AND NOT EXISTS(SELECT 1 FROM outgoing o WHERE o.id=r.operation_id) AND NOT EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=r.operation_id AND n.preparation IS NOT NULL)")?;
            for old in query.query_map([&job], |r| r.get::<_, String>(0))? {
                super::restriction::permit_result(
                    permits.retire_unprepared(&self.id, &job, &old?),
                    "unprepared_recovery",
                )?;
            }
            super::restriction::permit_result(
                permits.reserve_preparation(&self.id, &job, operation, input_with_fee),
                "source_reservation",
            )?;
        }
        Ok(())
    }
    pub fn require_preparation_available(&self) -> Result<()> {
        self.funding_restriction
            .require_new_funding("treasury_preparation")?;
        self.input_exclusions()?.require_readable()
    }
    pub fn disable_pool(&mut self, name: &str) -> Result<()> {
        ensure!(
            self.db
                .execute("UPDATE pools SET enabled=0 WHERE name=?1", [name])?
                == 1,
            "unknown pool"
        );
        Ok(())
    }
    /// Unfunded unit-fixture convenience. Production requires opaque Base evidence.
    #[cfg(test)]
    pub fn record_credit(
        &mut self,
        wallet: &str,
        balance: &str,
        _block_hash: &str,
        height: i64,
    ) -> Result<()> {
        let address: String =
            self.db
                .query_row("SELECT address FROM wallets WHERE id=?1", [wallet], |r| {
                    r.get(0)
                })?;
        let height = u64::try_from(height)?;
        let point = super::base::evidence::BalancePoint {
            anchor: super::base::Anchor {
                height,
                hash: format!("0x{height:064x}"),
            },
            amount: amount(balance)?,
        };
        let support = evidence::BalanceSupport {
            checkpoint: None,
            observation: super::base::evidence::BalanceObservation {
                wallet: wallet.into(),
                address,
                network: "eip155:8453".into(),
                asset: crate::payment::USDC.into(),
                endpoint: "a".repeat(64),
                confirmed: point.clone(),
                latest: super::base::evidence::BalancePoint {
                    anchor: super::base::Anchor {
                        height: height + 1,
                        hash: format!("0x{:064x}", height + 1),
                    },
                    amount: point.amount,
                },
                confirmations: 1,
            },
        };
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE wallets SET balance=?2,block_hash=?3,block_height=?4 WHERE id=?1",
            params![
                wallet,
                balance,
                support.observation.confirmed.anchor.hash,
                i64::try_from(height)?
            ],
        )?;
        let new_reserve = funding::publish_observed_credit(
            &tx,
            wallet,
            support.observation.available(),
            &self.funding_changes,
        )?;
        ensure!(
            funding::initial_credit_recorded(&tx, wallet)?,
            "insufficient confirmed credit"
        );
        let ready_target = if new_reserve {
            Some(tx.query_row(
                "SELECT pool_id,address FROM wallets WHERE id=?1",
                [wallet],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get_ref(1)?.as_str().ok().map(str::to_owned),
                    ))
                },
            )?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((pool, address)) = ready_target {
            let usable_ready = self.usable_managed_signer(&pool, wallet, address.as_deref())?;
            self.note_refill_balance_change(&pool, usable_ready, true);
        }
        Ok(())
    }
    /// Persist exact prepared bytes and the corresponding wallet snapshot in one commit.
    pub fn prepare(
        &mut self,
        id: &str,
        expected_revision: i64,
        snapshot: &[u8],
        raw: &[u8],
    ) -> Result<i64> {
        self.prepare_with_facts(id, expected_revision, snapshot, raw, None)
    }
    pub fn prepare_with_facts(
        &mut self,
        id: &str,
        expected_revision: i64,
        snapshot: &[u8],
        raw: &[u8],
        facts: Option<TransactionFacts>,
    ) -> Result<i64> {
        ensure!(
            !raw.is_empty() && !snapshot.is_empty(),
            "empty prepared operation"
        );
        if let Some((bytes, revision)) = self
            .db
            .query_row("SELECT raw,revision FROM outgoing WHERE id=?1", [id], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?
        {
            ensure!(
                unseal(
                    &self.key,
                    &format!("v1:{}:{}:outgoing:{id}", self.id, self.network.name()),
                    &bytes
                )?
                .as_slice()
                    == raw,
                "operation_conflict"
            );
            let saved: Vec<u8> = self.db.query_row(
                "SELECT bytes FROM snapshots WHERE revision=?1",
                [revision],
                |r| r.get(0),
            )?;
            ensure!(
                unseal(
                    &self.key,
                    &format!("v1:{}:{}:snapshot:{revision}", self.id, self.network.name()),
                    &saved
                )?
                .as_slice()
                    == snapshot,
                "operation_conflict"
            );
            if let Some(facts) = facts {
                ensure!(self.operation(id)?.facts == facts, "operation_conflict");
            }
            return Ok(revision);
        }
        // This completes the same already accepted calculation. A later pause,
        // permit expiry or destination credit cannot discard its signed result.
        ensure!(
            !self.direct_source_never_disclosed(id)?,
            "direct source closed before publication"
        );
        let intent = self.preparation_intent(id)?;
        if let Some(facts) = facts.as_ref() {
            self.require_direct_source_cost(id, facts.amount_zatoshis, facts.fee_zatoshis)?;
        }
        let direct_success = self.direct_source_succeeded(id)?;
        let next = expected_revision
            .checked_add(1)
            .context("snapshot revision overflow")?;
        let encrypted = seal(
            &self.key,
            &format!("v1:{}:{}:outgoing:{id}", self.id, self.network.name()),
            raw,
        )?;
        let snap = seal(
            &self.key,
            &format!("v1:{}:{}:snapshot:{next}", self.id, self.network.name()),
            snapshot,
        )?;
        let evidence = funding::FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row("SELECT MAX(revision) FROM snapshots", [], |r| r.get(0))?;
        ensure!(current == expected_revision, "snapshot_revision_conflict");
        tx.execute("INSERT INTO snapshots VALUES (?1,?2)", params![next, snap])?;
        // Settlement may arrive while the accepted SDK calculation is running.
        // Retain its exact result, but never disclose it after the swap succeeded.
        let fulfilled = funding::optional_provider_evidence(evidence.claim_succeeded(&tx, id))?
            || direct_success;
        ensure!(tx.execute(
            "INSERT INTO outgoing(id,state,raw,revision,preparation) SELECT ?1,?4,?2,?3,preparation FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL",
            params![id, encrypted, next, if fulfilled { "RESOLVED" } else { "PREPARED" }],
        )? == 1, "accepted calculation owner changed");
        if let Some(facts) = facts {
            let cost = facts
                .amount_zatoshis
                .checked_add(facts.fee_zatoshis)
                .context("source cost overflow")?;
            ensure!(
                cost == intent.cost_zatoshis,
                "invalid source cost or expiry"
            );
            tx.execute(
                "INSERT INTO treasury_operations VALUES (?1,?2,'PREPARED',0)",
                params![id, serde_json::to_string(&facts)?],
            )?;
        }
        tx.execute(
            "UPDATE operation_network SET preparation=NULL WHERE operation_id=?1",
            [id],
        )?;
        tx.commit()?;
        self.direct_changes.notify_one();
        Ok(next)
    }
    /// Proof for the pre-preparation path only; historical effects forbid deferral.
    pub fn require_unstarted_preparation(&self, id: &str) -> Result<()> {
        let touched: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1)
                 OR EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL)
                 OR EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1)
                 OR EXISTS(SELECT 1 FROM expired_operations WHERE id=?1)
                 OR EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1)",
            [id], |row| row.get(0),
        )?;
        ensure!(
            !touched,
            "preparation has durable effects; recovery required"
        );
        Ok(())
    }

    pub fn operation_pending(&self, id: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1 AND state='PREPARED')",
            [id],
            |r| r.get(0),
        )?)
    }
    /// Test convenience for fixtures containing one jobless original.
    #[cfg(test)]
    pub(crate) fn jobless_pending_operation(&self) -> Result<Option<String>> {
        Ok(self.db.query_row("SELECT x.id FROM outgoing x WHERE x.state='PREPARED' AND NOT EXISTS(SELECT 1 FROM funding_progress j WHERE j.operation_id=x.id)",[],|r|r.get(0)).optional()?)
    }
    #[cfg(test)]
    pub(crate) fn retire_wallet_for_test(&mut self, wallet: &str) -> Result<()> {
        self.db.execute(
            "UPDATE wallets SET role='RETIRED', balance='0', low_balance=1 WHERE id=?1",
            [wallet],
        )?;
        self.db.execute(
            "UPDATE reserve_claims SET wallet_id=NULL WHERE wallet_id=?1",
            [wallet],
        )?;
        Ok(())
    }
    pub fn prepared_bytes(&self, id: &str) -> Result<Zeroizing<Vec<u8>>> {
        self.db
            .query_row("SELECT raw FROM outgoing WHERE id=?1", [id], |row| {
                Ok(row.get_ref(0)?.as_blob().ok().map(|bytes| {
                    unseal(
                        &self.key,
                        &format!("v1:{}:{}:outgoing:{id}", self.id, self.network.name()),
                        bytes,
                    )
                }))
            })
            .optional()?
            .flatten()
            .context(preparation::SourceRecordDamage)?
            .context(preparation::SourceRecordDamage)
    }
    /// Called only after exact transaction and canonical confirmation observation.
    pub fn confirm_spend(&mut self, id: &str) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let already_confirmed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
             WHERE x.id=?1 AND x.state='RESOLVED' AND t.submission='CONFIRMED'
               AND NOT EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=x.id))",
            [id],
            |row| row.get(0),
        )?;
        if already_confirmed {
            return Ok(());
        }
        source_reconciliation::archive_expiry(&tx, id)?;
        ensure!(
            tx.execute("UPDATE outgoing SET state='RESOLVED' WHERE id=?1", [id])? == 1,
            "unknown prepared operation"
        );
        tx.execute(
            "UPDATE treasury_operations SET submission='CONFIRMED' WHERE id=?1",
            [id],
        )?;
        tx.commit()?;
        self.treasury_changes.notify_one();
        self.note_spendability_changed();
        Ok(())
    }
    fn wallet_key_aad(&self, pool: &str, wallet: &str) -> String {
        format!("v1:{}:{}:{pool}:evm:{wallet}", self.id, self.network.name())
    }

    pub fn wallet_secret(&self, pool: &str, wallet: &str) -> Result<Zeroizing<Vec<u8>>> {
        use super::error::WalletSignerFailure;

        let aad = self.wallet_key_aad(pool, wallet);
        self.db.query_row(
            "SELECT key FROM wallets WHERE id=?1 AND pool_id=?2",
            params![wallet, pool],
            |row| {
                let value = row.get_ref(0)?;
                Ok(value
                    .as_blob()
                    .context(WalletSignerFailure::InvalidCiphertextType)
                    .and_then(|bytes| {
                        unseal(&self.key, &aad, bytes).context(WalletSignerFailure::Unseal)
                    }))
            },
        )?
    }
    #[cfg(test)]
    pub(crate) fn set_wallet_secret_for_test(
        &self,
        pool: &str,
        wallet: &str,
        secret: &[u8],
    ) -> Result<()> {
        let encrypted = seal(&self.key, &self.wallet_key_aad(pool, wallet), secret)?;
        self.db.execute(
            "UPDATE wallets SET key=?3 WHERE pool_id=?1 AND id=?2",
            params![pool, wallet, encrypted],
        )?;
        Ok(())
    }
    pub fn status(&self) -> Result<Status> {
        reporting::runtime_status(self)
    }
}
fn allocation_jobs(
    permits: Option<&std::sync::Arc<dyn super::restriction::FundingPermits>>,
    db: &Connection,
    treasury: &str,
    pool: &str,
    sequences: &[i64],
) -> Result<Vec<String>> {
    let Some(permits) = permits else {
        return Ok(sequences
            .iter()
            .map(|_| Uuid::new_v4().to_string())
            .collect());
    };
    let name: String = db.query_row("SELECT name FROM pools WHERE id=?1", [pool], |r| r.get(0))?;
    let jobs = super::restriction::permit_result(
        permits.reserve_allocations(treasury, &name, sequences),
        "allocation",
    )?;
    ensure!(
        jobs.len() == sequences.len(),
        "qualification_funding_denied: incomplete allocation permits"
    );
    let mut unique = std::collections::BTreeSet::new();
    for job in &jobs {
        let id = Uuid::parse_str(job)?;
        ensure!(
            !id.is_nil() && unique.insert(id),
            "qualification_funding_denied: invalid allocation job identity"
        );
    }
    Ok(jobs)
}
#[derive(Clone, Copy)]
pub enum ExpectedIdentity<'a> {
    MustMatch(&'a str),
    Unbound,
}
impl<'a> From<Option<&'a str>> for ExpectedIdentity<'a> {
    fn from(value: Option<&'a str>) -> Self {
        value.map_or(Self::Unbound, Self::MustMatch)
    }
}

/// Borrow the caller's transaction or the serialized runtime owner's connection.
/// Verify identity before reading financial state.
struct StoreSnapshot<'a> {
    db: &'a Connection,
    id: String,
}
impl<'a> StoreSnapshot<'a> {
    fn verified(
        db: &'a Connection,
        network: TreasuryNetwork,
        expected: ExpectedIdentity<'_>,
    ) -> Result<Self> {
        let id = read_identity(db, network)?;
        if let ExpectedIdentity::MustMatch(expected) = expected {
            ensure!(id == expected, "state identity mismatch");
        }
        Ok(Self { db, id })
    }
    fn open<T>(
        dir: &Path,
        expected: ExpectedIdentity<'_>,
        read: impl FnOnce(StoreSnapshot<'_>) -> Result<T>,
    ) -> Result<T> {
        Self::open_on(dir, TreasuryNetwork::Mainnet, expected, read)
    }
    fn open_on<T>(
        dir: &Path,
        network: TreasuryNetwork,
        expected: ExpectedIdentity<'_>,
        read: impl FnOnce(StoreSnapshot<'_>) -> Result<T>,
    ) -> Result<T> {
        directory(dir)?;
        sqlite::inspect(
            &dir.join("state.sqlite"),
            StrictPrivateDir,
            &dir.join("owner.lock"),
            |db| read(StoreSnapshot::verified(db, network, expected)?),
        )
    }
    fn open_owned<T>(
        dir: &Path,
        _owner: &ExclusiveLock,
        expected: ExpectedIdentity<'_>,
        read: impl FnOnce(StoreSnapshot<'_>) -> Result<T>,
    ) -> Result<T> {
        let snapshot = preflight::snapshot(dir)?;
        read(StoreSnapshot::verified(
            &snapshot.db,
            TreasuryNetwork::Mainnet,
            expected,
        )?)
    }
    fn status(self) -> Result<Status> {
        read_status_with_identity(self.db, self.id)
    }
}

pub fn treasury_id(dir: &Path) -> Result<String> {
    treasury_id_on(dir, TreasuryNetwork::Mainnet)
}

pub(crate) fn treasury_id_on(dir: &Path, network: TreasuryNetwork) -> Result<String> {
    StoreSnapshot::open_on(dir, network, ExpectedIdentity::Unbound, |snapshot| {
        Ok(snapshot.id)
    })
}

fn read_identity(db: &Connection, expected_network: TreasuryNetwork) -> Result<String> {
    let schema: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        schema == 23,
        "unsupported state schema; stopped-service conversion required"
    );
    let mut query = db.prepare("SELECT id,version,network,account FROM instance")?;
    let mut rows = query.query([])?;
    let row = rows.next()?.context("missing state identity")?;
    let id: String = row.get(0)?;
    let version: u32 = row.get(1)?;
    let network: String = row.get(2)?;
    let account: u32 = row.get(3)?;
    ensure!(
        version == 1 && network == expected_network.name() && account == 0,
        "state identity/network/schema mismatch"
    );
    ensure!(!Uuid::parse_str(&id)?.is_nil(), "invalid state identity");
    ensure!(rows.next()?.is_none(), "ambiguous state identity");
    Ok(id)
}

/// Identity and managed profile bindings from one coherent read transaction.
/// Pool names remain reserved even when their financial reports cannot decode.
pub fn static_ownership(dir: &Path, expected: ExpectedIdentity<'_>) -> Result<Vec<String>> {
    StoreSnapshot::open(dir, expected, |snapshot| {
        Ok(snapshot
            .db
            .prepare("SELECT name FROM pools ORDER BY name")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    })
}

pub fn status(dir: &Path, expected: ExpectedIdentity<'_>) -> Result<Status> {
    StoreSnapshot::open(dir, expected, |s| s.status())
}
pub fn status_owned(
    dir: &Path,
    owner: &ExclusiveLock,
    expected: ExpectedIdentity<'_>,
) -> Result<Status> {
    StoreSnapshot::open_owned(dir, owner, expected, |s| s.status())
}
/// Authenticate one committed wallet snapshot without opening a writable Store.
pub(crate) fn inspect_wallet_snapshot(
    dir: &Path,
    key_file: &Path,
    expected_id: Option<&str>,
) -> Result<Option<(Status, Zeroizing<Vec<u8>>)>> {
    let key = match crate::private_fs::open_file(key_file, false) {
        Ok(file) => decode_key(file)?,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    StoreSnapshot::open(dir, expected_id.into(), |StoreSnapshot { db, id }| {
        let status = read_status_with_identity(db, id.clone())?;
        let (_, bytes) = read_snapshot(db, &key, &id, TreasuryNetwork::Mainnet)?;
        Ok(Some((status, bytes)))
    })
}
/// A single authenticated committed SDK snapshot, without financial-history decoding.
pub(crate) struct InspectedWalletSnapshot {
    pub treasury_id: String,
    pub revision: i64,
    pub bytes: Zeroizing<Vec<u8>>,
}

/// Read-only inspection shares identity and AEAD validation with existing Store reads.
/// Identity, revision and ciphertext are read under the same SQLite transaction.
pub(crate) fn inspect_note_snapshot(
    dir: &Path,
    key_file: &Path,
    expected_id: Option<&str>,
) -> Result<InspectedWalletSnapshot> {
    let key = read_key(key_file)?;
    StoreSnapshot::open(
        dir,
        expected_id.into(),
        |StoreSnapshot {
             db,
             id: treasury_id,
         }| {
            let (revision, bytes) =
                read_snapshot(db, &key, &treasury_id, TreasuryNetwork::Mainnet)?;
            Ok(InspectedWalletSnapshot {
                treasury_id,
                revision,
                bytes,
            })
        },
    )
}

#[cfg(test)]
fn read_status(db: &Connection, expected_network: TreasuryNetwork) -> Result<Status> {
    let id = read_identity(db, expected_network)?;
    read_status_with_identity(db, id)
}

fn read_status_with_identity(db: &Connection, id: String) -> Result<Status> {
    let version = 23;
    let (birthday, revision) = db.query_row(
        "SELECT birthday, (SELECT MAX(revision) FROM snapshots) FROM instance WHERE id=?1",
        [&id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut pools = reporting::read_pools(db)?;
    let sync = treasury_reads::sync_observation(db)?;
    let outgoing_pending = preparation::outgoing_pending(db)?;
    let sync_complete = sync.as_ref().is_some_and(|observation| {
        observation.phase == SyncPhase::Ready && observation.snapshot_revision == revision
    });
    let treasury_operations = reporting::read_operations(db)?;
    let funding_jobs = funding::read_jobs(db)?;
    let reserve_releases = reserve_replacement::read_releases(db)?;
    let released_jobs: std::collections::BTreeSet<_> = reserve_releases
        .iter()
        .map(|release| release.job_id.as_str())
        .collect();
    for pool in &mut pools {
        pool.funding_degraded = pool
            .reserve_claims
            .iter()
            .any(|c| c.blocked_funding_job_id.is_some())
            || funding_jobs.iter().any(|j| {
                j.pool_id == pool.id
                    && !released_jobs.contains(j.id.as_str())
                    && funding::job_degraded(
                        j.complete,
                        j.timed_out,
                        j.provider_outcome.as_deref(),
                        j.source_status.as_deref(),
                    )
            });
    }
    Ok(Status {
        schema_version: 6,
        state_schema_version: version,
        funding_jobs,
        reserve_releases,
        treasury_operations,
        sync_complete,
        sync,
        outgoing_pending,
        treasury_id: id,
        birthday,
        snapshot_revision: revision,
        pools,
    })
}

// The async facade serializes all SQL on a dedicated blocking task. A cancelled
// caller drops only its response receiver; an accepted transaction still finishes.
/// The caller owns any remaining recovery; this does not grant mutation retry.
#[derive(Clone, Copy)]
pub(crate) enum FailureDisposition {
    Terminal,
    Retrying,
}
pub(crate) fn database_busy(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _))
        if matches!(failure.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}

type Work = Box<dyn FnOnce(&mut Store) + Send>;
#[derive(Default)]
struct GroupOwners {
    payment: std::sync::Arc<tokio::sync::Mutex<()>>,
    reconciliation: std::sync::Arc<tokio::sync::Mutex<()>>,
    capacity_changed: std::sync::Arc<tokio::sync::Notify>,
}
type GroupGates = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, GroupOwners>>>;
/// The serialized Store has ended. Retrying a closure cannot restore this capability.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkerStopped;
impl std::fmt::Display for WorkerStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Store worker stopped; affected wallet operations require restart; accepted financial work remains unresolved")
    }
}
impl std::error::Error for WorkerStopped {}
#[derive(Clone)]
pub struct StoreHandle {
    sender: tokio::sync::mpsc::Sender<Work>,
    // Accepted consumers retain the original exclusive lock after worker death.
    _lock: std::sync::Arc<ExclusiveLock>,
    worker_stopped: tokio::sync::watch::Receiver<bool>,
    group_gates: GroupGates,
    treasury_changes: std::sync::Arc<tokio::sync::Notify>,
    funding_changes: std::sync::Arc<tokio::sync::Notify>,
    direct_changes: std::sync::Arc<tokio::sync::Notify>,
    balance_observers: observation::Observers,
    funding_owner: std::sync::Arc<tokio::sync::Mutex<super::funding::scheduler::Owner>>,
}
impl StoreHandle {
    pub fn spawn(store: Store) -> (Self, tokio::task::JoinHandle<()>) {
        let lock = store._lock.clone();
        let group_gates = store.group_gates.clone();
        let treasury_changes = store.treasury_changes.clone();
        let funding_changes = store.funding_changes.clone();
        let direct_changes = store.direct_changes.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Work>(32);
        let retry = std::sync::Arc::new(tokio::sync::Notify::new());
        let worker_retry = retry.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            let mut store = store;
            if !store.pending_bootstrap_demand.is_empty() {
                worker_retry.notify_one();
            }
            while let Some(work) = receiver.blocking_recv() {
                let idle = store.pending_bootstrap_demand.is_empty();
                work(&mut store);
                if idle && !store.pending_bootstrap_demand.is_empty() {
                    worker_retry.notify_one();
                }
            }
        });
        let retry_sender = sender.downgrade();
        let (stopped, worker_stopped) = tokio::sync::watch::channel(false);
        // Supervise the exact blocking worker, including when no caller is using
        // the Store. Never replay its accepted closures or restart its connection.
        let task = tokio::spawn(async move {
            let result = tokio::select! {
                result = &mut worker => result,
                () = Self::retry_bootstrap_demand(retry, retry_sender) => worker.await,
            };
            stopped.send_replace(true);
            if let Err(error) = result {
                let cause = if error.is_panic() { "worker_panic" } else { "worker_cancelled" };
                tracing::error!(category = "store_worker_stopped", cause,
                    "Wallet storage stopped; dependent payments, funding and reconciliation are unavailable until restart. Independent wallets remain usable; accepted financial work remains unresolved");
                // A panic payload can contain credentials. Preserve failure at
                // join/close without exposing the original payload.
                std::panic::resume_unwind(Box::new("Store worker stopped"));
            }
        }.with_current_subscriber());
        (
            Self {
                sender,
                _lock: lock,
                worker_stopped,
                group_gates,
                treasury_changes,
                funding_changes,
                direct_changes,
                balance_observers: Default::default(),
                funding_owner: Default::default(),
            },
            task,
        )
    }
    async fn retry_bootstrap_demand(
        ready: std::sync::Arc<tokio::sync::Notify>,
        sender: tokio::sync::mpsc::WeakSender<Work>,
    ) {
        loop {
            ready.notified().await;
            loop {
                tokio::time::sleep(bootstrap_demand::RETRY_DELAY).await;
                let (work, result) = Self::work(
                    |store| Ok(store.retry_bootstrap_demand()),
                    FailureDisposition::Retrying,
                );
                {
                    // A pending retry cannot retain the Store after serving shuts down.
                    let Some(sender) = sender.upgrade() else {
                        return;
                    };
                    if sender.send(work).await.is_err() {
                        return;
                    }
                }
                if !matches!(result.await, Ok(Ok(true))) {
                    break;
                }
            }
        }
    }
    pub(crate) async fn stopped(&self) -> WorkerStopped {
        let mut stopped = self.worker_stopped.clone();
        let _ = stopped.wait_for(|stopped| *stopped).await;
        WorkerStopped
    }
    pub(crate) fn is_stopped(&self) -> bool {
        self.sender.is_closed()
    }
    pub(crate) fn funding_changes(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.funding_changes.clone()
    }
    pub(crate) fn funding_owner(
        &self,
    ) -> std::sync::Arc<tokio::sync::Mutex<super::funding::scheduler::Owner>> {
        self.funding_owner.clone()
    }
    /// All independently constructed payment owners for this store/group share
    /// the same gate, including while an accepted SQL job outlives its waiter.
    pub(crate) fn group_gate(&self, pool: &str) -> Result<std::sync::Arc<tokio::sync::Mutex<()>>> {
        let mut gates = self
            .group_gates
            .lock()
            .map_err(|_| anyhow::anyhow!("group gate registry poisoned"))?;
        Ok(gates.entry(pool.to_owned()).or_default().payment.clone())
    }
    /// Maintenance lifetime ownership is shared across separately constructed
    /// handles, but never holds the payment gate while acquiring network evidence.
    pub(crate) fn reconciliation_gate(
        &self,
        pool: &str,
    ) -> Result<std::sync::Arc<tokio::sync::Mutex<()>>> {
        let mut gates = self
            .group_gates
            .lock()
            .map_err(|_| anyhow::anyhow!("group gate registry poisoned"))?;
        Ok(gates
            .entry(pool.to_owned())
            .or_default()
            .reconciliation
            .clone())
    }
    /// Keep group ownership with an accepted store job even if its response
    /// waiter is cancelled. The caller may retain the same guard through signing
    /// and journal acknowledgement; no second lock is acquired here.
    pub(crate) async fn call_with_guard<T: Send + 'static>(
        &self,
        guard: std::sync::Arc<tokio::sync::OwnedMutexGuard<()>>,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |store| {
            let _guard = guard;
            f(store)
        })
        .await
    }
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call_with_disposition(FailureDisposition::Terminal, f)
            .await
    }

    pub(crate) async fn call_retrying<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call_with_disposition(FailureDisposition::Retrying, f)
            .await
    }

    async fn call_with_disposition<T: Send + 'static>(
        &self,
        disposition: FailureDisposition,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (work, recv) = Self::work(f, disposition);
        crate::limits::send_capacity(&self.sender, work, "store_queue_full", 32)
            .await
            .map_err(|_| WorkerStopped)?;
        recv.await.map_err(|_| WorkerStopped)?
    }
    pub(crate) fn call_blocking<T: Send + 'static>(
        &self,
        disposition: FailureDisposition,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (work, recv) = Self::work(f, disposition);
        self.sender.blocking_send(work).map_err(|_| WorkerStopped)?;
        recv.blocking_recv().map_err(|_| WorkerStopped)?
    }

    fn work<T: Send + 'static>(
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
        disposition: FailureDisposition,
    ) -> (Work, tokio::sync::oneshot::Receiver<Result<T>>) {
        let (send, recv) = tokio::sync::oneshot::channel();
        let work = Box::new(move |store: &mut Store| {
            let result = f(store).inspect_err(|error| {
                // Report contention even if the accepted command's reply
                // waiter disappeared; this never authorizes mutation retry.
                if database_busy(error) {
                    match disposition {
                        FailureDisposition::Terminal => tracing::warn!(
                            reason = "store_database_busy",
                            limit_ms = 5000,
                            setting = "hardcoded_store_busy_timeout",
                            action = "operation_failed",
                            "Store database contention prevented an operation"
                        ),
                        FailureDisposition::Retrying => tracing::debug!(
                            reason = "store_database_busy",
                            limit_ms = 5000,
                            setting = "hardcoded_store_busy_timeout",
                            action = "retrying",
                            "Wallet storage is busy; accepted work remains recorded and will retry"
                        ),
                    }
                }
            });
            let _ = send.send(result);
        }) as Work;
        (work, recv)
    }
}

pub(crate) struct PreparedPayment {
    pub id: String,
    pub wallet: String,
    pub address: String,
    pub key: Zeroizing<Vec<u8>>,
    pool: String,
    cost: U256,
    requirements_hash: String,
}
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdmissionExpired;
impl std::fmt::Display for AdmissionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "wallet_not_ready: unpublished authorization expired; this signature was not submitted",
        )
    }
}
impl std::error::Error for AdmissionExpired {}
pub(crate) struct Authorization {
    pub payer: String,
    pub payee: String,
    pub nonce: String,
    pub valid_after: u64,
    pub valid_before: u64,
}
impl Store {
    /// Check mode conflicts before changing any pool, then disable removed profiles.
    pub fn configure_profiles(
        &mut self,
        managed: &std::collections::BTreeSet<String>,
        statics: &std::collections::BTreeSet<String>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let names: Vec<String> = tx
            .prepare("SELECT name FROM pools")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for name in &names {
            ensure!(
                !statics.contains(name),
                "managed pool {name} cannot become static without explicit retirement"
            );
        }
        for name in names {
            if !managed.contains(&name) {
                tx.execute("UPDATE pools SET enabled=0 WHERE name=?1", [name])?;
            }
        }

        tx.commit()?;
        Ok(())
    }
    /// Query construction may rebuild derived chain projections from original
    /// attempts. It never reclaims a live signer's unsigned reservation.
    pub fn chain_query(&self, pool: &str) -> Result<super::base::ChainQuery> {
        self.chain_query_inner(pool, true)
    }
    /// Historical authorizations still reconcile, but retired balances cannot
    /// fund a payment and must not delay acquisition of active admission evidence.
    #[cfg(test)]
    pub(crate) fn payment_chain_query(&self, pool: &str) -> Result<super::base::ChainQuery> {
        self.chain_query_inner(pool, false)
    }
    fn chain_query_inner(
        &self,
        pool: &str,
        retired_balances: bool,
    ) -> Result<super::base::ChainQuery> {
        let wallets: Vec<(String,String)> = self
            .db
            .prepare("SELECT id,address FROM wallets WHERE pool_id=?1 AND (role!='RETIRED' OR (?2 AND EXISTS (SELECT 1 FROM payment_attempts a WHERE a.wallet_id=wallets.id AND a.state='POSSIBLY_SUBMITTED')))")?
            .query_map(params![pool, retired_balances], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let pending: Vec<super::base::PendingAuthorization> = self.db.prepare("SELECT a.id,a.wallet_id,a.payer,a.nonce,a.valid_before FROM payment_attempts a WHERE pool_id=?1 AND state='POSSIBLY_SUBMITTED'")?.query_map([pool], |r| Ok(super::base::PendingAuthorization { id:r.get(0)?,wallet:r.get(1)?,payer:r.get(2)?,nonce:r.get(3)?,valid_before:sql_u64(r,4)? }))?.collect::<rusqlite::Result<_>>()?;
        let captures = wallets
            .iter()
            .map(|(wallet, _)| wallet)
            .chain(pending.iter().map(|auth| &auth.wallet))
            .map(|wallet| Ok((wallet.clone(), self.capture_evidence(wallet)?)))
            .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
        Ok(super::base::ChainQuery {
            wallets,
            pending,
            captures,
        })
    }
    /// Ordinary retirement authority comes from the explicit tolerance, even
    /// while replenishment is paused. Qualification funding permits authorize
    /// allocation/preparation only; they confer no retirement mutation authority.
    fn automatic_retirement_allowed(&self) -> bool {
        self.funding_restriction != super::restriction::FundingRestriction::DenyNewFunding
            && self.funding_permits.is_none()
    }

    /// Capture a bounded explicit wallet or authorization page. Historical work
    /// carries no unrelated balance inventory or pool-wide chain dependency.
    pub(crate) fn scoped_chain_query(
        &self,
        pool: &str,
        wallets: Vec<String>,
        pending: Vec<super::base::PendingAuthorization>,
    ) -> Result<super::base::ChainQuery> {
        ensure!(
            wallets.len() <= history::PAGE_SIZE && pending.len() <= history::PAGE_SIZE,
            "evidence page exceeds resource bound"
        );
        let pending = self.pending_history(pool, pending)?;
        let wallets = wallets
            .into_iter()
            .map(|wallet| {
                let address: String = self.db.query_row(
                    "SELECT address FROM wallets WHERE id=?1 AND pool_id=?2",
                    params![wallet, pool],
                    |row| row.get(0),
                )?;
                address
                    .parse::<alloy_primitives::Address>()
                    .map_err(|_| super::base::evidence::EvidenceFailure::MalformedSupport)
                    .context(super::base::VerificationStage("stored wallet address"))?;
                Ok((wallet, address))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut captures = std::collections::BTreeMap::new();
        for (wallet, _) in &wallets {
            captures.insert(wallet.clone(), self.capture_evidence(wallet)?);
        }
        for auth in &pending {
            let wallet = &auth.wallet;
            let belongs: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM wallets WHERE id=?1 AND pool_id=?2)",
                params![wallet, pool],
                |r| r.get(0),
            )?;
            ensure!(belongs, "evidence wallet group mismatch");
            if !captures.contains_key(wallet) {
                captures.insert(wallet.clone(), self.capture_authorization(wallet)?);
            }
        }
        Ok(super::base::ChainQuery {
            wallets,
            pending,
            captures,
        })
    }

    pub fn publish_scoped_evidence(
        &mut self,
        pool: &str,
        view: super::base::ChainView,
    ) -> Result<()> {
        self.commit_scoped_view(pool, view, false, ScopedBalance::Available)
            .map(|_| ())
    }

    /// Return the effective committed evidence, which may supersede the incoming
    /// view with a compatible newer observation published by another caller.
    pub(crate) fn publish_scoped_view(
        &mut self,
        pool: &str,
        view: super::base::ChainView,
    ) -> Result<super::base::ChainView> {
        self.commit_scoped_view(pool, view, true, ScopedBalance::Available)
    }

    fn commit_scoped_view(
        &mut self,
        pool: &str,
        view: super::base::ChainView,
        retiring: bool,
        balance_mode: ScopedBalance,
    ) -> Result<super::base::ChainView> {
        let retirement_allowed = self.automatic_retirement_allowed();
        let prepared =
            self.prepare_scoped_evidence(Some(pool), view, retiring, retirement_allowed)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let depleted = apply_chain_view(
            &tx,
            pool,
            &prepared.view,
            self,
            balance_mode,
            retirement_allowed.then_some(&prepared.incompatible),
        )?;
        commit_chain_view(
            tx,
            pool,
            &prepared.view,
            &depleted,
            &mut self.retirement_work,
        )?;
        self.commit_evidence_cache(prepared.cache_updates);
        for wallet in &depleted.restored_payers {
            self.note_restored_payer(pool, wallet);
        }
        self.note_refill_balance_change(
            pool,
            depleted.reserve_became_ready,
            depleted.refill_balance_changed,
        );
        self.notify_capacity_changed(pool);
        Ok(prepared.view)
    }

    fn write_chain_balance(
        &self,
        tx: &Connection,
        wallet: &str,
        balance: U256,
        anchor: &super::base::Anchor,
    ) -> Result<()> {
        tx.execute(
            "UPDATE wallets SET balance=?1,block_hash=?2,block_height=?3 WHERE id=?4",
            params![
                balance.to_string(),
                anchor.hash,
                i64::try_from(anchor.height)?,
                wallet,
            ],
        )?;
        Ok(())
    }

    /// Bind an operation's network identity before calculation; bindings are immutable.
    pub fn bind_operation_recipient(&mut self, operation: &str, recipient: &str) -> Result<()> {
        let address: alloy_primitives::Address = recipient.parse()?;
        let recipient = address.to_string();
        self.db.execute(
            "INSERT INTO operation_network(operation_id,recipient) VALUES (?1,?2) ON CONFLICT(operation_id) DO UPDATE SET recipient=COALESCE(recipient,excluded.recipient)",
            params![operation, recipient],
        )?;
        let saved: String = self.db.query_row(
            "SELECT recipient FROM operation_network WHERE operation_id=?1",
            [operation],
            |r| r.get(0),
        )?;
        ensure!(saved == recipient, "network_identity_conflict");
        Ok(())
    }
    pub fn operation_recipient(&self, operation: &str) -> Result<Option<String>> {
        let rows = self.db.prepare("SELECT recipient FROM operation_network WHERE operation_id=?1 AND recipient IS NOT NULL UNION SELECT w.address FROM funding_progress p JOIN funding_jobs j ON j.id=p.job_id JOIN wallets w ON w.id=j.wallet_id WHERE p.operation_id=?1 UNION SELECT w.address FROM funding_recovery p JOIN funding_jobs j ON j.id=p.job_id JOIN wallets w ON w.id=j.wallet_id WHERE p.operation_id=?1")?.query_map([operation], |r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut address = None;
        for row in rows {
            let parsed: alloy_primitives::Address = row.parse()?;
            ensure!(
                address.is_none_or(|previous| previous == parsed),
                "network_identity_conflict"
            );
            address = Some(parsed);
        }
        Ok(address.map(|a| a.to_string()))
    }
    #[cfg(test)]
    pub(crate) fn payment_candidate(
        &self,
        pool: &str,
    ) -> Result<super::manager::PaymentCandidateHandle> {
        let wallet = capacity::default_identity(&self.db, pool)?
            .map(|(wallet, _)| wallet)
            .context(AdmissionError::WalletNotReady(
                "funded payment identity unavailable",
            ))?;
        self.db
            .query_row(
                "SELECT address FROM wallets WHERE id=?1 AND pool_id=?2",
                params![wallet, pool],
                |r| {
                    Ok(super::manager::PaymentCandidateHandle {
                        wallet: wallet.clone(),
                        address: r.get(0)?,
                    })
                },
            )
            .map_err(Into::into)
    }
    pub(crate) fn prepare_advisory_payment(
        &self,
        pool: &str,
        cost: U256,
        requirements_hash: &str,
        expected: &super::manager::PaymentCandidateHandle,
    ) -> Result<PreparedPayment> {
        let ownership = capacity::payment_ownership(&self.db, pool, &expected.wallet)?.context(
            AdmissionError::WalletNotReady("payment wallet no longer eligible"),
        )?;
        ensure!(
            cost > U256::ZERO && cost <= ownership.payment_limit,
            AdmissionError::PriceLimit("payment exceeds configured API payment ceiling")
        );
        let address: String = self.db.query_row(
            "SELECT address FROM wallets WHERE id=?1 AND pool_id=?2",
            params![expected.wallet, pool],
            |r| r.get(0),
        )?;
        ensure!(address == expected.address, AdmissionError::PayerChanged);
        Ok(PreparedPayment {
            id: Uuid::new_v4().to_string(),
            pool: pool.into(),
            cost,
            requirements_hash: requirements_hash.into(),
            wallet: expected.wallet.clone(),
            address,
            key: self.wallet_secret(pool, &expected.wallet)?,
        })
    }
    pub(crate) fn journal_authorization(
        &mut self,
        admission: &PreparedPayment,
        auth: Authorization,
        qualification: Option<&crate::qualification::PaymentContext>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ownership = capacity::payment_ownership(&tx, &admission.pool, &admission.wallet)?
            .context(AdmissionError::WalletNotReady(
                "payment wallet no longer eligible",
            ))?;
        let (address, estimate): (String, Option<String>) = tx.query_row(
            "SELECT address,balance FROM wallets WHERE id=?1 AND pool_id=?2",
            params![admission.wallet, admission.pool],
            |r| Ok((r.get(0)?, r.get_ref(1)?.as_str().ok().map(str::to_owned))),
        )?;
        ensure!(address == admission.address, AdmissionError::PayerChanged);
        ensure!(
            admission.cost > U256::ZERO && admission.cost <= ownership.payment_limit,
            AdmissionError::PriceLimit("payment exceeds configured API payment ceiling")
        );
        ensure!(
            auth.valid_before > auth.valid_after && auth.payer == admission.address,
            "invalid authorization interval"
        );
        let clock = super::base::now()?;
        ensure!(auth.valid_after <= clock, "authorization not yet valid");
        ensure!(clock < auth.valid_before, AdmissionExpired);
        // Preserve legacy report metadata without using it as admission authority.
        tx.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state,payer,payee,nonce,valid_after,valid_before,reconciliation_sequence) VALUES (?1,?2,?3,(SELECT generation FROM pools WHERE id=?2),?4,?5,'POSSIBLY_SUBMITTED',?6,?7,?8,?9,?10,?11)",params![admission.id,admission.pool,admission.wallet,admission.cost.to_string(),admission.requirements_hash,auth.payer,auth.payee,auth.nonce,i64::try_from(auth.valid_after)?,i64::try_from(auth.valid_before)?,evidence::next_sequence(&tx)?])?;
        // Advisory data can change concurrently or be unavailable. Debit the
        // value present in this transaction exactly once, with the new journal row.
        let estimate = estimate.as_deref().and_then(|value| amount(value).ok());
        if let Some(balance) = estimate {
            tx.execute(
                "UPDATE wallets SET balance=?2 WHERE id=?1",
                params![
                    admission.wallet,
                    balance.saturating_sub(admission.cost).to_string()
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO payment_admission_evidence(attempt_id,balance,payer_role,reserve_slot,claim_generation) VALUES (?1,?2,?3,?4,?5)",
            params![admission.id,estimate.map(|v| v.to_string()),ownership.role,ownership.slot,ownership.claim_generation])?;
        let promoted =
            capacity::consume_reserve(&tx, &admission.pool, &admission.wallet)?.is_some();
        if let Some(context) = qualification {
            // The separate qualification journal claims this case before the
            // financial commit can dispatch. A crash between databases keeps
            // the case charged, never grants permission to retry it.
            let qualification_deadline = context.record(&qualification::payment_evidence(
                StoreSnapshot::verified(&tx, self.network, ExpectedIdentity::MustMatch(&self.id))?,
                &admission.id,
            )?)?;
            let clock = super::base::now()?;
            ensure!(
                clock < auth.valid_before && clock < u64::try_from(qualification_deadline)?,
                AdmissionError::WalletNotReady(
                    "qualified payment authority expired before commit; no submission"
                )
            );
        }
        tx.commit()?;
        if promoted {
            self.note_restored_payer(&admission.pool, &admission.wallet);
            self.active_insufficient_funds.remove(&admission.pool);
        }
        if promoted || ownership.role == "ACTIVE" {
            self.funding_changes.notify_one();
        }
        Ok(())
    }
}

fn sql_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    row.get::<_, i64>(index)?.try_into().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(e),
        )
    })
}

// Preserve raw journals for reconciliation. Only current disposition queries
// mask an expiry after confirmation, including on read-only schema 23.
const EFFECTIVE_EXPIRY: &str = "(SELECT e.id,e.revision FROM expired_operations e
    WHERE NOT EXISTS (SELECT 1 FROM treasury_operations t
                      WHERE t.id=e.id AND t.submission='CONFIRMED'))";
// Superseded attempts still need polling after a later confirmation, even
// before reconciliation moves the original expiry into history.
const EXPIRY_EVIDENCE: &str = "(SELECT id FROM expired_operations
    UNION ALL SELECT id FROM source_disposition_history WHERE submission='EXPIRED')";

/// Conservative read-only disclosure projection. Invalid local sequencing data
/// can withhold first-send authority, but cannot veto canonical observation.
fn observation_disclosure(
    row: &rusqlite::Row<'_>,
    status: usize,
    count: usize,
    present: bool,
    expired: bool,
) -> rusqlite::Result<(Option<String>, i64)> {
    use rusqlite::types::ValueRef;
    let raw_status = row.get_ref(status)?;
    let raw_count = row.get_ref(count)?;
    if !present {
        return Ok((None, 0));
    }
    let status = match raw_status {
        ValueRef::Text(value) => std::str::from_utf8(value).ok(),
        _ => None,
    }
    .filter(|value| {
        matches!(
            *value,
            "PREPARED" | "BROADCAST_REQUESTED" | "BROADCAST" | "UNKNOWN" | "CONFIRMED" | "EXPIRED"
        )
    });
    let count = match raw_count {
        ValueRef::Integer(value) if value >= 0 => Some(value),
        _ => None,
    };
    // Disclosure comes from the native sequence. An expiry proof closes future
    // inclusion without proving the original was ever disclosed.
    let canonical = matches!(status, Some("CONFIRMED" | "EXPIRED"));
    let valid = status.is_some() && count.is_some();
    let status = if valid || canonical {
        status.unwrap()
    } else {
        "UNKNOWN"
    };
    let count = count.unwrap_or(1);
    Ok((
        Some(if expired { "EXPIRED" } else { status }.into()),
        if status == "PREPARED" && valid {
            count
        } else {
            count.max(1)
        },
    ))
}

impl Store {
    /// Signed identity and expiry are projections, not separate authority. Read
    /// them from the authenticated original before scheduling or disclosure.
    fn decoded_operation_facts(&self, id: &str, saved: &str) -> Result<TransactionFacts> {
        let transaction = self.signed_source(id)?;
        let mut facts: serde_json::Value =
            crate::strict_json::from_str(saved).context(scheduling::FundingDecodeFailure)?;
        let fields = facts
            .as_object_mut()
            .context("operation facts must be an object")
            .context(scheduling::FundingDecodeFailure)?;
        fields.insert("txid".into(), transaction.txid().to_string().into());
        fields.insert(
            "expiry_height".into(),
            u32::from(transaction.expiry_height()).into(),
        );
        crate::config_io::decode_json(&facts).context(scheduling::FundingDecodeFailure)
    }

    pub(crate) fn operation_facts(
        &self,
        id: &str,
    ) -> Result<Option<super::transaction::TransactionFacts>> {
        let facts: Option<String> = self
            .db
            .query_row(
                "SELECT facts FROM treasury_operations WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        facts
            .map(|facts| self.decoded_operation_facts(id, &facts))
            .transpose()
    }

    pub(crate) fn source_observation(&self, id: &str) -> Result<Option<(String, i64)>> {
        Ok(self.db.query_row(
            &format!("SELECT submission,attempts,EXISTS(SELECT 1 FROM {EFFECTIVE_EXPIRY} e WHERE e.id=o.id) FROM treasury_operations o WHERE id=?1"),
            [id],
            |row| observation_disclosure(row, 0, 1, true, row.get(2)?),
        ).optional()?.map(|(submission, attempts)| {
            (submission.unwrap_or_else(|| "UNKNOWN".into()), attempts)
        }))
    }

    pub(crate) fn advisory_source_deadline(&self, id: &str) -> Result<Option<u64>> {
        match self.managed_source_quote(id) {
            Ok(Some(quote)) => return Ok(Some(quote.deadline)),
            Err(error) if scheduling::is_local_funding_error(&error) => return Ok(None),
            Err(error) => return Err(error),
            Ok(None) => {}
        }
        let saved: Option<String> = self
            .db
            .query_row(
                "SELECT facts FROM treasury_operations WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(saved
            .and_then(|saved| crate::strict_json::value_str(&saved).ok())
            .and_then(|facts| facts["deadline"].as_u64()))
    }

    pub(crate) fn signed_expiry_height(&self, id: &str) -> Result<u32> {
        Ok(self.signed_source(id)?.expiry_height().into())
    }

    fn signed_source(&self, id: &str) -> Result<zcash_primitives::transaction::Transaction> {
        crate::treasury::submission::decode(&self.prepared_bytes(id)?)
            .context(preparation::SourceRecordDamage)
    }

    #[cfg(test)]
    pub(crate) fn observation_operation(&self, id: &str) -> Result<OperationStatus> {
        let (facts, (submission, attempts)) = self.db.query_row(
            &format!("SELECT facts,submission,attempts,EXISTS(SELECT 1 FROM {EFFECTIVE_EXPIRY} e WHERE e.id=o.id) FROM treasury_operations o WHERE id=?1"),
            [id], |row| Ok((row.get::<_,String>(0)?, observation_disclosure(row,1,2,true,row.get(3)?)?)),
        ).optional()?.context("operation metadata missing")?;
        Ok(OperationStatus {
            operation_id: id.into(),
            facts: self.decoded_operation_facts(id, &facts)?,
            submission: submission.unwrap_or_else(|| "UNKNOWN".into()),
            attempts,
        })
    }

    pub fn operation(&self, id: &str) -> Result<OperationStatus> {
        let (facts, submission, attempts, expired): (String, String, i64, bool) = self
            .db
            .query_row(
                &format!("SELECT facts,submission,attempts,EXISTS(SELECT 1 FROM {EFFECTIVE_EXPIRY} e WHERE e.id=o.id) FROM treasury_operations o WHERE id=?1"),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .context("operation metadata missing")?;
        ensure!(attempts >= 0, "invalid source disclosure count");
        ensure!(
            matches!(
                submission.as_str(),
                "PREPARED"
                    | "BROADCAST_REQUESTED"
                    | "BROADCAST"
                    | "UNKNOWN"
                    | "CONFIRMED"
                    | "EXPIRED"
            ),
            "invalid source disclosure status"
        );
        let submission = if expired {
            "EXPIRED".into()
        } else {
            submission
        };
        Ok(OperationStatus {
            operation_id: id.to_owned(),
            facts: self.decoded_operation_facts(id, &facts)?,
            submission,
            attempts,
        })
    }
    pub fn abandon_unprepared(&mut self, id: &str) -> Result<()> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(!exists, "cannot abandon prepared transaction");
        let accepted:bool=self.db.query_row("SELECT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL)",[id],|r|r.get(0))?;
        ensure!(
            !accepted,
            "accepted calculation requires recovery; cannot abandon input owner"
        );
        Ok(())
    }
    /// The network request may occur only after this returns successfully.
    pub fn request_broadcast(
        &mut self,
        id: &str,
        now: u64,
        height: u64,
        retry: bool,
    ) -> Result<i64> {
        ensure!(
            self.source_observation(id)?
                .is_some_and(|(_, attempts)| attempts > 0)
                || self.superseded_funding_sources(id, "")?.is_empty(),
            "replacement requires the treasury's canonical source check"
        );
        self.request_broadcast_checked(id, now, height, retry)
    }

    pub(crate) fn request_broadcast_checked(
        &mut self,
        id: &str,
        now: u64,
        height: u64,
        retry: bool,
    ) -> Result<i64> {
        ensure!(self.operation_pending(id)?, "transaction is not pending");
        ensure!(
            !self.funding_evidence().provider_succeeded(&self.db, id)?
                && !self.direct_source_succeeded(id)?,
            "swap already succeeded; source submission is closed"
        );
        let mut operation = self.operation(id)?;
        ensure!(
            operation.attempts > 0 || !self.funding_evidence().claim_succeeded(&self.db, id)?,
            "initial funding claim already fulfilled; first source disclosure is closed"
        );
        ensure!(
            operation.attempts > 0 || operation.submission == "PREPARED",
            "source disclosure history uncertain; observe original transaction"
        );
        ensure!(
            retry || !self.source_previously_closed(id)?,
            "explicit_rebroadcast_required"
        );
        self.bind_source_deadline(id, &mut operation.facts, operation.attempts == 0)?;
        operation
            .facts
            .require_protocol_validity(|| Ok(now), height)?;
        ensure!(
            retry || operation.attempts == 0,
            "explicit_rebroadcast_required"
        );
        if operation.attempts == 0 {
            self.require_operation_source_policy(id, "source_submission")?;
            if let Some(job) = funding::operation_job(&self.db, id)? {
                let current: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM funding_progress WHERE operation_id=?1 AND job_id=?2)",
                    params![id,job], |row| row.get(0),
                )?;
                ensure!(
                    current,
                    "archived funding attempt cannot start source submission"
                );
                ensure!(
                    !reserve_replacement::job_released(&self.db, &job)?,
                    "released funding job cannot start source submission"
                );
                ensure!(
                    self.bootstrap_job_selected(&job)?,
                    bootstrap::BootstrapFundingPaused
                );
                self.check_job_permit(&job)?;
                ensure!(
                    capacity::funding_claim_present(&self.db, &job)?,
                    "initial funding claim consumed or disabled"
                );
            } else {
                ensure!(
                    self.funding_permits.is_none(),
                    "qualification_funding_denied: operation lacks a current funding job"
                );
                if let Some(pool) = self.preparation_intent(id)?.pool {
                    let enabled: bool = self.db.query_row(
                        "SELECT enabled FROM pools WHERE id=?1",
                        [pool],
                        |r| r.get(0),
                    )?;
                    ensure!(enabled, "pool disabled");
                }
            }
        }
        let attempt = operation
            .attempts
            .checked_add(1)
            .context("attempt overflow")?;
        let tx = self.db.transaction()?;
        tx.execute("UPDATE treasury_operations SET submission='BROADCAST_REQUESTED',attempts=?1 WHERE id=?2", params![attempt,id])?;
        let managed = health::broadcast_started(&tx, id, now)?;
        tx.commit()?;
        if managed && attempt == 1 {
            self.funding_changes.notify_one();
        }
        Ok(attempt)
    }
    pub fn broadcast_result(&mut self, id: &str, attempt: i64, accepted: bool) -> Result<()> {
        ensure!(self.db.execute("UPDATE treasury_operations SET submission=?1 WHERE id=?2 AND attempts=?3 AND submission='BROADCAST_REQUESTED'", params![if accepted {"BROADCAST"} else {"UNKNOWN"},id,attempt])? == 1, "submission_attempt_conflict");
        Ok(())
    }
}

#[derive(Default)]
struct ChainPublication {
    depleted: Vec<String>,
    restored_payers: Vec<String>,
    refill_balance_changed: bool,
    reserve_became_ready: bool,
    retired_remainders: Vec<(String, U256, U256, U256)>,
}

/// Emit depletion only after reconciliation has durably committed. Reservations
/// and unfunded allocations do not constitute a confirmed balance transition.
fn commit_chain_view(
    tx: rusqlite::Transaction<'_>,
    pool: &str,
    view: &super::base::ChainView,
    depleted: &ChainPublication,
    retirement_work: &mut std::collections::BTreeMap<String, retirement::Demand>,
) -> Result<()> {
    tx.commit()?;
    // Irreversible retirement needs no completed-demand marker. Remove only
    // committed transitions, including publication outside the maintenance owner.
    for (wallet, _, _, _) in &depleted.retired_remainders {
        retirement_work.remove(wallet);
    }
    for wallet in &depleted.depleted {
        tracing::debug!(
            category = "evm_wallet_depleted",
            pool,
            wallet,
            block_height = view.anchor.height,
            balance_atomic = 0,
            "EVM wallet observed USDC balance reached zero; saved estimate updated"
        );
    }
    for (wallet, confirmed, latest, tolerance) in &depleted.retired_remainders {
        tracing::info!(reason="automatic_retirement", pool, wallet, confirmed_atomic=%confirmed, latest_atomic=%latest, remainder_atomic=%confirmed.max(latest), tolerance_atomic=%tolerance, "Retained wallet retired; remaining USDC stays owned at its address and keys remain available");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ScopedBalance {
    Available,
    Latest,
}

fn apply_chain_view(
    tx: &Connection,
    pool: &str,
    view: &super::base::ChainView,
    store: &Store,
    balance_mode: ScopedBalance,
    retirement: Option<&std::collections::BTreeSet<String>>,
) -> Result<ChainPublication> {
    apply_chain_resolutions(tx, pool, view, store.evidence_namespace)?;
    publish_chain_balances(tx, pool, view, store, balance_mode, retirement)
}

fn apply_chain_resolutions(
    tx: &Connection,
    pool: &str,
    view: &super::base::ChainView,
    namespace: Uuid,
) -> Result<()> {
    ensure!(
        view.resolution_certificates.len() == view.resolutions.len(),
        "missing verified evidence certificates"
    );
    ensure!(
        view.released.len() == view.resolutions.len()
            && view
                .released
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == view.released.len()
            && view
                .released
                .iter()
                .all(|id| view.resolutions.contains_key(id)),
        "authorization release lacks complete canonical resolution evidence"
    );
    for id in &view.released {
        let resolution = &view.resolutions[id];
        let anchor = resolution.anchor.as_ref().unwrap_or(&view.anchor);
        ensure!(
            anchor.height <= view.anchor.height,
            "authorization evidence is newer than admission view"
        );
        let outcome = match resolution.outcome {
            super::base::AuthorizationOutcome::Used => "USED",
            super::base::AuthorizationOutcome::ExpiredUnused => "EXPIRED_UNUSED",
        };
        let certificate = view
            .resolution_certificates
            .get(id)
            .context("missing verified resolution certificate")?;
        ensure!(
            certificate.anchor() == anchor
                && certificate.outcome() == &resolution.outcome
                && certificate.block_time() == resolution.block_time,
            "resolution_certificate_binding_mismatch"
        );
        let support = evidence::check_resolution(tx, namespace, certificate)?;
        let changed = tx.execute("UPDATE payment_attempts SET state='RESOLVED' WHERE id=?1 AND pool_id=?2 AND state='POSSIBLY_SUBMITTED'",params![id,pool])?;
        if changed == 1 {
            let wallet: String = tx.query_row(
                "SELECT wallet_id FROM payment_attempts WHERE id=?1",
                [id],
                |row| row.get(0),
            )?;
            tx.execute("INSERT INTO payment_resolutions(attempt_id,outcome,height,hash,block_time,support) VALUES(?1,?2,?3,?4,?5,?6)",
                params![id,outcome,i64::try_from(anchor.height)?,anchor.hash,i64::try_from(resolution.block_time)?,support])?;
            evidence::advance_checkpoint(tx, &wallet, anchor, outcome == "USED")?;
        }
    }
    Ok(())
}

fn publish_chain_balances(
    tx: &Connection,
    pool: &str,
    view: &super::base::ChainView,
    store: &Store,
    balance_mode: ScopedBalance,
    retirement: Option<&std::collections::BTreeSet<String>>,
) -> Result<ChainPublication> {
    let mut depleted = ChainPublication::default();
    let track_restoration = store.has_group_health_incident(pool);
    for (id, balance) in &view.balances {
        let support =
            evidence::check_balance(tx, store.evidence_namespace, &view.balance_certificates[id])?;
        let observation = &support.observation;
        let advisory = match balance_mode {
            ScopedBalance::Available => *balance,
            ScopedBalance::Latest => observation.latest.amount,
        };
        let (role, previous) = tx.query_row(
            "SELECT role,balance FROM wallets WHERE pool_id=?1 AND id=?2",
            params![pool, id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    balances::advisory_balance(row, 1)?,
                ))
            },
        )?;
        depleted.refill_balance_changed |=
            matches!(role.as_str(), "ACTIVE" | "READY") && previous != Some(advisory);
        if track_restoration && balances::positive_capacity_restored(&role, previous, advisory) {
            depleted.restored_payers.push(id.clone());
        }
        if advisory == U256::ZERO && previous.is_some_and(|value| value > U256::ZERO) {
            depleted.depleted.push(id.clone());
        }
        store.write_chain_balance(tx, id, advisory, &observation.confirmed.anchor)?;
        if funding::publish_observed_credit(
            tx,
            id,
            support.observation.available(),
            &store.funding_changes,
        )? {
            depleted.refill_balance_changed = true;
            let address: Option<String> = tx
                .query_row("SELECT address FROM wallets WHERE id=?1", [id], |row| {
                    Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
                })
                .optional()?
                .flatten();
            if store.usable_managed_signer(pool, id, address.as_deref())? {
                depleted.reserve_became_ready = true;
            }
        }
        if let Some(incompatible) = retirement
            && !incompatible.contains(id)
            && capacity::retire_with_verified_delivery(
                tx,
                pool,
                id,
                &support,
                super::base::now()?,
                || store.wallet_retirement_delivery_pending(id),
            )?
        {
            let tolerance: String = tx.query_row(
                "SELECT retirement_tolerance FROM pools WHERE id=?1",
                [pool],
                |r| r.get(0),
            )?;
            depleted.retired_remainders.push((
                id.clone(),
                support.observation.confirmed.amount,
                support.observation.latest.amount,
                amount(&tolerance)?,
            ));
        }
    }
    Ok(depleted)
}

#[cfg(test)]
#[path = "../../tests/support/store_integrity.rs"]
mod integrity_tests;

#[cfg(all(test, unix))]
#[path = "../../tests/support/store_filesystem.rs"]
mod filesystem_tests;

#[cfg(test)]
#[path = "../../tests/support/funding_restriction.rs"]
mod funding_restriction_tests;
