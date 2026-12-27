//! Display-only SDK proposals; no input ownership or executable terms escape.
use super::{
    Treasury, balances::spendable_after_exclusions, native_recipient, send::source_proposal,
};
use crate::rotation::store::preparation::InputExclusions;
use anyhow::{Result, ensure};
use zcash_client_backend::zip321::{Payment, TransactionRequest};
use zcash_keys::address::Address;
use zcash_protocol::{PoolType, value::Zatoshis};
use zingolib::wallet::{LightWallet, error::ProposeSendError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FeeTarget {
    Native(String),
    NearDeposit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FeePreviewUnavailable {
    ScanRequired,
    InsufficientFunds,
    Unsupported,
    Unavailable,
}

impl std::fmt::Display for FeePreviewUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ScanRequired => "scan_required",
            Self::InsufficientFunds => "insufficient_funds",
            Self::Unsupported => "unsupported_transaction",
            Self::Unavailable => "unavailable",
        })
    }
}
impl std::error::Error for FeePreviewUnavailable {}

#[derive(Debug)]
pub(crate) struct FeePreview {
    pub spendable_zatoshis: Option<u64>,
    pub fee: std::result::Result<u64, FeePreviewUnavailable>,
}

impl Treasury {
    pub(super) async fn preview_fee(&self, target: FeeTarget, amount: u64) -> Result<FeePreview> {
        let client = self
            .client
            .as_ref()
            .ok_or(FeePreviewUnavailable::Unavailable)?;
        let exclusions = self.store.call(|store| store.input_exclusions()).await?;
        Ok(wallet_preview(
            &*client.wallet().read().await,
            target,
            amount,
            &exclusions,
        ))
    }
}

fn wallet_preview(
    wallet: &LightWallet,
    target: FeeTarget,
    amount: u64,
    exclusions: &InputExclusions,
) -> FeePreview {
    let mut spendable_zatoshis = spendable_after_exclusions(wallet, exclusions);
    let fee = wallet_fee(wallet, target, amount, exclusions).map_err(|error| {
        error
            .downcast_ref::<FeePreviewUnavailable>()
            .copied()
            .unwrap_or(FeePreviewUnavailable::Unavailable)
    });
    // The pinned SDK balance API falls back to zero when scan/anchor data is
    // absent. The proposal's typed result distinguishes that from a scanned zero.
    if fee == Err(FeePreviewUnavailable::ScanRequired) {
        spendable_zatoshis = None;
    }
    FeePreview {
        spendable_zatoshis,
        fee,
    }
}

fn wallet_fee(
    wallet: &LightWallet,
    target: FeeTarget,
    amount: u64,
    exclusions: &InputExclusions,
) -> Result<u64> {
    ensure!(
        !exclusions.blocks_spendability(),
        FeePreviewUnavailable::Unavailable
    );
    let amount = Zatoshis::from_u64(amount)?;
    ensure!(amount > Zatoshis::ZERO, "preview amount must be positive");
    let chain = wallet.chain_type();
    let native = matches!(&target, FeeTarget::Native(_));
    let recipient = match target {
        FeeTarget::Native(encoded) => {
            native_recipient(&chain, &encoded).map_err(|_| FeePreviewUnavailable::Unsupported)?
        }
        FeeTarget::NearDeposit => {
            // Zero public-key hash, used only to model one P2PKH deposit output.
            // Decode through an existing dependency, then encode for this chain.
            // This receiver and the proposal never leave this display-only path.
            Address::decode(
                &zingolib::config::ChainType::Mainnet,
                "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs",
            )
            .ok_or(FeePreviewUnavailable::Unavailable)?
        }
    };
    let payment = Payment::new(
        recipient.encode(&chain).parse()?,
        Some(amount),
        None,
        None,
        None,
        vec![],
    )?;
    let proposal = source_proposal(wallet, TransactionRequest::new(vec![payment])?, exclusions)
        .map_err(proposal_error)?;
    // Use the same supported source shape as preparation, without accepting it.
    let step = proposal.steps().first();
    if proposal.steps().len() != 1
        || !step.transparent_inputs().is_empty()
        || step.shielded_inputs().is_none()
        || (native
            && (step.payment_pools().len() != 1
                || step.payment_pools().get(&0) != Some(&PoolType::IRONWOOD)))
        || step
            .balance()
            .proposed_change()
            .iter()
            .any(|change| change.output_pool() != PoolType::IRONWOOD)
        || super::inputs::selected_inputs(&proposal).is_err()
    {
        return Err(FeePreviewUnavailable::Unsupported.into());
    }
    Ok(zingolib::data::proposal::total_fee(&proposal)?.into_u64())
}

fn proposal_error(error: ProposeSendError) -> FeePreviewUnavailable {
    use zcash_client_backend::data_api::error::Error;
    use zingolib::wallet::error::WalletError;
    match error {
        ProposeSendError::Proposal(error) => match error.as_ref() {
            Error::InsufficientFunds { .. } => FeePreviewUnavailable::InsufficientFunds,
            Error::ScanRequired
            | Error::DataSource(
                WalletError::NoSyncData
                | WalletError::SyncIncomplete
                | WalletError::CheckpointNotFound { .. },
            ) => FeePreviewUnavailable::ScanRequired,
            _ => FeePreviewUnavailable::Unavailable,
        },
        _ => FeePreviewUnavailable::Unavailable,
    }
}

#[cfg(all(test, feature = "zcash-testutils"))]
mod tests {
    use super::*;
    use zingolib::testutils::synthetic_wallet::SyntheticWalletBuilder;

