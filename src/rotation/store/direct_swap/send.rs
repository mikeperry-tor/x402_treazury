//! Accepted direct payouts reuse the treasury's input, byte and recovery journals.
use super::*;
use crate::rotation::transaction::PrepareRequest;

const REJECTED_DEBIT_LIMIT: &str = "rejected_debit_limit";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "serde_json::Map<String, Value>")]
pub struct DirectSendAuthority {
    pub max_debit_zatoshis: Option<u64>,
}
// All writers save the debit field, including null for an uncapped send.
// Decode an object only. A positional sequence cannot identify the cap.
impl TryFrom<serde_json::Map<String, Value>> for DirectSendAuthority {
    type Error = &'static str;

    fn try_from(fields: serde_json::Map<String, Value>) -> Result<Self, Self::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Saved {
            #[serde(deserialize_with = "Option::deserialize")]
            max_debit_zatoshis: Option<u64>,
            #[serde(
                default,
                rename = "max_fee_zatoshis",
                deserialize_with = "u64::deserialize"
            )]
            _legacy_fee: u64,
        }
        let saved: Saved = crate::config_io::decode_json(&Value::Object(fields))
            .map_err(|_| "invalid saved direct send authority")?;
        Ok(Self {
            max_debit_zatoshis: saved.max_debit_zatoshis,
        })
    }
}

#[derive(Clone)]
pub struct DirectSendBinding {
    pub recipient: String,
    pub principal: u64,
    pub deadline: Option<u64>,
    pub authority: DirectSendAuthority,
}
pub enum DirectSourceCondition {
    CostLimit,
    InsufficientFunds,
    Unavailable,
}
impl DirectSourceCondition {
    fn message(self) -> &'static str {
        match self {
            Self::CostLimit => {
                "Transaction cost exceeds the accepted direct-send total-debit limit"
            }
            Self::InsufficientFunds => "Waiting for spendable treasury funds",
            Self::Unavailable => {
                "Source work is waiting for treasury availability; original accepted terms remain"
            }
        }
    }
}
pub enum DirectSendAction {
    Prepare(PrepareRequest),
    Submit,
    NoAutomaticAction,
}

use super::super::preparation::SourceJournal as DirectSourceJournal;

pub(crate) struct DirectRefundProbe {
    pub(crate) address: String,
    pub(crate) provider: Value,
    pub(crate) expected_zatoshis: Option<u64>,
}

