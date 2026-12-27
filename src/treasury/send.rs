//! Serialized, calculate-only deposit preparation and durable submission control.
#[cfg(all(test, feature = "zcash-testutils"))]
mod proving_tests;
use super::{SyncPhase, Treasury, TreasuryObservationDemand, TreasurySyncReason, prover};
use crate::rotation::{
    base::now,
    store::preparation::InputExclusions,
    transaction::{
        BroadcastTransaction, PrepareRequest, PreparedTransaction, SubmissionOutcome,
        TransactionFacts, TransactionPresence, TransactionSubmission,
    },
};
use anyhow::{Context, Result, ensure};
use pepper_sync::wallet::{OutgoingNoteInterface, TransactionRecord};
use zcash_client_backend::{
    data_api::{
        AccountMeta, ChangeReceivers, InputSource, NoteFilter, ReceivedNotes, TargetValue,
        WalletRead,
        locking::LockFilter,
        wallet::{
            ConfirmationsPolicy, TargetHeight,
            input_selection::{GreedyInputSelector, InputSelector, SpendPolicy},
        },
    },
    wallet::{Note, ReceivedNote},
    zip321::TransactionRequest,
};
use zcash_keys::address::Address;
use zcash_protocol::value::Zatoshis;
use zcash_protocol::{ShieldedPool, TxId, consensus::BlockHeight};
use zingolib::wallet::{
    LightWallet,
    error::{ProposeSendError, WalletError},
    output::OutputRef,
};

pub(super) type DepositProposal = zcash_client_backend::proposal::Proposal<
    zcash_primitives::transaction::fees::zip317::FeeRule,
    zingolib::wallet::output::OutputRef,
>;

/// Native transfers use only the exact shielded receivers encoded by the caller.
pub(crate) fn native_recipient(
    chain: &zingolib::config::ChainType,
    encoded: &str,
) -> Result<Address> {
    let address = Address::decode(chain, encoded).context("invalid native Zcash recipient")?;
    ensure!(
        matches!(&address, Address::Unified(ua)
        if ua.transparent().is_none() && ua.orchard().is_some()),
        "native Zcash recipient requires a shielded-only unified address with an Orchard receiver for Ironwood delivery"
    );
    Ok(address)
}

fn validate_native_outputs(
    record: &TransactionRecord,
    recipient: &Address,
    amount: u64,
) -> Result<()> {
    ensure!(
        record
            .outgoing_sapling_notes()
            .iter()
            .all(|note| note.value() == 0)
            && record
                .outgoing_orchard_notes()
                .iter()
                .all(|note| note.value() == 0),
        "native Zcash delivery requires Ironwood outputs"
    );
    let Address::Unified(address) = recipient else {
        anyhow::bail!("native Zcash recipient requires a unified address");
    };
    let receiver = address
        .orchard()
        .context("native Zcash recipient lacks an Ironwood-compatible receiver")?;
    // Sender encrypts the payment with an OVK and leaves implicit change without
    // OVK encryption. Equal incoming self-payment/change notes remain one payment.
    let mut outputs = record
        .outgoing_ironwood_notes()
        .iter()
        .filter(|note| note.value() > 0);
    let output = outputs
        .next()
        .context("calculated native Ironwood payment missing")?;
    ensure!(
        output.recipient() == *receiver && output.value() == amount && outputs.next().is_none(),
        "calculated native recipient, amount or output count mismatch"
    );
    Ok(())
}

fn validate_calculated_payment(
    record: &TransactionRecord,
    recipient: &Address,
    amount: Zatoshis,
    fee: u64,
) -> Result<()> {
    let transaction = record.transaction();
    ensure!(
        transaction.sapling_bundle().is_none() && transaction.orchard_bundle().is_none(),
        "new source transactions require Ironwood-only shielded bundles"
    );
    let transparent_principal = match recipient {
        Address::Transparent(receiver) => {
            let transparent = transaction
                .transparent_bundle()
                .context("deposit output missing")?;
            ensure!(
                transparent.vin().is_empty()
                    && transparent.pq_inputs().is_empty()
                    && transparent.pq_outputs().is_empty()
                    && transparent.vout().len() == 1,
                "unexpected transparent inputs or outputs"
            );
            let output = &transparent.vout()[0];
            ensure!(
                output.value() == amount && *output.script_pubkey() == receiver.script().into(),
                "calculated recipient or amount mismatch"
            );
            amount.into_u64()
        }
        _ => {
            ensure!(
                transaction
                    .transparent_bundle()
                    .is_none_or(|bundle| bundle.is_empty()),
                "native send contains transparent inputs or outputs"
            );
            validate_native_outputs(record, recipient, amount.into_u64())?;
            0
        }
    };
    let shielded_value = i64::from(
        *transaction
            .ironwood_bundle()
            .context("Ironwood source bundle missing")?
            .value_balance(),
    );
    ensure!(
        shielded_value.checked_sub(i64::try_from(transparent_principal)?)
            == Some(i64::try_from(fee)?),
        "calculated fee mismatch"
    );
    Ok(())
}

pub(super) struct ExcludingInputSource<'a> {
    pub(super) wallet: &'a LightWallet,
    pub(super) exclusions: &'a InputExclusions,
}

impl ExcludingInputSource<'_> {
    fn merged_exclusions(&self, exclude: &[OutputRef]) -> Vec<OutputRef> {
        exclude
            .iter()
            .chain(&self.exclusions.notes)
            .copied()
            .collect()
    }
}

