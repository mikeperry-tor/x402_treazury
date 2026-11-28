//! SDK observations for reporting only; proposal selection owns spendability.
use super::send::{ExcludingInputSource, source_confirmations};
use crate::rotation::{error::TreasuryFunds, store::preparation::InputExclusions};
use pepper_sync::wallet::IronwoodNote;
use pepper_sync::wallet::OutputInterface;
use zcash_client_backend::data_api::{
    InputSource, MaxSpendMode, TargetValue, WalletRead, locking::LockFilter,
    wallet::input_selection::LockedInputPolicy,
};
use zcash_protocol::{PoolType, ShieldedPool};
use zingolib::wallet::{LightWallet, output::OutputRef};

/// Computed on demand from an existing SDK snapshot; never persisted separately.
#[derive(Default)]
pub(crate) struct SnapshotBalances {
    pub confirmed_shielded: Option<u64>,
    pub pending_shielded: Option<u64>,
    pub spendable_shielded: Option<u64>,
    pub confirmed_transparent: Option<u64>,
    pub pending_transparent: Option<u64>,
}
impl SnapshotBalances {
    pub(super) fn read(wallet: &LightWallet) -> Self {
        let account = zip32::AccountId::ZERO;
        Self {
            confirmed_shielded: wallet
                .confirmed_balance::<IronwoodNote>(account)
                .ok()
                .map(|v| v.into_u64()),
            pending_shielded: wallet
                .unconfirmed_balance::<IronwoodNote>(account)
                .ok()
                .map(|v| v.into_u64()),
            spendable_shielded: wallet
                .spendable_balance::<IronwoodNote>(account, false)
                .ok()
                .map(|v| v.into_u64()),
            // Stable report fields do not advertise unsupported input pools.
            confirmed_transparent: None,
            pending_transparent: None,
        }
    }
}

pub(super) fn spendable_after_exclusions(
    wallet: &LightWallet,
    exclusions: &InputExclusions,
) -> Option<u64> {
    if exclusions.blocks_spendability() {
        return None;
    }
    let account = zip32::AccountId::ZERO;
    if !exclusions
        .notes
        .iter()
        .any(|note| note.pool_type() == PoolType::IRONWOOD)
    {
        return wallet
            .spendable_balance::<IronwoodNote>(account, false)
            .ok()
            .map(|value| value.into_u64());
    }
    let confirmations = source_confirmations(wallet);
    let (target_height, _) = wallet
        .get_target_and_anchor_heights(confirmations.trusted())
        .ok()??;
    // Use SDK spendability and dust rules instead of subtracting the value
    // of notes that may already have an SDK spend link or lack a witness.
    ExcludingInputSource { wallet, exclusions }
        .select_spendable_notes(
            account,
            TargetValue::AllFunds(MaxSpendMode::MaxSpendable),
            &[ShieldedPool::Ironwood],
            target_height,
            confirmations,
            &[],
            LockFilter::Policy(&LockedInputPolicy::Exclude),
        )
        .ok()?
        .ironwood_value()
        .ok()
        .map(|value| value.into_u64())
}

pub(super) fn funding_assessment(
    wallet: &LightWallet,
    complete_scan: bool,
    required: u64,
    exclusions: &InputExclusions,
) -> TreasuryFunds {
    if !complete_scan || exclusions.blocks_spendability() {
        return TreasuryFunds::Unavailable;
    }
    // The SDK checks ownership and spend links. The same exact output
    // identities used in proposals exclude notes a rescan may make available.
    let owned = wallet.get_filtered_balance::<IronwoodNote, _>(
        |note, transaction| {
            let status = transaction.status();
            (status.is_confirmed() || status.is_pending())
                && !exclusions
                    .notes
                    .contains(&OutputRef::new(note.output_id(), PoolType::IRONWOOD))
        },
        zip32::AccountId::ZERO,
    );
    match owned {
        Ok(total) if total.into_u64() < required => TreasuryFunds::Shortfall,
        Ok(_) => TreasuryFunds::Waiting,
        Err(_) => TreasuryFunds::Unavailable,
    }
}

#[cfg(all(test, feature = "zcash-testutils"))]
mod tests {
    use super::*;
    use pepper_sync::wallet::WalletTransaction;
    use zcash_protocol::TxId;
    use zingo_status::confirmation_status::ConfirmationStatus;
    use zingolib::testutils::synthetic_wallet::SyntheticWalletBuilder;