impl Store {
    fn optional_direct(&self, id: &str) -> Result<Option<DirectOperation>> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM direct_operations WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?;
        exists.then(|| self.direct_by_id(id)).transpose()
    }

    pub(crate) fn reject_direct_send_debit(&mut self, id: &str) -> Result<()> {
        let mut record = self.direct_by_id(id)?;
        ensure!(
            record.kind == "send"
                && record.route == DirectRoute::Near
                && record.state == "unknown_create"
                && record.authority.is_none()
                && record.quote.is_none(),
            "operation is not an unaccepted foreign send"
        );
        record.state = REJECTED_DEBIT_LIMIT.into();
        record.source_error =
            Some("Quoted ZEC principal and the minimum network fee exceed the send limit".into());
        self.save_direct(&record)
    }

    pub fn accept_direct_send(
        &mut self,
        id: &str,
        quote: Option<Value>,
        authority: DirectSendAuthority,
    ) -> Result<DirectOperation> {
        let mut record = self.direct_by_id(id)?;
        ensure!(record.kind == "send", "operation is not a direct send");
        if record.authority.is_some() {
            return Ok(record);
        }
        ensure!(
            record.state != REJECTED_DEBIT_LIMIT,
            "direct send was rejected by the debit limit"
        );
        let fresh_route = match record.route {
            DirectRoute::Native => record.state == "reserved" && record.address.is_none(),
            DirectRoute::Near => record.state == "unknown_create" && record.address.is_some(),
        };
        ensure!(
            fresh_route
                && record.source_closure.is_none()
                && record.source_error.is_none()
                && record.first_disclosure_veto.is_none()
                && !record.bound_send_success
                && record.status.is_none()
                && !DirectSourceJournal::read(&self.db, id)?.has_any(),
            "cannot replace missing authority on an existing direct send"
        );
        self.require_direct_spending_policy()?;
        ensure!(
            record.quote.is_none(),
            "direct send quote acceptance is immutable"
        );
        record.quote = quote;
        record.authority = Some(authority);
        if record.route == DirectRoute::Near {
            let quote = record.direct_quote()?;
            let validated = crate::direct_swap::route::validate_quote_on(
                &self.network.chain(),
                quote.request,
                quote.response,
                crate::rotation::base::now()?,
            )?;
            record.quote = Some(serde_json::to_value(validated)?);
        }
        self.binding_for_record(&record)?;
        record.state = "accepted".into();
        self.save_direct(&record)?;
        self.direct_changes.notify_one();
        self.treasury_changes.notify_one();
        Ok(record)
    }
    pub(super) fn binding_for_record(&self, record: &DirectOperation) -> Result<DirectSendBinding> {
        ensure!(record.kind == "send", "operation is not a direct send");
        let authority = record
            .authority
            .clone()
            .context("direct send authority is not accepted")?;
        let destination = record
            .terms
            .get("recipient")
            .and_then(Value::as_str)
            .context("direct destination is missing")?;
        let (recipient, principal, deadline) = match record.route {
            DirectRoute::Native => {
                ensure!(
                    record.quote.is_none(),
                    "native send cannot use a provider quote"
                );
                ensure!(
                    record.terms["asset_id"] == crate::direct_swap::route::ZEC
                        && record.terms["chain"] == "zec",
                    "native send asset binding mismatch"
                );
                crate::treasury::native_recipient(&self.network.chain(), destination)?;
                (destination.to_owned(), native_amount(&record.terms)?, None)
            }
            DirectRoute::Near => {
                let quote = record.direct_quote()?;
                ensure!(
                    quote.request["dry"] == false
                        && quote.request["swapType"] == "EXACT_OUTPUT"
                        && quote.request["originAsset"] == crate::direct_swap::route::ZEC
                        && quote.request["destinationAsset"] == record.terms["asset_id"]
                        && quote.request["recipient"] == destination
                        && quote.request["amount"] == record.terms["amount"]
                        && quote.request["refundTo"].as_str() == record.address.as_deref(),
                    "direct quote destination or refund binding mismatch"
                );
                let validated = crate::direct_swap::route::validate_quote_binding_on(
                    &self.network.chain(),
                    quote.request.clone(),
                    quote.response.clone(),
                )?;
                ensure!(
                    quote == validated,
                    "direct source quote disagrees with its saved response"
                );
                let principal = quote
                    .input
                    .parse::<u64>()
                    .context("direct source exceeds SDK monetary range")?;
                zcash_protocol::value::Zatoshis::from_u64(principal)?;
                let deposit = quote.deposit.context("direct source deposit missing")?;
                (deposit, principal, Some(quote.deadline))
            }
        };
        ensure!(
            authority
                .max_debit_zatoshis
                .is_none_or(|cap| principal <= cap),
            "direct source principal exceeds accepted debit authority"
        );
        Ok(DirectSendBinding {
            recipient,
            principal,
            deadline,
            authority,
        })
    }
    pub(super) fn direct_inventory_binding(
        &self,
        record: &DirectOperation,
    ) -> Option<DirectSendBinding> {
        record.authority.as_ref()?;
        match self.binding_for_record(record) {
            Ok(binding) => Some(binding),
            Err(_) => {
                tracing::debug!(
                    category = "direct_source_binding_invalid",
                    operation_id = ?Uuid::parse_str(&record.id).ok(),
                    "A saved direct payment has an invalid source binding. The treasury retains its original records for reconciliation"
                );
                None
            }
        }
    }

    pub(super) fn direct_send_observes(&self, record: &DirectOperation) -> Result<bool> {
        Ok(record.authority.is_some()
            && !provider_terminal(record)
            && (record.source_closure.is_none()
                || (record.route == DirectRoute::Near
                    && DirectSourceJournal::read(&self.db, &record.id)?.has_transaction())))
    }

    /// Only a persisted closure can release a direct input owner.
    pub(crate) fn direct_source_never_disclosed(&self, id: &str) -> Result<bool> {
        if DirectSourceJournal::read(&self.db, id)?.has_transaction() {
            return Ok(false);
        }
        match self.optional_direct(id) {
            Ok(record) => Ok(record.is_some_and(|record| {
                record.kind == "send"
                    && record.authority.is_some()
                    && record.source_closure.is_some()
            })),
            // Preserve the input owner if its closure cannot be authenticated.
            Err(error) if error.is::<DirectDecodeFailure>() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn direct_send_binding(&self, id: &str) -> Result<Option<DirectSendBinding>> {
        self.direct_source_binding(id, false)
    }

    pub(in crate::rotation::store) fn direct_source_binding(
        &self,
        id: &str,
        first_submission: bool,
    ) -> Result<Option<DirectSendBinding>> {
        self.optional_direct(id)?
            .map(|record| {
                if first_submission {
                    self.direct_disclosure_binding(&record)
                } else {
                    self.binding_for_record(&record)
                }
            })
            .transpose()
    }

    pub fn direct_operation_identity(
        &self,
        id: &str,
    ) -> Result<Option<crate::network::IsolationId>> {
        Ok(self
            .optional_direct(id)?
            .map(|record| crate::network::IsolationId::direct_swap(&self.id, &record.id)))
    }
    fn require_direct_spending_policy(&self) -> Result<()> {
        ensure!(
            self.funding_permits.is_none(),
            "qualification_funding_denied: direct sends are not authorized by funding permits"
        );
        if self.funding_restriction
            == super::super::super::restriction::FundingRestriction::DenyNewFunding
        {
            self.funding_restriction
                .require_new_funding("direct_source_preparation")?;
        }
        Ok(())
    }
    pub(crate) fn require_operation_source_policy(
        &self,
        id: &str,
        action: &'static str,
    ) -> Result<()> {
        match self.optional_direct(id)? {
            Some(record) if record.kind == "send" && record.authority.is_some() => {
                self.binding_for_record(&record)?;
                self.require_direct_spending_policy()
            }
            _ => self.funding_restriction.require_new_funding(action),
        }
    }
    pub(crate) fn require_operation_preparation_available(&self, id: &str) -> Result<()> {
        self.require_operation_source_policy(id, "treasury_preparation")
    }
    pub(crate) fn require_direct_source_cost(
        &self,
        id: &str,
        principal: u64,
        fee: u64,
    ) -> Result<()> {
        let Some(binding) = self.direct_send_binding(id)? else {
            return Ok(());
        };
        ensure!(
            principal == binding.principal,
            "direct source principal binding mismatch"
        );
        let cost = principal
            .checked_add(fee)
            .context("direct source cost overflow")?;
        ensure!(
            binding
                .authority
                .max_debit_zatoshis
                .is_none_or(|maximum| cost <= maximum),
            crate::rotation::error::FundingCondition::CostLimit
        );
        Ok(())
    }
    pub(crate) fn require_direct_preparation_binding(
        &self,
        id: &str,
        pool: Option<&str>,
        recipient: &str,
        principal: u64,
        deadline: Option<u64>,
    ) -> Result<bool> {
        let Some(record) = self.optional_direct(id)? else {
            return Ok(false);
        };
        let binding = self.direct_disclosure_binding(&record)?;
        ensure!(
            pool.is_none()
                && binding.recipient == recipient
                && binding.principal == principal
                && binding.deadline == deadline,
            "persisted direct source binding mismatch"
        );
        Ok(true)
    }

    fn direct_disclosure_binding(&self, record: &DirectOperation) -> Result<DirectSendBinding> {
        let binding = self.binding_for_record(record)?;
        ensure!(
            record.source_closure.is_none(),
            "direct source closed before disclosure"
        );
        ensure!(
            record.disclosure_veto().is_none(),
            "direct provider outcome closes first source disclosure"
        );
        Ok(binding)
    }

    pub(crate) fn require_direct_source_admission(
        &self,
        id: &str,
    ) -> Result<Option<DirectSendBinding>> {
        self.optional_direct(id)?
            .map(|record| {
                let binding = self.direct_disclosure_binding(&record)?;
                ensure!(
                    !DirectSourceJournal::read(&self.db, id)?.has_transaction(),
                    "direct transaction already recorded"
                );
                if let Some(deadline) = binding.deadline {
                    ensure!(
                        crate::rotation::base::now()? < deadline,
                        crate::rotation::near::QuoteWindowExpired
                    );
                }
                Ok(binding)
            })
            .transpose()
    }

    pub(in crate::rotation::store) fn close_unpublished_direct_sources(
        &mut self,
        now: Option<u64>,
    ) -> Result<()> {
        // Caller exclusively owns the SDK and has drained accepted calculations.
        let tx = self.db.unchecked_transaction()?;
        let ids = {
            let mut statement = tx.prepare(
                "SELECT d.id FROM direct_operations d WHERE d.kind='send'
                 AND NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=d.id)
                 AND NOT EXISTS(SELECT 1 FROM treasury_operations o WHERE o.id=d.id)",
            )?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut changed = false;
        for id in ids {
            let Some(mut record) = self.direct_inventory_record(&id)? else {
                continue;
            };
            if record.kind != "send"
                || record.authority.is_none()
                || record.source_closure.is_some()
            {
                continue;
            }
            let journal = DirectSourceJournal::read(&tx, &id)?;
            if journal.has_transaction() {
                continue;
            }
            if journal.intent {
                record.close_source(DirectSourceClosure::InterruptedBeforePublication);
            } else {
                let Some(binding) = self.direct_inventory_binding(&record) else {
                    continue;
                };
                if !binding
                    .deadline
                    .zip(now)
                    .is_some_and(|(deadline, now)| now >= deadline)
                {
                    continue;
                }
                record.close_source(DirectSourceClosure::QuoteExpiredBeforePreparation);
            }
            self.write_direct(&record)?;
            changed = true;
        }
        tx.commit()?;
        if changed {
            self.note_spendability_changed();
            self.treasury_changes.notify_one();
            self.direct_changes.notify_one();
        }
        Ok(())
    }

    pub fn direct_send_action(&mut self, id: &str, now: Option<u64>) -> Result<DirectSendAction> {
        let mut record = self.direct_by_id(id)?;
        if record.kind != "send" || record.authority.is_none() || record.source_closure.is_some() {
            return Ok(DirectSendAction::NoAutomaticAction);
        }
        let binding = self.binding_for_record(&record)?;
        let journal = DirectSourceJournal::read(&self.db, id)?;
        if !journal.intent
            && !journal.has_transaction()
            && binding
                .deadline
                .zip(now)
                .is_some_and(|(deadline, now)| now >= deadline)
        {
            record.close_source(DirectSourceClosure::QuoteExpiredBeforePreparation);
            self.save_direct(&record)?;
            self.treasury_changes.notify_one();
            return Ok(DirectSendAction::NoAutomaticAction);
        }
        if record.disclosure_veto().is_some() {
            return Ok(DirectSendAction::NoAutomaticAction);
        }
        if journal.has_transaction() {
            if journal.outgoing && journal.factual && self.operation_pending(id)? {
                let operation = self.operation(id)?;
                if operation.attempts == 0 && operation.submission == "PREPARED" {
                    return Ok(DirectSendAction::Submit);
                }
            }
            return Ok(DirectSendAction::NoAutomaticAction);
        }
        if journal.intent || (binding.deadline.is_some() && now.is_none()) {
            return Ok(DirectSendAction::NoAutomaticAction);
        }
        self.require_operation_source_policy(id, "direct_source_preparation")?;
        Ok(DirectSendAction::Prepare(PrepareRequest {
            managed_funding: None,
            operation_id: id.into(),
            pool_id: None,
            recipient: binding.recipient,
            amount_zatoshis: binding.principal,
            deadline: binding.deadline,
        }))
    }
    /// A fixed derived diagnostic cannot change accepted authority or work ownership.
    pub fn direct_source_error(
        &mut self,
        id: &str,
        condition: Option<DirectSourceCondition>,
    ) -> Result<()> {
        let mut record = self.direct_by_id(id)?;
        ensure!(
            record.kind == "send" && record.authority.is_some(),
            "direct source authority is not accepted"
        );
        if record.source_closure.is_some() {
            return Ok(());
        }
        record.source_error = condition.map(|condition| condition.message().to_owned());
        let payload = seal(
            &self.key,
            &self.direct_aad(id),
            &serde_json::to_vec(&record)?,
        )?;
        self.db.execute(
            "UPDATE direct_operations SET payload=?2 WHERE id=?1",
            params![id, payload],
        )?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn direct_source_status(&self, id: &str) -> Result<Value> {
        self.project_direct_source_status(&self.direct_by_id(id)?, None)
    }

    pub(crate) fn project_direct_source_status(
        &self,
        record: &DirectOperation,
        canonical: Option<(i64, Option<u64>)>,
    ) -> Result<Value> {
        let id = &record.id;
        let journal = DirectSourceJournal::read(&self.db, id)?;
        let mut operation = journal.factual.then(|| self.operation(id)).transpose()?;
        if let (Some(operation), Some((_, height))) = (&mut operation, canonical) {
            if height.is_some() {
                operation.submission = "CONFIRMED".into();
            } else if operation.submission == "CONFIRMED" {
                operation.submission = "UNKNOWN".into();
            }
        }
        let binding_invalid = record.kind == "send"
            && record.authority.is_some()
            && self.binding_for_record(record).is_err();
        let closure = if journal.has_transaction() {
            None
        } else {
            record.source_closure.as_ref()
        };
        let mut source = serde_json::json!({
            "operation": operation, "preparation_accepted": journal.intent,
            "binding_invalid": binding_invalid,
            "source_error": record.source_error, "never_disclosed": closure,
        });
        if journal.disposition && !journal.factual {
            source["unavailable"] = Value::Bool(true);
        }
        if record.route == DirectRoute::Native {
            source["canonical_confirmation"] =
                serde_json::json!(canonical.map(|(revision, height)| {
                    serde_json::json!({"snapshot_revision": revision, "height": height})
                }));
        }
        Ok(source)
    }
    pub(crate) fn direct_source_succeeded(&self, id: &str) -> Result<bool> {
        let Some(record) = self.optional_direct(id)? else {
            return Ok(false);
        };
        let succeeded = record.send_succeeded();
        if succeeded && record.authority.is_some() {
            self.binding_for_record(&record)?;
        }
        Ok(succeeded)
    }

    pub(in crate::rotation::store) fn direct_source_succeeded_for_observation(
        &self,
        id: &str,
    ) -> Result<bool> {
        let record = match self.optional_direct(id) {
            Err(error) if error.is::<DirectDecodeFailure>() => {
                // The signed journal also owns reorg recovery after confirmation.
                self.signed_expiry_height(id)?;
                return Ok(false);
            }
            result => result?,
        };
        Ok(record.is_some_and(|record| {
            record.send_succeeded()
                && (record.authority.is_none() || self.direct_inventory_binding(&record).is_some())
        }))
    }
    pub(crate) fn direct_refund_probe(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<Option<DirectRefundProbe>> {
        let record = self.direct_operation(owner, id)?;
        let Some(provider) = record.status.as_ref().map(|status| &status["provider"]) else {
            return Ok(None);
        };
        if record.kind != "send"
            || record.route != DirectRoute::Near
            || provider["status"] != "REFUNDED"
        {
            return Ok(None);
        }
        let binding = self.binding_for_record(&record)?;
        let Some(address) = record.address else {
            return Ok(None);
        };
        let details = &provider["swapDetails"];
        let submitted_amount = if self
            .source_observation(id)?
            .is_some_and(|(_, attempts)| attempts > 0)
        {
            Some(self.operation(id)?.facts.amount_zatoshis)
        } else {
            None
        };
        let expected_zatoshis = details["refundedAmount"]
            .as_str()
            .and_then(|amount| crate::direct_swap::route::atomic(amount).ok())
            .and_then(|amount| u64::try_from(amount).ok())
            .filter(|amount| *amount > 0)
            .filter(|amount| {
                *amount <= binding.principal && submitted_amount == Some(binding.principal)
            });
        Ok(Some(DirectRefundProbe {
            address,
            provider: provider.clone(),
            expected_zatoshis,
        }))
    }

    pub(crate) fn direct_source_needed(&self) -> Result<bool> {
        let ids = self
            .db
            .prepare("SELECT id FROM direct_operations WHERE observe_receive=1 AND kind='send'")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            let Some(record) = self.direct_inventory_record(&id)? else {
                continue;
            };
            if record.source_closure.is_some() || record.disclosure_veto().is_some() {
                continue;
            }
            let Some(binding) = self.direct_inventory_binding(&record) else {
                continue;
            };
            let journal = DirectSourceJournal::read(&self.db, &id)?;
            if !journal.intent
                && !journal.has_transaction()
                && self.funding_restriction
                    != super::super::super::restriction::FundingRestriction::DenyNewFunding
                && self.funding_permits.is_none()
                && !binding.deadline.is_some_and(|deadline| {
                    crate::rotation::base::now()
                        .ok()
                        .is_none_or(|now| now >= deadline)
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::{
        store::preparation::{CalculationInputs, InputPool, OwnedInput},
        transaction::{PreparedTransaction, TransactionFacts},
    };
    use serde_json::json;

    use crate::rotation::store::test_support::fixture;
    fn native(store: &mut Store, request: &str, cap: Option<u64>) -> DirectOperation {
        let address = crate::rotation::near::test_shielded_refund(&store.network.chain());
        let (operation, _) = store.reserve_native("owner", "send", request, json!({"asset_id":crate::direct_swap::route::ZEC,"chain":"zec","amount":"50","recipient":address})).unwrap();
        store
            .accept_direct_send(
                &operation.id,
                None,
                DirectSendAuthority {
                    max_debit_zatoshis: cap,
                },
            )
            .unwrap()
    }
    fn inputs(recipient: &str) -> CalculationInputs {
        CalculationInputs {
            destination: recipient.into(),
            inputs: vec![OwnedInput {
                pool: InputPool::Ironwood,
                txid: format!("{:064x}", 1),
                output_index: 0,
            }],
        }
    }
    fn facts(fee: u64, deadline: Option<u64>) -> TransactionFacts {
        TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(100),
            expiry_height: 100,
            amount_zatoshis: 50,
            fee_zatoshis: fee,
            deadline,
        }
    }
    fn reseal_authority(
        store: &Store,
        operation: &DirectOperation,
        authority: Value,
    ) -> Result<()> {
        let mut record = serde_json::to_value(operation)?;
        if authority.is_null() {
            record.as_object_mut().unwrap().remove("authority");
        } else {
            record["authority"] = authority;
        }
        let payload = seal(
            &store.key,
            &store.direct_aad(&operation.id),
            &serde_json::to_vec(&record)?,
        )?;
        store.db.execute(
            "UPDATE direct_operations SET payload=?2 WHERE id=?1",
            params![operation.id, payload],
        )?;
        Ok(())
    }

    #[test]
    fn missing_native_authority_cannot_be_replaced_by_retry() -> Result<()> {
        let (_dir, mut store) = fixture(b"initial");
        let original = native(&mut store, "strict", Some(60));
        let id = &original.id;
        let unlimited = DirectSendAuthority {
            max_debit_zatoshis: None,
        };
        let mut damaged = original.clone();
        damaged.authority = None;
        store.save_direct(&damaged)?;
        assert!(
            store
                .accept_direct_send(id, None, unlimited.clone())
                .is_err()
        );
        reseal_authority(&store, &original, Value::Null)?;
        assert!(
            store
                .accept_direct_send(id, None, unlimited.clone())
                .is_err()
        );
        assert!(store.direct_by_id(id)?.authority.is_none());
        assert!(!DirectSourceJournal::read(&store.db, id)?.has_any());

        let (reserved, _) = store.reserve_native("owner", "send", "retry", original.terms)?;
        let accepted = store.accept_direct_send(&reserved.id, None, unlimited.clone())?;
        assert_eq!(accepted.authority.as_ref(), Some(&unlimited));
        let binding = store.direct_send_binding(&reserved.id)?.unwrap();
        store.accept_preparation(&reserved.id, None, 60, Some(inputs(&binding.recipient)))?;
        store.save_direct(&reserved)?;
        assert!(
            store
                .accept_direct_send(&reserved.id, None, unlimited)
                .is_err()
        );
        assert!(DirectSourceJournal::read(&store.db, &reserved.id)?.intent);
        Ok(())
    }

    #[test]
    fn malformed_authority_never_becomes_an_uncapped_send() -> Result<()> {
        let (_dir, mut store) = fixture(b"initial");
        let operation = native(&mut store, "strict", None);
        let id = &operation.id;
        store.require_direct_source_cost(id, 50, 10)?;
        for bad in [
            json!({}),
            json!([null]),
            json!({"max_fee_zatoshis":1}),
            json!({"max_debit_zatoshi":55}),
            json!({"max_debit_zatoshis":null,"other":1}),
            json!({"max_debit_zatoshis":"55"}),
            json!({"max_debit_zatoshis":55,"max_fee_zatoshis":null}),
        ] {
            reseal_authority(&store, &operation, bad)?;
            assert!(store.direct_send_action(id, None).is_err());
            assert!(store.require_direct_source_cost(id, 50, 10).is_err());
            assert!(store.prepared_bytes(id).is_err());
        }
        Ok(())
    }

    #[test]
    fn malformed_authority_preserves_signed_recovery_after_restart() -> Result<()> {
        for authority in [json!({"max_debt_zatoshis":60}), Value::Null] {
            signed_recovery_after_restart(authority)?;
        }
        Ok(())
    }

    fn signed_recovery_after_restart(authority: Value) -> Result<()> {
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let operation = native(&mut store, "signed", Some(60));
        let id = &operation.id;
        let binding = store.direct_send_binding(id)?.unwrap();
        store.accept_preparation(id, None, 60, Some(inputs(&binding.recipient)))?;
        let bytes = crate::rotation::store::test_support::transaction_raw(100);
        let revision =
            store.prepare_with_facts(id, 1, b"published", &bytes, Some(facts(10, None)))?;
        reseal_authority(&store, &operation, authority)?;
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )?;
        assert!(store.request_broadcast(id, 1, 1, false).is_err());
        assert_eq!(store.observation_operation(id)?.attempts, 0);
        assert!(!store.source_provider_fulfilled_for_scan(id)?);
        store.confirm_spend(id)?;
        let scan = SyncObservation {
            phase: SyncPhase::Ready,
            last_error: None,
            snapshot_revision: revision,
            started_snapshot_revision: None,
            checked_at: Some(100),
            checkpoint_at: 100,
            scanned_blocks: 99,
            target_height: Some(99),
            observed_tip_height: Some(99),
            height: Some(99),
            confirmations: 2,
            confirmed_pool_balances_zatoshis: None,
            confirmed_shielded_zatoshis: 1000,
            spendable_shielded_zatoshis: 1000,
        };
        let revision = store.save_sync_snapshot(revision, b"displaced", Some(scan))?;
        assert!(store.reopen_displaced_source(id, revision)?);
        assert!(store.operation_pending(id)?);
        assert_eq!(store.prepared_bytes(id)?.as_slice(), bytes.as_slice());
        assert!(store.request_broadcast(id, 1, 99, false).is_err());
        assert!(store.request_broadcast(id, 1, 99, true).is_err());
        // A displaced confirmation projects uncertainty even with no local disclosure.
        let attempts: i64 = store.db.query_row(
            "SELECT attempts FROM treasury_operations WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        assert_eq!(attempts, 0);
        Ok(())
    }

    #[test]
    fn old_fee_fields_do_not_limit_source_and_changed_retry_shape_fails_without_replacement() {
        let (_dir, mut store) = fixture(b"initial");
        let operation = native(&mut store, "old-fields", Some(60));
        let mut old = serde_json::to_value(&operation).unwrap();
        old["authority"]["max_fee_zatoshis"] = json!(1);
        old["terms"]["max_source_zatoshis"] = json!("1");
        let payload = seal(
            &store.key,
            &store.direct_aad(&operation.id),
            &serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        store
            .db
            .execute(
                "UPDATE direct_operations SET payload=?2 WHERE id=?1",
                params![operation.id, payload],
            )
            .unwrap();
        let saved = store.direct_request("owner", "send", "old-fields").unwrap();
        assert_eq!(saved.terms, old["terms"]);
        assert_eq!(
            saved.authority.as_ref().unwrap().max_debit_zatoshis,
            Some(60)
        );
        store
            .require_direct_source_cost(&operation.id, 50, 10)
            .unwrap();
        assert!(
            store
                .require_direct_source_cost(&operation.id, 50, 11)
                .is_err()
        );
        assert!(matches!(
            store.direct_send_action(&operation.id, None).unwrap(),
            DirectSendAction::Prepare(_)
        ));
        assert!(
            store
                .reserve_native("owner", "send", "old-fields", operation.terms.clone())
                .is_err()
        );
        assert_eq!(
            store
                .direct_request("owner", "send", "old-fields")
                .unwrap()
                .id,
            operation.id
        );
        let after: Vec<u8> = store
            .db
            .query_row(
                "SELECT payload FROM direct_operations WHERE id=?1",
                [&operation.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            unseal(&store.key, &store.direct_aad(&operation.id), &after)
                .unwrap()
                .as_slice(),
            serde_json::to_vec(&old).unwrap().as_slice()
        );
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        assert!(!store.status().unwrap().outgoing_pending);
    }

    #[test]
    fn native_authority_binds_actual_cost_and_survives_pause_and_config_changes() {
        let (_dir, mut store) = fixture(b"initial");
        store.pause_new_funding();
        let operation = native(&mut store, "native", Some(55));
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        assert!(store.require_preparation_available().is_err());
        store
            .require_operation_preparation_available(&operation.id)
            .unwrap();
        store
            .require_direct_source_cost(&operation.id, 50, 5)
            .unwrap();
        assert!(
            store
                .require_direct_source_cost(&operation.id, 50, 6)
                .is_err()
        );
        assert!(
            store
                .require_direct_source_cost(&operation.id, 49, 5)
                .is_err()
        );
        store
            .require_preparation_binding(&operation.id, None, &binding.recipient, 50, None)
            .unwrap();
        assert!(
            store
                .require_preparation_binding(&operation.id, None, "replacement", 50, None)
                .is_err()
        );
        assert!(
            store
                .require_preparation_binding(&operation.id, None, &binding.recipient, 51, None)
                .is_err()
        );
        assert!(
            store
                .require_preparation_binding(&operation.id, None, &binding.recipient, 50, Some(1))
                .is_err()
        );
        let retried = store
            .accept_direct_send(
                &operation.id,
                None,
                DirectSendAuthority {
                    max_debit_zatoshis: Some(1),
                },
            )
            .unwrap();
        assert_eq!(retried.authority, operation.authority);
        let DirectSendAction::Prepare(request) =
            store.direct_send_action(&operation.id, None).unwrap()
        else {
            panic!("native send must be preparable without UTC");
        };
        assert!(request.deadline.is_none());
        store.deny_new_funding();
        assert!(
            store
                .require_operation_preparation_available(&operation.id)
                .is_err()
        );
        assert!(
            store
                .accept_preparation(&operation.id, None, 55, Some(inputs(&binding.recipient)))
                .is_err()
        );
    }
    #[test]
    fn native_input_intent_handoff_publication_and_first_broadcast_keep_one_owner_after_restart() {
        use futures_util::FutureExt;
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let operation = native(&mut store, "handoff", Some(60));
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        assert!(store.treasury_observation_needed(&[]).unwrap());
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        store
            .direct_source_error(&operation.id, Some(DirectSourceCondition::Unavailable))
            .unwrap();
        assert!(
            store
                .direct_operation("owner", &operation.id)
                .unwrap()
                .source_error
                .is_some()
        );
        store.direct_source_error(&operation.id, None).unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.direct_source_needed().unwrap());
        assert!(matches!(
            store.direct_send_action(&operation.id, None).unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert!(matches!(
            store.direct_send_action(&operation.id, None).unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        let revision = store.snapshot().unwrap().0;
        let _ = store.direct_changes.notified().now_or_never();
        assert!(
            store
                .prepare_with_facts(
                    &operation.id,
                    revision,
                    b"bad publication",
                    crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                    Some(facts(11, None))
                )
                .is_err()
        );
        assert_eq!(store.snapshot().unwrap().0, revision);
        store
            .prepare_with_facts(
                &operation.id,
                revision,
                b"published",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(facts(10, None)),
            )
            .unwrap();
        assert!(store.direct_changes.notified().now_or_never().is_some());
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        assert!(matches!(
            store.direct_send_action(&operation.id, None).unwrap(),
            DirectSendAction::Submit
        ));
        let loaded = PreparedTransaction::load(&store, &operation.id).unwrap();
        assert_eq!(
            loaded.network_identity().unwrap(),
            crate::network::IsolationId::direct_swap(&treasury, &operation.id)
        );
        store.pause_new_funding();
        store.request_broadcast(&operation.id, 1, 1, false).unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(
            store
                .pending_sources_for_maintenance(None, false)
                .unwrap()
                .contains(&(operation.id.clone(), false))
        );
        assert!(store.require_unstarted_preparation(&operation.id).is_err());
        assert!(store.abandon_unprepared(&operation.id).is_err());
        let public = store
            .direct_source_status(&operation.id)
            .unwrap()
            .to_string();
        assert!(!public.contains("published") && !public.contains("inputs"));
    }

    #[test]
    fn interrupted_scan_checkpoint_fences_confirmed_inputs_before_and_after_open() -> Result<()> {
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let operation = native(&mut store, "checkpoint", Some(60));
        let binding = store.direct_send_binding(&operation.id)?.unwrap();
        let calculation = inputs(&binding.recipient);
        store.accept_preparation(&operation.id, None, 60, Some(calculation))?;
        let revision = store.prepare_with_facts(
            &operation.id,
            1,
            b"published",
            crate::rotation::store::test_support::transaction_raw(100).as_slice(),
            Some(facts(10, None)),
        )?;
        store.confirm_spend(&operation.id)?;
        assert!(!store.input_exclusions()?.blocks_spendability());
        let progress = crate::rotation::store::SyncObservation {
            phase: crate::rotation::store::SyncPhase::Syncing,
            last_error: None,
            snapshot_revision: revision,
            started_snapshot_revision: Some(revision),
            checked_at: None,
            checkpoint_at: 0,
            scanned_blocks: 1,
            target_height: Some(100),
            height: Some(1),
            observed_tip_height: None,
            confirmations: 2,
            confirmed_pool_balances_zatoshis: None,
            confirmed_shielded_zatoshis: 0,
            spendable_shielded_zatoshis: 0,
        };
        let partial = store.save_sync_snapshot(revision, b"partial scan", Some(progress))?;
        assert!(store.input_exclusions()?.reconciliation_pending);
        assert!(!store.input_exclusions()?.unknown);
        drop(store);
        let store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )?;
        assert_eq!(store.snapshot()?.0, partial);
        assert!(store.input_exclusions()?.reconciliation_pending);
        assert!(!store.input_exclusions()?.unknown);
        Ok(())
    }

    fn near(store: &mut Store, request_id: &str) -> DirectOperation {
        use crate::direct_swap::route::{Asset, SwapType, ZEC, request_on, validate_quote_on};
        let now = crate::rotation::base::now().unwrap();
        let refund = crate::rotation::near::test_shielded_refund(&store.network.chain());
        let (operation,_)=store.reserve_direct("owner","send",request_id,json!({"asset_id":"foreign:usd","chain":"foreign","amount":"1000","recipient":"destination"})).unwrap();
        store
            .save_direct_address(
                &operation.id,
                &refund,
                store.snapshot().unwrap().0,
                b"refund",
            )
            .unwrap();
        let origin = Asset {
            asset_id: ZEC.into(),
            blockchain: "zec".into(),
            decimals: 8,
            symbol: "ZEC".into(),
            metadata: Default::default(),
        };
        let destination = Asset {
            asset_id: "foreign:usd".into(),
            blockchain: "foreign".into(),
            decimals: 6,
            symbol: "USD".into(),
            metadata: Default::default(),
        };
        let request = request_on(
            &store.network.chain(),
            &origin,
            &destination,
            "destination",
            &refund,
            "1000",
            SwapType::ExactOutput,
            500,
            now + 3600,
            false,
        )
        .unwrap();
        let response = json!({"quoteRequest":request,"quote":{"amountIn":"50","minAmountIn":"45","amountOut":"1000","minAmountOut":"1000","depositAddress":"t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F","deadline":request["deadline"]}});
        let mut quote = validate_quote_on(&store.network.chain(), request, response, now).unwrap();
        quote.input = "1".into(); // Rebuild derived fields from the validated response at acceptance.
        store
            .accept_direct_send(
                &operation.id,
                Some(serde_json::to_value(quote).unwrap()),
                DirectSendAuthority {
                    max_debit_zatoshis: Some(60),
                },
            )
            .unwrap()
    }
    #[test]
    fn exclusive_reconstruction_closes_unpublished_direct_intents_and_expired_unstarted_quotes() {
        let (dir, mut store) = fixture(b"initial");
        let interrupted = native(&mut store, "interrupted", None);
        let native_unstarted = native(&mut store, "native-unstarted", None);
        let foreign_interrupted = near(&mut store, "foreign-interrupted");
        let expired = near(&mut store, "expired");
        let binding = store.direct_send_binding(&expired.id).unwrap().unwrap();
        let expiry = binding.deadline.unwrap();
        let valid = near(&mut store, "valid");
        let native_binding = store.direct_send_binding(&interrupted.id).unwrap().unwrap();
        for operation in [&interrupted, &foreign_interrupted, &expired] {
            store
                .direct_source_error(&operation.id, Some(DirectSourceCondition::Unavailable))
                .unwrap();
        }
        store
            .accept_preparation(
                &interrupted.id,
                None,
                60,
                Some(inputs(&native_binding.recipient)),
            )
            .unwrap();
        let mut foreign_inputs = inputs(&binding.recipient);
        foreign_inputs.inputs[0].output_index += 1;
        store
            .accept_preparation(&foreign_interrupted.id, None, 60, Some(foreign_inputs))
            .unwrap();
        assert!(
            !store
                .direct_source_never_disclosed(&interrupted.id)
                .unwrap()
        );
        assert!(matches!(
            store
                .direct_send_action(&interrupted.id, Some(expiry))
                .unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        assert!(matches!(
            store
                .direct_send_action(&valid.id, Some(expiry - 1))
                .unwrap(),
            DirectSendAction::Prepare(_)
        ));
        assert!(matches!(
            store.direct_send_action(&expired.id, Some(expiry)).unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        assert!(store.direct_source_never_disclosed(&expired.id).unwrap());
        store
            .close_unpublished_direct_sources(Some(expiry - 1))
            .unwrap();
        for original in [&interrupted, &foreign_interrupted] {
            assert!(store.direct_source_never_disclosed(&original.id).unwrap());
            assert!(!store.prepared_inputs(&original.id).unwrap().is_empty());
            assert!(!store.operation_pending(&original.id).unwrap());
            assert!(matches!(
                store.direct_send_action(&original.id, None).unwrap(),
                DirectSendAction::NoAutomaticAction
            ));
        }
        for operation in [&native_unstarted, &valid] {
            assert!(matches!(
                store
                    .direct_send_action(&operation.id, Some(expiry - 1))
                    .unwrap(),
                DirectSendAction::Prepare(_)
            ));
        }
        let treasury = store.id().to_owned();
        drop(store);
        let store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        for (original, outcome) in [
            (&interrupted, "interrupted_before_publication"),
            (&foreign_interrupted, "interrupted_before_publication"),
            (&expired, "quote_expired_before_preparation"),
        ] {
            let reopened = store.direct_operation("owner", &original.id).unwrap();
            assert_eq!(reopened.terms, original.terms);
            assert_eq!(reopened.quote, original.quote);
            assert_eq!(reopened.request_id, original.request_id);
            assert!(reopened.source_error.is_none());
            assert_eq!(
                store.direct_source_status(&original.id).unwrap()["never_disclosed"],
                outcome
            );
        }
    }

    #[test]
    fn direct_provider_terminal_veto_survives_display_correction() {
        let (_dir, mut store) = fixture(b"initial");
        let failed = near(&mut store, "failed-before-acceptance");
        let binding = store.direct_send_binding(&failed.id).unwrap().unwrap();
        store
            .require_preparation_binding(&failed.id, None, &binding.recipient, 50, binding.deadline)
            .unwrap();
        store
            .save_direct_status(&failed.id, json!({"provider":{"status":"FAILED"}}))
            .unwrap();
        assert!(
            store
                .accept_preparation(&failed.id, None, 60, Some(inputs(&binding.recipient)))
                .is_err()
        );
        let mut record = store.direct_by_id(&failed.id).unwrap();
        assert_eq!(
            record.first_disclosure_veto,
            Some(DirectDisclosureVeto::Failed)
        );
        record.status = Some(json!({"provider":{"status":"PENDING_DEPOSIT"}}));
        store.save_direct(&record).unwrap();
        assert!(
            store
                .accept_preparation(&failed.id, None, 60, Some(inputs(&binding.recipient)))
                .is_err()
        );
        assert!(!store.direct_source_never_disclosed(&failed.id).unwrap());

        let refunded = near(&mut store, "refunded-after-publication");
        let binding = store.direct_send_binding(&refunded.id).unwrap().unwrap();
        store
            .accept_preparation(&refunded.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &refunded.id,
                revision,
                b"published",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        store
            .save_direct_status(&refunded.id, json!({"provider":{"status":"REFUNDED"}}))
            .unwrap();
        let mut record = store.direct_by_id(&refunded.id).unwrap();
        assert_eq!(
            record.first_disclosure_veto,
            Some(DirectDisclosureVeto::Refunded)
        );
        record.status = Some(json!({"provider":{"status":"PENDING_DEPOSIT"}}));
        store.save_direct(&record).unwrap();
        store
            .close_unpublished_direct_sources(binding.deadline)
            .unwrap();
        assert!(store.request_broadcast(&refunded.id, 1, 1, false).is_err());
        assert_eq!(store.operation(&refunded.id).unwrap().attempts, 0);
        assert!(store.operation_pending(&refunded.id).unwrap());
        assert!(!store.direct_source_never_disclosed(&refunded.id).unwrap());
    }

    #[test]
    fn direct_quote_deadline_governs_disclosure_when_plaintext_deadline_disagrees() {
        let (_dir, mut store) = fixture(b"initial");
        let operation = near(&mut store, "deadline");
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        let deadline = binding.deadline.unwrap();
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        let raw = crate::rotation::store::test_support::transaction_raw(100);
        store
            .prepare_with_facts(
                &operation.id,
                store.snapshot().unwrap().0,
                b"published",
                &raw,
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        for saved_deadline in [None, Some(deadline + 1)] {
            let plaintext = serde_json::to_string(&facts(10, saved_deadline)).unwrap();
            store
                .db
                .execute(
                    "UPDATE treasury_operations SET facts=?2 WHERE id=?1",
                    params![operation.id, plaintext],
                )
                .unwrap();
            let prepared = PreparedTransaction::load(&store, &operation.id).unwrap();
            let protocol = prepared.facts().unwrap();
            assert_eq!(protocol.deadline, Some(deadline));
            assert!(
                protocol
                    .require_protocol_validity(|| Ok(deadline - 1), 1)
                    .is_ok()
            );
            assert!(
                protocol
                    .require_protocol_validity(|| Ok(deadline), 1)
                    .is_err()
            );
            assert!(
                store
                    .request_broadcast(&operation.id, deadline, 1, false)
                    .is_err()
            );
            assert_eq!(store.operation(&operation.id).unwrap().attempts, 0);
            assert_eq!(
                store.prepared_bytes(&operation.id).unwrap().as_slice(),
                raw.as_slice()
            );
            assert_eq!(store.signed_expiry_height(&operation.id).unwrap(), 100);
        }
        assert_eq!(
            store
                .request_broadcast(&operation.id, deadline - 1, 1, false)
                .unwrap(),
            1
        );
    }

    #[test]
    fn invalid_direct_binding_does_not_hide_healthy_inventory_or_shared_failures() {
        let (_dir, mut store) = fixture(b"initial");
        let mut invalid = near(&mut store, "invalid");
        invalid.quote.as_mut().unwrap()["input"] = json!("51");
        store.save_direct(&invalid).unwrap();
        let healthy = native(&mut store, "healthy", None);
        assert!(store.direct_send_binding(&invalid.id).is_err());
        assert_eq!(store.direct_pending().unwrap(), vec![healthy]);
        assert!(store.direct_source_needed().unwrap());
        let mut interrupted = near(&mut store, "invalid-with-intent");
        let binding = store.direct_send_binding(&interrupted.id).unwrap().unwrap();
        store
            .accept_preparation(&interrupted.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        interrupted.quote.as_mut().unwrap()["input"] = json!("51");
        store.save_direct(&interrupted).unwrap();
        store
            .close_unpublished_direct_sources(Some(u64::MAX))
            .unwrap();
        assert!(!store.direct_source_never_disclosed(&invalid.id).unwrap());
        assert!(
            store
                .direct_source_never_disclosed(&interrupted.id)
                .unwrap()
        );
        let saved = store.direct_source_status(&interrupted.id).unwrap();
        assert_eq!(saved["binding_invalid"], true);
        assert_eq!(saved["never_disclosed"], "interrupted_before_publication");
        assert_eq!(
            interrupted.quote,
            store.direct_by_id(&interrupted.id).unwrap().quote
        );
        assert!(!store.prepared_inputs(&interrupted.id).unwrap().is_empty());
        store
            .db
            .execute("DROP TABLE direct_operations", [])
            .unwrap();
        assert!(store.direct_pending().is_err());
        assert!(store.direct_source_needed().is_err());
        assert!(store.close_unpublished_direct_sources(None).is_err());
    }

    #[tokio::test]
    async fn direct_watcher_repairs_legacy_resolved_index_and_cancels_held_read() {
        use crate::direct_swap::{Config, Service};
        use std::sync::Arc;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        let (dir, mut store) = fixture(b"initial");
        let treasury_id = store.id().to_owned();
        let mut operation = near(&mut store, "legacy-resolved");
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        let raw = crate::rotation::store::test_support::transaction_raw(100);
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &operation.id,
                revision,
                b"journal",
                raw.as_slice(),
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
                [&operation.id],
            )
            .unwrap();
        operation.close_source(DirectSourceClosure::InterruptedBeforePublication);
        store.save_direct(&operation).unwrap();
        store
            .db
            .execute(
                "UPDATE direct_operations SET observe_receive=0 WHERE id=?1",
                [&operation.id],
            )
            .unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        drop(store);
        let state_path = dir.path().join("state");
        let key_path = dir.path().join("key");
        let store = Store::open(&state_path, &key_path, &treasury_id).unwrap();
        let (handle, worker) = StoreHandle::spawn(store);
        let entered = Arc::new(Notify::new());
        let app = axum::Router::new().route(
            "/v0/status",
            axum::routing::get({
                let entered = entered.clone();
                move || {
                    let entered = entered.clone();
                    async move {
                        entered.notify_one();
                        std::future::pending::<axum::Json<Value>>().await
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = crate::rotation::near::NearClient::test_at(&format!(
            "http://{}",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (treasury, commands) = crate::treasury::actor::channel();
        let service = Service::new(
            handle.clone(),
            treasury,
            near,
            serde_json::from_value(json!({})).unwrap(),
        );
        let stop = CancellationToken::new();
        let watcher = tokio::spawn({
            let (service, stop) = (service.clone(), stop.clone());
            async move { service.run(stop).await }
        });
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, entered.notified())
            .await
            .unwrap();
        let id = operation.id.clone();
        assert!(
            handle
                .call(move |s| Ok(s.direct_pending()?.remove(0).id == id))
                .await
                .unwrap()
        );
        service.stop_provider_reads();
        tokio::time::timeout(timeout, service.drain_provider_writes())
            .await
            .unwrap();
        let result = service
            .invoke(
                "owner",
                &Config::default(),
                "x402_treazury_swap_status",
                json!({"operation_id":operation.id,"refresh_provider":true}),
            )
            .await
            .unwrap();
        assert_eq!(result["provider_refresh"], "unavailable");
        assert!(result["operation"]["status"].is_null());
        assert!(result["source"]["never_disclosed"].is_null());
        assert_eq!(result["source"]["operation"]["attempts"], 0);
        assert!(commands.test_is_empty());
        stop.cancel();
        tokio::time::timeout(timeout, watcher)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop((service, handle));
        worker.await.unwrap();
        let reopened = Store::open(&state_path, &key_path, &treasury_id).unwrap();
        assert_eq!(
            reopened.prepared_bytes(&operation.id).unwrap().as_slice(),
            raw.as_slice()
        );
        assert!(!reopened.operation_pending(&operation.id).unwrap());
        http.abort();
    }

    #[test]
    fn direct_success_keeps_accepted_bytes_closed_after_correction_and_restart() {
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let operation = near(&mut store, "success-before-bytes");
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        for uncertain in ["SUCCESS", "REFUNDED"] {
            store
                .save_direct_status(&operation.id, json!({"provider":{"status":uncertain}}))
                .unwrap();
        }
        let raw = crate::rotation::store::test_support::transaction_raw(100);
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &operation.id,
                revision,
                b"after correction",
                raw.as_slice(),
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert_eq!(
            store
                .direct_operation("owner", &operation.id)
                .unwrap()
                .status
                .unwrap()["provider"]["status"],
            "REFUNDED"
        );
        assert_eq!(
            store.prepared_bytes(&operation.id).unwrap().as_slice(),
            raw.as_slice()
        );
        assert!(!store.operation_pending(&operation.id).unwrap());
        assert!(
            store
                .request_broadcast(&operation.id, binding.deadline.unwrap() - 1, 1, false)
                .is_err()
        );
        assert_eq!(store.operation(&operation.id).unwrap().attempts, 0);
    }

    #[test]
    fn direct_status_and_signed_source_closure_roll_back_together() {
        let (_dir, mut store) = fixture(b"initial");
        let operation = near(&mut store, "contradictory-closure");
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        let raw = crate::rotation::store::test_support::transaction_raw(100);
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &operation.id,
                revision,
                b"signed",
                raw.as_slice(),
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        let mut record = store.direct_by_id(&operation.id).unwrap();
        record.close_source(DirectSourceClosure::InterruptedBeforePublication);
        store.save_direct(&record).unwrap();
        assert_eq!(store.direct_pending().unwrap(), vec![record.clone()]);
        assert!(!store.direct_source_never_disclosed(&operation.id).unwrap());
        assert!(matches!(
            store
                .direct_send_action(&operation.id, Some(binding.deadline.unwrap() - 1))
                .unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        assert!(
            store
                .request_broadcast(&operation.id, binding.deadline.unwrap() - 1, 1, false)
                .is_err()
        );

        store.db.execute_batch("CREATE TEMP TRIGGER fail_closure BEFORE UPDATE OF state ON outgoing BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
        let success = json!({"provider":{"status":"SUCCESS"}});
        assert!(
            store
                .save_direct_status(&operation.id, success.clone())
                .is_err()
        );
        assert_eq!(store.direct_by_id(&operation.id).unwrap(), record);
        assert!(store.operation_pending(&operation.id).unwrap());
        assert_eq!(
            store.prepared_bytes(&operation.id).unwrap().as_slice(),
            raw.as_slice()
        );
        store
            .db
            .execute_batch("DROP TRIGGER fail_closure;")
            .unwrap();
        store.save_direct_status(&operation.id, success).unwrap();
        assert!(!store.operation_pending(&operation.id).unwrap());
        assert!(store.direct_pending().unwrap().is_empty());
        assert_eq!(store.operation(&operation.id).unwrap().attempts, 0);
    }

    #[test]
    fn near_source_acceptance_binds_original_quote_and_success_closes_exact_pending_bytes() {
        let (_dir, mut store) = fixture(b"initial");
        let operation = near(&mut store, "near");
        let binding = store.direct_send_binding(&operation.id).unwrap().unwrap();
        assert_eq!(binding.principal, 50);
        assert!(matches!(
            store.direct_send_action(&operation.id, None).unwrap(),
            DirectSendAction::NoAutomaticAction
        ));
        store
            .require_preparation_binding(
                &operation.id,
                None,
                &binding.recipient,
                50,
                binding.deadline,
            )
            .unwrap();
        assert!(
            store
                .require_preparation_binding(&operation.id, None, &binding.recipient, 50, None)
                .is_err()
        );
        store
            .accept_preparation(&operation.id, None, 60, Some(inputs(&binding.recipient)))
            .unwrap();
        assert_eq!(
            store.direct_pending().unwrap().len(),
            1,
            "provider status keeps its lane after input acceptance"
        );
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &operation.id,
                revision,
                b"near signed",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(facts(10, binding.deadline)),
            )
            .unwrap();
        store
            .save_direct_status(
                &operation.id,
                json!({"provider":{"status":"SUCCESS"},"observed_at":1}),
            )
            .unwrap();
        assert!(store.funding_operation_fulfilled(&operation.id).unwrap());
        assert!(!store.operation_pending(&operation.id).unwrap());
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(store.request_broadcast(&operation.id, 1, 1, false).is_err());
        assert!(!store.prepared_bytes(&operation.id).unwrap().is_empty());
    }

    #[test]
    fn near_accept_direct_send_rejects_missing_authority_on_non_fresh_records() {
        let authority = DirectSendAuthority {
            max_debit_zatoshis: Some(1_000_000),
        };
        for case in [
            "wrong_state",
            "missing_address",
            "source_closure",
            "source_journal",
        ] {
            let (_dir, mut store) = fixture(b"initial");
            let (mut record, _, ()) = store
                .reserve_direct_route(
                    "owner",
                    "send",
                    &format!("req-{case}"),
                    json!({"asset_id": "nep141:usdc", "recipient": "0x1", "amount": "100"}),
                    DirectRoute::Near,
                    |_| Ok(()),
                )
                .unwrap();
            if case != "missing_address" {
                let revision = store.snapshot().unwrap().0;
                store
                    .save_direct_address(&record.id, "utest1refund", revision, b"addr")
                    .unwrap();
                record = store.direct_by_id(&record.id).unwrap();
            }
            match case {
                "wrong_state" => {
                    record.state = "accepted".into();
                    store.save_direct(&record).unwrap();
                }
                "missing_address" => {}
                "source_closure" => {
                    record.close_source(DirectSourceClosure::InterruptedBeforePublication);
                    store.save_direct(&record).unwrap();
                }
                "source_journal" => {
                    let accepted = near(&mut store, "req-near-journal");
                    let binding = store.direct_send_binding(&accepted.id).unwrap().unwrap();
                    store
                        .accept_preparation(
                            &accepted.id,
                            None,
                            60,
                            Some(inputs(&binding.recipient)),
                        )
                        .unwrap();
                    record = accepted;
                    record.state = "unknown_create".into();
                    record.authority = None;
                    record.quote = None;
                    store.save_direct(&record).unwrap();
                }
                _ => unreachable!(),
            }
            let error = store
                .accept_direct_send(&record.id, None, authority.clone())
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("cannot replace missing authority on an existing direct send"),
                "case {case}: {error:#}"
            );
        }
    }
}