impl InputSource for ExcludingInputSource<'_> {
    type Error = WalletError;
    type AccountId = zip32::AccountId;
    type NoteRef = OutputRef;

    fn get_spendable_note(
        &self,
        txid: &TxId,
        protocol: ShieldedPool,
        index: u32,
        target_height: TargetHeight,
        lock_filter: LockFilter<'_>,
    ) -> std::result::Result<Option<ReceivedNote<OutputRef, Note>>, WalletError> {
        Ok(self
            .wallet
            .get_spendable_note(txid, protocol, index, target_height, lock_filter)?
            .filter(|note| !self.exclusions.notes.contains(note.internal_note_id())))
    }

    fn anchor_computable(
        &self,
        protocol: ShieldedPool,
        height: BlockHeight,
    ) -> std::result::Result<bool, WalletError> {
        self.wallet.anchor_computable(protocol, height)
    }

    fn select_spendable_notes(
        &self,
        account: zip32::AccountId,
        target: TargetValue,
        sources: &[ShieldedPool],
        target_height: TargetHeight,
        confirmations: ConfirmationsPolicy,
        exclude: &[OutputRef],
        lock_filter: LockFilter<'_>,
    ) -> std::result::Result<ReceivedNotes<OutputRef>, WalletError> {
        let exclude = self.merged_exclusions(exclude);
        self.wallet.select_spendable_notes(
            account,
            target,
            sources,
            target_height,
            confirmations,
            &exclude,
            lock_filter,
        )
    }

    fn select_unspent_notes(
        &self,
        account: zip32::AccountId,
        sources: &[ShieldedPool],
        target_height: TargetHeight,
        exclude: &[OutputRef],
        lock_filter: LockFilter<'_>,
    ) -> std::result::Result<ReceivedNotes<OutputRef>, WalletError> {
        let exclude = self.merged_exclusions(exclude);
        self.wallet
            .select_unspent_notes(account, sources, target_height, &exclude, lock_filter)
    }

    fn get_change_receivers(
        &self,
        account: zip32::AccountId,
    ) -> std::result::Result<ChangeReceivers, WalletError> {
        self.wallet.get_change_receivers(account)
    }

    fn get_account_metadata(
        &self,
        account: zip32::AccountId,
        selector: &NoteFilter,
        target_height: TargetHeight,
        exclude: &[OutputRef],
        lock_filter: LockFilter<'_>,
    ) -> std::result::Result<AccountMeta, WalletError> {
        let exclude = self.merged_exclusions(exclude);
        self.wallet
            .get_account_metadata(account, selector, target_height, &exclude, lock_filter)
    }
}

pub(super) fn source_confirmations(wallet: &LightWallet) -> ConfirmationsPolicy {
    ConfirmationsPolicy::new_symmetrical(wallet.wallet_settings.min_confirmations, false)
}

pub(super) fn source_proposal(
    wallet: &LightWallet,
    request: TransactionRequest,
    exclusions: &InputExclusions,
) -> std::result::Result<DepositProposal, ProposeSendError> {
    use zcash_client_backend::{
        data_api::error::Error,
        fees::{DustAction, DustOutputPolicy},
        proposal::MaxTransactionSize,
    };
    let chain = wallet.chain_type();
    let confirmations = source_confirmations(wallet);
    let (target, anchor) = wallet
        .get_target_and_anchor_heights(confirmations.trusted())
        .map_err(|error| ProposeSendError::Proposal(Box::new(Error::DataSource(error))))?
        .ok_or_else(|| ProposeSendError::Proposal(Box::new(Error::ScanRequired)))?;
    let migration = wallet.pool_migration_params(&chain);
    let inputs = ExcludingInputSource { wallet, exclusions };
    let strategy = zcash_client_backend::fees::zip317::SingleOutputChangeStrategy::new(
        zcash_primitives::transaction::fees::zip317::FeeRule::standard(),
        Some(zcash_protocol::memo::MemoBytes::empty()),
        ShieldedPool::Ironwood,
        DustOutputPolicy::new(DustAction::AllowDustChange, None),
    );
    // An Ironwood-only policy cannot use the transfer helper's Orchard
    // migration proposal. Retain its ordinary selection and size checks.
    let proposal = GreedyInputSelector::new()
        .propose_transaction(
            &chain,
            &inputs,
            target,
            anchor,
            &migration,
            confirmations,
            zip32::AccountId::ZERO,
            request,
            &strategy,
            &SpendPolicy::shielded_pools([ShieldedPool::Ironwood]),
            None,
            MaxTransactionSize::ZIP_273_DEFAULT,
        )
        .map_err(|error| ProposeSendError::Proposal(Box::new(error.into())))?;
    proposal
        .check_transaction_size(&chain, MaxTransactionSize::ZIP_273_DEFAULT)
        .map_err(|error| ProposeSendError::Proposal(Box::new(error.into())))?;
    Ok(proposal.with_proposed_version(None))
}

fn calculate_deposit(
    wallet: &mut zingolib::wallet::LightWallet,
    proposal: &DepositProposal,
) -> Result<Vec<zcash_protocol::TxId>> {
    let chain = wallet.chain_type();
    let usk: zcash_keys::keys::UnifiedSpendingKey = wallet
        .unified_key_store
        .get(&zip32::AccountId::ZERO)
        .context("missing treasury account")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("treasury spend key unavailable"))?;
    zcash_client_backend::data_api::wallet::create_proposed_transactions::<
        _,
        _,
        std::convert::Infallible,
        _,
        std::convert::Infallible,
        _,
    >(
        wallet,
        &chain,
        &zcash_client_backend::util::SystemClock,
        &mut zingolib::utils::system_rng(),
        &prover::UNSUPPORTED_SAPLING,
        &prover::UNSUPPORTED_SAPLING,
        &zcash_client_backend::data_api::wallet::SpendingKeys::new(usk),
        zcash_client_backend::wallet::OvkPolicy::Sender,
        proposal,
        Some(zingolib::wallet::expiry::tx_expiry_height(
            &chain,
            proposal.min_target_height().into(),
        )),
    )
    .map(|ids| ids.into_iter().collect())
    .map_err(|_| anyhow::anyhow!("treasury calculation failed"))
}