    const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn native_address(wallet: &LightWallet) -> String {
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
        zcash_keys::address::UnifiedAddress::from_receivers(Some(receiver), None, None, None, None)
            .unwrap()
            .encode(&wallet.chain_type())
    }

    #[tokio::test]
    async fn sdk_fees_leave_wallet_and_existing_proposal_unchanged() {
        let wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(500_000)
            .build();
        let recipient = native_address(&wallet);
        let mut client = zingolib::lightclient::LightClient::new_for_test(wallet).await;
        let payment = Payment::new(
            recipient.parse().unwrap(),
            Some(Zatoshis::from_u64(50_000).unwrap()),
            None,
            None,
            None,
            vec![],
        )
        .unwrap();
        // Retain an unrelated cached proposal; fee display must not replace or clear it.
        let cached = client
            .propose_send(
                TransactionRequest::new(vec![payment]).unwrap(),
                zip32::AccountId::ZERO,
            )
            .await
            .unwrap();
        let expected_native_fee = zingolib::data::proposal::total_fee(&cached)
            .unwrap()
            .into_u64();
        let mut wallet = client.wallet().write().await;
        let before = super::super::snapshot_wallet(&mut wallet).unwrap().0;
        // Debug also covers unsaved proposal and advisory-lock state. Never print this
        // representation; all wallet keys here are the public deterministic test seed.
        let before_ephemeral = format!("{wallet:?}");
        let observation = wallet_preview(
            &wallet,
            FeeTarget::Native(recipient.clone()),
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(observation.spendable_zatoshis, Some(500_000));
        assert_eq!(observation.fee, Ok(expected_native_fee));
        let foreign = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(foreign.spendable_zatoshis, observation.spendable_zatoshis);
        assert!(foreign.fee.unwrap() > 0);
        assert!(
            before_ephemeral == format!("{wallet:?}"),
            "fee preview changed wallet or cached proposal state"
        );
        assert!(
            before == super::super::snapshot_wallet(&mut wallet).unwrap().0,
            "fee preview changed persisted wallet bytes"
        );
    }

    #[test]
    fn unavailable_fees_are_typed_and_do_not_fall_back_to_legacy_funds() {
        let mut wallet = SyntheticWalletBuilder::new(SEED).build();
        let recipient = native_address(&wallet);
        let observed = wallet_preview(
            &wallet,
            FeeTarget::Native(recipient.clone()),
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(observed.spendable_zatoshis, Some(0));
        assert_eq!(observed.fee, Err(FeePreviewUnavailable::InsufficientFunds));
        let error = wallet_fee(
            &wallet,
            FeeTarget::Native(recipient),
            50_000,
            &InputExclusions::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FeePreviewUnavailable>(),
            Some(&FeePreviewUnavailable::InsufficientFunds)
        );
        wallet.sync_state = pepper_sync::wallet::SyncState::new();
        let observed = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(observed.spendable_zatoshis, None);
        assert_eq!(observed.fee, Err(FeePreviewUnavailable::ScanRequired));
        let error = wallet_fee(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FeePreviewUnavailable>(),
            Some(&FeePreviewUnavailable::ScanRequired)
        );

        let legacy = SyntheticWalletBuilder::new(SEED)
            .orchard_note(500_000)
            .build();
        assert!(
            wallet_fee(
                &legacy,
                FeeTarget::NearDeposit,
                50_000,
                &InputExclusions::default()
            )
            .is_err()
        );
    }

    #[test]
    fn missing_scan_data_reports_unknown_funded_balance_and_restoration_recovers_it() {
        let mut wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(500_000)
            .build();
        let before = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(before.spendable_zatoshis, Some(500_000));
        assert!(before.fee.is_ok());
        let saved = std::mem::replace(
            &mut wallet.sync_state,
            pepper_sync::wallet::SyncState::new(),
        );
        let missing = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(missing.spendable_zatoshis, None);
        assert_eq!(missing.fee, Err(FeePreviewUnavailable::ScanRequired));
        wallet.sync_state = saved;
        let restored = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            50_000,
            &InputExclusions::default(),
        );
        assert_eq!(restored.spendable_zatoshis, before.spendable_zatoshis);
        assert_eq!(restored.fee, before.fee);
    }

    #[test]
    fn balance_survives_unavailable_fee_with_a_static_safe_reason() {
        let wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(500_000)
            .build();
        let observation = wallet_preview(
            &wallet,
            FeeTarget::NearDeposit,
            u64::MAX,
            &InputExclusions::default(),
        );
        assert_eq!(observation.spendable_zatoshis, Some(500_000));
        assert_eq!(observation.fee, Err(FeePreviewUnavailable::Unavailable));
        assert_eq!(observation.fee.unwrap_err().to_string(), "unavailable");
    }

    #[test]
    fn transparent_shape_stays_private_and_native_rejects_it() {
        let mut wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(500_000)
            .build();
        let chain = wallet.chain_type();
        let address = Address::decode(
            &zingolib::config::ChainType::Mainnet,
            "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs",
        )
        .unwrap();
        assert!(matches!(address, Address::Transparent(_)));
        let encoded = address.encode(&chain);
        assert!(matches!(
            Address::decode(&chain, &encoded),
            Some(Address::Transparent(_))
        ));
        let before = super::super::snapshot_wallet(&mut wallet).unwrap().0;
        let error = wallet_fee(
            &wallet,
            FeeTarget::Native(encoded),
            50_000,
            &InputExclusions::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FeePreviewUnavailable>(),
            Some(&FeePreviewUnavailable::Unsupported)
        );
        assert!(before == super::super::snapshot_wallet(&mut wallet).unwrap().0);
    }
}