    const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn rescanned_note_is_excluded_from_capital_and_spendable_assessments() {
        let wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(100_000)
            .ironwood_note(40_000)
            .build();
        let locked = wallet
            .wallet_transactions
            .values()
            .flat_map(|transaction| transaction.ironwood_notes())
            .find(|note| note.value() == 100_000)
            .unwrap();
        let mut exclusions = InputExclusions::default();
        exclusions
            .notes
            .insert(OutputRef::new(locked.output_id(), PoolType::IRONWOOD));
        assert_eq!(
            spendable_after_exclusions(&wallet, &exclusions),
            Some(40_000)
        );
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &exclusions),
            TreasuryFunds::Shortfall
        );
        assert_eq!(
            funding_assessment(&wallet, true, 30_000, &exclusions),
            TreasuryFunds::Waiting
        );
        exclusions.unknown = true;
        assert_eq!(spendable_after_exclusions(&wallet, &exclusions), None);
        assert_eq!(
            funding_assessment(&wallet, true, 30_000, &exclusions),
            TreasuryFunds::Unavailable
        );
    }

    #[test]
    fn sdk_capital_assessment_distinguishes_shortage_from_waits_and_unknown() {
        let mut wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(1_000)
            .build();
        assert_eq!(
            funding_assessment(&wallet, false, 50_000, &InputExclusions::default()),
            TreasuryFunds::Unavailable
        );
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Shortfall,
            "dust alone cannot become sufficient by waiting"
        );
        assert_eq!(
            funding_assessment(&wallet, true, 500, &InputExclusions::default()),
            TreasuryFunds::Waiting,
            "dust must not be treated as absent capital"
        );
        let spender = TxId::from_bytes([42; 32]);
        wallet
            .wallet_transactions
            .values_mut()
            .next()
            .unwrap()
            .ironwood_notes_mut()[0]
            .set_spending_transaction(Some(spender));
        for status in [
            ConfirmationStatus::Calculated(10.into()),
            ConfirmationStatus::Mempool(10.into()),
            ConfirmationStatus::Confirmed(10.into()),
        ] {
            wallet
                .wallet_transactions
                .insert(spender, WalletTransaction::new_for_test(spender, status));
            assert_eq!(
                funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
                TreasuryFunds::Shortfall,
                "spent original inputs without owned change cannot resolve a shortage"
            );
        }
        let wallet = SyntheticWalletBuilder::new(SEED)
            .transparent_coin(100_000)
            .build();
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Shortfall,
            "unsupported transparent holdings do not authorize shielding or hide an Ironwood shortage"
        );
        assert_eq!(SnapshotBalances::read(&wallet).confirmed_transparent, None);
        let wallet = SyntheticWalletBuilder::new(SEED)
            .ironwood_note(100_000)
            .build();
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Waiting,
            "sufficient confirmed holdings may still need confirmations or witnesses"
        );
    }

    #[test]
    fn unsupported_history_cannot_inflate_ironwood_balances_or_hide_shortfalls() {
        let mut wallet = SyntheticWalletBuilder::new(SEED)
            .tip(30)
            .ironwood_note(20_000)
            .sapling_note(80_000)
            .orchard_note(100_000)
            .transparent_coin(100_000)
            .build();
        let balances = SnapshotBalances::read(&wallet);
        assert_eq!(balances.confirmed_shielded, Some(20_000));
        assert_eq!(balances.spendable_shielded, Some(20_000));
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Shortfall
        );
        let unsupported = wallet
            .wallet_transactions
            .values_mut()
            .find(|tx| !tx.orchard_notes().is_empty())
            .unwrap();
        *unsupported = WalletTransaction::new_for_test_with_orchard_notes(
            unsupported.txid(),
            ConfirmationStatus::Mempool(31.into()),
            unsupported.orchard_notes().to_vec(),
            vec![],
        );
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Shortfall,
            "unsupported pending funds are not a supported capital wait"
        );
        assert_eq!(SnapshotBalances::read(&wallet).pending_shielded, Some(0));
    }

    #[test]
    fn actual_supported_pending_capital_can_resolve_a_shortfall() {
        let mut wallet = SyntheticWalletBuilder::new(SEED)
            .tip(30)
            .ironwood_note(70_000)
            .build();
        let transaction = wallet.wallet_transactions.values_mut().next().unwrap();
        *transaction = WalletTransaction::new_for_test_with_ironwood_notes(
            transaction.txid(),
            ConfirmationStatus::Mempool(31.into()),
            transaction.ironwood_notes().to_vec(),
            vec![],
        );
        assert_eq!(
            SnapshotBalances::read(&wallet).pending_shielded,
            Some(70_000)
        );
        assert_eq!(
            funding_assessment(&wallet, true, 50_000, &InputExclusions::default()),
            TreasuryFunds::Waiting
        );
        assert_eq!(
            funding_assessment(&wallet, true, 80_000, &InputExclusions::default()),
            TreasuryFunds::Shortfall
        );
    }
}