impl Treasury {
    /// Check permission and capture input ownership before calculation.
    /// Return after committing the snapshot and signed bytes without broadcasting.
    pub async fn prepare(&mut self, request: PrepareRequest) -> Result<PreparedTransaction> {
        self.prepare_with_observation(request, None).await
    }

    pub(super) async fn source_work_fulfilled(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.store
            .call(move |s| s.funding_operation_fulfilled(&id))
            .await
    }

    pub(super) async fn signed_source_work_fulfilled(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.store
            .call(move |s| s.signed_operation_fulfilled_for_observation(&id))
            .await
    }
    pub(crate) async fn prepare_with_observation(
        &mut self,
        request: PrepareRequest,
        stop: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PreparedTransaction> {
        self.drain_calculation().await;
        ensure!(
            self.healthy,
            "treasury requires reopen after failed preparation"
        );
        uuid::Uuid::parse_str(&request.operation_id).context("operation ID must be a UUID")?;
        let recipient = if request.deadline.is_none() {
            native_recipient(&self.network.chain(), &request.recipient)?
        } else {
            let address = Address::decode(&self.network.chain(), &request.recipient)
                .context("invalid source deposit recipient")?;
            ensure!(
                matches!(address, Address::Transparent(_)),
                "source deposit requires a transparent address on the configured network"
            );
            address
        };
        ensure!(
            request.amount_zatoshis > 0,
            "deposit amount must be positive"
        );
        let amount = Zatoshis::from_u64(request.amount_zatoshis)?;
        let settings = self
            .sync_settings
            .clone()
            .context("sync endpoint not configured")?;
        let id = request.operation_id.clone();
        let authority = request.managed_funding.clone();
        let principal = request.amount_zatoshis;
        let deposit = request.recipient.clone();
        let binding_pool = request.pool_id.clone();
        let deadline = request.deadline;
        let native = deadline.is_none();
        let treasury_id = self
            .store
            .call(move |s| {
                // Existing accepted ownership must be recognized before any
                // binding/authority error can claim this request is unstarted.
                s.require_unstarted_preparation(&id)?;
                s.require_operation_preparation_available(&id)
                    .map_err(|error| {
                        error.context(crate::rotation::transaction::PreparationDeferred)
                    })?;
                if native {
                    ensure!(
                        s.direct_send_binding(&id)?.is_some(),
                        "native send requires an accepted direct operation"
                    );
                }
                s.require_preparation_binding(
                    &id,
                    binding_pool.as_deref(),
                    &deposit,
                    principal,
                    deadline,
                )
                .map_err(|e| e.context(crate::rotation::transaction::PreparationDeferred))?;
                s.require_preparation_authority(&id, authority.as_ref())
                    .map_err(|e| e.context(crate::rotation::transaction::PreparationDeferred))?;
                Ok(s.id().to_owned())
            })
            .await?;
        self.client
            .as_mut()
            .context("treasury unavailable")?
            .clear_proposal()
            .await;
        let identity = crate::network::IsolationId::treasury(&treasury_id);
        // SDK selection is local. Capital waiting must not probe tips between
        // shared scan ticks merely to learn that spendable funds are unchanged.
        let standalone_scan = if stop.is_none() {
            let id = request.operation_id.clone();
            let managed = request.managed_funding.is_some();
            self.store
                .call(move |s| {
                    Ok(s.has_confirmed_source_for_reconciliation()?
                        || managed && !s.superseded_funding_sources(&id, "")?.is_empty())
                })
                .await?
        } else {
            false
        };
        let standalone_stop = standalone_scan.then(tokio_util::sync::CancellationToken::new);
        let stop = stop.or(standalone_stop.as_ref());
        if let Some(stop) = stop
            && self
                .store
                .call(|s| Ok(s.source_input_reconciliation_pending()))
                .await?
        {
            if standalone_stop.is_some() {
                self.scan_for_preparation(stop).await?;
            } else if self.reusable_sync_revision == Some(self.revision) {
                self.maintain_after_scan(stop).await;
            }
        }
        let mut selected = self.select_deposit(&request, amount).await?;
        if let Some(stop) = stop {
            let validation = self.can_reuse_sync(stop).await;
            if !matches!(validation, Ok(true)) {
                self.client
                    .as_mut()
                    .context("treasury client unavailable")?
                    .clear_proposal()
                    .await;
                validation.map_err(|error| {
                    error.context(crate::rotation::transaction::PreparationDeferred)
                })?;
                drop(selected);
                self.scan_for_preparation(stop).await?;
                // The proposal pause is released before scanning. Select exact
                // inputs again against the changed canonical SDK snapshot.
                selected = self.select_deposit(&request, amount).await?;
            }
        }
        // Read-only checks precede any reservation, library mutation or poisoning.
        let preflight: Result<_> = async {
            if request.managed_funding.is_some() {
                self.check_superseded_funding_sources(&request.operation_id)
                    .await?;
            }
            // The actor already validated the canonical network/anchor above.
            // Only direct preparation needs its own network connection and check.
            if stop.is_none() {
                let mut indexer = crate::network::global()
                    .grpc(&identity, &settings.endpoint)
                    .await?;
                let info = indexer
                    .get_lightd_info(zingolib::lightclient::DEFAULT_REQUEST_TIMEOUT)
                    .await
                    .map_err(|status| super::diagnostics::tip_failure(status, "preparation_tip"))?;
                ensure!(
                    info.chain_name == self.network.rpc_name(),
                    "indexer is not on mainnet"
                );
            }
            if let Some(deadline) = request.deadline {
                ensure!(deadline > now()?, "funding_deadline_expired");
            }
            Ok(selected)
        }
        .await;
        let (calculation, authorized_cost, fee, proposal, pause) = match preflight {
            Ok(selected) => selected,
            Err(error) => {
                if let Some(client) = self.client.as_mut() {
                    client.clear_proposal().await;
                }
                return Err(error.context(crate::rotation::transaction::PreparationDeferred));
            }
        };
        let id = request.operation_id.clone();
        let pool = request.pool_id.clone();
        let deadline = request.deadline;
        let authority = request.managed_funding;
        let stop_for_acceptance = stop.cloned();
        self.calculate_owned(
            request.operation_id.clone(),
            move |s| {
                ensure!(
                    stop_for_acceptance
                        .as_ref()
                        .is_none_or(|stop| !stop.is_cancelled()),
                    "treasury stopping before input acceptance"
                );
                if let Some(deadline) = deadline {
                    ensure!(now()? < deadline, "funding_deadline_expired");
                }
                s.require_preparation_authority(&id, authority.as_ref())?;
                s.require_direct_source_cost(&id, principal, fee)?;
                s.accept_preparation(&id, pool.as_deref(), authorized_cost, Some(calculation))?;
                s.set_sync_phase(crate::rotation::store::SyncPhase::Preparing)?;
                Ok(())
            },
            move |wallet| {
                let _pause = pause;
                calculate_deposit(wallet, &proposal)
            },
            move |wallet, id| {
                let record = wallet
                    .wallet_transactions
                    .get(id)
                    .context("calculated transaction missing")?;
                let transaction = record.transaction();
                validate_calculated_payment(record, &recipient, amount, fee)?;
                let facts = TransactionFacts {
                    txid: transaction.txid().to_string(),
                    expiry_height: transaction.expiry_height().into(),
                    amount_zatoshis: request.amount_zatoshis,
                    fee_zatoshis: fee,
                    deadline: request.deadline,
                };
                Ok(facts)
            },
        )
        .await
    }
}
impl Treasury {
    async fn scan_for_preparation(
        &mut self,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.sync_once_with_context(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::PrepareTransaction),
        )
        .await
        .map_err(|error| error.context(crate::rotation::transaction::PreparationDeferred))
    }

    async fn select_deposit(
        &mut self,
        request: &PrepareRequest,
        amount: Zatoshis,
    ) -> Result<(
        crate::rotation::store::preparation::CalculationInputs,
        i64,
        u64,
        DepositProposal,
        zingolib::lightclient::sync::SyncPauseGuard,
    )> {
        let exclusions = self
            .store
            .call(|store| store.input_exclusions())
            .await
            .map_err(|error| error.context(crate::rotation::transaction::PreparationDeferred))?;
        exclusions
            .require_readable()
            .context(crate::rotation::transaction::PreparationDeferred)?;
        // SyncSession returns an offline client after stopping its isolated
        // runtime; create/open/reconstruction also restore offline clients.
        // Only that session launches SDK sync, so no scan can race selection.
        let client = self
            .client
            .as_mut()
            .context("treasury client unavailable")?;
        let payment = zcash_client_backend::zip321::Payment::new(
            request.recipient.parse()?,
            Some(amount),
            None,
            None,
            None,
            vec![],
        )?;
        let pause = client
            .pause_sync_scoped()
            .map_err(|_| anyhow::anyhow!("cannot pause sync"))?;
        let proposal = source_proposal(
            &*client.wallet().read().await,
            TransactionRequest::new(vec![payment])?,
            &exclusions,
        );
        let proposal = match proposal {
            Ok(proposal) => proposal,
            Err(zingolib::wallet::error::ProposeSendError::Proposal(error))
                if matches!(
                    error.as_ref(),
                    zcash_client_backend::data_api::error::Error::InsufficientFunds { .. }
                ) =>
            {
                let zcash_client_backend::data_api::error::Error::InsufficientFunds {
                    required,
                    ..
                } = error.as_ref()
                else {
                    unreachable!()
                };
                let assessment = super::balances::funding_assessment(
                    &*client.wallet().read().await,
                    self.reusable_sync_revision == Some(self.revision),
                    required.into_u64(),
                    &exclusions,
                );
                return Err(anyhow::Error::new(
                    crate::rotation::error::FundingCondition::InsufficientFunds,
                )
                .context(assessment)
                .context(crate::rotation::transaction::PreparationDeferred));
            }
            Err(_) => {
                return Err(anyhow::anyhow!("treasury proposal failed")
                    .context(crate::rotation::transaction::PreparationDeferred));
            }
        };
        let selected_proposal: Result<_> = async {
            ensure!(
                proposal.steps().len() == 1,
                "multi-step deposits are unsupported"
            );
            let step = proposal.steps().first();
            ensure!(
                step.transparent_inputs().is_empty() && step.shielded_inputs().is_some(),
                "deposit must use shielded inputs"
            );
            if request.deadline.is_none() {
                ensure!(
                    step.payment_pools().len() == 1
                        && step.payment_pools().get(&0)
                            == Some(&zcash_protocol::PoolType::IRONWOOD),
                    "native Zcash delivery requires an Ironwood payment proposal"
                );
            }
            ensure!(
                step.balance()
                    .proposed_change()
                    .iter()
                    .all(|change| change.output_pool() == zcash_protocol::PoolType::IRONWOOD),
                "new shielded source change must use Ironwood"
            );
            let fee = zingolib::data::proposal::total_fee(&proposal)?.into_u64();
            let total = request
                .amount_zatoshis
                .checked_add(fee)
                .context("source cost overflow")?;
            ensure!(
                zingolib::data::proposal::total_payment_amount(&proposal)? == amount,
                "proposal amount mismatch"
            );
            let selected = super::inputs::selected_inputs(&proposal)?;
            let calculation = crate::rotation::store::preparation::CalculationInputs {
                destination: request.recipient.clone(),
                inputs: selected,
            };
            Ok((calculation, i64::try_from(total)?, fee, proposal, pause))
        }
        .await;
        match selected_proposal {
            Ok(value) => Ok(value),
            Err(error) => {
                client.clear_proposal().await;
                Err(error.context(crate::rotation::transaction::PreparationDeferred))
            }
        }
    }
    /// Explicit submission/rebroadcast only; no caller constructs a new transfer
    /// because a response was lost. The adapter must be a trusted configured sender.
    pub async fn submit_prepared(
        &mut self,
        id: String,
        sender: &mut impl TransactionSubmission,
        rebroadcast: bool,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<SubmissionOutcome> {
        self.drain_calculation().await;
        ensure!(self.healthy, "treasury requires reopen");
        let operation = id.clone();
        let durable = self
            .store
            .call(move |s| {
                let transaction = PreparedTransaction::load(s, &operation)?;
                s.require_supported_source(&operation, transaction.bytes())?;
                Ok(transaction)
            })
            .await?;
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("treasury stopping before submission intent"),
            result = sender.preflight(&durable, rebroadcast) => result?,
        }
        // Reuse only an unchanged in-process scan after rechecking the chain.
        // Restart/mutation still requires scanning; a pending send stays owned.
        self.sync_for_command(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::SubmitTransaction),
        )
        .await?;
        let (_, revision, observation) =
            self.store.call(|s| s.funding_preparation_context()).await?;
        ensure!(
            (observation.phase == SyncPhase::Ready && observation.snapshot_revision == revision),
            "treasury_snapshot_changed"
        );
        let height = observation.height.context("missing sync height")?;
        let operation = id.clone();
        let first = self
            .store
            .call(move |s| {
                Ok(s.source_observation(&operation)?
                    .is_some_and(|(_, attempts)| attempts == 0))
            })
            .await?;
        if first {
            self.check_superseded_funding_sources(&id).await?;
        }
        let deadline = durable.facts().context("operation facts missing")?.deadline;
        // Re-read required time after awaited preflight. Only the store mints authority;
        // cancellation after that commit remains an unknown outcome.
        let operation = id.clone();
        let (prepared, attempt) = self
            .store
            .call(move |s| {
                // Native sends have no provider deadline. Their timestamp is diagnostic, and
                // source deposits still require a readable current clock.
                let instant = now();
                let instant = if deadline.is_some() {
                    instant?
                } else {
                    instant.unwrap_or_default()
                };
                let prepared = BroadcastTransaction::request_checked(
                    s,
                    &operation,
                    instant,
                    height,
                    rebroadcast,
                )?;
                let attempt = prepared.attempt();
                Ok((prepared, attempt))
            })
            .await?;
        let outcome = tokio::select! {
            biased;
            _ = stop.cancelled() => SubmissionOutcome::Unknown,
            result = sender.submit(prepared) => result.unwrap_or(SubmissionOutcome::Unknown),
        };
        let accepted = outcome == SubmissionOutcome::Accepted;
        self.store
            .call(move |s| s.broadcast_result(&id, attempt, accepted))
            .await?;
        Ok(outcome)
    }
    /// The completed SDK observation proves exact-byte confirmation at configured
    /// depth. Lookup can request further observation but cannot veto that proof.
    pub async fn reconcile_prepared(
        &mut self,
        id: String,
        sender: &mut impl TransactionSubmission,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<TransactionPresence> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(TransactionPresence::Unknown);
        }
        self.sync_for_command(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::ReconcileTransaction),
        )
        .await?;
        self.reconcile_scanned(id, sender, stop).await
    }
    pub(crate) async fn reconcile_for_observation(
        &mut self,
        id: String,
        sender: &mut impl TransactionSubmission,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<TransactionPresence> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(TransactionPresence::Unknown);
        }
        self.sync_for_observation(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::ReconcileTransaction),
        )
        .await?;
        self.reconcile_scanned(id, sender, stop).await
    }
    async fn reconcile_scanned(
        &mut self,
        id: String,
        sender: &mut impl TransactionSubmission,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<TransactionPresence> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(TransactionPresence::Unknown);
        }
        let operation = id.clone();
        let raw = self
            .store
            .call(move |s| {
                ensure!(
                    s.operation_pending(&operation)?,
                    "transaction is not pending"
                );
                s.prepared_bytes(&operation)
            })
            .await?;
        let transaction = super::submission::decode(&raw)?;
        if let Some(height) = self.confirm_sdk_txid(&id, transaction.txid()).await? {
            return Ok(TransactionPresence::Confirmed { height });
        }
        let expiry = u32::from(transaction.expiry_height());
        let expected_revision = self.revision;
        let expiry_buried = self
            .store
            .call(move |s| {
                let (_, revision, observation) = s.funding_preparation_context()?;
                Ok(revision == expected_revision
                    && observation.phase == SyncPhase::Ready
                    && observation.snapshot_revision == revision
                    && expiry > 0
                    && observation.height.is_some_and(|height| {
                        height >= u64::from(expiry) + u64::from(observation.confirmations)
                    }))
            })
            .await?;
        if expiry_buried {
            // A lookup cannot establish more than the next canonical input
            // proof. Unknown grants no absence, release or submission authority.
            return Ok(TransactionPresence::Unknown);
        }
        let operation = id.clone();
        let supported = self
            .store
            .call(move |s| Ok(s.require_supported_source(&operation, &raw).is_ok()))
            .await?;
        if !supported {
            return Ok(TransactionPresence::Unknown);
        }
        let operation = id.clone();
        let prepared = self
            .store
            .call(move |s| PreparedTransaction::load(s, &operation))
            .await?;
        // Failed lookup acquisition/validation must retain Source error backoff;
        // SDK proofs above remain independent of this optional observation.
        let presence = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(TransactionPresence::Unknown),
            result = sender.lookup(&prepared) => result,
        }?;
        if let TransactionPresence::Confirmed { height } = presence {
            let wallet = self
                .client
                .as_ref()
                .context("treasury client unavailable")?
                .wallet()
                .read()
                .await;
            let confirmation = crate::rotation::transaction::ConfirmationObservation {
                lookup_height: height,
                wallet_height: None,
                scanned_height: wallet
                    .wallet_blocks
                    .keys()
                    .next_back()
                    .map(|height| u64::from(u32::from(*height))),
            };
            if confirmation.awaiting_scan() {
                return Err(
                    crate::rotation::transaction::RecoveryEvidenceError::ConfirmationPending.into(),
                );
            }
            return Err(anyhow::Error::new(
                crate::rotation::transaction::RecoveryEvidenceError::ConfirmationMismatch,
            )
            .context(confirmation));
        }
        Ok(presence)
    }

    pub(super) async fn confirm_sdk_txid(
        &self,
        operation: &str,
        txid: zcash_protocol::TxId,
    ) -> Result<Option<u64>> {
        let Some(height) = self.sdk_confirmation_height(txid).await? else {
            return Ok(None);
        };
        let id = operation.to_owned();
        let expected_revision = self.revision;
        self.store
            .call(move |s| {
                let (_, revision, observation) = s.funding_preparation_context()?;
                ensure!(
                    revision == expected_revision
                        && observation.phase == SyncPhase::Ready
                        && observation.snapshot_revision == revision,
                    "treasury_snapshot_changed"
                );
                ensure!(
                    confirmed_at_depth(&observation, height),
                    crate::rotation::transaction::RecoveryEvidenceError::ConfirmationPending
                );
                s.confirm_spend(&id)
            })
            .await?;
        Ok(Some(height))
    }

    /// Report current view separately from the signed source journal. Status does
    /// not request a scan, change accepted work, or authorize disclosure.
    pub(super) async fn native_source_confirmation(
        &self,
        id: String,
    ) -> Result<(i64, Option<u64>)> {
        ensure!(self.healthy, "treasury requires reopen");
        let (raw, revision, observation) = self
            .store
            .call(move |s| {
                let (_, revision, observation) = s.funding_preparation_context()?;
                Ok((s.prepared_bytes(&id)?, revision, observation))
            })
            .await?;
        ensure!(
            revision == self.revision
                && observation.phase == SyncPhase::Ready
                && observation.snapshot_revision == revision,
            "treasury_snapshot_changed"
        );
        let txid = super::submission::decode(&raw)?.txid();
        let height = self
            .sdk_confirmation_height(txid)
            .await?
            .filter(|height| confirmed_at_depth(&observation, *height));
        if height.is_none() {
            super::coverage::require_current_tip(&observation)?;
        }
        Ok((revision, height))
    }

    async fn sdk_confirmation_height(&self, txid: zcash_protocol::TxId) -> Result<Option<u64>> {
        let wallet = self
            .client
            .as_ref()
            .context("treasury client unavailable")?
            .wallet()
            .read()
            .await;
        let Some(record) = wallet.wallet_transactions.get(&txid) else {
            return Ok(None);
        };
        let Some(height) = record
            .status()
            .get_confirmed_height()
            .map(|height| u64::from(u32::from(height)))
        else {
            return Ok(None);
        };
        // ZIP 244 permits different authorizing bytes with the same committed
        // effects. Match the canonical transaction's computed identity, while
        // retaining the exact original signed journal for any disclosure.
        ensure!(
            record.transaction().txid() == txid,
            crate::rotation::transaction::RecoveryEvidenceError::TransactionMismatch
        );
        Ok(Some(height))
    }
}

fn confirmed_at_depth(observation: &crate::rotation::store::SyncObservation, height: u64) -> bool {
    height > 0
        && observation.height.is_some_and(|tip| {
            tip >= height && tip - height + 1 >= u64::from(observation.confirmations)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::store::{SyncObservation, SyncPhase};
    use crate::treasury::snapshot;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn native_recipient_requires_an_ironwood_receiver_without_transparent_receivers() {
        let chain = zingolib::config::ChainType::Mainnet;
        let Address::Unified(public) =
            Address::decode(&chain, crate::rotation::near::PUBLIC_REFUND_UA).unwrap()
        else {
            panic!("expected public unified address fixture");
        };
        let encoded = |orchard, sapling, transparent| {
            zcash_keys::address::UnifiedAddress::from_receivers(
                orchard,
                sapling,
                transparent,
                None,
                None,
            )
            .unwrap()
            .encode(&chain)
        };
        let Address::Transparent(transparent) =
            Address::decode(&chain, "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F").unwrap()
        else {
            panic!("expected public transparent address fixture");
        };
        assert!(native_recipient(&chain, &encoded(public.orchard().copied(), None, None)).is_ok());
        for recipient in [
            Address::from(*public.sapling().unwrap()).encode(&chain),
            encoded(None, public.sapling().copied(), None),
            encoded(public.orchard().copied(), None, Some(transparent)),
            Address::Transparent(transparent).encode(&chain),
            Address::Tex([1; 20]).encode(&chain),
        ] {
            assert!(native_recipient(&chain, &recipient).is_err(), "{recipient}");
        }
    }

    #[tokio::test]
    async fn known_sdk_proposal_rejection_defers_without_poisoning_or_accepting_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut treasury = Treasury::create(state.clone(), key.clone(), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        let id = treasury.status().await.unwrap().treasury_id;
        let addresses = treasury.addresses().await.unwrap();
        // Deliberately optimistic cached funds: the real empty zingolib wallet
        // must reject the proposal without producing bytes or accepting inputs.
        let bytes = snapshot(treasury.client.as_ref().unwrap()).await.unwrap();
        treasury.revision = treasury
            .store
            .call(move |s| {
                s.save_sync_snapshot(
                    1,
                    &bytes,
                    Some(SyncObservation {
                        phase: SyncPhase::Ready,
                        last_error: None,
                        snapshot_revision: 1,
                        started_snapshot_revision: None,
                        checked_at: Some(now()?),
                        checkpoint_at: 0,
                        scanned_blocks: 1,
                        target_height: Some(2_000_000),
                        observed_tip_height: Some(2_000_000),
                        height: Some(2_000_000),
                        confirmations: 3,
                        confirmed_pool_balances_zatoshis: None,
                        confirmed_shielded_zatoshis: 1_000_000,
                        spendable_shielded_zatoshis: 1_000_000,
                    }),
                )
            })
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let advancement = Arc::new(AtomicUsize::new(4));
        let tip = advancement.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let count = count.clone();
            let tip = tip.clone();
            async move {
                assert!(uri.path().ends_with("GetLightdInfo"));
                count.fetch_add(1, Ordering::SeqCst);
                let message = vec![
                    0x22,
                    4,
                    b'm',
                    b'a',
                    b'i',
                    b'n',
                    0x38,
                    0x80 + tip.load(Ordering::SeqCst) as u8,
                    0x89,
                    0x7a,
                ];
                let body = [
                    vec![0],
                    (message.len() as u32).to_be_bytes().to_vec(),
                    message,
                ]
                .concat();
                (
                    [("content-type", "application/grpc"), ("grpc-status", "0")],
                    body,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        treasury.configure_sync(
            super::super::SyncSettings::new(
                format!("http://{}", listener.local_addr().unwrap()),
                3,
            )
            .unwrap(),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        for index in 0..2 {
            let pool = treasury
                .ensure_capacity_group(
                    format!("unfunded_{index}"),
                    crate::rotation::test_capacity::small_reserve("5"),
                    None,
                    0,
                )
                .await
                .unwrap();
            let job = treasury
                .allocate_capacity_kind(pool, crate::rotation::store::AllocationKind::Small, true)
                .await
                .unwrap()
                .unwrap();
            let job = treasury
                .store
                .call(move |s| Ok(s.funding_job(&job)?.unwrap()))
                .await
                .unwrap();
            let deadline = now().unwrap() + 600;
            let saved = job.clone();
            treasury.store.call(move |s| {
                let quote=crate::rotation::near::Quote {sizing_preview:None,
                    request:serde_json::json!({"amount":saved.target,"recipient":saved.recipient,
                        "refundTo":crate::rotation::near::test_shielded_refund(&s.network().chain())}),
                    response:serde_json::json!({}),input:50_000,deadline,
                    deposit:Some("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into())};
                s.save_fixture_quote(&saved,&serde_json::to_vec(&quote)?)
            }).await.unwrap();
            let attempt = PrepareRequest {
                managed_funding: Some(crate::rotation::transaction::ManagedFundingAuthority {
                    job_id: job.id,
                    auto_fund: true,
                }),
                operation_id: job.operation_id,
                pool_id: Some(job.pool_id),
                deadline: Some(deadline),
                recipient: "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into(),
                amount_zatoshis: 50_000,
            };
            let operation = attempt.operation_id.clone();
            let error = treasury.prepare(attempt).await.err().unwrap();
            assert!(
                error.is::<crate::rotation::transaction::PreparationDeferred>(),
                "{error:#}"
            );
            // A cached report cannot invent an SDK scan. This unscanned wallet
            // rejects locally before selection, rather than proving a shortfall.
            assert!(
                error
                    .downcast_ref::<crate::rotation::error::FundingCondition>()
                    .is_none(),
                "{error:#}"
            );
            assert!(
                error
                    .chain()
                    .any(|cause| cause.to_string() == "treasury proposal failed"),
                "{error:#}"
            );
            assert!(treasury.healthy);
            treasury
                .store
                .call(move |s| s.require_unstarted_preparation(&operation))
                .await
                .unwrap();
            assert!(!treasury.status().await.unwrap().outgoing_pending);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "rejected local SDK proposals must not probe unchanged chain tips"
        );
        treasury.close().await.unwrap();
        let restored = Treasury::open(state, key, id).await.unwrap();
        assert_eq!(restored.addresses().await.unwrap(), addresses);
        restored
            .store
            .call(move |s| s.abandon_unprepared("never-accepted"))
            .await
            .unwrap();
        restored.close().await.unwrap();
        server.abort();
    }
}

#[cfg(all(test, feature = "zcash-testutils"))]
mod native_output_tests {
    use super::*;
    use pepper_sync::wallet::{NoteInterface, OutputInterface};
    use zingolib::testutils::synthetic_wallet::SyntheticWalletBuilder;

    const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[tokio::test]
    async fn standard_fee_above_old_ceiling_selects_and_actual_direct_total_remains_authoritative()
    {
        let mut builder = SyntheticWalletBuilder::new(SEED).tip(40);
        for _ in 0..20 {
            builder = builder.ironwood_note(30_000);
        }
        let wallet = builder.build();
        let chain = wallet.chain_type();
        let spending: zcash_keys::keys::UnifiedSpendingKey = wallet
            .unified_key_store
            .get(&zip32::AccountId::ZERO)
            .unwrap()
            .try_into()
            .unwrap();
        let receiver = spending
            .to_unified_full_viewing_key()
            .orchard()
            .unwrap()
            .address_at(0u32, zip32::Scope::External);
        let recipient = zcash_keys::address::UnifiedAddress::from_receivers(
            Some(receiver),
            None,
            None,
            None,
            None,
        )
        .unwrap()
        .encode(&chain);
        let dir = tempfile::tempdir().unwrap();
        let mut owner = super::super::Treasury::create_with_network(
            dir.path().join("state"),
            dir.path().join("key"),
            1,
            Some(zeroize::Zeroizing::new(SEED.into())),
            super::super::TreasuryNetwork::Synthetic,
        )
        .await
        .unwrap();
        owner.client = Some(zingolib::lightclient::LightClient::new_for_test(wallet).await);
        let principal = 400_000;
        let request = PrepareRequest {
            managed_funding: None,
            operation_id: uuid::Uuid::new_v4().to_string(),
            pool_id: None,
            deadline: None,
            recipient: recipient.clone(),
            amount_zatoshis: principal,
        };
        let (inputs, total, fee, proposal, pause) = owner
            .select_deposit(&request, Zatoshis::from_u64(principal).unwrap())
            .await
            .unwrap();
        assert!(
            fee > 30_000,
            "fixture must exceed the removed application fee ceiling"
        );
        assert_eq!(u64::try_from(total).unwrap(), principal + fee);
        assert_eq!(
            zingolib::data::proposal::total_fee(&proposal)
                .unwrap()
                .into_u64(),
            fee
        );
        assert!(inputs.inputs.len() > 6);
        assert!(inputs.inputs.iter().all(|input| input.pool ==
            crate::rotation::store::preparation::InputPool::Ironwood));
        drop((proposal, pause));
        owner
            .store
            .call(move |store| {
                for (request_id, cap, accepted) in [
                    ("too-small", Some(principal + fee - 1), false),
                    ("exact-total", Some(principal + fee), true),
                    ("unlimited", None, true),
                ] {
                    let operation = store
                        .reserve_native(
                            "owner",
                            "send",
                            request_id,
                            serde_json::json!({"asset_id":crate::direct_swap::route::ZEC,
                        "chain":"zec","amount":principal.to_string(),"recipient":recipient}),
                        )?
                        .0;
                    store.accept_direct_send(
                        &operation.id,
                        None,
                        crate::rotation::store::DirectSendAuthority {
                            max_debit_zatoshis: cap,
                        },
                    )?;
                    assert_eq!(
                        store
                            .require_direct_source_cost(&operation.id, principal, fee)
                            .is_ok(),
                        accepted
                    );
                    store.require_unstarted_preparation(&operation.id)?;
                }
                assert!(!store.status()?.outgoing_pending);
                Ok(())
            })
            .await
            .unwrap();
        owner.close().await.unwrap();
    }

    #[tokio::test]
    async fn ironwood_self_payment_accepts_same_receiver_same_value_internal_change_and_proves_actual_fee()
     {
        for extra_payment in [false, true] {
            let wallet = SyntheticWalletBuilder::new(SEED)
                .ironwood_note(if extra_payment { 210_000 } else { 110_000 })
                .build();
            let chain = wallet.chain_type();
            let spending: zcash_keys::keys::UnifiedSpendingKey = wallet
                .unified_key_store
                .get(&zip32::AccountId::ZERO)
                .unwrap()
                .try_into()
                .unwrap();
            let receiver = spending
                .to_unified_full_viewing_key()
                .orchard()
                .unwrap()
                .address_at(0u32, zip32::Scope::Internal);
            let encoded = zcash_keys::address::UnifiedAddress::from_receivers(
                Some(receiver),
                None,
                None,
                None,
                None,
            )
            .unwrap()
            .encode(&chain);
            let recipient = native_recipient(&chain, &encoded).unwrap();
            let amount = Zatoshis::from_u64(50_000).unwrap();
            let payment = || {
                zcash_client_backend::zip321::Payment::new(
                    encoded.parse().unwrap(),
                    Some(amount),
                    None,
                    None,
                    None,
                    vec![],
                )
                .unwrap()
            };
            let payments = if extra_payment {
                vec![payment(), payment()]
            } else {
                vec![payment()]
            };
            let mut client = zingolib::lightclient::LightClient::new_for_test(wallet).await;
            let proposal = client
                .propose_send(
                    zcash_client_backend::zip321::TransactionRequest::new(payments).unwrap(),
                    zip32::AccountId::ZERO,
                )
                .await
                .unwrap();
            let fee = zingolib::data::proposal::total_fee(&proposal)
                .unwrap()
                .into_u64();
            {
                let mut wallet = client.wallet().write().await;
                let ids = calculate_deposit(&mut wallet, &proposal).unwrap();
                assert_eq!(ids.len(), 1);
                let record = wallet.wallet_transactions.get(&ids[0]).unwrap();
                assert!(record.transaction().orchard_bundle().is_none());
                assert!(record.transaction().ironwood_bundle().is_some());
                assert_eq!(
                    record
                        .outgoing_ironwood_notes()
                        .iter()
                        .filter(|note| note.recipient() == receiver && note.value() == 50_000)
                        .count(),
                    if extra_payment { 2 } else { 1 }
                );
                assert_eq!(
                    record
                        .ironwood_notes()
                        .iter()
                        .filter(|note| note.note().recipient() == receiver
                            && note.value() == 50_000
                            && note.key_id().scope == zip32::Scope::Internal)
                        .count(),
                    2
                );
                if extra_payment {
                    // Real Sender-encrypted extra payment to an owned receiver is
                    // still unauthorized; incoming ownership cannot turn it into change.
                    assert!(validate_calculated_payment(record, &recipient, amount, fee).is_err());
                } else {
                    assert_eq!(fee, 10_000);
                    validate_calculated_payment(record, &recipient, amount, fee).unwrap();
                    assert!(
                        validate_calculated_payment(record, &recipient, amount, fee + 1).is_err()
                    );
                    assert!(
                        validate_calculated_payment(
                            record,
                            &recipient,
                            Zatoshis::from_u64(49_999).unwrap(),
                            fee
                        )
                        .is_err()
                    );
                }
            }
            client.clear_proposal().await;
        }
    }
}
