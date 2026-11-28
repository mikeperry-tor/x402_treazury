//! Funding workflow journal. The source operation ID is allocated before any
//! calculation and remains immutable across crashes and ambiguous submissions.

use super::*;

/// Selected nominal sizing terms for one unsigned quote. `target` is the chosen
/// amount for this operation (or the fixed target); `ceiling` is the authorized
/// maximum. Neither is a minimum credited balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteTerms {
    pub target: U256,
    pub ceiling: U256,
}

/// Keep the USDC result separate from nominal sizing authority. Accepted output
/// quotes, including journals without an explicit mode, use one amount for both.
fn quote_amounts(value: &serde_json::Value) -> Result<(String, String)> {
    match value["request"]["swapType"].as_str() {
        Some("EXACT_INPUT") => {
            let quote: crate::rotation::near::Quote = serde_json::from_value(value.clone())?;
            Ok((
                quote.output_atomic()?.to_string(),
                quote.sizing_output_atomic()?.to_string(),
            ))
        }
        None | Some("EXACT_OUTPUT") => {
            let output = value["request"]["amount"]
                .as_str()
                .context("accepted output missing")?;
            Ok((output.to_owned(), output.to_owned()))
        }
        _ => anyhow::bail!("unsupported accepted quote mode"),
    }
}
// The current schema journals acceptance before any SDK calculation. A missing
// accepted intent AND outgoing journal proves that this code never calculated.
pub(crate) fn safely_unprepared(facts: &FundingFacts) -> bool {
    facts.source_closed
        || (!facts.preparation_accepted
            && !facts.source_pending
            && facts.source_submission.is_none())
}
pub(crate) fn can_recover_facts(facts: &FundingFacts) -> bool {
    !facts.provider_success
        && facts.source_submission.as_deref().map_or_else(
            || safely_unprepared(facts),
            |submission| {
                submission != "CONFIRMED" || facts.provider_failed || facts.provider_refunded
            },
        )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FundingPhase {
    Allocated,
    Quoted,
    Preparing,
    Prepared,
    DepositPending,
    Swapping,
    VerifyingCredit,
    Complete,
    RefundPending,
    RecoveryRequired,
}
impl FundingPhase {
    fn permits(&self, next: &Self) -> bool {
        use FundingPhase::*;
        matches!(
            (self, next),
            (Allocated, Quoted)
                | (Quoted, Preparing)
                | (Preparing, Prepared)
                | (Prepared, DepositPending)
                | (DepositPending, Swapping)
                | (Swapping, VerifyingCredit)
                | (DepositPending, VerifyingCredit)
                | (DepositPending | Swapping | VerifyingCredit, RefundPending)
                | (
                    Allocated
                        | Quoted
                        | Preparing
                        | Prepared
                        | DepositPending
                        | Swapping
                        | VerifyingCredit
                        | RefundPending,
                    RecoveryRequired
                )
        )
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FundingJob {
    pub id: String,
    pub pool_id: String,
    pub pool_name: String,
    pub wallet_id: String,
    pub recipient: String,
    /// Original allocation floor; not the selected or credited amount.
    pub target: String,
    /// Selected nominal USDC amount for the current operation.
    #[serde(default)]
    pub selected_output: Option<String>,
    /// Expected USDC output of the accepted executable quote.
    #[serde(default)]
    pub accepted_output: Option<String>,
    pub phase: FundingPhase,
    pub operation_id: String,
    pub attempts: u32,
    pub started_at: Option<u64>,
    pub error_streak: u32,
    pub timed_out: bool,
    pub next_poll: u64,
    pub last_error: Option<String>,
    /// Local time of the last committed, binding-validated NEAR response.
    /// Advisory reporting only; not the provider's update time or current status.
    #[serde(default)]
    pub provider_observed_at: Option<u64>,
    /// Saved terminal provider evidence, distinct from local workflow phase.
    #[serde(default)]
    pub provider_outcome: Option<String>,
}
/// Exact persisted obligations for one attempt. This is a read snapshot of the
/// existing journals, not another durable work state or source of authority.
#[derive(Debug, Default)]
pub struct FundingFacts {
    /// Current claim eligibility for an uncredited, never-submitted attempt.
    /// Mutation boundaries still check actual preparation/submission authority.
    pub new_funding_allowed: bool,
    pub source_pending: bool,
    pub preparation_accepted: bool,
    pub initial_credit_recorded: bool,
    pub accepted_quote: bool,
    pub archived: bool,
    /// Exact operation/job archive plus zero remaining source liability.
    pub source_closed: bool,
    pub refund_reserve_released: bool,
    pub provider_success: bool,
    pub claim_fulfilled: bool,
    pub archived_credit_pending: bool,
    pub provider_failed: bool,
    pub provider_refunded: bool,
    pub refund_observed: bool,
    pub provider_incomplete: bool,
    pub source_submission: Option<String>,
    pub source_attempts: u32,
}
impl FundingFacts {
    pub(crate) fn source_never_disclosed(&self) -> bool {
        self.source_closed && self.source_submission.is_none()
    }
    /// Fresh allocations cannot receive swap credit before source work is accepted.
    /// Keep uncertain, completed and recovered source attempts observable across restart.
    pub(crate) fn credit_needed(&self) -> bool {
        !self.initial_credit_recorded
            && (self.claim_fulfilled
                || self.archived_credit_pending
                || (!self.source_never_disclosed()
                    && (self.preparation_accepted
                        || self.source_pending
                        || self.source_submission.is_some()
                        || self.source_attempts > 0)))
    }
    pub(crate) fn credited_source_settlement_due(&self) -> bool {
        self.initial_credit_recorded
            && (self.claim_fulfilled || (!self.source_pending && !self.preparation_accepted))
    }
    pub fn status_needed(&self) -> bool {
        !self.source_never_disclosed()
            && self.accepted_quote
            && (self.source_attempts > 0
                || self.source_submission.as_deref() == Some("CONFIRMED")
                || self.provider_incomplete)
            && !self.provider_success
            && !(self.provider_refunded && self.refund_observed)
    }
    pub(crate) fn recovery_due(&self) -> bool {
        self.preparation_accepted
            || self.source_closed
            || self.provider_failed
            || self.provider_refunded
            || self.provider_incomplete
    }
    pub(crate) fn closed_source_expired(&self) -> bool {
        self.source_closed && self.source_submission.as_deref() == Some("EXPIRED")
    }
    pub fn refund_observation_needed(&self) -> bool {
        !self.provider_success
            && (self.provider_failed || self.provider_refunded)
            && !self.refund_observed
    }
    pub fn source_reconciliation_needed(&self) -> bool {
        !self.provider_success && self.source_pending && self.source_attempts > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationRequirement {
    pub operation_id: Option<String>,
    pub amount: String,
    pub recorded: bool,
}

/// Transaction-local interpretation of persisted accepted terms. Callers must
/// never substitute current configuration for an outstanding operation's output.
pub fn applicable_requirement(db: &Connection, job: &str) -> Result<DestinationRequirement> {
    type RequirementRow = (
        Option<String>,
        Option<String>,
        String,
        String,
        bool,
        Option<String>,
        Option<String>,
        String,
    );
    let (recorded_operation, recorded_amount, original, operation, accepted, output, recipient, address):
        RequirementRow = db.query_row(
        "SELECT f.readiness_operation,f.readiness_requirement,f.target,j.operation_id,j.quote IS NOT NULL,j.accepted_output,j.accepted_recipient,w.address FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id JOIN wallets w ON w.id=f.wallet_id WHERE f.id=?1",
        [job], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)))?;
    if let Some(amount) = recorded_amount {
        return Ok(DestinationRequirement {
            operation_id: recorded_operation,
            amount,
            recorded: true,
        });
    }
    if accepted {
        let output = output.context("accepted destination requirement missing")?;
        ensure!(
            recipient
                .as_deref()
                .context("accepted recipient missing")?
                .parse::<alloy_primitives::Address>()?
                == address.parse::<alloy_primitives::Address>()?,
            "accepted destination binding mismatch"
        );
        amount(&output)?;
        Ok(DestinationRequirement {
            operation_id: Some(operation),
            amount: output,
            recorded: false,
        })
    } else {
        Ok(DestinationRequirement {
            operation_id: None,
            amount: original,
            recorded: false,
        })
    }
}

/// The wallet's unique initial claim is consumed by its first positive observed
/// credit. It is never reopened by spending, reorgs, refunds or provider flags.
/// Existing readiness columns retain this fact; they no longer certify a target.
fn record_initial_credit(
    db: &Connection,
    wallet: &str,
    balance: U256,
    funding_changes: &tokio::sync::Notify,
) -> Result<bool> {
    if balance > U256::ZERO {
        let correlation = db
            .query_row(
                "SELECT j.operation_id FROM funding_jobs f LEFT JOIN funding_progress j ON j.job_id=f.id
                 WHERE f.wallet_id=?1 AND f.readiness_requirement IS NULL",
                [wallet],
                |row| Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned)),
            )
            .optional()?;
        if let Some(operation) = correlation
            && db.execute(
                "UPDATE funding_jobs SET readiness_operation=?2,readiness_requirement=?3,readiness_capacity=?3
                 WHERE wallet_id=?1 AND readiness_requirement IS NULL",
                params![wallet, operation, balance.to_string()],
            )? != 0
        {
            // Eligibility reads queue on the same Store owner and run after this
            // transaction completes. A rollback causes only a redundant read.
            funding_changes.notify_one();
            return Ok(true);
        }
    }
    initial_credit_recorded(db, wallet)
}

/// Publish a consumed claim and report whether the group gains a READY reserve.
pub(super) fn publish_observed_credit(
    db: &Connection,
    wallet: &str,
    balance: U256,
    funding_changes: &tokio::sync::Notify,
) -> Result<bool> {
    if record_initial_credit(db, wallet, balance, funding_changes)? {
        return publish_initial_credit(db, wallet);
    }
    Ok(false)
}
pub(crate) fn initial_credit_recorded(db: &Connection, wallet: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT readiness_requirement IS NOT NULL FROM funding_jobs WHERE wallet_id=?1",
        [wallet],
        |r| r.get(0),
    )?)
}
/// The historical table name is retained: these are proven non-disclosed
/// resets, including quote refreshes and calculations lost before publication.
fn non_disclosed_reset(db: &Connection, job: &str, operation: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM funding_recovery r JOIN funding_quote_refreshes q ON q.operation_id=r.operation_id WHERE r.job_id=?1 AND r.operation_id=?2) AND NOT EXISTS(SELECT 1 FROM outgoing WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM expired_operations WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?2)",params![job,operation],|r|r.get(0))?)
}
pub(super) fn source_attempt_closed(db: &Connection, job: &str, operation: &str) -> Result<bool> {
    if non_disclosed_reset(db, job, operation)? {
        return Ok(true);
    }
    Ok(db.query_row("SELECT (NOT EXISTS(SELECT 1 FROM outgoing WHERE id=?1) AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1) AND NOT EXISTS(SELECT 1 FROM expired_operations WHERE id=?1) AND NOT EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1) AND NOT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL)) OR (EXISTS(SELECT 1 FROM outgoing WHERE id=?1 AND state='RESOLVED') AND (EXISTS(SELECT 1 FROM expired_operations WHERE id=?1) OR EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1 AND submission='CONFIRMED')))",[operation],|r|r.get(0))?)
}

pub(super) fn verified_funding_source_expiry(db: &Connection, operation: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM expired_operations e JOIN outgoing x ON x.id=e.id
            WHERE e.id=?1 AND x.state='RESOLVED'
              AND e.revision=(SELECT MAX(revision) FROM snapshots)
              AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=e.id AND t.submission='CONFIRMED')
        )",
        [operation],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
pub(crate) fn record_readiness(
    db: &Connection,
    wallet: &str,
    support: &super::evidence::BalanceSupport,
) -> Result<bool> {
    record_initial_credit(
        db,
        wallet,
        support.observation.available(),
        &tokio::sync::Notify::new(),
    )
}

impl Store {
    /// Persist a current advisory read against the captured initial operation.
    /// A positive credit consumes that wallet's unique claim, including partial credit.
    #[cfg(test)]
    pub(crate) fn record_funding_balance(
        &mut self,
        job: &str,
        operation: &str,
        wallet: &str,
        recipient: &str,
        balance: U256,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (pool,address):(String,String)=tx.query_row("SELECT w.pool_id,w.address FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id JOIN funding_progress j ON j.job_id=f.id WHERE f.id=?1 AND j.operation_id=?2 AND w.id=?3",params![job,operation,wallet],|r|Ok((r.get(0)?,r.get(1)?)))?;
        ensure!(
            address.parse::<alloy_primitives::Address>()?
                == recipient.parse::<alloy_primitives::Address>()?,
            "initial credit recipient changed"
        );
        tx.execute("UPDATE wallets SET balance=?2,low_balance=refresh_pending,balance_refresh_error=NULL WHERE id=?1",params![wallet,balance.to_string()])?;
        let new_reserve = publish_observed_credit(&tx, wallet, balance, &self.funding_changes)?;
        tx.commit()?;
        let usable_ready =
            new_reserve && self.usable_managed_signer(&pool, wallet, Some(&address))?;
        self.note_refill_balance_change(&pool, usable_ready, new_reserve);
        self.notify_capacity_changed(&pool);
        Ok(())
    }
    /// One configured group, two independent vacancy commits. Failure in one
    /// slot never rolls back another or changes an existing operation.
    pub(crate) fn fill_funding_vacancies(&mut self, name: &str) -> Result<()> {
        self.fill_vacancies(name, true)
    }

    /// Bootstrap retries vacancies without replacing its captured generations.
    pub(crate) fn fill_bootstrap_vacancies(&mut self, name: &str) -> Result<()> {
        self.fill_vacancies(name, false)
    }

    fn fill_vacancies(&mut self, name: &str, replace_completed: bool) -> Result<()> {
        let pool: Option<String> = self
            .db
            .query_row(
                "SELECT id FROM pools WHERE name=?1 AND enabled=1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        let Some(pool) = pool else {
            return Ok(());
        };
        let mut failure = None;
        for kind in [super::AllocationKind::Small, super::AllocationKind::Large] {
            let replacement = if replace_completed {
                self.replace_completed_reserve(&pool, kind)
            } else {
                Ok(())
            };
            if let Err(error) =
                replacement.and_then(|()| self.allocate_capacity_kind(&pool, kind, true))
            {
                let busy = super::database_busy(&error);
                failure.get_or_insert(error);
                if busy {
                    break;
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn funding_facts(&self, job: &str, operation: &str) -> Result<FundingFacts> {
        let attempt = self.read_attempt_request(job, operation)?;
        ensure!(attempt.current, FundingAttemptEvidenceError::Missing);
        self.attempt_facts(job, operation, attempt, true)
    }

    /// Follow readable archived deliveries even when the current attempt is
    /// unreadable. The fallback grants only destination observation.
    pub(crate) fn funding_work_facts(&self, job: &str, operation: &str) -> Result<FundingFacts> {
        let mut facts = match self.funding_facts(job, operation) {
            Ok(facts) => facts,
            Err(error) if error.is::<FundingAttemptEvidenceError>() => {
                let fallback = self.archived_credit_facts(job, Some(operation))?;
                return if fallback.credit_needed() {
                    Ok(fallback)
                } else {
                    Err(error)
                };
            }
            Err(error) => return Err(error),
        };
        if !facts.initial_credit_recorded && !facts.claim_fulfilled {
            facts.archived_credit_pending = self.archived_delivery_pending(job, Some(operation))?;
        }
        Ok(facts)
    }

    pub(super) fn archived_credit_facts(
        &self,
        job: &str,
        current: Option<&str>,
    ) -> Result<FundingFacts> {
        let initial_credit_recorded = self.db.query_row(
            "SELECT readiness_requirement IS NOT NULL FROM funding_jobs WHERE id=?1",
            [job],
            |row| row.get(0),
        )?;
        let mut facts = FundingFacts {
            initial_credit_recorded,
            ..FundingFacts::default()
        };
        if !initial_credit_recorded {
            facts.claim_fulfilled = optional_provider_evidence(
                self.funding_evidence().claim_has_success(&self.db, job),
            )?;
            facts.archived_credit_pending =
                !facts.claim_fulfilled && self.archived_delivery_pending(job, current)?;
        }
        Ok(facts)
    }

    fn archived_delivery_pending(&self, job: &str, current: Option<&str>) -> Result<bool> {
        let mut query = self.db.prepare(
            "SELECT r.operation_id FROM funding_recovery r
             JOIN treasury_operations t ON t.id=r.operation_id
             WHERE r.job_id=?1 AND r.operation_id IS NOT ?2 AND r.quote IS NOT NULL
               AND (t.submission='CONFIRMED'
                    OR (t.attempts>0 AND EXISTS(SELECT 1 FROM outgoing x
                                                WHERE x.id=t.id AND x.state='PREPARED')))",
        )?;
        for operation in query.query_map(params![job, current], |row| {
            Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
        })? {
            let Some(operation) = operation? else {
                continue;
            };
            match self.read_attempt_request(job, &operation) {
                Ok(attempt) => {
                    let (_, failed, refunded, _) = attempt.flags;
                    if !refunded && (!failed || archived_source_reconfirmed(&self.db, &operation)?)
                    {
                        return Ok(true);
                    }
                }
                Err(error) if error.is::<FundingAttemptEvidenceError>() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    pub fn funding_attempt_facts(&self, job: &str, operation: &str) -> Result<FundingFacts> {
        let attempt = self.read_attempt_request(job, operation)?;
        self.attempt_facts(job, operation, attempt, true)
    }

    pub(crate) fn funding_status_needed(&self, job: &str, operation: &str) -> Result<bool> {
        let attempt = self.read_attempt_request(job, operation)?;
        Ok(self
            .attempt_facts(job, operation, attempt, false)?
            .status_needed())
    }

    fn attempt_facts(
        &self,
        job: &str,
        operation: &str,
        attempt: AttemptRequest,
        inspect_claim: bool,
    ) -> Result<FundingFacts> {
        let (initial_credit_recorded, enabled, source_pending, preparation_accepted, (submission, attempts)) =
            self.db.query_row(
                "SELECT f.readiness_requirement IS NOT NULL,p.enabled,
                        x.state IS 'PREPARED' OR (o.id IS NOT NULL AND x.id IS NULL),
                        EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=?2 AND n.preparation IS NOT NULL),
                        o.submission,COALESCE(o.attempts,0),o.id IS NOT NULL OR x.id IS NOT NULL,
                        EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=?2)
                 FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id
                 JOIN pools p ON p.id=f.pool_id
                 LEFT JOIN outgoing x ON x.id=?2 LEFT JOIN treasury_operations o ON o.id=?2
                 WHERE f.id=?1",
                params![job,operation],
                |row| Ok((row.get(0)?,row.get::<_,bool>(1)?,row.get::<_,bool>(2)?,row.get(3)?,
                    observation_disclosure(row,4,5,row.get(6)?,row.get(7)?)?)),
            ).optional()?.context(FundingAttemptEvidenceError::Missing)?;
        let source_closed = attempt.archived && source_attempt_closed(&self.db, job, operation)?;
        let (provider_success, provider_failed, provider_refunded, provider_incomplete) =
            attempt.flags;
        let claim_success = if inspect_claim {
            match self.funding_evidence().claim_succeeded(&self.db, operation) {
                Ok(success) => Some(success),
                Err(error) if error.is::<FundingAttemptEvidenceError>() => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let mut facts = FundingFacts {
            initial_credit_recorded,
            accepted_quote: attempt.quote.is_some(),
            archived: attempt.archived,
            source_closed,
            refund_reserve_released: reserve_replacement::job_released(&self.db, job)?,
            provider_success,
            claim_fulfilled: claim_success == Some(true),
            archived_credit_pending: false,
            provider_failed,
            provider_refunded,
            provider_incomplete,
            source_submission: submission,
            source_attempts: u32::try_from(attempts).unwrap_or(1),
            refund_observed: self.funding_refund_observed(operation)?,
            new_funding_allowed: false,
            source_pending: source_pending
                && !(provider_success && !self.operation_pending(operation)?),
            preparation_accepted,
        };
        facts.new_funding_allowed = claim_success == Some(false)
            && attempt.current
            && enabled
            && !facts.refund_reserve_released
            && (facts.source_never_disclosed()
                || (!facts.provider_failed
                    && !facts.provider_refunded
                    && !facts.provider_incomplete
                    && !self.source_previously_closed(operation)?
                    && facts.source_attempts == 0
                    && facts.source_submission.as_deref() != Some("CONFIRMED")))
            && !facts.initial_credit_recorded
            && self.funding_restriction == super::super::restriction::FundingRestriction::Ordinary
            && capacity::funding_claim_present(&self.db, job)?;
        Ok(facts)
    }

    /// Use exact attempt bindings and current source closure evidence. A
    /// private calculation or a native zero-attempt journal cannot stall delivery.
    pub(super) fn stalled_reserve_attempt(
        &self,
        job: &str,
        credit_present: bool,
    ) -> Result<Option<(String, &'static str)>> {
        let mut query = self.db.prepare(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1
             UNION SELECT operation_id FROM funding_recovery WHERE job_id=?1",
        )?;
        let mut found = false;
        let mut damaged = None;
        for operation in query.query_map([job], |row| {
            Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
        })? {
            let Some(operation) = operation? else {
                damaged.get_or_insert(FundingAttemptEvidenceError::Missing.into());
                continue;
            };
            found = true;
            if non_disclosed_reset(&self.db, job, &operation)? {
                continue;
            }
            let attempt = match self.read_attempt_request(job, &operation) {
                Ok(attempt) => attempt,
                Err(error) if error.is::<FundingAttemptEvidenceError>() => {
                    damaged.get_or_insert(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let (success, _, refunded, incomplete) = attempt.flags;
            let disposition = self.source_observation(&operation)?;
            let reason = if success {
                if credit_present {
                    continue;
                }
                "NEAR reports success but the Base credit is missing"
            } else if verified_funding_source_expiry(&self.db, &operation)?
                && self.funding_expiry_scan_current()?
            {
                continue;
            } else if let Some((submission, attempts)) = disposition
                && (attempts > 0 || submission == "CONFIRMED")
            {
                if submission == "CONFIRMED"
                    && refunded
                    && source_attempt_closed(&self.db, job, &operation)?
                    && self.funding_refund_observed(&operation)?
                {
                    continue;
                }
                if refunded {
                    "NEAR reports a refund but no confirmed Ironwood receipt is visible"
                } else if incomplete {
                    "NEAR reports an incomplete deposit"
                } else if attempt.archived {
                    "an archived swap can still deliver"
                } else {
                    "the disclosed swap has no settled Base credit"
                }
            } else if incomplete {
                "NEAR reports an incomplete deposit"
            } else {
                let missing_facts = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1)
                     AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1)",
                    [&operation],
                    |row| row.get::<_, bool>(0),
                )?;
                if missing_facts {
                    "the saved deposit has uncertain disclosure history"
                } else {
                    continue;
                }
            };
            return Ok(Some((operation, reason)));
        }
        ensure!(
            found,
            anyhow::Error::new(FundingAttemptEvidenceError::Missing)
                .context(super::scheduling::FundingDecodeFailure)
        );
        damaged.map_or(Ok(None), Err)
    }

    fn released_credit_state(&self, job: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT (m.prior_credit=0 AND f.readiness_requirement IS NOT NULL)
             FROM reserve_releases m JOIN funding_jobs f ON f.id=m.job_id WHERE f.id=?1",
            [job],
            |row| row.get(0),
        )?)
    }

    /// An unsettled or unreadable attempt remains observable after its job
    /// changes current operation or is marked complete.
    pub(super) fn released_credit_pending(&self, job: &str) -> Result<bool> {
        match self.stalled_reserve_attempt(job, self.released_credit_state(job)?) {
            Ok(attempt) => Ok(attempt.is_some()),
            Err(error)
                if error.is::<super::scheduling::FundingDecodeFailure>()
                    || error.is::<FundingAttemptEvidenceError>() =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn wallet_retirement_delivery_pending(&self, wallet: &str) -> Result<bool> {
        let release = self
            .db
            .query_row(
                "SELECT f.id FROM reserve_releases m JOIN funding_jobs f ON f.id=m.job_id
             WHERE f.wallet_id=?1",
                [wallet],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(job) = release else {
            return destination_obligation_pending_with_evidence(
                &self.db,
                wallet,
                Some(&self.funding_evidence()),
            );
        };
        Ok(self.reserve_source_work_pending(&job)?
            || self.released_credit_pending(&job)?
            || destination_obligation_pending_with_evidence(
                &self.db,
                wallet,
                Some(&self.funding_evidence()),
            )?)
    }

    pub(super) fn reserve_source_work_pending(&self, job: &str) -> Result<bool> {
        let mut query = self.db.prepare(
            "WITH attempts AS (
                SELECT operation_id FROM funding_progress WHERE job_id=?1
                UNION SELECT operation_id FROM funding_recovery WHERE job_id=?1
            )
            SELECT a.operation_id,n.preparation IS NOT NULL OR COALESCE(x.state='PREPARED',0),
                   e.id IS NOT NULL,COALESCE(x.state='RESOLVED',0) AND e.id IS NULL
                   AND NOT EXISTS(SELECT 1 FROM treasury_operations t
                                  WHERE t.id=a.operation_id AND t.submission='CONFIRMED')
            FROM attempts a
            LEFT JOIN operation_network n ON n.operation_id=a.operation_id
            LEFT JOIN outgoing x ON x.id=a.operation_id
            LEFT JOIN expired_operations e ON e.id=a.operation_id
                AND NOT EXISTS(SELECT 1 FROM treasury_operations t
                               WHERE t.id=a.operation_id AND t.submission='CONFIRMED')
            WHERE n.preparation IS NOT NULL OR x.id IS NOT NULL OR e.id IS NOT NULL",
        )?;
        for candidate in query.query_map([job], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })? {
            let (operation, preparing, expired, unproven_resolution) = candidate?;
            if preparing && !non_disclosed_reset(&self.db, job, &operation)?
                || expired
                    && (!verified_funding_source_expiry(&self.db, &operation)?
                        || !self.funding_expiry_scan_current()?)
                || unproven_resolution && !self.managed_source_provider_fulfilled(&operation)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_attempt_request(&self, job: &str, operation: &str) -> Result<AttemptRequest> {
        self.funding_evidence()
            .read_attempt_request(&self.db, job, operation)
    }

    pub(super) fn funding_evidence(&self) -> FundingEvidence<'_> {
        FundingEvidence::new(&self.key, &self.id, self.network.name())
    }

    /// NEAR owns settlement of this exact accepted swap, not SDK source history.
    pub(crate) fn funding_operation_fulfilled(&mut self, operation: &str) -> Result<bool> {
        operation_job(&self.db, operation)?;
        let direct_success = self.direct_source_succeeded(operation)?;
        self.close_fulfilled_operation(operation, direct_success)
    }

    pub(crate) fn signed_operation_fulfilled_for_observation(
        &mut self,
        operation: &str,
    ) -> Result<bool> {
        let direct_success = self.direct_source_succeeded_for_observation(operation)?;
        self.close_fulfilled_operation(operation, direct_success)
    }

    fn close_fulfilled_operation(&mut self, operation: &str, direct_success: bool) -> Result<bool> {
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self.db.transaction()?;
        let mut resolved_outgoing = if direct_success {
            tx.execute(
                "UPDATE outgoing SET state='RESOLVED' WHERE id=?1 AND state='PREPARED'",
                [operation],
            )? > 0
        } else {
            false
        };
        let closed = close_fulfilled_source(&tx, &evidence, operation)?;
        resolved_outgoing |= closed.resolved_outgoing;
        let fulfilled = closed.fulfilled || direct_success;
        tx.commit()?;
        if resolved_outgoing {
            self.note_spendability_changed();
        } else if fulfilled {
            self.notify_all_capacity_changed();
        }
        Ok(fulfilled)
    }

    /// Verified non-inclusion and source expiry allow a fresh attempt even
    /// when the provider reports a refund. Other bound refunds require a
    /// confirmed receipt at the saved receiver and original source closure.
    pub(crate) fn funding_retry_allowed(&self, job: &str, operation: &str) -> Result<bool> {
        let attempt = self.read_attempt_request(job, operation)?;
        ensure!(attempt.current, FundingAttemptEvidenceError::Missing);
        let (success, _, refunded, incomplete) = attempt.flags;
        let (attempts, confirmed, no_journal, expired, released) = self.db.query_row(
            "SELECT COALESCE(o.attempts,0),COALESCE(o.submission='CONFIRMED',0),
                NOT EXISTS(SELECT 1 FROM outgoing WHERE id=j.operation_id) AND o.id IS NULL,
                o.submission,o.id IS NOT NULL,EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=j.operation_id),
                EXISTS(SELECT 1 FROM reserve_releases m WHERE m.job_id=j.job_id)
             FROM funding_progress j LEFT JOIN treasury_operations o ON o.id=j.operation_id
             WHERE j.job_id=?1 AND j.operation_id=?2",
            params![job,operation],
            |r| Ok((observation_disclosure(r,3,0,r.get(4)?,r.get(5)?)?.1,
                r.get::<_,bool>(1)?,r.get::<_,bool>(2)?,r.get::<_,bool>(5)?,r.get::<_,bool>(6)?)),
        )?;
        if released
            || success
            || self
                .funding_evidence()
                .claim_succeeded(&self.db, operation)?
        {
            return Ok(false);
        }
        if expired && !confirmed {
            return Ok(self.funding_expiry_scan_current()?
                && verified_funding_source_expiry(&self.db, operation)?);
        }
        if refunded {
            return Ok(self.funding_refund_observed(operation)?
                && source_attempt_closed(&self.db, job, operation)?);
        }
        Ok(
            (no_journal && source_attempt_closed(&self.db, job, operation)?)
                || (attempts == 0 && !confirmed && !incomplete),
        )
    }

    pub fn require_funding_attempt(&self, job: &str) -> Result<()> {
        self.funding_restriction
            .require_new_funding("funding_attempt_start")?;
        self.check_job_permit(job)
    }
    pub(crate) fn current_funding_claim(&self, job: &str) -> Result<super::capacity::FundingClaim> {
        super::capacity::current_funding_claim(&self.db, job)?
            .context("funding claim disabled or changed")
    }

    pub(crate) fn accepted_quote_suits_current_claim(
        &self,
        job: &str,
        operation: &str,
    ) -> Result<bool> {
        let claim = self.current_funding_claim(job)?;
        let quote: serde_json::Value =
            serde_json::from_slice(&self.funding_quote_for_operation(job, operation)?)?;
        let (_, sizing) = quote_amounts(&quote)?;
        let sizing = amount(&sizing)?;
        Ok(sizing >= claim.target && sizing <= claim.maximum_output)
    }

    /// Validate the current process policy at the serialized source owner. Exact
    /// journal binding prevents a queued command from following a replaced attempt.
    pub(crate) fn require_preparation_authority(
        &self,
        operation: &str,
        authority: Option<&super::super::transaction::ManagedFundingAuthority>,
    ) -> Result<()> {
        let binding: Option<(String, bool)> = self.db.query_row(
            "SELECT j.job_id,p.enabled FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id JOIN wallets w ON w.id=f.wallet_id JOIN pools p ON p.id=w.pool_id WHERE j.operation_id=?1",
            [operation],
            |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        match (binding, authority) {
            (Some((job, enabled)), Some(authority)) => {
                ensure!(job == authority.job_id, "funding operation binding changed");
                ensure!(
                    enabled && authority.auto_fund,
                    super::super::error::FundingCondition::Disabled
                );
                self.require_funding_attempt(&job)?;
                ensure!(
                    self.accepted_quote_suits_current_claim(&job, operation)?,
                    "funding quote unsuitable for current claim"
                );
                Ok(())
            }
            (None, None) => Ok(()),
            _ => anyhow::bail!("funding preparation authority missing or stale"),
        }
    }

    pub(crate) fn require_preparation_binding(
        &self,
        operation: &str,
        pool: Option<&str>,
        recipient: &str,
        input: u64,
        deadline: Option<u64>,
    ) -> Result<()> {
        if self.require_direct_preparation_binding(operation, pool, recipient, input, deadline)? {
            return Ok(());
        }
        let binding: Option<(String,String)> = self.db.query_row(
            "SELECT j.job_id,w.pool_id FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id JOIN wallets w ON w.id=f.wallet_id WHERE j.operation_id=?1",
            [operation], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        let (job, expected_pool) = binding.context(
            "source preparation requires a saved funding quote or accepted direct payment",
        )?;
        ensure!(
            pool == Some(expected_pool.as_str()),
            "funding source pool binding mismatch"
        );
        let quote: crate::rotation::near::Quote =
            serde_json::from_slice(&self.funding_quote_for_operation(&job, operation)?)?;
        ensure!(
            quote.deposit.as_deref() == Some(recipient)
                && quote.input == input
                && Some(quote.deadline) == deadline,
            "persisted funding source binding mismatch"
        );
        // This boundary follows require_unstarted_preparation: accepted work
        // keeps its original authority, while cached quotes cannot grant new
        // financial input ownership to a transparent refund receiver.
        crate::rotation::near::require_shielded_refund(
            &self.network().chain(),
            quote.request["refundTo"]
                .as_str()
                .context("missing refund binding")?,
        )?;
        Ok(())
    }

    /// Options retained for local evidence cannot grant a network identity.
    pub(crate) fn supports_signed_network_source(&self, operation: &str, raw: &[u8]) -> bool {
        crate::treasury::submission::decode(raw).is_ok_and(|tx| {
            tx.sapling_bundle().is_none()
                && tx.orchard_bundle().is_none()
                && (tx.transparent_bundle().is_none()
                    || self.require_supported_source(operation, raw).is_ok())
        })
    }

    pub(crate) fn require_supported_source(&self, operation: &str, raw: &[u8]) -> Result<()> {
        use zcash_keys::address::Address;
        let tx = crate::treasury::submission::decode(raw)?;
        ensure!(
            tx.sapling_bundle().is_none()
                && tx.orchard_bundle().is_none()
                && tx.ironwood_bundle().is_some(),
            "source network operations require Ironwood inputs"
        );
        let Some(bundle) = tx.transparent_bundle() else {
            return Ok(());
        };
        ensure!(
            bundle.vin.is_empty() && bundle.vout.len() == 1,
            "source contains unsupported transparent inputs or outputs"
        );
        let (recipient, principal) = if let Some(binding) = self.direct_send_binding(operation)? {
            ensure!(
                binding.deadline.is_some(),
                "native source contains a transparent output"
            );
            (binding.recipient, binding.principal)
        } else {
            let job: String = self
                .db
                .query_row(
                    "SELECT job_id FROM funding_progress WHERE operation_id=?1
                 UNION SELECT job_id FROM funding_recovery WHERE operation_id=?1",
                    [operation],
                    |row| row.get(0),
                )
                .context("transparent output requires an accepted swap quote")?;
            let (raw_quote, _) = self.funding_status_request(&job, operation)?;
            let quote: super::super::near::Quote = serde_json::from_slice(&raw_quote)?;
            super::super::near::require_shielded_refund(
                &self.network().chain(),
                quote.request["refundTo"]
                    .as_str()
                    .context("saved refund receiver missing")?,
            )?;
            (quote.deposit.context("saved deposit missing")?, quote.input)
        };
        let Some(Address::Transparent(receiver)) =
            Address::decode(&self.network().chain(), &recipient)
        else {
            anyhow::bail!("saved swap deposit is not a transparent address on this network");
        };
        let output = &bundle.vout[0];
        ensure!(
            output.value().into_u64() == principal
                && *output.script_pubkey() == receiver.script().into(),
            "source output differs from the accepted swap deposit"
        );
        Ok(())
    }

    pub(crate) fn funding_sync_observation(&self) -> Result<SyncObservation> {
        let observation: String = self.db.query_row(
            "SELECT observation FROM treasury_sync WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&observation)?)
    }

    pub(crate) fn funding_wallet_type(&self, job: &str) -> Result<String> {
        Ok(self.db.query_row(
            "SELECT allocation_kind FROM funding_jobs WHERE id=?1",
            [job],
            |r| r.get(0),
        )?)
    }

    pub fn funding_source_ready(&self) -> Result<bool> {
        Ok(!self.input_exclusions()?.unknown)
    }

    pub(crate) fn funding_preparation_context(&self) -> Result<(String, i64, SyncObservation)> {
        let revision = self.db.query_row(
            "SELECT revision FROM snapshots ORDER BY revision DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        Ok((self.id.clone(), revision, self.funding_sync_observation()?))
    }

    /// Test/fixture-facing selection at a proven-clean quote boundary. Production
    /// attempts use `select_quote_terms_for_attempt` with current claim authority.
    /// This is unsigned request history, never a source
    /// reservation or an accepted quote.
    /// A clean saved choice is reused across ordinary failures and restarts when
    /// it remains within the current claim and operation floor. This avoids a
    /// historical mode ledger while still repairing choices below a new floor.
    #[doc(hidden)]
    pub fn select_quote_terms(
        &mut self,
        job: &str,
        operation: &str,
        floor: &str,
        preferred: &str,
    ) -> Result<QuoteTerms> {
        let claim = self.current_funding_claim(job)?;
        self.select_quote_terms_for_claim(job, operation, &claim, floor, preferred, true)
    }

    /// Serialized selection for a fresh funding attempt under current permit/claim authority.
    pub(crate) fn select_quote_terms_for_attempt(
        &mut self,
        job: &str,
        operation: &str,
        preferred: &str,
    ) -> Result<QuoteTerms> {
        let claim = self.current_funding_claim(job)?;
        self.select_quote_terms_for_claim(
            job,
            operation,
            &claim,
            &claim.target.to_string(),
            preferred,
            true,
        )
    }

    fn select_quote_terms_for_claim(
        &mut self,
        job: &str,
        operation: &str,
        claim: &super::capacity::FundingClaim,
        floor: &str,
        preferred: &str,
        initial: bool,
    ) -> Result<QuoteTerms> {
        let (floor, preferred, ceiling) =
            self.quote_term_authority(job, claim, floor, preferred, initial)?;
        let chosen = if initial {
            let saved: Option<Option<String>> = self
                .db
                .query_row(
                    "SELECT quote_target FROM funding_progress WHERE job_id=?1 AND operation_id=?2",
                    params![job, operation],
                    |r| r.get(0),
                )
                .optional()?;
            let saved = saved.flatten().and_then(|value| amount(&value).ok());
            saved
                .filter(|saved| *saved >= floor && *saved <= ceiling)
                .unwrap_or(preferred)
        } else {
            preferred
        };
        ensure!(
            !self
                .funding_evidence()
                .claim_succeeded(&self.db, operation)?,
            "initial funding claim is fulfilled"
        );
        self.persist_quote_terms(job, operation, chosen, ceiling)?;
        Ok(QuoteTerms {
            target: chosen,
            ceiling,
        })
    }

    /// Replace an unsigned choice after a provider floor increase. The saved
    /// choice above the new floor is not reused, so restarts retain the redraw.
    /// Current funding and permit authority is revalidated because the claim may
    /// have changed since the initial selection; a bounded redraw must not bypass
    /// withdrawal or qualification state.
    pub(crate) fn reselect_quote_terms(
        &mut self,
        job: &str,
        operation: &str,
        floor: &str,
        preferred: &str,
    ) -> Result<QuoteTerms> {
        let claim = self.current_funding_claim(job)?;
        self.select_quote_terms_for_claim(job, operation, &claim, floor, preferred, false)
    }

    fn quote_term_authority(
        &self,
        job: &str,
        claim: &super::capacity::FundingClaim,
        floor: &str,
        preferred: &str,
        initial: bool,
    ) -> Result<(U256, U256, U256)> {
        self.funding_restriction
            .require_new_funding("funding_quote_start")?;
        self.check_job_permit(job)?;
        let floor = amount(floor)?;
        let preferred = amount(preferred)?;
        let ceiling = claim.maximum_output;
        ensure!(
            floor == claim.target || (!initial && floor > claim.target),
            "funding quote policy changed"
        );
        ensure!(
            floor > U256::ZERO && ceiling >= floor,
            "invalid funding quote terms"
        );
        // A fresh draw uses current policy, while the claim is the spending
        // authority. Repair a stale draw into the current claim instead of
        // failing the attempt when the two projections briefly differ.
        let preferred = preferred.max(floor).min(ceiling);
        Ok((floor, preferred, ceiling))
    }

    #[cfg(test)]
    pub(crate) fn quote_terms_snapshot(&self, job: &str) -> Result<Option<(String, String)>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .db
            .query_row(
                "SELECT quote_target,quote_ceiling FROM funding_progress WHERE job_id=?1",
                [job],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(target, ceiling)| Some((target?, ceiling?))))
    }

    fn persist_quote_terms(
        &mut self,
        job: &str,
        operation: &str,
        target: U256,
        ceiling: U256,
    ) -> Result<()> {
        self.current_funding_claim(job)?;
        let changed=self.db.execute("UPDATE funding_progress SET quote_target=?3,quote_ceiling=?4 WHERE job_id=?1 AND operation_id=?2 AND quote IS NULL AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM outgoing WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?2 AND preparation IS NOT NULL) AND EXISTS(SELECT 1 FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id JOIN pools p ON p.id=w.pool_id WHERE f.id=?1 AND f.readiness_requirement IS NULL AND w.role='ALLOCATED' AND p.enabled=1)",params![job,operation,target.to_string(),ceiling.to_string()])?;
        ensure!(changed == 1, "funding quote boundary changed");
        Ok(())
    }

    /// Resolve under the caller's store transaction: accepted terms override original
    /// intent, while a recorded readiness observation remains immutable after spending.
    pub fn destination_requirement(&self, job: &str) -> Result<DestinationRequirement> {
        applicable_requirement(&self.db, job)
    }

    /// Record destination readiness independently from the operation's financial
    /// completion. The owner publishes roles in the same surrounding transaction.
    #[cfg(test)]
    pub fn record_destination_readiness(
        &mut self,
        job: &str,
        capacity: &str,
        hash: &str,
        height: i64,
    ) -> Result<bool> {
        let (wallet,address):(String,String)=self.db.query_row("SELECT w.id,w.address FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id WHERE f.id=?1",[job],|r|Ok((r.get(0)?,r.get(1)?)))?;
        ensure!(!hash.is_empty() && height >= 0, "missing chain evidence");
        let height = u64::try_from(height)?;
        let point = crate::rotation::base::evidence::BalancePoint {
            anchor: crate::rotation::base::Anchor {
                height,
                hash: format!("0x{height:064x}"),
            },
            amount: amount(capacity)?,
        };
        let support = super::evidence::BalanceSupport {
            checkpoint: None,
            observation: crate::rotation::base::evidence::BalanceObservation {
                wallet: wallet.clone(),
                address,
                network: "eip155:8453".into(),
                asset: crate::payment::USDC.into(),
                endpoint: "a".repeat(64),
                confirmed: point.clone(),
                latest: crate::rotation::base::evidence::BalancePoint {
                    anchor: crate::rotation::base::Anchor {
                        height: height + 1,
                        hash: format!("0x{:064x}", height + 1),
                    },
                    amount: point.amount,
                },
                confirmations: 1,
            },
        };
        record_readiness(&self.db, &wallet, &support)
    }

    /// Completion is a conjunction of exact original-operation facts. Destination
    /// spending and successful excess returns do not revoke those facts.
    pub fn finish_funding_if_proven(&mut self, job: &str, operation: &str) -> Result<bool> {
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (completed, resolved_outgoing) = finish_if_proven(&tx, &evidence, job, operation)?;
        tx.commit()?;
        if completed {
            self.funding_conditions.remove(job);
        }
        if resolved_outgoing {
            self.note_spendability_changed();
        }
        Ok(completed)
    }

    /// Settle existing work and read the bound current decision snapshot in one
    /// serialized Store job. The reused mutations retain their own transactions.
    pub(crate) fn settle_funding_source(
        &mut self,
        job: &str,
        operation: &str,
        phase_reconciliation_due: bool,
    ) -> Result<Option<(FundingJob, FundingFacts)>> {
        #[cfg(test)]
        self.inventory_read_fault(super::inventory::Read::FundingSettlement)?;
        if phase_reconciliation_due {
            self.reconcile_funding_phase(job, operation)?;
        }
        if self.finish_funding_if_proven(job, operation)? {
            return Ok(None);
        }
        let current = self.funding_job(job)?.context("funding job missing")?;
        ensure!(
            current.operation_id == operation,
            "funding operation binding changed"
        );
        let facts = self.funding_facts(job, operation)?;
        if facts.initial_credit_recorded
            && !facts.claim_fulfilled
            && !facts.archived_credit_pending
            && !facts.preparation_accepted
            && !facts.source_pending
            && facts.source_submission.is_none()
            && facts.source_attempts == 0
        {
            if !facts.source_never_disclosed() {
                self.close_unprepared_funding_for_operation(job, operation)?;
                self.finish_funding_if_proven(job, operation)?;
            }
            return Ok(None);
        }
        Ok(Some((current, facts)))
    }

    /// Source publication derives phase from all committed provider facts. It
    /// cannot overwrite a concurrently observed success, refund or review result.
    pub fn reconcile_funding_phase(&mut self, job: &str, operation: &str) -> Result<()> {
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let resolved_outgoing = derive_operation_phase(&tx, &evidence, job, operation)?;
        tx.commit()?;
        if resolved_outgoing {
            self.note_spendability_changed();
        }
        Ok(())
    }

    /// Persist only adapter-validated status, bound to the exact accepted operation.
    /// Terminal facts accumulate so a contradictory response cannot erase evidence.
    pub fn record_provider_outcome(
        &mut self,
        job: &str,
        operation: &str,
        status: &crate::rotation::near::SwapStatus,
        observed_at: u64,
    ) -> Result<()> {
        use crate::rotation::near::SwapStatus;
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let attempt = evidence.read_attempt_request(&tx, job, operation)?;
        let current = attempt.current;
        let (success, failed, refunded, incomplete) = attempt.flags;
        ensure!(
            attempt.quote.is_some(),
            FundingAttemptEvidenceError::Missing
        );
        for (table, authenticated) in [
            ("funding_progress", attempt.current_quote),
            ("funding_recovery", attempt.archive_quote),
        ] {
            if !authenticated {
                continue;
            }
            let update = format!(
                "UPDATE {table} SET provider_success=?3,provider_failed=?4,provider_refunded=?5,
                    provider_incomplete=?6,provider_observed_at=MAX(COALESCE(provider_observed_at,0),?7)
                 WHERE job_id=?1 AND operation_id=?2"
            );
            tx.execute(
                &update,
                params![
                    job,
                    operation,
                    success || matches!(status, SwapStatus::Success),
                    failed || matches!(status, SwapStatus::Failed),
                    refunded || matches!(status, SwapStatus::Refunded),
                    incomplete || matches!(status, SwapStatus::IncompleteDeposit),
                    i64::try_from(observed_at)?,
                ],
            )?;
        }
        let current_operation = read_current_funding_operation(&tx, job)?;
        let mut resolved_outgoing =
            close_fulfilled_source(&tx, &evidence, operation)?.resolved_outgoing;
        if let Some(current_operation) = current_operation.as_deref()
            && current_operation != operation
        {
            resolved_outgoing |=
                close_fulfilled_source(&tx, &evidence, current_operation)?.resolved_outgoing;
        }
        if current {
            resolved_outgoing |= derive_operation_phase(&tx, &evidence, job, operation)?;
        } else if matches!(status, SwapStatus::Success)
            && let Some(current_operation) = current_operation.as_deref()
        {
            resolved_outgoing |= derive_operation_phase(&tx, &evidence, job, current_operation)?;
        }
        tx.commit()?;
        if matches!(status, SwapStatus::Success) {
            self.refund_observations.remove(operation);
        }
        let treasury_outcome_changed = (matches!(status, SwapStatus::Failed) && !failed)
            || (matches!(status, SwapStatus::Refunded) && !refunded)
            || (matches!(status, SwapStatus::Success) && !success);
        let outcome_changed = treasury_outcome_changed
            || (matches!(status, SwapStatus::IncompleteDeposit) && !incomplete);
        if treasury_outcome_changed {
            // Wake an idle treasury to discover new refund work (or stop it).
            // Repeated polls cannot shorten the existing scan cadence.
            self.treasury_changes.notify_one();
        }
        if resolved_outgoing {
            self.note_spendability_changed();
        } else if outcome_changed {
            self.funding_changes.notify_one();
            self.notify_all_capacity_changed();
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FundingAttemptEvidenceError {
    Missing,
    ConflictingOwner,
    ConflictingQuote,
    UnreadableQuote,
}

impl std::fmt::Display for FundingAttemptEvidenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "funding attempt evidence missing",
            Self::ConflictingOwner => "funding attempt owners conflict",
            Self::ConflictingQuote => "funding attempt quotes conflict",
            Self::UnreadableQuote => "funding attempt quote unreadable",
        })
    }
}

impl std::error::Error for FundingAttemptEvidenceError {}

#[derive(Default)]
struct AttemptRequest {
    current: bool,
    archived: bool,
    quote: Option<Zeroizing<Vec<u8>>>,
    current_quote: bool,
    archive_quote: bool,
    flags: ProviderFlags,
}

pub(super) struct FundingEvidence<'a> {
    key: &'a [u8; 32],
    id: &'a str,
    network: &'a str,
}

impl<'a> FundingEvidence<'a> {
    pub(super) fn new(key: &'a [u8; 32], id: &'a str, network: &'a str) -> Self {
        Self { key, id, network }
    }

    fn read_attempt_request(
        &self,
        db: &Connection,
        job: &str,
        operation: &str,
    ) -> Result<AttemptRequest> {
        let mut query = db.prepare(
            "SELECT 1,job_id,quote,provider_success,provider_failed,provider_refunded,provider_incomplete
               FROM funding_progress WHERE operation_id=?1
             UNION ALL
             SELECT 0,job_id,quote,provider_success,provider_failed,provider_refunded,provider_incomplete
               FROM funding_recovery WHERE operation_id=?1",
        )?;
        let mut rows = query.query([operation])?;
        let mut attempt = AttemptRequest::default();
        let mut unreadable = false;
        let aad = format!("v1:{}:{}:funding:{job}", self.id, self.network);
        while let Some(row) = rows.next()? {
            let current: bool = row.get(0)?;
            let saved_job: String = row
                .get(1)
                .context(super::scheduling::FundingDecodeFailure)?;
            ensure!(
                saved_job == job,
                anyhow::Error::new(FundingAttemptEvidenceError::ConflictingOwner)
                    .context(super::scheduling::FundingDecodeFailure)
            );
            attempt.current |= current;
            attempt.archived |= !current;
            let raw = match row.get_ref(2)? {
                rusqlite::types::ValueRef::Null => continue,
                rusqlite::types::ValueRef::Blob(raw) => raw,
                _ => {
                    unreadable = true;
                    continue;
                }
            };
            let Ok(quote) = unseal(self.key, &aad, raw) else {
                unreadable = true;
                continue;
            };
            ensure!(
                attempt
                    .quote
                    .as_ref()
                    .is_none_or(|saved| saved.as_slice() == quote.as_slice()),
                anyhow::Error::new(FundingAttemptEvidenceError::ConflictingQuote)
                    .context(super::scheduling::FundingDecodeFailure)
            );
            attempt.current_quote |= current;
            attempt.archive_quote |= !current;
            if attempt.quote.is_none() {
                attempt.quote = Some(quote);
            }
            let flags = provider_flags(row, 3)?;
            attempt.flags.0 |= flags.0;
            attempt.flags.1 |= flags.1;
            attempt.flags.2 |= flags.2;
            attempt.flags.3 |= flags.3;
        }
        ensure!(
            attempt.current || attempt.archived,
            FundingAttemptEvidenceError::Missing
        );
        ensure!(
            attempt.quote.is_some() || !unreadable,
            anyhow::Error::new(FundingAttemptEvidenceError::UnreadableQuote)
                .context(super::scheduling::FundingDecodeFailure)
        );
        Ok(attempt)
    }

    pub(super) fn provider_succeeded(&self, db: &Connection, operation: &str) -> Result<bool> {
        let Some(job) = operation_job(db, operation)? else {
            return Ok(false);
        };
        self.read_attempt_request(db, &job, operation)
            .map(|attempt| attempt.flags.0)
    }

    pub(super) fn claim_succeeded(&self, db: &Connection, operation: &str) -> Result<bool> {
        let Some(job) = operation_job(db, operation)? else {
            return Ok(false);
        };
        self.claim_has_success(db, &job)
    }

    fn claim_has_success(&self, db: &Connection, job: &str) -> Result<bool> {
        let mut query = db.prepare(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1 AND quote IS NOT NULL
                AND typeof(provider_success)='integer' AND provider_success!=0
             UNION
             SELECT operation_id FROM funding_recovery WHERE job_id=?1 AND quote IS NOT NULL
                AND typeof(provider_success)='integer' AND provider_success!=0",
        )?;
        let mut damaged = None;
        for id in query.query_map([job], |row| {
            Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
        })? {
            let Some(id) = id? else {
                damaged.get_or_insert(FundingAttemptEvidenceError::Missing.into());
                continue;
            };
            match self.read_attempt_request(db, job, &id) {
                Ok(attempt) if attempt.flags.0 => return Ok(true),
                Ok(_) => {}
                Err(error) if error.is::<FundingAttemptEvidenceError>() => {
                    damaged.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        damaged.map_or(Ok(false), Err)
    }
}

pub(super) fn operation_job(db: &Connection, operation: &str) -> Result<Option<String>> {
    let mut query = db.prepare(
        "SELECT job_id FROM funding_progress WHERE operation_id=?1
        UNION SELECT job_id FROM funding_recovery WHERE operation_id=?1",
    )?;
    let mut rows = query.query([operation])?;
    let job = rows.next()?.map(|row| row.get(0)).transpose()?;
    ensure!(
        rows.next()?.is_none(),
        anyhow::Error::new(FundingAttemptEvidenceError::ConflictingOwner)
            .context(super::scheduling::FundingDecodeFailure)
    );
    Ok(job)
}

fn read_current_funding_operation(db: &Connection, job: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [job],
            |row| Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned)),
        )
        .optional()?
        .flatten())
}

// A damaged quote cannot override canonical observation of independently
// authenticated signed bytes. Admission uses the strict predicates above.
pub(super) fn optional_provider_evidence(result: Result<bool>) -> Result<bool> {
    match result {
        Err(error) if error.is::<FundingAttemptEvidenceError>() => Ok(false),
        result => result,
    }
}

type ProviderFlags = (bool, bool, bool, bool);

pub(super) fn provider_flag(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<bool> {
    Ok(matches!(row.get_ref(index)?, rusqlite::types::ValueRef::Integer(value) if value != 0))
}

fn provider_flags(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<ProviderFlags> {
    Ok((
        provider_flag(row, start)?,
        provider_flag(row, start + 1)?,
        provider_flag(row, start + 2)?,
        provider_flag(row, start + 3)?,
    ))
}

pub(super) struct ClosedSource {
    pub(super) fulfilled: bool,
    pub(super) resolved_outgoing: bool,
}

/// Idempotently close local source work while retaining factual SDK submission status.
fn close_fulfilled_source(
    db: &Connection,
    evidence: &FundingEvidence<'_>,
    operation: &str,
) -> Result<ClosedSource> {
    let claim = optional_provider_evidence(evidence.claim_succeeded(db, operation))?;
    let exact = optional_provider_evidence(evidence.provider_succeeded(db, operation))?;
    let resolved_outgoing = if exact {
        db.execute(
            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1 AND state='PREPARED'",
            [operation],
        )? > 0
    } else if claim {
        // Only an intact native first-send sequence proves non-disclosure.
        // Malformed or already-disclosed originals retain their observation owner.
        db.execute("UPDATE outgoing SET state='RESOLVED' WHERE id=?1 AND state='PREPARED' AND EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=?1 AND t.submission='PREPARED' AND typeof(t.attempts)='integer' AND t.attempts=0)",[operation])? > 0
    } else {
        false
    };
    let pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1 AND state='PREPARED') OR (EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1) AND NOT EXISTS(SELECT 1 FROM outgoing WHERE id=?1))",
        [operation],
        |r| r.get(0),
    )?;
    let disclosed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=?1
         AND (t.submission!='PREPARED' OR t.attempts>0))",
        [operation],
        |row| row.get(0),
    )?;
    let fulfilled = exact || (claim && !pending && !disclosed);
    Ok(ClosedSource {
        fulfilled,
        resolved_outgoing,
    })
}

fn finish_if_proven(
    tx: &Connection,
    evidence: &FundingEvidence<'_>,
    job: &str,
    operation: &str,
) -> Result<(bool, bool)> {
    let (ready, correlated, uncorrelated, flags, attempts, confirmed):
            (bool, bool, bool, rusqlite::Result<ProviderFlags>, rusqlite::Result<i64>, bool) = tx.query_row(
            "SELECT f.readiness_requirement IS NOT NULL,f.readiness_operation IS ?2,f.readiness_operation IS NULL,
                    j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,COALESCE(o.attempts,0),
                    EXISTS(SELECT 1 FROM treasury_operations o WHERE o.id=j.operation_id AND o.submission='CONFIRMED'),
                    o.submission,o.id IS NOT NULL,EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=j.operation_id)
             FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id LEFT JOIN treasury_operations o ON o.id=j.operation_id
             WHERE f.id=?1 AND j.operation_id=?2", params![job,operation], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,provider_flags(r,3),observation_disclosure(r,9,7,r.get(10)?,r.get(11)?).map(|(_,attempts)|attempts),r.get(8)?)))?;
    let (_success, failed, refunded, incomplete) =
        flags.context(super::scheduling::FundingDecodeFailure)?;
    let wallet: String = tx.query_row(
        "SELECT wallet_id FROM funding_jobs WHERE id=?1",
        [job],
        |r| r.get(0),
    )?;
    let ready = ready && initial_credit_recorded(tx, &wallet)?;
    let resolved_outgoing = close_fulfilled_source(tx, evidence, operation)?.resolved_outgoing;
    let fulfilled = optional_provider_evidence(evidence.claim_succeeded(tx, operation))?;
    if fulfilled {
        tx.execute("UPDATE funding_progress SET phase=CASE WHEN EXISTS(SELECT 1 FROM funding_jobs f WHERE f.id=?1 AND f.completion_outcome IS NOT NULL) THEN '\"COMPLETE\"' ELSE '\"VERIFYING_CREDIT\"' END,last_error=NULL WHERE job_id=?1 AND operation_id=?2", params![job,operation])?;
    }
    let outcome = if ready && correlated && fulfilled {
        Some("SUCCESS")
    } else if ready
        && (non_disclosed_reset(tx, job, operation)?
            || failed
            || refunded
            || (!confirmed && !incomplete && attempts.unwrap_or(1) == 0))
        && (uncorrelated || correlated)
        && source_attempt_closed(tx, job, operation)?
    {
        let signed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1)",
            [operation],
            |r| r.get(0),
        )?;
        Some(if signed { "RECOVERED" } else { "EXTERNAL" })
    } else {
        None
    };
    if let Some(outcome) = outcome {
        tx.execute("UPDATE funding_jobs SET state='COMPLETE',completion_outcome=?2 WHERE id=?1 AND completion_outcome IS NULL",params![job,outcome])?;
        tx.execute(
            "UPDATE funding_progress SET phase='\"COMPLETE\"',last_error=NULL WHERE job_id=?1",
            [job],
        )?;
    }
    Ok((outcome.is_some(), resolved_outgoing))
}

/// Publication is driven by destination readiness, never financial completion.
/// Exact configured claims govern publication of funded roles.
fn publish_initial_credit(db: &Connection, wallet: &str) -> Result<bool> {
    let job: String = db.query_row(
        "SELECT id FROM funding_jobs WHERE wallet_id=?1 AND readiness_requirement IS NOT NULL",
        [wallet],
        |r| r.get(0),
    )?;
    // Source completion is observed separately; it cannot roll back an initial
    // credit or leave that consumed claim available for a second deposit.
    super::capacity::publish_funded_role(db, &job)
}

fn derive_operation_phase(
    db: &Connection,
    evidence: &FundingEvidence<'_>,
    job: &str,
    operation: &str,
) -> Result<bool> {
    let matched: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM funding_progress WHERE job_id=?1 AND operation_id=?2)",
        params![job, operation],
        |r| r.get(0),
    )?;
    ensure!(matched, "funding operation correlation mismatch");
    // NEAR fulfillment and destination readiness are independently established.
    let (completed, resolved_outgoing) = finish_if_proven(db, evidence, job, operation)?;
    if completed || optional_provider_evidence(evidence.claim_succeeded(db, operation))? {
        return Ok(resolved_outgoing);
    }
    db.execute("UPDATE funding_progress SET phase=CASE WHEN provider_failed=1 OR provider_refunded=1 THEN '\"REFUND_PENDING\"' WHEN provider_incomplete=1 THEN '\"RECOVERY_REQUIRED\"' WHEN EXISTS(SELECT 1 FROM treasury_operations o WHERE o.id=operation_id AND o.submission='CONFIRMED') THEN '\"SWAPPING\"' WHEN EXISTS(SELECT 1 FROM treasury_operations o JOIN outgoing x ON x.id=o.id WHERE o.id=operation_id AND o.attempts>0 AND x.state='PREPARED') THEN '\"DEPOSIT_PENDING\"' ELSE phase END WHERE job_id=?1 AND operation_id=?2 AND phase!='\"COMPLETE\"'", params![job,operation])?;
    Ok(resolved_outgoing)
}

/// Source work and bridge delivery are independent original obligations.
/// A successful delivery needs its first observed Base credit.
pub fn destination_obligation_pending(db: &Connection, wallet: &str) -> Result<bool> {
    destination_obligation_pending_with_evidence(db, wallet, None)
}

fn destination_obligation_pending_with_evidence(
    db: &Connection,
    wallet: &str,
    evidence: Option<&FundingEvidence<'_>>,
) -> Result<bool> {
    let credited = initial_credit_recorded(db, wallet)?;
    if !credited
        && db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM funding_jobs f WHERE f.wallet_id=?1 AND (
                    EXISTS(SELECT 1 FROM reserve_claims c JOIN wallets w ON w.id=c.wallet_id
                            WHERE c.pool_id=f.pool_id AND c.slot=f.allocation_kind
                              AND c.generation=f.claim_generation AND c.wallet_id=f.wallet_id
                              AND w.role='ALLOCATED'
                              AND f.completion_outcome IS NULL)
                )
            )",
            [wallet],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(true);
    }
    let mut query = db.prepare("WITH operations AS (
        SELECT j.job_id,j.operation_id,j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,j.quote FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id WHERE f.wallet_id=?1
        UNION ALL SELECT r.job_id,r.operation_id,r.provider_success,r.provider_failed,r.provider_refunded,r.provider_incomplete,r.quote FROM funding_jobs f JOIN funding_recovery r ON r.job_id=f.id WHERE f.wallet_id=?1)
        SELECT o.provider_success,o.provider_failed,o.provider_refunded,o.provider_incomplete,o.quote IS NOT NULL,
        EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=o.operation_id AND n.preparation IS NOT NULL),
        EXISTS(SELECT 1 FROM outgoing x WHERE x.id=o.operation_id AND x.state='PREPARED'),
        COALESCE(t.attempts,0),COALESCE(t.submission='CONFIRMED',0),
        t.id IS NULL AND (EXISTS(SELECT 1 FROM outgoing x WHERE x.id=o.operation_id)
             OR EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=o.operation_id)
             OR EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=o.operation_id)),
        o.job_id,o.operation_id,t.submission,t.id IS NOT NULL,EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=o.operation_id)
        FROM operations o LEFT JOIN treasury_operations t ON t.id=o.operation_id")?;
    let mut original = false;
    for obligation in query.query_map([wallet], |r| {
        Ok((
            provider_flags(r, 0)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
            r.get::<_, bool>(6)?,
            observation_disclosure(r, 12, 7, r.get(13)?, r.get(14)?).map(|(_, attempts)| attempts),
            r.get::<_, bool>(8)?,
            r.get::<_, bool>(9)?,
            r.get::<_, String>(10)?,
            r.get::<_, String>(11)?,
        ))
    })? {
        let (
            (success, failed, refunded, incomplete),
            quoted,
            intent_pending,
            raw_pending,
            attempts,
            confirmed,
            missing_original,
            job,
            operation,
        ) = obligation?;
        original = true;
        let ((success, failed, refunded, incomplete), quoted) = match evidence {
            Some(evidence) => match evidence.read_attempt_request(db, &job, &operation) {
                Ok(attempt) => (attempt.flags, attempt.quote.is_some()),
                Err(error) if error.is::<FundingAttemptEvidenceError>() => return Ok(true),
                Err(error) => return Err(error),
            },
            None => ((success, failed, refunded, incomplete), quoted),
        };
        let reset = non_disclosed_reset(db, &job, &operation)?;
        if raw_pending || (intent_pending && !(quoted && success) && !reset) {
            return Ok(true);
        }
        if !credited
            && quoted
            && (success
                || (failed
                    && !refunded
                    && confirmed
                    && archived_source_reconfirmed(db, &operation)?))
        {
            return Ok(true);
        }
        if missing_original {
            if evidence.is_some() {
                return Ok(true);
            }
            anyhow::bail!("destination obligation original treasury operation missing");
        }
        if reset || (quoted && (success || failed || refunded)) {
            continue;
        }
        if attempts.unwrap_or(1) > 0 || confirmed || incomplete {
            return Ok(true);
        }
    }
    Ok(!credited && !original)
}

fn archived_source_reconfirmed(db: &Connection, operation: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM source_disposition_history h
            JOIN treasury_operations t ON t.id=h.id
            JOIN funding_recovery r ON r.operation_id=h.id
            WHERE h.id=?1 AND h.submission='EXPIRED' AND t.submission='CONFIRMED'
              AND NOT EXISTS(SELECT 1 FROM funding_progress j WHERE j.operation_id=h.id)
        )",
        [operation],
        |row| row.get(0),
    )?)
}

fn completed_error(error: Option<&str>) -> Option<&str> {
    // Destination credit does not establish source confirmation.
    error.filter(|e| {
        e.starts_with("source_reconciliation_failed;")
            || e.starts_with("funding_integrity_conflict;")
            || e.starts_with("base_credit_unverified;")
    })
}
impl Store {
    /// Only the exclusive Treasury reconstruction owner calls this after dropping
    /// the old offline SDK and proving no live completed result remains. No
    /// journal and no factual operation means production could not disclose it.
    pub(crate) fn close_unpublished_preparations(&mut self) -> Result<()> {
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self.db.transaction()?;
        let candidates = {
            let mut query = tx.prepare("SELECT f.id,j.operation_id FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id JOIN operation_network n ON n.operation_id=j.operation_id WHERE n.preparation IS NOT NULL AND NOT EXISTS(SELECT 1 FROM outgoing WHERE id=j.operation_id) AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=j.operation_id) AND NOT EXISTS(SELECT 1 FROM expired_operations WHERE id=j.operation_id) AND NOT EXISTS(SELECT 1 FROM source_disposition_history WHERE id=j.operation_id) AND NOT EXISTS(SELECT 1 FROM funding_recovery r WHERE r.operation_id=j.operation_id AND r.job_id!=f.id) AND NOT EXISTS(SELECT 1 FROM funding_recovery r JOIN funding_quote_refreshes q ON q.operation_id=r.operation_id WHERE r.job_id=f.id AND r.operation_id=j.operation_id)")?;
            query
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut changed = false;
        for (job, operation) in candidates {
            let succeeded =
                optional_provider_evidence(evidence.provider_succeeded(&tx, &operation))?;
            changed = true;
            tx.execute("INSERT OR IGNORE INTO funding_recovery(operation_id,job_id,phase,quote,refund,provider_success,provider_failed,provider_refunded,provider_incomplete,provider_observed_at,quote_target,quote_ceiling,accepted_output,accepted_recipient) SELECT j.operation_id,j.job_id,j.phase,j.quote,r.address,j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,j.provider_observed_at,j.quote_target,j.quote_ceiling,j.accepted_output,j.accepted_recipient FROM funding_progress j LEFT JOIN funding_refunds r ON r.job_id=j.job_id WHERE j.job_id=?1 AND j.operation_id=?2",params![job,operation])?;
            tx.execute(
                "INSERT OR IGNORE INTO funding_quote_refreshes VALUES (?1)",
                [&operation],
            )?;
            if !succeeded {
                tx.execute("UPDATE funding_progress SET phase='\"RECOVERY_REQUIRED\"',last_error='preparation_interrupted_before_publication; original intent retained' WHERE job_id=?1 AND operation_id=?2 AND NOT EXISTS(SELECT 1 FROM funding_jobs f WHERE f.id=?1 AND f.completion_outcome IS NOT NULL)",params![job,operation])?;
            }
        }
        tx.commit()?;
        if changed {
            self.note_spendability_changed();
        }
        self.close_unpublished_direct_sources(crate::rotation::base::now().ok())
    }

    /// Called only after a typed response proving the preparer was never invoked.
    /// Absence of bytes by itself is not authority to repeat preparation.
    pub fn defer_unstarted_preparation(&mut self, job: &str) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [job],
            |r| r.get(0),
        )?;
        self.defer_unstarted_preparation_for_operation(job, &operation)
    }
    pub fn defer_unstarted_preparation_for_operation(
        &mut self,
        job: &str,
        expected_operation: &str,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let operation: String = tx.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1 AND operation_id=?2",
            params![job, expected_operation],
            |r| r.get(0),
        )?;
        let touched: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1) OR EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1) OR EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL) OR EXISTS(SELECT 1 FROM expired_operations WHERE id=?1) OR EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1)", [&operation], |r| r.get(0))?;
        ensure!(
            !touched,
            "preparation has durable effects; recovery required"
        );
        tx.execute(
            "UPDATE funding_progress SET phase=?2 WHERE job_id=?1",
            params![job, serde_json::to_string(&FundingPhase::Quoted)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Archive proven-unprepared work without authorizing another attempt. This
    /// cleanup remains available when current funding policy is disabled.
    /// PREPARING is deliberately excluded: missing bytes do not prove nonexecution.
    pub fn close_unprepared_funding(&mut self, job: &str) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [job],
            |r| r.get(0),
        )?;
        self.close_unprepared_funding_for_operation(job, &operation)
    }
    pub fn close_unprepared_funding_for_operation(
        &mut self,
        job: &str,
        expected_operation: &str,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let operation: String = tx.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1 AND operation_id=?2",
            params![job, expected_operation],
            |r| r.get(0),
        )?;
        let archived: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE operation_id=?1 AND job_id=?2)",
            params![operation, job],
            |r| r.get(0),
        )?;
        if archived {
            ensure!(
                source_attempt_closed(&tx, job, &operation)?,
                "funding closure proof missing"
            );
            return Ok(());
        }
        // Accepted calculation and source records must be absent to
        // classify this attempt as never disclosed.
        let touched: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1) OR EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1) OR EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL) OR EXISTS(SELECT 1 FROM expired_operations WHERE id=?1) OR EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1)",[&operation],|r|r.get(0))?;
        ensure!(!touched, "unprepared closure has source effects");
        tx.execute("INSERT INTO funding_recovery(operation_id,job_id,phase,quote,refund,provider_success,provider_failed,provider_refunded,provider_incomplete,provider_observed_at,quote_target,quote_ceiling,accepted_output,accepted_recipient) SELECT j.operation_id,j.job_id,j.phase,j.quote,r.address,j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,j.provider_observed_at,j.quote_target,j.quote_ceiling,j.accepted_output,j.accepted_recipient FROM funding_progress j LEFT JOIN funding_refunds r ON r.job_id=j.job_id WHERE j.job_id=?1",[job])?;
        tx.execute(
            "INSERT INTO funding_quote_refreshes(operation_id) VALUES (?1)",
            [&operation],
        )?;
        tx.execute("UPDATE funding_progress SET phase='\"RECOVERY_REQUIRED\"',last_error='funding_attempt_closed; current authority required for another attempt' WHERE job_id=?1",[job])?;
        tx.commit()?;
        Ok(())
    }

    /// Operator-requested safe closure. New identity and dispatch require the
    /// separate profile-aware recovery path and its current authority.
    pub fn recover_unprepared_funding(&mut self, job: &str) -> Result<()> {
        self.close_unprepared_funding(job)
    }
    /// Reauthorize a previously closed operation without rewriting its history.
    pub fn reauthorize_closed_funding(&mut self, job: &str) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [job],
            |r| r.get(0),
        )?;
        self.reauthorize_closed_funding_for_operation(job, &operation)
    }
    pub fn reauthorize_closed_funding_for_operation(
        &mut self,
        job: &str,
        expected_operation: &str,
    ) -> Result<()> {
        self.funding_restriction
            .require_new_funding("funding_attempt_start")?;
        self.check_job_permit(job)?;
        ensure!(
            self.funding_retry_allowed(job, expected_operation)?,
            "swap_outcome_pending"
        );
        let evidence = FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            super::capacity::current_funding_claim(&tx, job)?.is_some(),
            "funding claim disabled or changed"
        );
        let operation: String = tx.query_row(
            "SELECT j.operation_id FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id JOIN wallets w ON w.id=f.wallet_id JOIN pools p ON p.id=w.pool_id WHERE f.id=?1 AND j.operation_id=?2 AND f.readiness_requirement IS NULL AND w.role='ALLOCATED' AND p.enabled=1",
            params![job,expected_operation], |r| r.get(0))?;
        let closed_journal: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)
                OR EXISTS(SELECT 1 FROM outgoing WHERE id=?2 AND state='RESOLVED')",
            params![job, operation],
            |row| row.get(0),
        )?;
        ensure!(
            closed_journal && source_attempt_closed(&tx, job, &operation)?,
            "funding closure proof missing"
        );
        tx.execute("INSERT OR IGNORE INTO funding_recovery(operation_id,job_id,phase,quote,refund,provider_success,provider_failed,provider_refunded,provider_incomplete,provider_observed_at,quote_target,quote_ceiling,accepted_output,accepted_recipient) SELECT j.operation_id,j.job_id,j.phase,j.quote,r.address,j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,j.provider_observed_at,j.quote_target,j.quote_ceiling,j.accepted_output,j.accepted_recipient FROM funding_progress j LEFT JOIN funding_refunds r ON r.job_id=j.job_id WHERE j.job_id=?1",[job])?;
        let attempt = evidence.read_attempt_request(&tx, job, &operation)?;
        if attempt.current_quote && !attempt.archive_quote {
            // Preserve the sole authenticated request and the evidence bound to it.
            tx.execute(
                "UPDATE funding_recovery SET (quote,provider_success,provider_failed,
                    provider_refunded,provider_incomplete,provider_observed_at,quote_target,
                    quote_ceiling,accepted_output,accepted_recipient) = (
                    SELECT quote,provider_success,provider_failed,provider_refunded,
                        provider_incomplete,provider_observed_at,quote_target,quote_ceiling,
                        accepted_output,accepted_recipient FROM funding_progress WHERE job_id=?1
                ) WHERE job_id=?1 AND operation_id=?2",
                params![job, operation],
            )?;
        }
        tx.execute("DELETE FROM funding_refunds WHERE job_id=?1", [job])?;
        tx.execute("DELETE FROM funding_health WHERE job_id=?1", [job])?;
        tx.execute("UPDATE funding_progress SET operation_id=?2,phase='\"ALLOCATED\"',quote=NULL,provider_success=0,provider_failed=0,provider_refunded=0,provider_incomplete=0,provider_observed_at=NULL,quote_target=NULL,quote_ceiling=NULL,accepted_output=NULL,accepted_recipient=NULL,attempts=0,next_poll=0,last_error=NULL WHERE job_id=?1",params![job,Uuid::new_v4().to_string()])?;
        tx.commit()?;
        tracing::info!(
            job_id = job,
            operation = expected_operation,
            "Wallet funding replacement authorized; the original operation is archived and a fresh quote and refund receiver will be obtained"
        );
        Ok(())
    }
    pub fn refresh_unprepared_quote(&mut self, job: &str) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [job],
            |r| r.get(0),
        )?;
        self.refresh_unprepared_quote_for_operation(job, &operation)
    }
    pub fn refresh_unprepared_quote_for_operation(
        &mut self,
        job: &str,
        expected_operation: &str,
    ) -> Result<()> {
        self.funding_restriction
            .require_new_funding("funding_attempt_reset")?;
        self.check_job_permit(job)?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            super::capacity::current_funding_claim(&tx, job)?.is_some(),
            "funding claim disabled or changed"
        );
        let operation: String = tx.query_row(
            "SELECT operation_id FROM funding_progress
            WHERE job_id=?1 AND operation_id=?2 AND quote IS NOT NULL",
            params![job, expected_operation],
            |r| r.get(0),
        )?;
        let signed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1)
                  OR EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1)
                  OR EXISTS(SELECT 1 FROM expired_operations WHERE id=?1)
                  OR EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1)",
            [&operation],
            |r| r.get(0),
        )?;
        ensure!(!signed, "recovery refused: operation has signed bytes");
        let reserved: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL)",
            [&operation],
            |r| r.get(0),
        )?;
        ensure!(
            !reserved,
            "recovery refused: preparation has durable effects"
        );
        tx.execute("INSERT INTO funding_recovery(operation_id,job_id,phase,quote,refund,provider_success,provider_failed,provider_refunded,provider_incomplete,provider_observed_at,quote_target,quote_ceiling,accepted_output,accepted_recipient) SELECT j.operation_id,j.job_id,j.phase,j.quote,r.address,j.provider_success,j.provider_failed,j.provider_refunded,j.provider_incomplete,j.provider_observed_at,j.quote_target,j.quote_ceiling,j.accepted_output,j.accepted_recipient FROM funding_progress j LEFT JOIN funding_refunds r ON r.job_id=j.job_id WHERE j.job_id=?1", [job])?;
        tx.execute(
            "INSERT INTO funding_quote_refreshes(operation_id) VALUES(?1)",
            [&operation],
        )?;
        tx.execute("DELETE FROM funding_refunds WHERE job_id=?1", [job])?;
        tx.execute("UPDATE funding_progress SET operation_id=?2,phase='\"ALLOCATED\"',quote=NULL,provider_success=0,provider_failed=0,provider_refunded=0,provider_incomplete=0,provider_observed_at=NULL,quote_target=NULL,quote_ceiling=NULL,accepted_output=NULL,accepted_recipient=NULL,next_poll=0,last_error=NULL WHERE job_id=?1", params![job,Uuid::new_v4().to_string()])?;
        tx.execute("DELETE FROM funding_health WHERE job_id=?1", [job])?;
        tx.commit()?;
        Ok(())
    }

    pub fn refund_address(&self, job: &str) -> Result<Option<String>> {
        let bytes: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT address FROM funding_refunds WHERE job_id=?1",
                [job],
                |r| r.get(0),
            )
            .optional()?;
        bytes
            .map(|bytes| {
                let plain = unseal(
                    &self.key,
                    &format!("v1:{}:{}:refund:{job}", self.id, self.network.name()),
                    &bytes,
                )?;
                Ok(std::str::from_utf8(&plain)?.to_owned())
            })
            .transpose()
    }
    pub fn save_refund_address(
        &mut self,
        job: &str,
        address: &str,
        revision: i64,
        snapshot: &[u8],
    ) -> Result<i64> {
        self.save_wallet_snapshot(revision, snapshot, None, Some((job, address)))
    }

    /// Correlate optional reporting with a readable current attempt.
    pub(crate) fn funding_current_operation(&self, job: &str) -> Result<Option<String>> {
        read_current_funding_operation(&self.db, job)
    }
    pub fn funding_job(&self, id: &str) -> Result<Option<FundingJob>> {
        Ok(read_jobs_matching(&self.db, Some(id), false)?
            .into_iter()
            .next())
    }
    /// Read exact operation journals committed atomically with allocation.
    /// Missing provenance is corruption, never permission to invent an attempt.
    pub fn funding_jobs(&self) -> Result<Vec<FundingJob>> {
        read_jobs_matching(&self.db, None, false)
    }
    /// Persist a quote encrypted; it links treasury refunds to destination keys.
    /// Repeated delivery must match exactly and cannot replace an accepted quote.
    pub fn save_funding_quote(&mut self, id: &str, quote: &[u8]) -> Result<()> {
        self.save_quote(id, quote, None, None)
    }
    /// Persist the accepted bridge output separately from the immutable original
    /// allocation floor, after validating the current claim's allowed range.
    pub fn save_funding_quote_with_target(
        &mut self,
        id: &str,
        quote: &[u8],
        target: &str,
    ) -> Result<()> {
        let parsed: crate::rotation::near::Quote = serde_json::from_slice(quote)?;
        ensure!(
            parsed.output_atomic()?.to_string() == target,
            "quote target mismatch"
        );
        self.save_quote(id, quote, Some(target), None)
    }
    pub fn save_funding_quote_for_operation(
        &mut self,
        id: &str,
        operation: &str,
        quote: &[u8],
        target: &str,
    ) -> Result<()> {
        let parsed: crate::rotation::near::Quote = serde_json::from_slice(quote)?;
        ensure!(
            parsed.output_atomic()?.to_string() == target,
            "quote target mismatch"
        );
        self.save_quote(id, quote, Some(target), Some(operation))
    }
    fn save_quote(
        &mut self,
        id: &str,
        quote: &[u8],
        target: Option<&str>,
        expected_operation: Option<&str>,
    ) -> Result<()> {
        ensure!(!quote.is_empty(), "empty funding quote");
        let aad = format!("v1:{}:{}:funding:{id}", self.id, self.network.name());
        let encrypted = seal(&self.key, &aad, quote)?;
        let tx = self.db.transaction()?;
        let (previous, operation): (Option<Vec<u8>>, String) = tx.query_row(
            "SELECT quote,operation_id FROM funding_progress WHERE job_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            expected_operation.is_none_or(|expected| expected == operation),
            "funding operation correlation mismatch"
        );
        if let Some(previous) = previous {
            ensure!(
                unseal(&self.key, &aad, &previous)?.as_slice() == quote,
                "funding_quote_conflict"
            );
        } else {
            ensure!(
                !FundingEvidence::new(&self.key, &self.id, self.network.name())
                    .claim_succeeded(&tx, &operation)?,
                "initial funding claim is fulfilled"
            );
            self.funding_restriction
                .require_new_funding("funding_quote_acceptance")?;
            let parsed: serde_json::Value =
                serde_json::from_slice(quote).context("invalid accepted funding quote")?;
            let (output, sizing) = quote_amounts(&parsed)?;
            let recipient = parsed["request"]["recipient"]
                .as_str()
                .context("accepted recipient missing")?;
            ensure!(
                amount(&output)? > U256::ZERO && target.is_none_or(|target| target == output),
                "quote target mismatch"
            );
            let (_wallet, address, enabled, ready, pending): (String,String,bool,bool,bool) = tx.query_row(
                "SELECT w.id,w.address,p.enabled,f.readiness_requirement IS NOT NULL,EXISTS(SELECT 1 FROM outgoing o WHERE o.id=j.operation_id) OR EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=j.operation_id) OR EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=j.operation_id AND n.preparation IS NOT NULL) FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id JOIN pools p ON p.id=w.pool_id JOIN funding_progress j ON j.job_id=f.id WHERE f.id=?1 AND w.role='ALLOCATED'", [id],
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            ensure!(
                enabled && !ready && !pending,
                "funding quote boundary changed"
            );
            ensure!(
                recipient.parse::<alloy_primitives::Address>()?
                    == address.parse::<alloy_primitives::Address>()?,
                "accepted destination binding mismatch"
            );
            let claim = super::capacity::current_funding_claim(&tx, id)?
                .context("funding claim disabled or changed")?;
            ensure!(
                amount(&sizing)? >= claim.target && amount(&sizing)? <= claim.maximum_output,
                "funding quote outside current terms"
            );
            let (selected, ceiling): (Option<String>, Option<String>) = tx.query_row(
                "SELECT quote_target,quote_ceiling FROM funding_progress WHERE job_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if expected_operation.is_some() || selected.is_some() {
                let selected = selected.context("funding quote terms missing")?;
                let ceiling = ceiling.context("funding quote ceiling missing")?;
                ensure!(
                    amount(&sizing)? >= amount(&selected)? && amount(&sizing)? <= amount(&ceiling)?,
                    "funding quote outside selected terms"
                );
            }
            tx.execute(
                "UPDATE funding_progress SET phase='\"QUOTED\"',quote=?2,accepted_output=?3,accepted_recipient=?4 WHERE job_id=?1",
                params![id, encrypted, output, recipient],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn funding_quote_for_operation(
        &self,
        id: &str,
        operation: &str,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let bound: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_progress WHERE job_id=?1 AND operation_id=?2)",
            params![id, operation],
            |r| r.get(0),
        )?;
        ensure!(bound, "funding operation binding changed");
        self.funding_quote(id)
    }
    #[cfg(test)]
    pub(crate) fn funding_status_quote(
        &self,
        job: &str,
        operation: &str,
    ) -> Result<Zeroizing<Vec<u8>>> {
        Ok(self.funding_status_request(job, operation)?.0)
    }
    /// Read the exact request and its presentation-only retained-request context.
    pub(crate) fn funding_status_request(
        &self,
        job: &str,
        operation: &str,
    ) -> Result<(Zeroizing<Vec<u8>>, bool)> {
        let attempt = self.read_attempt_request(job, operation)?;
        let (success, failed, refunded, _) = attempt.flags;
        let retained = attempt.archived && !success && !failed && !refunded;
        Ok((
            attempt
                .quote
                .context(FundingAttemptEvidenceError::Missing)?,
            retained,
        ))
    }
    pub fn funding_quote(&self, id: &str) -> Result<Zeroizing<Vec<u8>>> {
        let bytes: Vec<u8> = self.db.query_row(
            "SELECT quote FROM funding_progress WHERE job_id=?1",
            [id],
            |r| r.get(0),
        )?;
        unseal(
            &self.key,
            &format!("v1:{}:{}:funding:{id}", self.id, self.network.name()),
            &bytes,
        )
    }
    pub fn advance_funding(
        &mut self,
        id: &str,
        expected: FundingPhase,
        next: FundingPhase,
    ) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [id],
            |r| r.get(0),
        )?;
        self.advance_funding_operation(id, &operation, expected, next)
    }
    pub fn advance_funding_operation(
        &mut self,
        id: &str,
        operation: &str,
        expected: FundingPhase,
        next: FundingPhase,
    ) -> Result<()> {
        ensure!(expected.permits(&next), "invalid funding transition");
        if next == FundingPhase::Preparing {
            self.funding_restriction
                .require_new_funding("funding_preparation_start")?;
            self.check_job_permit(id)?;
        }
        let changed = self.db.execute(
            "UPDATE funding_progress SET phase=?3,last_error=CASE WHEN ?4 THEN last_error ELSE NULL END WHERE job_id=?1 AND phase=?2 AND operation_id=?5 AND EXISTS(SELECT 1 FROM funding_jobs f WHERE f.id=job_id AND (?6=0 OR f.readiness_requirement IS NULL))",
            params![
                id,
                serde_json::to_string(&expected)?,
                serde_json::to_string(&next)?,
                next == FundingPhase::RecoveryRequired,
                operation,
                next == FundingPhase::Preparing
            ],
        )?;
        ensure!(changed == 1, "funding phase conflict");
        Ok(())
    }
    pub fn mark_funding_timeout(&mut self, id: &str) -> Result<()> {
        let operation: String = self.db.query_row(
            "SELECT operation_id FROM funding_progress WHERE job_id=?1",
            [id],
            |row| row.get(0),
        )?;
        self.mark_funding_operation_timeout(id, &operation)
    }
    pub(crate) fn mark_funding_operation_timeout(
        &mut self,
        id: &str,
        operation: &str,
    ) -> Result<()> {
        self.db.execute("INSERT INTO funding_health(job_id,timed_out) SELECT ?1,1 WHERE EXISTS(SELECT 1 FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id WHERE j.job_id=?1 AND j.operation_id=?2 ) ON CONFLICT(job_id) DO UPDATE SET timed_out=1",params![id,operation])?;
        Ok(())
    }
    pub fn defer_funding(
        &mut self,
        id: &str,
        next_poll: u64,
        error: Option<&str>,
        quote_attempt: bool,
    ) -> Result<()> {
        self.defer_funding_result(id, None, next_poll, error, quote_attempt)
    }
    pub fn defer_funding_result(
        &mut self,
        id: &str,
        operation: Option<&str>,
        next_poll: u64,
        error: Option<&str>,
        quote_attempt: bool,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        if let Some(operation) = operation {
            let current: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_progress WHERE job_id=?1 AND operation_id=?2)",
                params![id, operation],
                |r| r.get(0),
            )?;
            if !current {
                return Ok(());
            }
        }
        let complete: bool = tx.query_row(
            "SELECT completion_outcome IS NOT NULL FROM funding_jobs WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        let error = if complete {
            completed_error(error)
        } else {
            error
        };
        ensure!(tx.execute("UPDATE funding_progress SET next_poll=?2,last_error=?3,attempts=attempts+?4 WHERE job_id=?1",params![id,i64::try_from(next_poll)?,error,u32::from(quote_attempt)])? == 1, "unknown funding job");
        tx.execute("INSERT INTO funding_health(job_id,error_streak) VALUES (?1,?2) ON CONFLICT(job_id) DO UPDATE SET error_streak=CASE WHEN excluded.error_streak=0 THEN 0 ELSE MIN(error_streak+1,32) END",params![id,u32::from(error.is_some())])?;
        tx.execute("UPDATE funding_health SET timed_out=0 WHERE job_id=?1 AND EXISTS(SELECT 1 FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id JOIN treasury_operations o ON o.id=j.operation_id WHERE f.id=?1 AND f.completion_outcome IS NOT NULL AND f.readiness_requirement IS NOT NULL AND o.submission='CONFIRMED')",[id])?;
        tx.commit()?;
        Ok(())
    }
}
pub(super) fn read_jobs(db: &Connection) -> Result<Vec<FundingJob>> {
    read_jobs_matching(db, None, true)
}
fn read_jobs_matching(db: &Connection, job: Option<&str>, strict: bool) -> Result<Vec<FundingJob>> {
    let query = "SELECT f.id,w.pool_id,p.name,w.id,w.address,f.target,j.phase,j.operation_id,j.attempts,j.next_poll,j.last_error,j.provider_observed_at,j.quote_target,j.accepted_output,j.provider_success,j.provider_failed,j.provider_refunded FROM funding_jobs f LEFT JOIN funding_progress j ON j.job_id=f.id JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id JOIN pools p ON p.id=w.pool_id";
    let query = if job.is_some() {
        format!("{query} WHERE f.id=?1")
    } else {
        format!("{query} ORDER BY f.rowid")
    };
    let mut stmt = db.prepare(&query)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(job), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6),
            r.get::<_, String>(7)?,
            if strict {
                r.get::<_, u32>(8)?
            } else {
                r.get::<_, u32>(8).unwrap_or(0)
            },
            if strict {
                r.get::<_, i64>(9)
            } else {
                Ok(r.get::<_, i64>(9).ok().filter(|n| *n >= 0).unwrap_or(0))
            },
            if strict {
                r.get::<_, Option<String>>(10)?
            } else {
                r.get::<_, Option<String>>(10).unwrap_or(None)
            },
            // Optional reporting cannot obstruct accepted financial work.
            r.get::<_, Option<i64>>(11)
                .ok()
                .flatten()
                .and_then(|n| u64::try_from(n).ok()),
            r.get::<_, Option<String>>(12).unwrap_or(None),
            r.get::<_, Option<String>>(13).unwrap_or(None),
            if provider_flag(r, 14).unwrap_or(false) {
                Some("SUCCESS".to_owned())
            } else if provider_flag(r, 16).unwrap_or(false) {
                Some("REFUNDED".to_owned())
            } else if provider_flag(r, 15).unwrap_or(false) {
                Some("FAILED".to_owned())
            } else {
                None
            },
        ))
    })?;
    rows.map(|r| {
        let (
            id,
            pool_id,
            pool_name,
            wallet_id,
            recipient,
            target,
            phase,
            operation_id,
            attempts,
            next_poll,
            last_error,
            provider_observed_at,
            selected_output,
            accepted_output,
            provider_outcome,
        ) = r.map_err(|error| match error {
            rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::Utf8Error(..) => {
                anyhow::Error::new(error).context(super::scheduling::FundingDecodeFailure)
            }
            error => error.into(),
        })?;
        // Keep execution/stepping failures outside the diagnostic-value fallback.
        let (started_at, error_streak, timed_out): (Option<i64>, u32, bool) = db
            .query_row(
                "SELECT started_at,error_streak,timed_out FROM funding_health WHERE job_id=?1",
                [&id],
                |r| {
                    Ok(if strict {
                        (|| -> rusqlite::Result<_> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) })()
                    } else {
                        Ok((
                            r.get::<_, Option<i64>>(0)
                                .ok()
                                .flatten()
                                .filter(|n| *n >= 0),
                            r.get::<_, u32>(1).unwrap_or(0),
                            r.get::<_, bool>(2).unwrap_or(false),
                        ))
                    })
                },
            )
            .optional()?
            .unwrap_or(Ok((None, 0, false)))
            .context(super::scheduling::FundingDecodeFailure)?;
        // Runtime routing may recover established work without trusting a damaged
        // display phase. Actual phase transitions still enforce their stored CAS.
        let parsed_phase: FundingPhase = if strict {
            serde_json::from_str(&phase.context(super::scheduling::FundingDecodeFailure)?)
                .context(super::scheduling::FundingDecodeFailure)?
        } else {
            phase
                .ok()
                .and_then(|phase| serde_json::from_str(&phase).ok())
                .unwrap_or(FundingPhase::RecoveryRequired)
        };
        // Completion reporting keeps stale diagnostics out of established success.
        let last_error = if parsed_phase == FundingPhase::Complete {
            completed_error(last_error.as_deref()).map(str::to_owned)
        } else {
            last_error
        };
        let last_error = last_error.or_else(|| {
            timed_out.then(|| {
                "swap_timeout; local wait threshold exceeded; reconciliation continues".into()
            })
        });
        Ok(FundingJob {
            provider_outcome,
            provider_observed_at,
            started_at: started_at
                .map(u64::try_from)
                .transpose()
                .context(super::scheduling::FundingDecodeFailure)?,
            error_streak: if parsed_phase == FundingPhase::Complete && last_error.is_none() {
                0
            } else {
                error_streak
            },
            timed_out,
            id,
            pool_id,
            pool_name,
            wallet_id,
            recipient,
            target,
            selected_output,
            accepted_output,
            phase: parsed_phase,
            operation_id,
            attempts,
            next_poll: u64::try_from(next_poll.context(super::scheduling::FundingDecodeFailure)?)
                .context(super::scheduling::FundingDecodeFailure)?,
            last_error,
        })
    })
    .collect()
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[test]
    fn provider_observation_time_is_advisory_even_when_malformed() {
        let (_dir, store, job) = fixture();
        for (value, expected) in [
            ("NULL", None),
            ("123", Some(123)),
            ("-1", None),
            ("'malformed'", None),
        ] {
            store
                .db
                .execute(
                    &format!(
                        "UPDATE funding_progress SET provider_observed_at={value} WHERE job_id=?1"
                    ),
                    [&job.id],
                )
                .unwrap();
            assert_eq!(
                store
                    .funding_job(&job.id)
                    .unwrap()
                    .unwrap()
                    .provider_observed_at,
                expected
            );
            assert_eq!(
                read_jobs(&store.db).unwrap()[0].provider_observed_at,
                expected
            );
        }
    }

    #[test]
    fn preparation_phase_and_input_owner_commit_together() {
        let (dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        store.db.execute_batch("CREATE TRIGGER reject_preparing BEFORE UPDATE OF phase ON funding_progress WHEN NEW.phase='\"PREPARING\"' BEGIN SELECT RAISE(ABORT,'fixture phase publication failure'); END;").unwrap();
        assert!(
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .is_err()
        );
        store
            .require_unstarted_preparation(&job.operation_id)
            .unwrap();
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().phase,
            FundingPhase::Quoted
        );
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().operation_id,
            job.operation_id
        );
        store
            .db
            .execute_batch("DROP TRIGGER reject_preparing")
            .unwrap();
        store
            .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
            .unwrap();
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().phase,
            FundingPhase::Preparing
        );
        let treasury = store.id().to_owned();
        drop(store);
        let store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().phase,
            FundingPhase::Preparing
        );
        assert!(
            store
                .require_unstarted_preparation(&job.operation_id)
                .is_err()
        );
    }

    #[test]
    fn exact_attempt_read_preserves_valid_copy_and_rejects_conflicting_quotes() -> Result<()> {
        let (_dir, mut store, job) = fixture();
        let operation = &job.operation_id;
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": { "amount": job.target, "recipient": job.recipient }
        }))?;
        store.save_funding_quote(&job.id, &quote)?;
        store.close_unprepared_funding_for_operation(&job.id, operation)?;
        store.db.execute(
            "UPDATE funding_progress SET quote=x'00' WHERE operation_id=?1",
            [operation],
        )?;
        assert_eq!(
            store
                .funding_status_request(&job.id, operation)?
                .0
                .as_slice(),
            quote
        );
        let other = seal(
            &store.key,
            &format!(
                "v1:{}:{}:funding:{}",
                store.id,
                store.network.name(),
                job.id
            ),
            b"different accepted request",
        )?;
        store.db.execute(
            "UPDATE funding_progress SET quote=?2 WHERE operation_id=?1",
            params![operation, other],
        )?;
        assert_eq!(
            store
                .funding_attempt_facts(&job.id, operation)
                .unwrap_err()
                .downcast_ref::<FundingAttemptEvidenceError>(),
            Some(&FundingAttemptEvidenceError::ConflictingQuote),
        );
        store.db.execute(
            "UPDATE funding_progress SET quote=x'00' WHERE operation_id=?1",
            [operation],
        )?;
        store.db.execute(
            "UPDATE funding_recovery SET quote=x'00' WHERE operation_id=?1",
            [operation],
        )?;
        assert_eq!(
            store
                .funding_attempt_facts(&job.id, operation)
                .unwrap_err()
                .downcast_ref::<FundingAttemptEvidenceError>(),
            Some(&FundingAttemptEvidenceError::UnreadableQuote),
        );
        Ok(())
    }

    fn fixture() -> (tempfile::TempDir, Store, FundingJob) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        super::super::test_support::declare_two_reserves(
            &mut store,
            "pool",
            "0.000010",
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let job = store.funding_jobs().unwrap().remove(0);
        (dir, store, job)
    }

    #[test]
    fn mode_less_quote_keeps_exact_bytes_and_rejects_invalid_or_excess_terms() {
        let (dir, mut store, job) = fixture();
        let quote = |mode: Option<&str>, amount: &str| {
            let mut value = serde_json::json!({
                "request": {"amount": amount, "recipient": job.recipient},
                "accepted_label": "original terms"
            });
            if let Some(mode) = mode {
                value["request"]["swapType"] = serde_json::json!(mode);
            }
            format!(" \n{value}\n").into_bytes()
        };
        for rejected in [quote(Some("UNSUPPORTED"), "10"), quote(None, "11")] {
            let changes = store.db.total_changes();
            assert!(store.save_funding_quote(&job.id, &rejected).is_err());
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().phase,
                FundingPhase::Allocated
            );
            let saved: Option<Vec<u8>> = store
                .db
                .query_row(
                    "SELECT quote FROM funding_progress WHERE job_id=?1",
                    [&job.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(saved.is_none());
            assert_eq!(store.db.total_changes(), changes);
            assert!(store.operation(&job.operation_id).is_err());
            assert!(store.preparation_intent(&job.operation_id).is_err());
        }
        let accepted = quote(None, "10");
        store.save_funding_quote(&job.id, &accepted).unwrap();
        let identity = store.id().to_owned();
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &identity,
        )
        .unwrap();
        assert_eq!(store.funding_quote(&job.id).unwrap().as_slice(), accepted);
        store.save_funding_quote(&job.id, &accepted).unwrap();
        assert!(
            store
                .save_funding_quote(&job.id, &quote(None, "9"))
                .is_err()
        );
        assert!(
            store
                .accepted_quote_suits_current_claim(&job.id, &job.operation_id)
                .unwrap()
        );
        store
            .db
            .execute(
                "UPDATE reserve_claims SET target='9',maximum_output='9' WHERE wallet_id=?1",
                [&job.wallet_id],
            )
            .unwrap();
        assert!(
            !store
                .accepted_quote_suits_current_claim(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(store.funding_quote(&job.id).unwrap().as_slice(), accepted);
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().phase,
            FundingPhase::Quoted
        );
        assert!(store.operation(&job.operation_id).is_err());
        assert!(store.preparation_intent(&job.operation_id).is_err());
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().operation_id,
            job.operation_id
        );
    }

    #[test]
    fn input_quote_journals_usdc_and_preserves_nominal_authority_across_restart() {
        for output in ["9", "12"] {
            let (dir, mut store, job) = fixture();
            store
                .select_quote_terms(&job.id, &job.operation_id, "10", "10")
                .unwrap();
            let mut quote = crate::rotation::near::Quote {
                request: serde_json::json!({"swapType":"EXACT_INPUT","amount":"50000","recipient":job.recipient}),
                response: serde_json::json!({"quote":{"amountOut":output}}),
                input: 50_000,
                deadline: 1000,
                deposit: Some("fixture-deposit".into()),
                sizing_preview: Some(crate::rotation::near::SizingPreview {
                    request: serde_json::json!({"swapType":"EXACT_OUTPUT","amount":"10","dry":true,"slippageTolerance":0}),
                    response: serde_json::json!({"quote":{"amountIn":"50000","amountOut":"10"}}),
                }),
            };
            let invalid = |s: &mut Store, quote: &crate::rotation::near::Quote, target: &str| {
                assert!(
                    s.save_funding_quote_for_operation(
                        &job.id,
                        &job.operation_id,
                        &serde_json::to_vec(quote).unwrap(),
                        target
                    )
                    .is_err()
                );
                assert_eq!(
                    s.funding_job(&job.id).unwrap().unwrap().phase,
                    FundingPhase::Allocated
                );
                assert!(s.operation(&job.operation_id).is_err());
            };
            invalid(&mut store, &quote, "50000");
            quote.sizing_preview.as_mut().unwrap().request["amount"] = serde_json::json!("11");
            invalid(&mut store, &quote, output);
            quote.sizing_preview.as_mut().unwrap().request["amount"] = serde_json::json!("10");
            let encoded = serde_json::to_vec(&quote).unwrap();
            store
                .save_funding_quote_for_operation(&job.id, &job.operation_id, &encoded, output)
                .unwrap();
            let identity = store.id().to_owned();
            drop(store);
            let mut store = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &identity,
            )
            .unwrap();
            assert_eq!(store.funding_quote(&job.id).unwrap().as_slice(), encoded);
            assert!(
                store
                    .accepted_quote_suits_current_claim(&job.id, &job.operation_id)
                    .unwrap()
            );
            let accepted: String = store
                .db
                .query_row(
                    "SELECT accepted_output FROM funding_progress WHERE job_id=?1",
                    [&job.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                accepted, output,
                "source zatoshis must never become the USDC readiness requirement"
            );
            for projection in ["50000", "stale"] {
                store
                    .db
                    .execute(
                        "UPDATE funding_progress SET accepted_output=?2 WHERE job_id=?1",
                        params![job.id, projection],
                    )
                    .unwrap();
                assert!(
                    store
                        .accepted_quote_suits_current_claim(&job.id, &job.operation_id)
                        .unwrap(),
                    "a derived projection cannot veto immutable sizing authority"
                );
                assert_eq!(store.funding_quote(&job.id).unwrap().as_slice(), encoded);
            }
            store
                .db
                .execute(
                    "UPDATE reserve_claims SET target='11',maximum_output='11' WHERE wallet_id=?1",
                    [&job.wallet_id],
                )
                .unwrap();
            assert!(
                !store
                    .accepted_quote_suits_current_claim(&job.id, &job.operation_id)
                    .unwrap(),
                "a genuinely changed claim still governs unprepared work"
            );
            store
                .db
                .execute(
                    "UPDATE reserve_claims SET target='10',maximum_output='10' WHERE wallet_id=?1",
                    [&job.wallet_id],
                )
                .unwrap();
            store
                .record_destination_readiness(&job.id, "1", "partial-credit", 1)
                .unwrap();
            assert!(
                store.current_funding_claim(&job.id).is_err(),
                "any positive receipt consumes the initial claim"
            );
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().operation_id,
                job.operation_id
            );
            assert!(store.operation(&job.operation_id).is_err());
        }
    }

    #[test]
    fn untouched_closure_rejects_orphan_factual_metadata_without_classifying_history() {
        let (_dir, mut store, job) = fixture();
        store.db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        store.db.execute("INSERT INTO treasury_operations(id,facts,submission,attempts) VALUES (?1,'{}','BROADCAST_REQUESTED',1)", [&job.operation_id]).unwrap();
        store.db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        assert!(store.close_unprepared_funding(&job.id).is_err());
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().operation_id,
            job.operation_id
        );
        for table in ["funding_recovery", "funding_quote_refreshes"] {
            assert_eq!(
                store
                    .db
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().phase,
            FundingPhase::Allocated
        );
    }

    #[test]
    fn unpublished_cleanup_preserves_evidence_and_never_resets_published_or_fulfilled_work() {
        for case in [
            "unpublished",
            "published",
            "success",
            "complete",
            "orphan_metadata",
            "orphan_disposition",
        ] {
            let (_dir, mut store, job) = fixture();
            store.save_funding_quote(&job.id, &serde_json::to_vec(&serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}})).unwrap()).unwrap();
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .unwrap();
            let intent: Vec<u8> = store
                .db
                .query_row(
                    "SELECT COALESCE((SELECT preparation FROM operation_network WHERE operation_id=?1),(SELECT preparation FROM outgoing WHERE id=?1))",
                    [&job.operation_id],
                    |r| r.get(0),
                )
                .unwrap();
            match case {
                "published" => {
                    store
                        .prepare_with_facts(
                            &job.operation_id,
                            1,
                            b"committed SDK",
                            b"original bytes",
                            None,
                        )
                        .unwrap();
                }
                "success" => {
                    store
                        .record_provider_outcome(
                            &job.id,
                            &job.operation_id,
                            &crate::rotation::near::SwapStatus::Success,
                            1,
                        )
                        .unwrap();
                }
                "complete" => {
                    store
                        .db
                        .execute(
                            "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
                            [&job.id],
                        )
                        .unwrap();
                    super::super::scheduling::migrate_legacy_fixture(&store.db).unwrap();
                }
                "orphan_metadata" => {
                    store.db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
                    store.db.execute("INSERT INTO treasury_operations(id,facts,submission,attempts) VALUES (?1,'{}','PREPARED',0)", [&job.operation_id]).unwrap();
                    store.db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
                    assert!(store.close_unprepared_funding(&job.id).is_err());
                }
                "orphan_disposition" => {
                    store.db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
                    store.db.execute("INSERT INTO source_disposition_history(id,submission,revision) VALUES (?1,'CONFIRMED',1)", [&job.operation_id]).unwrap();
                    store.db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
                }
                _ => {}
            }
            let phase = store.funding_job(&job.id).unwrap().unwrap().phase;
            store.close_unpublished_preparations().unwrap();
            let reset: bool = store
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM funding_quote_refreshes WHERE operation_id=?1)",
                    [&job.operation_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                reset,
                matches!(case, "unpublished" | "success" | "complete"),
                "{case}"
            );
            assert_eq!(store.input_exclusions().unwrap().unknown, !reset, "{case}");
            assert_eq!(
                intent,
                store
                    .db
                    .query_row::<Vec<u8>, _, _>(
                        "SELECT COALESCE((SELECT preparation FROM operation_network WHERE operation_id=?1),(SELECT preparation FROM outgoing WHERE id=?1))",
                        [&job.operation_id],
                        |r| r.get(0)
                    )
                    .unwrap()
            );
            assert!(
                store
                    .require_unstarted_preparation(&job.operation_id)
                    .is_err()
            );
            if case == "unpublished" {
                assert!(
                    store
                        .funding_facts(&job.id, &job.operation_id)
                        .unwrap()
                        .source_closed
                );
                assert!(
                    destination_obligation_pending(&store.db, &job.wallet_id).unwrap(),
                    "current funding claim still owns its destination"
                );
                store
                    .db
                    .execute(
                        "UPDATE funding_progress SET phase='\"QUOTED\"' WHERE job_id=?1",
                        [&job.id],
                    )
                    .unwrap();
                store.close_unpublished_preparations().unwrap();
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().phase,
                    FundingPhase::Quoted,
                    "repeat reconstruction does not rewrite an already marked current phase"
                );
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().operation_id,
                    job.operation_id
                );
                store
                    .db
                    .execute(
                        "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
                        [&job.id],
                    )
                    .unwrap();
                assert!(
                    destination_obligation_pending(&store.db, &job.wallet_id).unwrap(),
                    "editing the display state does not remove current claim eligibility"
                );
            } else {
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().phase,
                    phase,
                    "{case}"
                );
            }
            if case == "published" {
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    b"original bytes"
                );
                assert!(store.require_preparation_available().is_err());
            }
        }
    }

    #[test]
    fn archived_status_and_credit_survive_missing_or_malformed_current_attempt() -> Result<()> {
        use crate::rotation::near::SwapStatus;

        for (damage, invalid_text) in [
            ("DELETE FROM funding_progress WHERE job_id=?1", false),
            (
                "UPDATE funding_progress SET operation_id=X'FF' WHERE job_id=?1",
                false,
            ),
            (
                "UPDATE funding_progress SET operation_id=CAST(X'FF' AS TEXT) WHERE job_id=?1",
                true,
            ),
        ] {
            let (_dir, mut store, _) = fixture();
            let mut jobs = store.funding_jobs()?;
            jobs.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            let job = jobs.remove(0);
            let sibling = jobs.remove(0);
            let quote =
                crate::test_funding_quote::bound(&job.target, &job.recipient, "archived status");
            store.save_funding_quote(&job.id, &quote)?;
            store.save_funding_quote(
                &sibling.id,
                &crate::test_funding_quote::bound(
                    &sibling.target,
                    &sibling.recipient,
                    "healthy sibling",
                ),
            )?;
            submit_source_for_status(&mut store, &job);
            store.db.execute(
                "INSERT INTO funding_recovery(operation_id,job_id,phase,quote)
                 SELECT operation_id,job_id,phase,quote FROM funding_progress WHERE job_id=?1",
                [&job.id],
            )?;
            store.db.execute(damage, [&job.id])?;
            assert!(store.funding_current_operation(&job.id)?.is_none());
            let through = store.funding_work_boundary()?;
            let checks = store.pending_preparation_checks()?;
            assert_eq!(checks.get(&sibling.id).unwrap().1, sibling.operation_id);
            assert!(!checks.contains_key(&job.id));
            let requests = store.funding_status_page(&(String::new(), String::new()), through)?;
            assert!(requests.iter().any(|(_, result)| {
                matches!(result, Ok(Some(request)) if request.operation_id == job.operation_id)
            }));
            let malformed = requests.iter().find(|(_, result)| result.is_err());
            assert_eq!(malformed.is_some(), invalid_text);
            if let Some((cursor, _)) = malformed {
                let next = store.funding_status_page(cursor, through)?;
                assert_eq!(next.len(), 1);
                assert_eq!(next[0].0.0, sibling.id);
            }
            assert!(
                requests
                    .iter()
                    .any(|((id, _), result)| { id == &sibling.id && matches!(result, Ok(None)) })
            );
            let work = store.funding_work_page("", through)?;
            assert!(
                work.iter()
                    .any(|(id, result)| id == &job.id && result.is_err())
            );
            assert!(
                work.iter()
                    .any(|(id, result)| id == &sibling.id && result.is_ok())
            );
            store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Refunded, 1)?;
            assert!(
                store
                    .funding_attempt_facts(&job.id, &job.operation_id)?
                    .provider_refunded
            );
            assert!(store.operation_pending(&job.operation_id)?);
            store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)?;
            assert!(!store.operation_pending(&job.operation_id)?);

            // The group observer receives this work even while the funding
            // scheduler owns credit checks for readable current attempts.
            let page = store.observation_page(&job.pool_id, -1, false)?;
            let observed = page
                .into_iter()
                .find(|row| row.wallet.as_deref() == Some(job.wallet_id.as_str()))
                .unwrap();
            assert!(observed.work.unwrap().scalar_requested);
            assert_eq!(
                store.begin_balance(&job.pool_id, &job.wallet_id)?,
                job.recipient
            );
            store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(7)))?;
            let credit: (String, String, Option<String>) = store.db.query_row(
                "SELECT w.role,w.balance,f.readiness_operation FROM wallets w
                 JOIN funding_jobs f ON f.wallet_id=w.id WHERE w.id=?1",
                [&job.wallet_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(credit, ("READY".to_owned(), "7".to_owned(), None));
            assert!(initial_credit_recorded(&store.db, &job.wallet_id)?);
            assert!(
                store
                    .observation_page(&job.pool_id, -1, false)?
                    .into_iter()
                    .find(|row| row.wallet.as_deref() == Some(job.wallet_id.as_str()))
                    .unwrap()
                    .work
                    .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn archived_success_survives_malformed_current_readiness_correlation() -> Result<()> {
        use crate::rotation::near::SwapStatus;

        let (_dir, mut store, job) = fixture();
        let current = expired_replacement(&mut store, &job);
        store.db.execute_batch(
            "CREATE TEMP TRIGGER reject_phase_projection BEFORE UPDATE OF phase ON funding_progress
             BEGIN SELECT RAISE(ABORT, 'projection write failure'); END;",
        )?;
        let error = store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 1)
            .unwrap_err();
        assert!(error.is::<rusqlite::Error>());
        assert!(
            !store
                .funding_attempt_facts(&job.id, &job.operation_id)?
                .provider_success
        );
        store
            .db
            .execute_batch("DROP TRIGGER reject_phase_projection")?;
        store.db.execute(
            "UPDATE funding_jobs SET readiness_operation=X'FF' WHERE id=?1",
            [&job.id],
        )?;
        store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)?;
        assert!(
            store
                .funding_attempt_facts(&job.id, &job.operation_id)?
                .provider_success
        );
        assert!(
            store
                .funding_work_facts(&job.id, &current.operation_id)?
                .credit_needed()
        );
        store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(7)))?;
        store.db.execute(
            "UPDATE funding_jobs SET readiness_operation=X'FF' WHERE id=?1",
            [&job.id],
        )?;
        assert!(
            store
                .funding_work_facts(&job.id, &current.operation_id)?
                .credited_source_settlement_due()
        );
        assert!(!store.finish_funding_if_proven(&job.id, &current.operation_id)?);
        assert!(initial_credit_recorded(&store.db, &job.wallet_id)?);
        Ok(())
    }

    #[test]
    fn missing_operation_journal_is_never_synthesized_or_hidden() {
        let (dir, mut store, job) = fixture();
        let treasury = store.id().to_owned();
        let other = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|other| other.id != job.id)
            .unwrap();
        store
            .db
            .execute("DELETE FROM funding_progress WHERE job_id=?1", [&job.id])
            .unwrap();
        for reopened in [false, true] {
            if reopened {
                drop(store);
                store = Store::open(
                    &dir.path().join("state"),
                    &dir.path().join("key"),
                    &treasury,
                )
                .unwrap();
            }
            let boundary = store.funding_work_boundary().unwrap();
            for _ in 0..2 {
                assert!(
                    store
                        .funding_job(&job.id)
                        .unwrap_err()
                        .is::<super::super::scheduling::FundingDecodeFailure>()
                );
                assert!(
                    store
                        .funding_jobs()
                        .unwrap_err()
                        .is::<super::super::scheduling::FundingDecodeFailure>()
                );
                let page = store.funding_work_page("", boundary).unwrap();
                assert!(page.iter().any(|(id, work)| id == &job.id && work.is_err()));
                assert!(
                    page.iter()
                        .any(|(id, work)| id == &other.id && work.is_ok())
                );
                assert!(store.status().is_err());
                assert!(store.funding_job("unknown").unwrap().is_none());
                assert_eq!(
                    store.funding_job(&other.id).unwrap().unwrap().operation_id,
                    other.operation_id
                );
                assert_eq!(
                    store
                        .db
                        .query_row(
                            "SELECT COUNT(*) FROM funding_progress WHERE job_id=?1",
                            [&job.id],
                            |r| r.get::<_, i64>(0)
                        )
                        .unwrap(),
                    0
                );
            }
        }
    }

    #[test]
    fn vacant_slots_share_one_busy_write_wait() {
        use std::cell::Cell;
        thread_local! {
            static BUSY_WRITES: Cell<usize> = const { Cell::new(0) };
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut store = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
        store
            .ensure_capacity_group(
                "pool",
                &crate::rotation::test_capacity::two_reserves("4"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
        store
            .db
            .busy_handler(Some(|_| {
                BUSY_WRITES.set(BUSY_WRITES.get() + 1);
                false
            }))
            .unwrap();

        let writer = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(super::super::database_busy(
            &store.fill_funding_vacancies("pool").unwrap_err()
        ));
        assert_eq!(BUSY_WRITES.get(), 1);
        assert!(store.funding_jobs().unwrap().is_empty());

        writer.execute_batch("ROLLBACK").unwrap();
        store.fill_funding_vacancies("pool").unwrap();
        assert_eq!(store.funding_jobs().unwrap().len(), 2);
    }

    #[test]
    fn vacancy_owner_commits_siblings_independently_and_rechecks_denial() {
        let (_dir, mut store, _) = fixture();
        let reserves = crate::rotation::config::ReservesConfig {
            small: crate::rotation::config::ReserveConfig {
                funding_amount_usdc: Some("1".into()),
                min_funding_amount_usdc: None,
                max_funding_amount_usdc: None,
            },
            large: Some(crate::rotation::config::ReserveConfig {
                funding_amount_usdc: Some("8".into()),
                min_funding_amount_usdc: None,
                max_funding_amount_usdc: None,
            }),
        };
        let pool = store
            .ensure_capacity_group("vacancies", &reserves, Some(U256::from(10_000_000)), 0)
            .unwrap();
        store.db.execute_batch("CREATE TRIGGER fail_large BEFORE INSERT ON funding_jobs WHEN NEW.allocation_kind='large' BEGIN SELECT RAISE(ABORT,'fixture_large_failure'); END;").unwrap();
        assert!(store.fill_funding_vacancies("vacancies").is_err());
        let count: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM funding_jobs WHERE pool_id=?1",
                [&pool],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "large failure must preserve the committed small claim"
        );
        store.db.execute_batch("DROP TRIGGER fail_large").unwrap();
        store.deny_new_funding();
        assert!(store.fill_funding_vacancies("vacancies").is_err());
        let count_after: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM funding_jobs WHERE pool_id=?1",
                [&pool],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_after, count);
    }

    #[test]
    fn obsolete_historical_readiness_annotations_do_not_veto_initial_credit() {
        for corruption in [
            "UPDATE funding_jobs SET readiness_support='not json' WHERE id=?1",
            "UPDATE funding_jobs SET readiness_capacity='99' WHERE id=?1",
            "UPDATE funding_jobs SET readiness_hash='wrong' WHERE id=?1",
        ] {
            let (_dir, mut store, job) = fixture();
            store
                .record_destination_readiness(&job.id, &job.target, "credit", 1)
                .unwrap();
            store.db.execute(corruption, [&job.id]).unwrap();
            assert!(
                store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
            let state: String = store
                .db
                .query_row(
                    "SELECT state FROM funding_jobs WHERE id=?1",
                    [&job.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(state, "COMPLETE");
            assert!(
                store
                    .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                    .is_err()
            );
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().operation_id,
                job.operation_id
            );
        }
    }

    #[test]
    fn readiness_and_source_owner_intent_have_one_serialized_winner() {
        use crate::rotation::transaction::{ManagedFundingAuthority, TransactionFacts};
        for credit_first in [true, false] {
            let (_dir, mut store, job) = fixture();
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            let authority = ManagedFundingAuthority {
                job_id: job.id.clone(),
                auto_fund: true,
            };
            if !credit_first {
                store
                    .require_preparation_authority(&job.operation_id, Some(&authority))
                    .unwrap();
                store
                    .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                    .unwrap();
            }
            store
                .record_destination_readiness(&job.id, &job.target, "credit", 1)
                .unwrap();
            if credit_first {
                assert!(
                    store
                        .require_preparation_authority(&job.operation_id, Some(&authority))
                        .is_err()
                );
                let effects:bool=store.db.query_row("SELECT EXISTS(SELECT 1 FROM outgoing) OR EXISTS(SELECT 1 FROM operation_network WHERE preparation IS NOT NULL)",[],|r|r.get(0)).unwrap();
                assert!(!effects);
                store
                    .close_unprepared_funding_for_operation(&job.id, &job.operation_id)
                    .unwrap();
                assert!(
                    store
                        .finish_funding_if_proven(&job.id, &job.operation_id)
                        .unwrap()
                );
            } else {
                // A later destination role change cannot discard accepted source work.
                store
                    .db
                    .execute(
                        "UPDATE wallets SET role='RETIRED' WHERE id=?1",
                        [&job.wallet_id],
                    )
                    .unwrap();

                let revision = store.snapshot().unwrap().0;
                store
                    .prepare_with_facts(
                        &job.operation_id,
                        revision,
                        b"snapshot",
                        crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                        Some(TransactionFacts {
                            txid: crate::rotation::store::test_support::transaction_txid(100),
                            expiry_height: 100,
                            amount_zatoshis: 50,
                            fee_zatoshis: 10,
                            deadline: Some(u64::MAX),
                        }),
                    )
                    .unwrap();
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
                assert!(
                    store
                        .request_broadcast(&job.operation_id, 1, 1, false)
                        .is_err()
                );
                assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 0);
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
            }
        }
    }

    #[test]
    fn new_source_preparation_rejects_unbound_destinations_before_side_effects() {
        let (_dir, mut store, _job) = fixture();
        for pool in [None, Some("unrelated-pool")] {
            let error = store
                .require_preparation_binding(
                    "unbound",
                    pool,
                    "t2RnBRiqrN1nW4ecZs1Fj3WWjNdnSs4kiX8",
                    50,
                    Some(1000),
                )
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("saved funding quote or accepted direct payment")
            );
        }
        let operation = store
            .reserve_direct(
                "owner",
                "send",
                "unaccepted",
                serde_json::json!({"recipient":"external","amount":"50"}),
            )
            .unwrap()
            .0;
        assert!(
            store
                .require_preparation_binding(
                    &operation.id,
                    None,
                    "t2RnBRiqrN1nW4ecZs1Fj3WWjNdnSs4kiX8",
                    50,
                    Some(1000)
                )
                .is_err()
        );
        let effects:bool=store.db.query_row("SELECT EXISTS(SELECT 1 FROM outgoing) OR EXISTS(SELECT 1 FROM operation_network WHERE preparation IS NOT NULL)",[],|row|row.get(0)).unwrap();
        assert!(
            !effects,
            "failed binding cannot accept inputs or publish signed bytes"
        );
    }

    #[test]
    fn source_preparation_binds_the_original_pool_and_exact_accepted_source_terms() {
        let (_dir, mut store, job) = fixture();
        let quote = crate::rotation::near::Quote {
            sizing_preview: None,
            request: serde_json::json!({"amount":job.target,"recipient":job.recipient,"refundTo":crate::rotation::near::test_shielded_refund(&store.network().chain())}),
            response: serde_json::json!({}),
            input: 50,
            deadline: 1000,
            deposit: Some("deposit".into()),
        };
        store
            .save_funding_quote(&job.id, &serde_json::to_vec(&quote).unwrap())
            .unwrap();
        store
            .require_preparation_binding(
                &job.operation_id,
                Some(&job.pool_id),
                "deposit",
                50,
                Some(1000),
            )
            .unwrap();
        for (pool, deposit, input, deadline) in [
            (None, "deposit", 50, Some(1000)),
            (Some("other-pool"), "deposit", 50, Some(1000)),
            (Some(job.pool_id.as_str()), "other-deposit", 50, Some(1000)),
            (Some(job.pool_id.as_str()), "deposit", 51, Some(1000)),
            (Some(job.pool_id.as_str()), "deposit", 50, Some(1001)),
        ] {
            assert!(
                store
                    .require_preparation_binding(&job.operation_id, pool, deposit, input, deadline)
                    .is_err()
            );
        }
        assert!(store.status().unwrap().treasury_operations.is_empty());
    }

    #[test]
    fn cached_transparent_refund_cannot_start_inputs_but_accepted_bytes_remain_owned() {
        use zcash_keys::address::{Address, UnifiedAddress};
        let chain = TreasuryNetwork::Mainnet.chain();
        let transparent = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        let Address::Transparent(t) = Address::decode(&chain, transparent).unwrap() else {
            panic!()
        };
        let Address::Unified(shielded) =
            Address::decode(&chain, &crate::rotation::near::test_shielded_refund(&chain)).unwrap()
        else {
            panic!()
        };
        let mixed =
            UnifiedAddress::from_receivers(shielded.orchard().cloned(), None, Some(t), None, None)
                .unwrap()
                .encode(&chain);
        for refund in [transparent, mixed.as_str()] {
            let (_dir, mut store, job) = fixture();
            let quote = crate::rotation::near::Quote {
                sizing_preview: None,
                request: serde_json::json!({"amount":job.target,"recipient":job.recipient,"refundTo":refund}),
                response: serde_json::json!({}),
                input: 50,
                deadline: 1000,
                deposit: Some("deposit".into()),
            };
            let saved = serde_json::to_vec(&quote).unwrap();
            store.save_funding_quote(&job.id, &saved).unwrap();
            store
                .require_unstarted_preparation(&job.operation_id)
                .unwrap();
            let revision = store.snapshot().unwrap().0;
            assert!(
                store
                    .require_preparation_binding(
                        &job.operation_id,
                        Some(&job.pool_id),
                        "deposit",
                        50,
                        Some(1000)
                    )
                    .unwrap_err()
                    .to_string()
                    .contains("shielded-only")
            );
            assert!(store.status().unwrap().treasury_operations.is_empty());
            assert!(!store.status().unwrap().outgoing_pending);
            assert_eq!(store.snapshot().unwrap().0, revision);
            assert_eq!(
                store
                    .funding_quote_for_operation(&job.id, &job.operation_id)
                    .unwrap()
                    .as_slice(),
                saved.as_slice()
            );
            // Model work already accepted under the prior policy; publication and
            // later observation keep its immutable original instead of re-admitting inputs.
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .unwrap();
            assert!(
                store
                    .require_unstarted_preparation(&job.operation_id)
                    .is_err()
            );
            let raw = crate::rotation::store::test_support::transaction_raw(100);
            store
                .prepare_with_facts(
                    &job.operation_id,
                    revision,
                    b"snapshot",
                    &raw,
                    Some(TransactionFacts {
                        txid: crate::rotation::store::test_support::transaction_txid(100),
                        expiry_height: 100,
                        amount_zatoshis: 50,
                        fee_zatoshis: 10,
                        deadline: Some(1000),
                    }),
                )
                .unwrap();
            assert_eq!(
                store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                raw
            );
            assert_eq!(
                store
                    .funding_quote_for_operation(&job.id, &job.operation_id)
                    .unwrap()
                    .as_slice(),
                saved.as_slice()
            );
            assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 0);
        }
    }

    #[test]
    fn treasury_owner_rechecks_policy_and_exact_attempt_before_preparation() {
        use crate::rotation::transaction::ManagedFundingAuthority;
        let (_dir, mut store, job) = fixture();
        let mut authority = ManagedFundingAuthority {
            job_id: job.id.clone(),
            auto_fund: false,
        };
        assert!(
            store
                .require_preparation_authority(&job.operation_id, Some(&authority))
                .is_err()
        );
        authority.auto_fund = true;
        assert!(
            store
                .require_preparation_authority(&job.operation_id, Some(&authority))
                .is_err(),
            "an accepted quote is required"
        );
        assert!(
            store
                .require_preparation_authority(&job.operation_id, None)
                .is_err()
        );
        let quote = serde_json::to_vec(
            &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
        )
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        store
            .require_preparation_authority(&job.operation_id, Some(&authority))
            .unwrap();
        store
            .refresh_unprepared_quote_for_operation(&job.id, &job.operation_id)
            .unwrap();
        assert!(
            store
                .require_preparation_authority(&job.operation_id, Some(&authority))
                .is_err()
        );
        let current = store.funding_job(&job.id).unwrap().unwrap();
        store.save_funding_quote(&current.id, &quote).unwrap();
        store
            .require_preparation_authority(&current.operation_id, Some(&authority))
            .unwrap();
        store
            .db
            .execute("UPDATE pools SET enabled=0 WHERE id=?1", [&job.pool_id])
            .unwrap();
        assert!(
            store
                .require_preparation_authority(&current.operation_id, Some(&authority))
                .is_err()
        );
        let effects: bool = store
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM outgoing) OR EXISTS(SELECT 1 FROM operation_network WHERE preparation IS NOT NULL)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!effects);
    }

    #[test]
    fn clean_quote_policy_changes_preserve_original_intent_and_stop_after_readiness() {
        let (_dir, mut store, job) = fixture();
        let configured = |target: &str, ceiling: &str| crate::rotation::config::ReservesConfig {
            small: crate::rotation::config::ReserveConfig {
                funding_amount_usdc: Some(target.into()),
                min_funding_amount_usdc: None,
                max_funding_amount_usdc: Some(ceiling.into()),
            },
            large: None,
        };
        store
            .configure_capacity_group(
                &job.pool_id,
                Some(U256::from(1_000_000)),
                0,
                &configured("0.000020", "0.000030"),
            )
            .unwrap();
        store
            .select_quote_terms(&job.id, &job.operation_id, "20", "20")
            .unwrap();
        store
            .configure_capacity_group(
                &job.pool_id,
                Some(U256::from(1_000_000)),
                0,
                &configured("0.000002", "0.000003"),
            )
            .unwrap();
        store
            .select_quote_terms(&job.id, &job.operation_id, "2", "2")
            .unwrap();
        let saved:(String,String,String)=store.db.query_row("SELECT f.target,j.quote_target,j.quote_ceiling FROM funding_jobs f JOIN funding_progress j ON j.job_id=f.id WHERE f.id=?1",[&job.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(saved, (job.target.clone(), "2".into(), "3".into()));
        store
            .record_destination_readiness(&job.id, &job.target, "block", 1)
            .unwrap();
        assert!(
            store
                .select_quote_terms(&job.id, &job.operation_id, "20", "20")
                .is_err()
        );
        assert_eq!(
            store.destination_requirement(&job.id).unwrap().amount,
            job.target
        );
    }

    #[test]
    fn initial_credit_is_independent_of_source_accounting_and_historical_support() {
        let (_dir, mut store, job) = fixture();
        let quote = serde_json::to_vec(
            &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
        )
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        assert!(destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
        assert!(
            record_initial_credit(
                &store.db,
                &job.wallet_id,
                U256::from(9),
                &store.funding_changes
            )
            .unwrap()
        );
        store.db.execute("UPDATE funding_jobs SET readiness_support='malformed',readiness_disputed='old' WHERE id=?1",[&job.id]).unwrap();
        assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
        assert!(
            record_initial_credit(
                &store.db,
                &job.wallet_id,
                U256::ZERO,
                &store.funding_changes
            )
            .unwrap()
        );
        assert_eq!(store.destination_requirement(&job.id).unwrap().amount, "9");
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().operation_id,
            job.operation_id
        );
        assert!(store.status().unwrap().treasury_operations.is_empty());
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .provider_success
        );
        assert_eq!(
            store
                .db
                .query_row::<String, _, _>(
                    "SELECT completion_outcome FROM funding_jobs WHERE id=?1",
                    [&job.id],
                    |r| r.get(0)
                )
                .unwrap(),
            "EXTERNAL"
        );
    }

    #[test]
    fn recorded_requirement_survives_spending_and_policy_changes() {
        let (_dir, mut store, job) = fixture();
        let mut reserves = super::super::test_support::reserves("0.000010");
        reserves.small.max_funding_amount_usdc = Some("0.000020".into());
        store
            .configure_capacity_group(&job.pool_id, Some(U256::from(1_000_000)), 0, &reserves)
            .unwrap();
        let quote = serde_json::to_vec(
            &serde_json::json!({"request":{"amount":"20","recipient":job.recipient}}),
        )
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        assert!(
            store
                .record_destination_readiness(&job.id, "10", "block", 1)
                .unwrap()
        );
        assert!(
            store
                .record_destination_readiness(&job.id, "20", "block", 1)
                .unwrap()
        );
        assert!(
            store
                .record_destination_readiness(&job.id, "0", "later", 2)
                .unwrap()
        );
        let requirement = store.destination_requirement(&job.id).unwrap();
        assert_eq!(requirement.amount, "10");
        assert_eq!(
            requirement.operation_id.as_deref(),
            Some(job.operation_id.as_str())
        );
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(store.status().unwrap().treasury_operations.is_empty());
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .provider_success
        );
        assert_eq!(
            store
                .db
                .query_row::<String, _, _>(
                    "SELECT completion_outcome FROM funding_jobs WHERE id=?1",
                    [&job.id],
                    |r| r.get(0)
                )
                .unwrap(),
            "EXTERNAL"
        );
    }

    #[test]
    fn external_readiness_closes_without_inventing_source_or_provider_facts() {
        let (_dir, mut store, job) = fixture();
        assert!(
            store
                .record_destination_readiness(&job.id, &job.target, "block", 1)
                .unwrap()
        );
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        let outcome: String = store
            .db
            .query_row(
                "SELECT completion_outcome FROM funding_jobs WHERE id=?1",
                [&job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome, "EXTERNAL");
        assert_eq!(
            store
                .db
                .query_row("SELECT COUNT(*) FROM outgoing", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn source_settlement_closes_a_clean_partial_credit_once() {
        for damaged in [false, true] {
            let (_dir, mut store, job) = fixture();
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            store
                .finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))
                .unwrap();
            if damaged {
                store
                    .db
                    .execute(
                        "UPDATE funding_jobs SET readiness_operation=X'FF' WHERE id=?1",
                        [&job.id],
                    )
                    .unwrap();
            }
            for _ in 0..2 {
                assert!(
                    store
                        .settle_funding_source(&job.id, &job.operation_id, false)
                        .unwrap()
                        .is_none()
                );
            }
            let current = store.funding_job(&job.id).unwrap().unwrap();
            assert_eq!(current.operation_id, job.operation_id);
            assert_eq!(
                current.phase,
                if damaged {
                    FundingPhase::RecoveryRequired
                } else {
                    FundingPhase::Complete
                }
            );
            assert!(!store.operation_pending(&job.operation_id).unwrap());
            assert!(store.operation(&job.operation_id).is_err());
            if damaged {
                assert!(non_disclosed_reset(&store.db, &job.id, &job.operation_id).unwrap());
                assert!(
                    !store
                        .funding_facts(&job.id, &job.operation_id)
                        .unwrap()
                        .new_funding_allowed
                );
            } else {
                assert_eq!(store.destination_requirement(&job.id).unwrap().amount, "1");
            }
        }
    }

    #[test]
    fn source_settlement_preserves_accepted_and_prepared_work_after_credit() {
        use crate::rotation::transaction::{ManagedFundingAuthority, TransactionFacts};
        for with_bytes in [false, true] {
            let (_dir, mut store, job) = fixture();
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            let authority = ManagedFundingAuthority {
                job_id: job.id.clone(),
                auto_fund: true,
            };
            store
                .require_preparation_authority(&job.operation_id, Some(&authority))
                .unwrap();
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .unwrap();
            if with_bytes {
                let revision = store.snapshot().unwrap().0;
                store
                    .prepare_with_facts(
                        &job.operation_id,
                        revision,
                        b"snapshot",
                        crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                        Some(TransactionFacts {
                            txid: crate::rotation::store::test_support::transaction_txid(100),
                            expiry_height: 100,
                            amount_zatoshis: 50,
                            fee_zatoshis: 10,
                            deadline: Some(u64::MAX),
                        }),
                    )
                    .unwrap();
            }
            store
                .record_destination_readiness(&job.id, "1", "partial-credit", 1)
                .unwrap();
            let (current, facts) = store
                .settle_funding_source(&job.id, &job.operation_id, false)
                .unwrap()
                .expect("destination credit cannot close accepted source work");
            assert_eq!(current.operation_id, job.operation_id);
            assert!(facts.initial_credit_recorded);
            assert!(!facts.new_funding_allowed);
            assert_eq!(facts.preparation_accepted, !with_bytes);
            assert_eq!(facts.source_pending, with_bytes);
            if with_bytes {
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
                assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 0);
            }
        }
    }

    #[test]
    fn readiness_closes_a_clean_quote_without_starting_replacement() {
        let (_dir, mut store, job) = fixture();
        let quote = serde_json::to_vec(
            &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
        )
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        store
            .record_destination_readiness(&job.id, "10", "block", 1)
            .unwrap();
        store.close_unprepared_funding(&job.id).unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(
            store.destination_requirement(&job.id).unwrap().operation_id,
            Some(job.operation_id)
        );
    }

    #[test]
    fn mismatched_destination_cannot_record_readiness() {
        let (_dir, mut store, job) = fixture();
        let quote = serde_json::to_vec(
            &serde_json::json!({"request":{"amount":"10","recipient":"another-wallet"}}),
        )
        .unwrap();
        assert!(store.save_funding_quote(&job.id, &quote).is_err());
        let recorded: bool = store
            .db
            .query_row(
                "SELECT readiness_requirement IS NOT NULL FROM funding_jobs WHERE id=?1",
                [&job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!recorded);
    }

    #[test]
    fn stale_operation_cannot_advance_a_refreshed_quote() {
        let (_dir, mut store, job) = fixture();
        let quote = &serde_json::to_vec(
            &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
        )
        .unwrap();
        store.save_funding_quote(&job.id, quote).unwrap();
        store.refresh_unprepared_quote(&job.id).unwrap();
        assert!(
            store
                .save_quote(&job.id, quote, None, Some(&job.operation_id))
                .is_err()
        );
        store.save_funding_quote(&job.id, quote).unwrap();
        assert!(
            store
                .refresh_unprepared_quote_for_operation(&job.id, &job.operation_id)
                .is_err()
        );
        assert!(
            store
                .defer_unstarted_preparation_for_operation(&job.id, &job.operation_id)
                .is_err()
        );
        assert!(
            store
                .close_unprepared_funding_for_operation(&job.id, &job.operation_id)
                .is_err()
        );
        assert!(
            store
                .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                .is_err()
        );
        store
            .defer_funding_result(
                &job.id,
                Some(&job.operation_id),
                99999,
                Some("late old-operation error"),
                false,
            )
            .unwrap();
        assert!(
            store
                .advance_funding_operation(
                    &job.id,
                    &job.operation_id,
                    FundingPhase::Quoted,
                    FundingPhase::Preparing
                )
                .is_err()
        );
        let current = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .unwrap();
        assert_ne!(current.operation_id, job.operation_id);
        for publication_due in [false, true] {
            assert!(
                store
                    .settle_funding_source(&job.id, &job.operation_id, publication_due)
                    .is_err()
            );
        }
        assert_eq!(
            store
                .funding_quote_for_operation(&current.id, &current.operation_id)
                .unwrap()
                .as_slice(),
            quote.as_slice()
        );
        let unchanged = store.funding_job(&job.id).unwrap().unwrap();
        assert_eq!(unchanged.operation_id, current.operation_id);
        assert_eq!(unchanged.phase, current.phase);
        assert_eq!(current.phase, FundingPhase::Quoted);
        assert_eq!(current.next_poll, 0);
        assert!(current.last_error.is_none());
    }

    #[test]
    fn safe_closure_preserves_identity_and_does_not_dispatch_another_attempt() {
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        store.close_unprepared_funding(&job.id).unwrap();
        store.close_unprepared_funding(&job.id).unwrap();
        let current = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .unwrap();
        assert_eq!(current.operation_id, job.operation_id);
        assert_eq!(current.phase, FundingPhase::RecoveryRequired);
        assert!(store.funding_quote(&job.id).is_ok());
        assert!(
            !store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
    }

    #[test]
    fn bound_success_keeps_initial_credit_without_source_confirmation_or_replay() {
        use crate::rotation::near::SwapStatus;
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        store
            .accept_preparation(&job.operation_id, Some(&job.pool_id), 100, None)
            .unwrap();
        let facts = TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(100),
            expiry_height: 100,
            amount_zatoshis: 90,
            fee_zatoshis: 10,
            deadline: Some(u64::MAX),
        };
        store
            .prepare_with_facts(
                &job.operation_id,
                1,
                b"snapshot",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(facts),
            )
            .unwrap();
        store
            .record_destination_readiness(&job.id, "10", "block", 1)
            .unwrap();
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 1)
            .unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(
            store.operation(&job.operation_id).unwrap().submission,
            "PREPARED"
        );
        assert!(!store.operation_pending(&job.operation_id).unwrap());
        assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 0);
        store
            .db
            .execute(
                "UPDATE wallets SET balance='0' WHERE id=?1",
                [&job.wallet_id],
            )
            .unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(store.destination_requirement(&job.id).unwrap().amount, "10");
    }

    fn submit_source_for_status(store: &mut Store, job: &FundingJob) {
        use crate::rotation::transaction::{ManagedFundingAuthority, TransactionFacts};
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .status_needed(),
            "a quote alone must not trigger status I/O"
        );
        store
            .require_preparation_authority(
                &job.operation_id,
                Some(&ManagedFundingAuthority {
                    job_id: job.id.clone(),
                    auto_fund: true,
                }),
            )
            .unwrap();
        store
            .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
            .unwrap();
        let revision = store.snapshot().unwrap().0;
        store
            .prepare_with_facts(
                &job.operation_id,
                revision,
                b"snapshot",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(TransactionFacts {
                    txid: crate::rotation::store::test_support::transaction_txid(100),
                    expiry_height: 100,
                    amount_zatoshis: 50,
                    fee_zatoshis: 10,
                    deadline: Some(u64::MAX),
                }),
            )
            .unwrap();
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .status_needed(),
            "private prepared bytes must not trigger status I/O"
        );
        store
            .request_broadcast(&job.operation_id, 1, 1, false)
            .unwrap();
        assert!(
            store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .status_needed()
        );
    }

    #[test]
    fn incomplete_provider_deposit_without_a_local_attempt_keeps_observing_without_topup() {
        use crate::rotation::near::SwapStatus;
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        store
            .record_provider_outcome(
                &job.id,
                &job.operation_id,
                &SwapStatus::IncompleteDeposit,
                1,
            )
            .unwrap();
        // There is no signed/disclosed source: closure may authorize a fresh
        // identity, while the current incomplete quote cannot initiate a top-up.
        let facts = store.funding_facts(&job.id, &job.operation_id).unwrap();
        assert!(facts.status_needed());
        assert!(!facts.new_funding_allowed);
        assert!(
            store
                .funding_retry_allowed(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(
            store
                .require_unstarted_preparation(&job.operation_id)
                .is_ok()
        );
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)
            .unwrap();
        assert!(
            store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .credit_needed()
        );
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .status_needed()
        );
        assert!(
            store
                .funding_job(&job.id)
                .unwrap()
                .unwrap()
                .last_error
                .is_none()
        );
    }

    #[test]
    fn incomplete_deposit_keeps_observing_until_a_terminal_provider_fact() {
        use crate::rotation::near::SwapStatus;
        for terminal in [
            SwapStatus::Success,
            SwapStatus::Failed,
            SwapStatus::Refunded,
        ] {
            let (_dir, mut store, job) = fixture();
            assert!(
                !store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed()
            );
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            submit_source_for_status(&mut store, &job);
            store.disable_pool(&job.pool_name).unwrap();
            for (n, status) in [SwapStatus::Processing, SwapStatus::IncompleteDeposit]
                .iter()
                .enumerate()
            {
                store
                    .record_provider_outcome(&job.id, &job.operation_id, status, n as u64 + 1)
                    .unwrap();
                assert!(
                    store
                        .funding_facts(&job.id, &job.operation_id)
                        .unwrap()
                        .status_needed(),
                    "pause or a nonterminal observation must not abandon submitted work"
                );
            }
            store
                .record_provider_outcome(&job.id, &job.operation_id, &terminal, 4)
                .unwrap();
            assert_eq!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed(),
                terminal != SwapStatus::Success,
                "negative provider reports retain checks until local refund observation"
            );
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().phase,
                if matches!(terminal, SwapStatus::Success) {
                    FundingPhase::VerifyingCredit
                } else {
                    FundingPhase::RefundPending
                }
            );
            assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
        }
    }

    #[test]
    fn positive_completion_recovers_prior_provider_reports_after_restart() {
        use crate::rotation::near::SwapStatus;
        for negative in [
            SwapStatus::IncompleteDeposit,
            SwapStatus::Failed,
            SwapStatus::Refunded,
        ] {
            for credit_first in [true, false] {
                let (dir, mut store, job) = fixture();
                let identity = store.id().to_owned();
                let quote = serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap();
                store.save_funding_quote(&job.id, &quote).unwrap();
                submit_source_for_status(&mut store, &job);
                let bytes = store.prepared_bytes(&job.operation_id).unwrap();
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &negative, 1)
                    .unwrap();
                if credit_first {
                    store
                        .record_destination_readiness(&job.id, "10", "block", 1)
                        .unwrap();
                }
                assert!(
                    !store
                        .finish_funding_if_proven(&job.id, &job.operation_id)
                        .unwrap(),
                    "credit and negative reporting cannot substitute for fulfillment"
                );
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)
                    .unwrap();
                assert!(!store.operation_pending(&job.operation_id).unwrap());
                assert_eq!(
                    store.operation(&job.operation_id).unwrap().submission,
                    "BROADCAST_REQUESTED"
                );
                assert_eq!(
                    store
                        .finish_funding_if_proven(&job.id, &job.operation_id)
                        .unwrap(),
                    credit_first
                );
                if !credit_first {
                    assert!(
                        !store
                            .finish_funding_if_proven(&job.id, &job.operation_id)
                            .unwrap(),
                        "source confirmation and fulfillment cannot substitute for destination credit"
                    );
                }
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().phase,
                    if credit_first {
                        FundingPhase::Complete
                    } else {
                        FundingPhase::VerifyingCredit
                    }
                );
                drop(store);
                store = Store::open(
                    &dir.path().join("state"),
                    &dir.path().join("key"),
                    &identity,
                )
                .unwrap();
                if !credit_first {
                    assert!(
                        store
                            .funding_facts(&job.id, &job.operation_id)
                            .unwrap()
                            .credit_needed()
                    );
                    store
                        .record_destination_readiness(&job.id, "10", "block", 1)
                        .unwrap();
                }
                assert!(
                    store
                        .settle_funding_source(&job.id, &job.operation_id, false)
                        .unwrap()
                        .is_none()
                );
                for status in [&negative, &SwapStatus::Processing] {
                    store
                        .record_provider_outcome(&job.id, &job.operation_id, status, 3)
                        .unwrap();
                    assert_eq!(
                        store.funding_job(&job.id).unwrap().unwrap().phase,
                        FundingPhase::Complete,
                        "a delayed report cannot revoke the same positive completion proof"
                    );
                }
                let facts = store.funding_facts(&job.id, &job.operation_id).unwrap();
                assert!(facts.provider_success);
                assert!(match negative {
                    SwapStatus::IncompleteDeposit => facts.provider_incomplete,
                    SwapStatus::Failed => facts.provider_failed,
                    SwapStatus::Refunded => facts.provider_refunded,
                    _ => unreachable!(),
                });
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    bytes.as_slice()
                );
                assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
                assert_eq!(
                    store.funding_quote(&job.id).unwrap().as_slice(),
                    quote.as_slice()
                );
                assert_eq!(store.funding_jobs().unwrap().len(), 2);
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().operation_id,
                    job.operation_id
                );
                assert!(
                    store
                        .record_provider_outcome(
                            &job.id,
                            "another-operation",
                            &SwapStatus::Success,
                            4
                        )
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn fulfilled_intent_survives_restart_without_blocking_unrelated_work_or_late_journal() {
        use crate::rotation::near::SwapStatus;
        use crate::rotation::store::preparation::{CalculationInputs, InputPool, OwnedInput};
        let (dir, mut store, job) = fixture();
        let identity = store.id().to_owned();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(&serde_json::json!({
                    "request":{"amount":job.target,"recipient":job.recipient}
                }))
                .unwrap(),
            )
            .unwrap();
        let calculation = CalculationInputs {
            destination: "original deposit".into(),
            inputs: vec![OwnedInput {
                pool: InputPool::Ironwood,
                txid: format!("{:064x}", 1),
                output_index: 2,
            }],
        };
        store
            .accept_preparation(
                &job.operation_id,
                Some(&job.pool_id),
                60,
                Some(calculation.clone()),
            )
            .unwrap();
        let accepted: Vec<u8> = store
            .db
            .query_row(
                "SELECT preparation FROM operation_network WHERE operation_id=?1",
                [&job.operation_id],
                |r| r.get(0),
            )
            .unwrap();
        store
            .record_destination_readiness(&job.id, &job.target, "block", 1)
            .unwrap();
        for status in [
            SwapStatus::Processing,
            SwapStatus::Failed,
            SwapStatus::Refunded,
        ] {
            store
                .record_provider_outcome(&job.id, &job.operation_id, &status, 2)
                .unwrap();
            store.require_preparation_available().unwrap();
            assert!(destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
        }
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 3)
            .unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        drop(store);
        store = Store::open(&state, &key, &identity).unwrap();
        assert!(!super::super::status(&state).unwrap().outgoing_pending);
        store.require_preparation_available().unwrap();
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT preparation FROM operation_network WHERE operation_id=?1",
                    [&job.operation_id],
                    |r| r.get::<_, Vec<u8>>(0)
                )
                .unwrap(),
            accepted
        );
        assert!(
            store
                .require_unstarted_preparation(&job.operation_id)
                .is_err()
        );
        assert!(
            store
                .request_broadcast(&job.operation_id, 4, 1, false)
                .is_err()
        );
        // Retrying acceptance is recognition of the same immutable owner, not
        // permission to repeat SDK calculation or disclose an original result.
        store
            .accept_preparation(
                &job.operation_id,
                Some(&job.pool_id),
                60,
                Some(calculation.clone()),
            )
            .unwrap();
        assert!(
            store
                .accept_preparation(
                    &job.operation_id,
                    Some(&job.pool_id),
                    61,
                    Some(calculation.clone())
                )
                .is_err()
        );
        let expected = store.snapshot().unwrap().0;
        store
            .accept_preparation(
                "unrelated",
                None,
                1,
                Some(CalculationInputs {
                    destination: "unrelated deposit".into(),
                    inputs: vec![OwnedInput {
                        pool: InputPool::Ironwood,
                        txid: format!("{:064x}", 2),
                        output_index: 2,
                    }],
                }),
            )
            .unwrap();
        let unrelated: Vec<u8> = store
            .db
            .query_row(
                "SELECT preparation FROM operation_network WHERE operation_id='unrelated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // An unrelated accepted intent alone cannot change the SDK revision or
        // consume this late result's preserved input/identity binding.
        assert_eq!(store.snapshot().unwrap().0, expected);
        let facts = TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(100),
            expiry_height: 100,
            amount_zatoshis: 50,
            fee_zatoshis: 10,
            deadline: Some(u64::MAX),
        };
        let revision = store
            .prepare_with_facts(
                &job.operation_id,
                expected,
                b"late accepted SDK",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(facts.clone()),
            )
            .unwrap();
        assert_eq!(
            store
                .prepare_with_facts(
                    &job.operation_id,
                    expected,
                    b"late accepted SDK",
                    crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                    Some(facts)
                )
                .unwrap(),
            revision
        );
        assert_eq!(
            store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
            crate::rotation::store::test_support::transaction_raw(100).as_slice()
        );
        assert_eq!(
            store.prepared_inputs(&job.operation_id).unwrap(),
            calculation.inputs
        );
        assert!(!store.operation_pending(&job.operation_id).unwrap());
        assert!(
            store
                .request_broadcast(&job.operation_id, 4, 1, false)
                .is_err()
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT preparation FROM outgoing WHERE id=?1",
                    [&job.operation_id],
                    |r| r.get::<_, Vec<u8>>(0)
                )
                .unwrap(),
            accepted
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT preparation FROM operation_network WHERE operation_id='unrelated'",
                    [],
                    |r| r.get::<_, Vec<u8>>(0)
                )
                .unwrap(),
            unrelated
        );
        store.require_preparation_available().unwrap();
        assert!(!store.status().unwrap().outgoing_pending);
        assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
    }

    fn expire_disclosed_source(store: &mut Store, old: &FundingJob) -> i64 {
        store
            .save_funding_quote(
                &old.id,
                &serde_json::to_vec(&serde_json::json!({
                    "request":{"amount":old.target,"recipient":old.recipient,"refundTo":crate::rotation::near::test_shielded_refund(&store.network().chain())},
                    "response":{}, "input":50, "deadline":1000, "deposit":"saved-deposit"
                }))
                .unwrap(),
            )
            .unwrap();
        submit_source_for_status(store, old);
        let revision = store.snapshot().unwrap().0;
        let observation = SyncObservation {
            phase: SyncPhase::Ready,
            last_error: None,
            snapshot_revision: revision,
            started_snapshot_revision: None,
            checked_at: Some(1),
            checkpoint_at: 1,
            scanned_blocks: 200,
            target_height: Some(200),
            observed_tip_height: Some(200),
            height: Some(200),
            confirmations: 2,
            confirmed_pool_balances_zatoshis: None,
            confirmed_shielded_zatoshis: 1000,
            spendable_shielded_zatoshis: 1000,
        };
        let revision = store
            .save_sync_snapshot(revision, b"expiry SDK", Some(observation))
            .unwrap();
        store.resolve_expired(&old.operation_id, revision).unwrap();
        revision
    }

    fn expired_replacement(store: &mut Store, old: &FundingJob) -> FundingJob {
        expire_disclosed_source(store, old);
        store
            .reauthorize_closed_funding_for_operation(&old.id, &old.operation_id)
            .unwrap();
        store.funding_job(&old.id).unwrap().unwrap()
    }

    #[test]
    fn archived_success_preserves_replacement_ownership_at_each_source_boundary() {
        use crate::rotation::{
            config::{ReserveConfig, ReservesConfig},
            near::SwapStatus,
        };
        for (stage, ranged, credit) in [
            ("before_acceptance", false, "1"),
            ("during_calculation", true, "25"),
            ("before_disclosure", true, "1"),
            ("credit_before_disclosure", true, "1"),
            ("after_disclosure", false, "25"),
        ] {
            let (dir, mut store, old) = fixture();
            let job = expired_replacement(&mut store, &old);
            let old_bytes = store.prepared_bytes(&old.operation_id).unwrap();
            let old_quote = store
                .funding_status_quote(&old.id, &old.operation_id)
                .unwrap();
            let output = if ranged { "17" } else { "10" };
            if ranged {
                store
                    .ensure_capacity_group(
                        "pool",
                        &ReservesConfig {
                            small: ReserveConfig {
                                funding_amount_usdc: None,
                                min_funding_amount_usdc: Some("0.000012".into()),
                                max_funding_amount_usdc: Some("0.000020".into()),
                            },
                            large: None,
                        },
                        Some(U256::from(1_000_000)),
                        0,
                    )
                    .unwrap();
                store
                    .select_quote_terms(&job.id, &job.operation_id, "12", "14")
                    .unwrap();
                store
                    .reselect_quote_terms(&job.id, &job.operation_id, "15", output)
                    .unwrap();
            } else {
                store
                    .select_quote_terms(&job.id, &job.operation_id, "10", output)
                    .unwrap();
            }
            let terms = store.quote_terms_snapshot(&job.id).unwrap();
            store
                .save_funding_quote(
                    &job.id,
                    &serde_json::to_vec(&serde_json::json!({
                        "request":{"amount":output,"recipient":job.recipient}
                    }))
                    .unwrap(),
                )
                .unwrap();
            if stage != "before_acceptance" {
                store
                    .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                    .unwrap();
            }
            let raw = super::super::test_support::transaction_raw(300);
            let facts = TransactionFacts {
                txid: super::super::test_support::transaction_txid(300),
                expiry_height: 300,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(u64::MAX),
            };
            if matches!(
                stage,
                "before_disclosure" | "credit_before_disclosure" | "after_disclosure"
            ) {
                store
                    .prepare_with_facts(
                        &job.operation_id,
                        store.snapshot().unwrap().0,
                        b"replacement SDK",
                        &raw,
                        Some(facts.clone()),
                    )
                    .unwrap();
            }
            if stage == "after_disclosure" {
                assert!(
                    store
                        .request_broadcast(&job.operation_id, 1, 200, false)
                        .is_err()
                );
                assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 0);
                store
                    .request_broadcast_checked(&job.operation_id, 1, 200, false)
                    .unwrap();
            }
            // A positive observation during replacement closes new-work authority,
            // even below the nominal minimum. It does not close disclosed work.
            if stage == "credit_before_disclosure" {
                store
                    .record_destination_readiness(&job.id, credit, "replacement credit", 1)
                    .unwrap();
                assert!(
                    store
                        .request_broadcast_checked(&job.operation_id, 2, 200, false)
                        .is_err()
                );
            }
            store
                .record_provider_outcome(&old.id, &old.operation_id, &SwapStatus::Success, 2)
                .unwrap();
            let facts_after = store.funding_facts(&job.id, &job.operation_id).unwrap();
            assert!(facts_after.claim_fulfilled && !facts_after.provider_success);
            assert!(!facts_after.new_funding_allowed);
            if stage == "before_acceptance" {
                assert!(
                    store
                        .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                        .is_err()
                );
            } else {
                if stage == "during_calculation" {
                    store
                        .prepare_with_facts(
                            &job.operation_id,
                            store.snapshot().unwrap().0,
                            b"replacement SDK",
                            &raw,
                            Some(facts),
                        )
                        .unwrap();
                }
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    raw.as_slice()
                );
                assert_eq!(
                    store.operation_pending(&job.operation_id).unwrap(),
                    stage == "after_disclosure"
                );
                assert_eq!(
                    store.operation(&job.operation_id).unwrap().attempts,
                    i64::from(stage == "after_disclosure")
                );
                if stage != "after_disclosure" {
                    assert!(
                        store
                            .request_broadcast_checked(&job.operation_id, 3, 200, false)
                            .is_err()
                    );
                }
            }
            store
                .record_destination_readiness(&job.id, credit, "positive credit", 2)
                .unwrap();
            assert!(
                store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert_eq!(
                store.destination_requirement(&job.id).unwrap().amount,
                credit
            );
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().target,
                old.target
            );
            assert_eq!(store.quote_terms_snapshot(&job.id).unwrap(), terms);
            let identity = store.id().to_owned();
            drop(store);
            store = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &identity,
            )
            .unwrap();
            assert_eq!(store.prepared_bytes(&old.operation_id).unwrap(), old_bytes);
            assert_eq!(
                store
                    .funding_status_quote(&old.id, &old.operation_id)
                    .unwrap(),
                old_quote
            );
            assert_eq!(store.operation(&old.operation_id).unwrap().attempts, 1);
            assert!(store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
            params![old.id, old.operation_id], |r| r.get::<_, bool>(0)
        ).unwrap());
            assert!(store.current_funding_claim(&job.id).is_err());
            assert_eq!(
                store.operation_pending(&job.operation_id).unwrap(),
                stage == "after_disclosure"
            );
            assert!(
                store
                    .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                    .is_err()
            );
        }
    }

    #[test]
    fn archived_success_during_unsigned_redraw_retains_current_nominal_choice() {
        use crate::rotation::{
            config::{ReserveConfig, ReservesConfig},
            near::SwapStatus,
        };
        let (_dir, mut store, old) = fixture();
        let job = expired_replacement(&mut store, &old);
        store
            .ensure_capacity_group(
                "pool",
                &ReservesConfig {
                    small: ReserveConfig {
                        funding_amount_usdc: None,
                        min_funding_amount_usdc: Some("0.000012".into()),
                        max_funding_amount_usdc: Some("0.000020".into()),
                    },
                    large: None,
                },
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
        store
            .select_quote_terms(&job.id, &job.operation_id, "12", "14")
            .unwrap();
        let terms = store.quote_terms_snapshot(&job.id).unwrap();
        store
            .record_provider_outcome(&old.id, &old.operation_id, &SwapStatus::Success, 2)
            .unwrap();
        assert!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "15", "17")
                .is_err()
        );
        assert!(
            store
                .save_funding_quote(
                    &job.id,
                    &serde_json::to_vec(&serde_json::json!({
                        "request":{"amount":"17","recipient":job.recipient}
                    }))
                    .unwrap()
                )
                .is_err()
        );
        assert!(
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .is_err()
        );
        assert_eq!(store.quote_terms_snapshot(&job.id).unwrap(), terms);
        assert_eq!(
            store.funding_job(&job.id).unwrap().unwrap().target,
            old.target
        );
        assert!(store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
            params![old.id, old.operation_id], |r| r.get::<_, bool>(0)
        ).unwrap());
        let prepared: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM outgoing", [], |r| r.get(0))
            .unwrap();
        assert_eq!(prepared, 1, "only the retained original has signed bytes");
    }

    #[test]
    fn fulfilled_operation_closes_before_acceptance_or_disclosure_and_retains_late_calculation() {
        use crate::rotation::near::SwapStatus;
        use crate::rotation::store::preparation::{CalculationInputs, InputPool, OwnedInput};
        let selected = CalculationInputs {
            destination: "original deposit".into(),
            inputs: vec![OwnedInput {
                pool: InputPool::Ironwood,
                txid: format!("{:064x}", 1),
                output_index: 0,
            }],
        };
        for stage in [
            "before_acceptance",
            "during_calculation",
            "before_disclosure",
            "after_disclosure",
        ] {
            let (_dir, mut store, job) = fixture();
            store
                .save_funding_quote(
                    &job.id,
                    &serde_json::to_vec(
                        &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                    )
                    .unwrap(),
                )
                .unwrap();
            if stage != "before_acceptance" {
                store
                    .accept_preparation(
                        &job.operation_id,
                        Some(&job.pool_id),
                        60,
                        Some(selected.clone()),
                    )
                    .unwrap();
            }
            let facts = TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(100),
                expiry_height: 100,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(u64::MAX),
            };
            if matches!(stage, "before_disclosure" | "after_disclosure") {
                store
                    .prepare_with_facts(
                        &job.operation_id,
                        store.snapshot().unwrap().0,
                        b"accepted SDK",
                        crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                        Some(facts.clone()),
                    )
                    .unwrap();
            }
            if stage == "after_disclosure" {
                store
                    .request_broadcast(&job.operation_id, 1, 1, false)
                    .unwrap();
            }
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)
                .unwrap();
            let ready = store.funding_facts(&job.id, &job.operation_id).unwrap();
            assert!(ready.provider_success && ready.credit_needed());
            assert!(!ready.new_funding_allowed && !ready.status_needed());
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().phase,
                FundingPhase::VerifyingCredit
            );
            if stage == "before_acceptance" {
                assert!(
                    store
                        .accept_preparation(
                            &job.operation_id,
                            Some(&job.pool_id),
                            60,
                            Some(selected.clone())
                        )
                        .is_err()
                );
                assert!(
                    store
                        .require_unstarted_preparation(&job.operation_id)
                        .is_ok()
                );
                assert_eq!(store.snapshot().unwrap().0, 1);
            } else {
                if stage == "during_calculation" {
                    assert!(
                        store.require_preparation_available().is_ok(),
                        "fulfilled intent remains audit evidence while unrelated work can proceed"
                    );
                    store
                        .accept_preparation(
                            &job.operation_id,
                            Some(&job.pool_id),
                            60,
                            Some(selected.clone()),
                        )
                        .unwrap();
                    store
                        .prepare_with_facts(
                            &job.operation_id,
                            store.snapshot().unwrap().0,
                            b"accepted SDK",
                            crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                            Some(facts),
                        )
                        .unwrap();
                }
                assert_eq!(
                    store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
                assert!(!store.operation_pending(&job.operation_id).unwrap());
                assert!(
                    store
                        .request_broadcast(&job.operation_id, 3, 1, false)
                        .is_err()
                );
                assert!(
                    store
                        .request_broadcast(&job.operation_id, 3, 1, true)
                        .is_err()
                );
                if stage == "after_disclosure" {
                    store.broadcast_result(&job.operation_id, 1, true).unwrap();
                    assert_eq!(
                        store.operation(&job.operation_id).unwrap().submission,
                        "BROADCAST"
                    );
                } else {
                    assert_eq!(
                        store.operation(&job.operation_id).unwrap().submission,
                        "PREPARED"
                    );
                }
                assert_eq!(
                    store.operation(&job.operation_id).unwrap().attempts,
                    i64::from(stage == "after_disclosure")
                );
            }
            assert!(
                !store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap(),
                "provider success cannot invent Base credit"
            );
            store
                .record_destination_readiness(&job.id, "10", "block", 1)
                .unwrap();
            assert!(
                store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().operation_id,
                job.operation_id
            );
            assert_eq!(store.funding_jobs().unwrap().len(), 2);
        }
    }

    #[test]
    fn existing_provider_success_closes_legacy_pending_work_without_decoding_source() {
        let (dir, mut store, job) = fixture();
        let identity = store.id().to_owned();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        submit_source_for_status(&mut store, &job);
        // Prior executable could retain source work after persisting provider success.
        store
            .db
            .execute(
                "UPDATE funding_progress SET provider_success=1 WHERE job_id=?1",
                [&job.id],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE treasury_operations SET facts='malformed original source',attempts='invalid historical counter' WHERE id=?1",
                [&job.operation_id],
            )
            .unwrap();
        let original = store.prepared_bytes(&job.operation_id).unwrap();
        drop(store);
        store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &identity,
        )
        .unwrap();
        assert!(store.operation_pending(&job.operation_id).unwrap());
        assert!(
            store
                .funding_operation_fulfilled(&job.operation_id)
                .unwrap()
        );
        assert!(
            store
                .funding_operation_fulfilled(&job.operation_id)
                .unwrap()
        );
        assert!(!store.operation_pending(&job.operation_id).unwrap());
        assert_eq!(
            store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
            original.as_slice()
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT submission FROM treasury_operations WHERE id=?1",
                    [&job.operation_id],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "BROADCAST_REQUESTED"
        );
        assert!(
            !store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(
            store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .credit_needed()
        );
        let work = store
            .funding_work_page("", store.funding_work_boundary().unwrap())
            .unwrap()
            .into_iter()
            .find(|(id, _)| id == &job.id)
            .unwrap()
            .1
            .unwrap();
        assert!(work.facts.provider_success && work.facts.credit_needed());
        assert!(!work.facts.new_funding_allowed && !work.facts.source_reconciliation_needed());
        store
            .record_destination_readiness(&job.id, "1", "late-credit", 1)
            .unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT attempts FROM treasury_operations WHERE id=?1",
                    [&job.operation_id],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "invalid historical counter"
        );
        assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
    }

    #[test]
    fn rollover_preserves_the_only_authenticated_quote() -> Result<()> {
        let (_dir, mut store, job) = fixture();
        expire_disclosed_source(&mut store, &job);
        let quote = store.funding_quote(&job.id)?;
        store.db.execute(
            "UPDATE funding_recovery SET quote=x'00' WHERE operation_id=?1",
            [&job.operation_id],
        )?;
        store.reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)?;
        assert_ne!(
            store.funding_current_operation(&job.id)?.as_deref(),
            Some(job.operation_id.as_str())
        );
        assert_eq!(
            store
                .funding_status_request(&job.id, &job.operation_id)?
                .0
                .as_slice(),
            quote.as_slice(),
        );
        Ok(())
    }

    #[test]
    fn exact_status_continues_while_a_sibling_quote_is_unreadable() -> Result<()> {
        let (_dir, mut store, old) = fixture();
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": { "amount": old.target, "recipient": old.recipient }
        }))?;
        store.save_funding_quote(&old.id, &quote)?;
        store.refresh_unprepared_quote(&old.id)?;
        let current = store.funding_job(&old.id)?.unwrap();
        store.save_funding_quote(&current.id, &quote)?;
        submit_source_for_status(&mut store, &current);
        store.db.execute(
            "UPDATE funding_recovery SET quote=x'00',provider_success=1 WHERE operation_id=?1",
            [&old.operation_id],
        )?;
        let facts = store.funding_facts(&current.id, &current.operation_id)?;
        assert!(facts.source_reconciliation_needed());
        assert!(!facts.new_funding_allowed);
        assert!(store.funding_status_needed(&current.id, &current.operation_id)?);
        Ok(())
    }

    #[test]
    fn source_expiry_keeps_current_provider_status_and_original_quote_binding() {
        use crate::rotation::near::SwapStatus;
        for terminal in [
            SwapStatus::Success,
            SwapStatus::Failed,
            SwapStatus::Refunded,
        ] {
            let (_dir, mut store, job) = fixture();
            expire_disclosed_source(&mut store, &job);
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 2)
                .unwrap();
            store
                .record_provider_outcome(
                    &job.id,
                    &job.operation_id,
                    &SwapStatus::IncompleteDeposit,
                    2,
                )
                .unwrap();
            let facts = store.funding_facts(&job.id, &job.operation_id).unwrap();
            assert!(facts.archived && facts.status_needed());
            assert!(
                store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap(),
                "canonical expiry permits local retry while the exact old request stays observed"
            );
            // A historical completion label cannot dispose of unresolved delivery.
            store
                .db
                .execute(
                    "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
                    [&job.id],
                )
                .unwrap();
            assert_eq!(
                store
                    .expiry_operation_evidence(&job.operation_id)
                    .unwrap()
                    .as_slice(),
                store.prepared_bytes(&job.operation_id).unwrap().as_slice()
            );
            assert!(destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
            store
                .record_provider_outcome(&job.id, &job.operation_id, &terminal, 3)
                .unwrap();
            assert_eq!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed(),
                terminal != SwapStatus::Success,
                "negative outcomes retain current-operation polling until refund receipt"
            );
            assert!(
                destination_obligation_pending(&store.db, &job.wallet_id).unwrap(),
                "editing the display state does not remove current claim eligibility"
            );
            assert!(
                store
                    .replaceable_blocked_job(&job.pool_id, "small")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap(),
                terminal != SwapStatus::Success,
                "verified source expiry permits a retry without a refund receipt"
            );
            store
                .record_destination_readiness(&job.id, "10", "block", 1)
                .unwrap();
            assert!(
                store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert_eq!(store.destination_requirement(&job.id).unwrap().amount, "10");
            assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
            assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
        }
    }

    #[test]
    fn historical_completion_observes_archived_success_on_a_retained_wallet() {
        use crate::rotation::near::SwapStatus;

        let (_dir, mut store, original) = fixture();
        let current = expired_replacement(&mut store, &original);
        store
            .db
            .execute(
                "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
                [&current.id],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE wallets SET role='RETAINED',balance='0' WHERE id=?1",
                [&current.wallet_id],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE reserve_claims SET wallet_id=NULL WHERE wallet_id=?1",
                [&current.wallet_id],
            )
            .unwrap();
        store
            .record_provider_outcome(
                &original.id,
                &original.operation_id,
                &SwapStatus::Success,
                3,
            )
            .unwrap();

        store
            .db
            .execute(
                "UPDATE funding_progress SET quote=X'00' WHERE job_id=?1",
                [&current.id],
            )
            .unwrap();

        let work = store
            .funding_work_page("", store.funding_work_boundary().unwrap())
            .unwrap()
            .into_iter()
            .find(|(id, _)| id == &current.id)
            .unwrap()
            .1
            .unwrap();
        assert_eq!(work.job.operation_id, current.operation_id);
        assert!(work.facts.claim_fulfilled && work.facts.credit_needed());
        assert!(!work.facts.provider_success && !work.facts.new_funding_allowed);
        assert!(destination_obligation_pending(&store.db, &current.wallet_id).unwrap());
        assert!(
            !store
                .retirement_eligible(&current.pool_id, &current.wallet_id)
                .unwrap()
        );
        store
            .db
            .execute_batch("DROP TRIGGER immutable_allocation;")
            .unwrap();
        store
            .db
            .execute(
                "UPDATE funding_jobs SET target=X'FF' WHERE id=?1",
                [&current.id],
            )
            .unwrap();
        let work = store
            .funding_work_page("", store.funding_work_boundary().unwrap())
            .unwrap();
        assert!(
            work.iter()
                .any(|(id, result)| id == &current.id && result.is_err())
        );
        assert!(
            work.iter()
                .any(|(id, result)| id != &current.id && result.is_ok())
        );
        let observed = store.observation_page(&current.pool_id, -1, false).unwrap();
        let recipient = observed
            .into_iter()
            .find(|row| row.wallet.as_deref() == Some(current.wallet_id.as_str()))
            .unwrap();
        assert!(recipient.work.unwrap().scalar_requested);
        store
            .finish_balance(&current.pool_id, &current.wallet_id, Some(U256::ONE))
            .unwrap();
        assert!(initial_credit_recorded(&store.db, &current.wallet_id).unwrap());
        assert!(!store.operation_pending(&current.operation_id).unwrap());
        assert!(store.operation(&current.operation_id).is_err());
    }

    #[test]
    fn reconfirmed_failed_archive_resumes_status_and_credit_observation() -> Result<()> {
        use crate::rotation::near::SwapStatus;

        let (_dir, mut store, original) = fixture();
        let current = expired_replacement(&mut store, &original);
        store.db.execute(
            "UPDATE wallets SET role='RETAINED',balance='0',low_balance=0 WHERE id=?1",
            [&original.wallet_id],
        )?;
        store.db.execute(
            "UPDATE reserve_claims SET wallet_id=NULL WHERE wallet_id=?1",
            [&original.wallet_id],
        )?;
        store.apply_retirement_tolerance(&original.pool_name, 1_000)?;
        store.record_provider_outcome(
            &original.id,
            &original.operation_id,
            &SwapStatus::Failed,
            2,
        )?;
        let observe_credit = |store: &mut Store| -> Result<bool> {
            Ok(store
                .observation_page(&original.pool_id, -1, false)?
                .into_iter()
                .find(|row| row.wallet.as_deref() == Some(original.wallet_id.as_str()))
                .unwrap()
                .work
                .is_some_and(|work| work.scalar_requested))
        };
        assert!(store.retirement_eligible(&original.pool_id, &original.wallet_id)?);
        assert!(!observe_credit(&mut store)?);
        store.confirm_spend(&original.operation_id)?;
        assert!(observe_credit(&mut store)?);
        assert!(!store.retirement_eligible(&original.pool_id, &original.wallet_id)?);
        store.db.execute(
            "UPDATE pools SET name=X'FF' WHERE id=?1",
            [&original.pool_id],
        )?;
        let requests = store.funding_status_page(
            &(String::new(), String::new()),
            store.funding_work_boundary()?,
        )?;
        let request = requests
            .into_iter()
            .find_map(|(_, row)| row.unwrap())
            .unwrap();
        assert_eq!(request.operation_id, original.operation_id);
        assert_eq!(request.pool_name, original.pool_id);
        assert_eq!(store.operation(&original.operation_id)?.attempts, 1);
        assert!(!store.operation_pending(&current.operation_id)?);
        assert!(store.operation(&current.operation_id).is_err());
        Ok(())
    }

    #[test]
    fn verified_expiry_preserves_refund_observation_after_replacement() {
        use crate::rotation::near::SwapStatus;

        for (outcome, before_replacement) in [
            (SwapStatus::Refunded, true),
            (SwapStatus::Refunded, false),
            (SwapStatus::Failed, true),
        ] {
            let (dir, mut store, job) = fixture();
            let revision = expire_disclosed_source(&mut store, &job);
            let raw = store.prepared_bytes(&job.operation_id).unwrap();
            let quote = store.funding_quote(&job.id).unwrap();
            if before_replacement {
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &outcome, 2)
                    .unwrap();
                assert_eq!(store.funding_refund_page("").unwrap().len(), 1);
            }
            assert!(!store.funding_refund_observed(&job.operation_id).unwrap());
            assert!(
                store
                    .funding_refund_scan_pools(&[], None)
                    .unwrap()
                    .is_empty()
            );

            store
                .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                .unwrap();
            let replacement = store.funding_job(&job.id).unwrap().unwrap();
            assert_ne!(replacement.operation_id, job.operation_id);
            assert_eq!(replacement.phase, FundingPhase::Allocated);
            assert_eq!(
                store
                    .expiry_operation_evidence(&job.operation_id)
                    .unwrap()
                    .as_slice(),
                store.prepared_bytes(&job.operation_id).unwrap().as_slice()
            );
            if !before_replacement {
                assert!(store.funding_refund_page("").unwrap().is_empty());
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &outcome, 2)
                    .unwrap();
            }

            let id = store.id().to_owned();
            drop(store);
            let mut store =
                Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
            assert_eq!(
                store.funding_refund_page("").unwrap(),
                vec![(
                    job.id.clone(),
                    job.operation_id.clone(),
                    job.pool_name.clone()
                )]
            );
            store.pause_new_funding();
            assert!(
                store
                    .treasury_observation_demand(&[], None)
                    .unwrap()
                    .is_empty()
            );
            if outcome == SwapStatus::Failed {
                store.confirm_spend(&job.operation_id).unwrap();
                let configured = std::slice::from_ref(&job.pool_name);
                assert!(
                    store
                        .funding_refund_scan_pools(configured, None)
                        .unwrap()
                        .is_empty()
                );
                store.funding_restriction =
                    crate::rotation::restriction::FundingRestriction::Ordinary;
                assert!(
                    store
                        .funding_refund_scan_pools(configured, None)
                        .unwrap()
                        .contains(&job.pool_name)
                );
            }
            let revision = store
                .save_sync_snapshot(revision, b"unrelated scan", None)
                .unwrap();
            assert_eq!(
                store
                    .funding_refund_receiver(&job.id, &job.operation_id, revision)
                    .unwrap()
                    .as_deref(),
                Some(
                    crate::rotation::near::test_shielded_refund(&store.network().chain()).as_str()
                )
            );
            assert!(
                !store
                    .observe_funding_refund("unrelated-job", &job.operation_id, revision, true)
                    .unwrap()
            );
            assert!(
                !store
                    .observe_funding_refund(&job.id, &job.operation_id, revision - 1, true)
                    .unwrap()
            );
            assert!(
                store
                    .observe_funding_refund(&job.id, &job.operation_id, revision, true)
                    .unwrap()
            );
            assert!(store.funding_refund_observed(&job.operation_id).unwrap());
            assert!(
                store
                    .funding_refund_scan_pools(std::slice::from_ref(&job.pool_name), None)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                !store
                    .funding_refund_observed(&replacement.operation_id)
                    .unwrap()
            );
            let current = store.funding_job(&job.id).unwrap().unwrap();
            assert_eq!(current.operation_id, replacement.operation_id);
            assert_eq!(current.phase, FundingPhase::Allocated);
            assert!(
                !store
                    .funding_facts(&job.id, &current.operation_id)
                    .unwrap()
                    .initial_credit_recorded
            );
            assert_eq!(
                store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
                raw.as_slice()
            );
            assert_eq!(
                store
                    .funding_status_quote(&job.id, &job.operation_id)
                    .unwrap()
                    .as_slice(),
                quote.as_slice()
            );
            assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
        }
    }

    #[test]
    fn expiry_and_replacement_ignore_advisory_facts_and_phase() {
        let (_dir, mut store, job) = fixture();
        let revision = expire_disclosed_source(&mut store, &job);
        store
            .db
            .execute(
                "UPDATE treasury_operations SET facts='{}' WHERE id=?1",
                [&job.operation_id],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE funding_progress SET phase='invalid' WHERE job_id=?1",
                [&job.id],
            )
            .unwrap();
        assert!(store.operation_facts(&job.operation_id).is_err());
        assert!(store.expiry_operation_evidence(&job.operation_id).is_ok());
        assert!(store.signed_expiry_height(&job.operation_id).unwrap() > 0);
        store.resolve_expired(&job.operation_id, revision).unwrap();
        store
            .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
            .unwrap();
        assert_ne!(
            store.funding_job(&job.id).unwrap().unwrap().operation_id,
            job.operation_id
        );
    }

    #[test]
    fn unsupported_saved_refund_receiver_creates_no_scan_demand() {
        let (_dir, mut store, job) = fixture();
        let transparent = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        store.save_funding_quote(
            &job.id,
            &serde_json::to_vec(&serde_json::json!({
                "request":{"amount":job.target,"recipient":job.recipient,"refundTo":transparent},
                "response":{}, "input":50, "deadline":1000, "deposit":"saved-deposit"
            })).unwrap(),
        ).unwrap();
        submit_source_for_status(&mut store, &job);
        store.confirm_spend(&job.operation_id).unwrap();
        store
            .record_provider_outcome(
                &job.id,
                &job.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                4,
            )
            .unwrap();
        assert!(
            store
                .funding_refund_scan_pools(&[], None)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .funding_refund_receiver(&job.id, &job.operation_id, store.snapshot().unwrap().0)
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .funding_retry_allowed(&job.id, &job.operation_id)
                .unwrap()
        );
    }

    #[test]
    fn released_reserve_keeps_exact_passive_refund_and_original_credit_observation() -> Result<()> {
        use crate::rotation::near::{PUBLIC_REFUND_UA, SwapStatus};

        let (dir, mut store, job) = fixture();
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": {"amount":job.target,"recipient":job.recipient,"refundTo":PUBLIC_REFUND_UA},
            "response": {}, "input": 50, "deadline": 1000, "deposit": "saved-deposit"
        }))?;
        store.save_funding_quote(&job.id, &quote)?;
        submit_source_for_status(&mut store, &job);
        store.confirm_spend(&job.operation_id)?;
        store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Refunded, 4)?;
        assert!(
            store
                .funding_refund_scan_pools(&[], None)?
                .contains(&job.pool_name)
        );

        assert_eq!(store.release_reserve(&job.operation_id)?.2, "released");
        let id = store.id().to_owned();
        drop(store);
        let mut store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id)?;
        store.apply_retirement_tolerance(&job.pool_name, 1_000)?;
        assert!(store.funding_refund_scan_pools(&[], None)?.is_empty());
        assert!(
            store
                .refund_observation_page("", false, &[], None)?
                .is_empty()
        );
        assert_eq!(
            store.funding_refund_page("")?,
            vec![(
                job.id.clone(),
                job.operation_id.clone(),
                job.pool_name.clone()
            )]
        );

        let work = store
            .funding_work_page("", store.funding_work_boundary()?)?
            .into_iter()
            .find(|(id, _)| id == &job.id)
            .unwrap()
            .1?;
        assert!(work.facts.refund_reserve_released && work.facts.credit_needed());
        assert!(!work.facts.provider_success && !work.facts.new_funding_allowed);
        let status = store
            .funding_status_page(
                &(String::new(), String::new()),
                store.funding_work_boundary()?,
            )?
            .into_iter()
            .find(|((id, _), _)| id == &job.id)
            .unwrap()
            .1?
            .unwrap();
        assert_eq!(status.operation_id, job.operation_id);

        let retained = store
            .observation_page(&job.pool_id, -1, true)?
            .into_iter()
            .find(|row| row.wallet.as_deref() == Some(job.wallet_id.as_str()))
            .unwrap();
        assert!(retained.work.unwrap().scalar_requested);
        assert!(!store.retirement_eligible(&job.pool_id, &job.wallet_id)?);

        let revision = store.snapshot()?.0;
        assert_eq!(
            store
                .funding_refund_receiver(&job.id, &job.operation_id, revision)?
                .as_deref(),
            Some(PUBLIC_REFUND_UA)
        );
        assert!(store.observe_funding_refund(&job.id, &job.operation_id, revision, true)?);
        assert!(store.funding_refund_observed(&job.operation_id)?);
        assert!(!store.funding_retry_allowed(&job.id, &job.operation_id)?);
        store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(7)))?;
        assert!(store.finish_funding_if_proven(&job.id, &job.operation_id)?);
        let (role, balance): (String, String) = store.db.query_row(
            "SELECT role,balance FROM wallets WHERE id=?1",
            [&job.wallet_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((role.as_str(), balance.as_str()), ("RETAINED", "7"));
        assert!(store.retirement_eligible(&job.pool_id, &job.wallet_id)?);
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)?
                .credit_needed()
        );
        assert_eq!(store.funding_quote(&job.id)?.as_slice(), quote);
        Ok(())
    }

    #[test]
    fn released_archived_source_keeps_passive_refund_and_late_credit_work() -> Result<()> {
        use crate::rotation::near::PUBLIC_REFUND_UA;

        let (_dir, mut store, job) = fixture();
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": {"amount":job.target,"recipient":job.recipient,"refundTo":PUBLIC_REFUND_UA},
            "response": {}, "input": 50, "deadline": 1000, "deposit": "saved-deposit"
        }))?;
        store.save_funding_quote(&job.id, &quote)?;
        submit_source_for_status(&mut store, &job);
        store.confirm_spend(&job.operation_id)?;
        store.db.execute(
            "INSERT INTO funding_recovery(operation_id,job_id,phase,quote)
             SELECT operation_id,job_id,phase,quote FROM funding_progress WHERE job_id=?1",
            [&job.id],
        )?;
        let unsigned = Uuid::new_v4().to_string();
        store.db.execute(
            "UPDATE funding_progress SET operation_id=?2,phase='\"ALLOCATED\"',quote=NULL
             WHERE job_id=?1",
            params![job.id, unsigned],
        )?;
        assert_eq!(store.release_reserve(&unsigned)?.2, "released");
        assert!(
            store
                .funding_facts(&job.id, &unsigned)?
                .refund_reserve_released
        );
        assert!(!store.funding_facts(&job.id, &unsigned)?.credit_needed());
        assert!(store.funding_refund_scan_pools(&[], None)?.is_empty());
        let page = store.refund_observation_page("", true, &[], None)?;
        assert_eq!(page.len(), 1);
        assert!(page[0].released && page[0].archived);
        assert_eq!(page[0].operation, job.operation_id);
        let revision = store.snapshot()?.0;
        assert_eq!(
            store
                .funding_refund_receiver(&job.id, &job.operation_id, revision)?
                .as_deref(),
            Some(PUBLIC_REFUND_UA)
        );
        assert!(store.observe_funding_refund(&job.id, &job.operation_id, revision, true)?);
        assert!(store.funding_refund_observed(&job.operation_id)?);
        store.db.execute(
            "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
            [&job.id],
        )?;
        let retained = store.observation_page(&job.pool_id, -1, false)?.remove(0);
        assert!(retained.work.unwrap().scalar_requested);
        store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))?;
        assert!(initial_credit_recorded(&store.db, &job.wallet_id)?);
        assert!(
            store.status()?.pools[0].reserve_claims[0]
                .wallet_id
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn replacement_requires_current_expiry_proof() {
        use crate::rotation::near::SwapStatus;
        for outcome in [None, Some(SwapStatus::Failed), Some(SwapStatus::Refunded)] {
            let (_dir, mut store, job) = fixture();
            let original_revision = expire_disclosed_source(&mut store, &job);
            if let Some(status) = outcome {
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &status, 2)
                    .unwrap();
            }

            let deep = store.treasury_sync_state().unwrap().sync.unwrap();
            store.set_sync_phase(SyncPhase::Offline).unwrap();
            assert!(
                !store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap()
            );
            let mut shallow = deep.clone();
            shallow.height = Some(1);
            shallow.target_height = Some(1);
            shallow.observed_tip_height = Some(1);
            let shallow_revision = store
                .save_sync_snapshot(original_revision, b"shallow SDK", Some(shallow))
                .unwrap();
            assert!(
                store
                    .resolve_expired(&job.operation_id, shallow_revision)
                    .is_err()
            );
            assert!(
                !store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap()
            );
            if outcome == Some(SwapStatus::Refunded) {
                store
                    .observe_funding_refund(&job.id, &job.operation_id, shallow_revision, true)
                    .unwrap();
                assert!(
                    !store
                        .funding_retry_allowed(&job.id, &job.operation_id)
                        .unwrap()
                );
                assert!(
                    store
                        .funding_refund_scan_pools(&[], None)
                        .unwrap()
                        .is_empty()
                );
            }
            let configured = [job.pool_name.clone()];
            let demand = store
                .treasury_observation_demand(&configured, None)
                .unwrap();
            assert!(demand.reason_codes().contains("outgoing_transaction"));
            assert!(!demand.reason_codes().contains("funding_refund"));
            store.pause_new_funding();
            let paused = store
                .treasury_observation_demand(&configured, None)
                .unwrap();
            assert!(!paused.reason_codes().contains("outgoing_transaction"));
            assert!(!paused.reason_codes().contains("funding_refund"));
            store.funding_restriction = crate::rotation::restriction::FundingRestriction::Ordinary;

            let current_revision = store
                .save_sync_snapshot(shallow_revision, b"current SDK", Some(deep))
                .unwrap();
            store
                .resolve_expired(&job.operation_id, current_revision)
                .unwrap();
            assert!(store.source_previously_closed(&job.operation_id).unwrap());
            assert!(
                store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert!(!store.funding_refund_observed(&job.operation_id).unwrap());
        }
    }

    #[test]
    fn never_disclosed_expired_original_can_complete_from_external_credit_without_status_polling() {
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(&serde_json::json!({
                    "request":{"amount":job.target,"recipient":job.recipient}
                }))
                .unwrap(),
            )
            .unwrap();
        store
            .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
            .unwrap();
        store
            .prepare_with_facts(
                &job.operation_id,
                1,
                b"prepared SDK",
                crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                Some(TransactionFacts {
                    txid: crate::rotation::store::test_support::transaction_txid(100),
                    expiry_height: 100,
                    amount_zatoshis: 50,
                    fee_zatoshis: 10,
                    deadline: None,
                }),
            )
            .unwrap();
        let revision = store.snapshot().unwrap().0;
        let revision = store
            .save_sync_snapshot(
                revision,
                b"canonical expired SDK",
                Some(SyncObservation {
                    phase: SyncPhase::Ready,
                    last_error: None,
                    snapshot_revision: revision,
                    started_snapshot_revision: None,
                    checked_at: Some(1),
                    checkpoint_at: 1,
                    scanned_blocks: 102,
                    target_height: Some(102),
                    observed_tip_height: Some(102),
                    height: Some(102),
                    confirmations: 2,
                    confirmed_pool_balances_zatoshis: None,
                    confirmed_shielded_zatoshis: 1000,
                    spendable_shielded_zatoshis: 1000,
                }),
            )
            .unwrap();
        store.resolve_expired(&job.operation_id, revision).unwrap();
        let observed = store.observation_operation(&job.operation_id).unwrap();
        assert_eq!(
            (observed.submission.as_str(), observed.attempts),
            ("EXPIRED", 0)
        );
        let facts = store.funding_facts(&job.id, &job.operation_id).unwrap();
        assert_eq!(facts.source_attempts, 0);
        assert!(
            !facts.status_needed(),
            "native PREPARED0 never disclosed a deposit"
        );
        store
            .record_destination_readiness(&job.id, "1", "external credit", 1)
            .unwrap();
        assert!(
            store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
        let native: (String, i64) = store
            .db
            .query_row(
                "SELECT submission,attempts FROM treasury_operations WHERE id=?1",
                [&job.operation_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            native,
            ("PREPARED".into(), 0),
            "closure keeps actual disclosure history unchanged"
        );
        assert_eq!(
            store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
            crate::rotation::store::test_support::transaction_raw(100).as_slice()
        );
    }

    #[test]
    fn pending_bridge_survives_partial_credit_source_closure_and_zero_attempt_label() {
        use crate::rotation::near::SwapStatus;
        for expired in [false, true] {
            let (_dir, mut store, job) = fixture();
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            submit_source_for_status(&mut store, &job);
            if expired {
                let revision = store.snapshot().unwrap().0;
                let observation = SyncObservation {
                    phase: SyncPhase::Ready,
                    last_error: None,
                    snapshot_revision: revision,
                    started_snapshot_revision: None,
                    checked_at: Some(1),
                    checkpoint_at: 1,
                    scanned_blocks: 200,
                    target_height: Some(200),
                    observed_tip_height: Some(200),
                    height: Some(200),
                    confirmations: 2,
                    confirmed_pool_balances_zatoshis: None,
                    confirmed_shielded_zatoshis: 1000,
                    spendable_shielded_zatoshis: 1000,
                };
                let revision = store
                    .save_sync_snapshot(revision, b"expiry SDK", Some(observation))
                    .unwrap();
                store.resolve_expired(&job.operation_id, revision).unwrap();
                // A stale zero counter/UNKNOWN label cannot make disclosed
                // expired work look never sent while delivery remains pending.
                store.db.execute("UPDATE treasury_operations SET attempts=0,submission='UNKNOWN' WHERE id=?1",[&job.operation_id]).unwrap();
            } else {
                store.confirm_spend(&job.operation_id).unwrap();
                // Canonical inclusion is stronger than an old local disclosure counter.
                store
                    .db
                    .execute(
                        "UPDATE treasury_operations SET attempts=0 WHERE id=?1",
                        [&job.operation_id],
                    )
                    .unwrap();
            }
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 1)
                .unwrap();
            store
                .record_destination_readiness(&job.id, "1", "partial-credit", 1)
                .unwrap();
            record_initial_credit(
                &store.db,
                &job.wallet_id,
                U256::ZERO,
                &store.funding_changes,
            )
            .unwrap();
            assert!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed()
            );
            assert!(
                !store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert!(destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Failed, 2)
                .unwrap();
            assert!(!destination_obligation_pending(&store.db, &job.wallet_id).unwrap());
            assert!(
                store
                    .finish_funding_if_proven(&job.id, &job.operation_id)
                    .unwrap()
            );
        }
    }

    #[test]
    fn destination_guard_does_not_invent_missing_original_provenance() {
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        submit_source_for_status(&mut store, &job);
        store.confirm_spend(&job.operation_id).unwrap();
        record_initial_credit(&store.db, &job.wallet_id, U256::ONE, &store.funding_changes)
            .unwrap();
        store
            .db
            .execute(
                "DELETE FROM treasury_operations WHERE id=?1",
                [&job.operation_id],
            )
            .unwrap();
        assert!(
            destination_obligation_pending(&store.db, &job.wallet_id)
                .unwrap_err()
                .to_string()
                .contains("original treasury operation missing")
        );
        assert!(store.prepared_bytes(&job.operation_id).is_ok());
    }

    #[test]
    fn provider_status_repairs_optional_flags_without_vetoing_known_success() {
        use crate::rotation::near::SwapStatus;
        for known_success in [false, true] {
            let (_dir, mut store, job) = fixture();
            store
                .save_funding_quote(
                    &job.id,
                    &serde_json::to_vec(
                        &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                    )
                    .unwrap(),
                )
                .unwrap();
            submit_source_for_status(&mut store, &job);
            store.db.execute("UPDATE funding_progress SET provider_success=?2,provider_failed='broken',provider_refunded=x'00',provider_incomplete='broken' WHERE job_id=?1", params![job.id, if known_success { rusqlite::types::Value::Integer(1) } else { rusqlite::types::Value::Text("broken".into()) }]).unwrap();
            assert_eq!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .provider_success,
                known_success
            );
            if known_success {
                store
                    .record_destination_readiness(&job.id, "1", "credit", 1)
                    .unwrap();
                assert!(
                    store
                        .finish_funding_if_proven(&job.id, &job.operation_id)
                        .unwrap()
                );
            }
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 1)
                .unwrap();
            let normalized: (bool,bool,bool,bool) = store.db.query_row("SELECT provider_success,provider_failed,provider_refunded,provider_incomplete FROM funding_progress WHERE job_id=?1", [&job.id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
            assert_eq!(normalized, (true, false, false, false));
            assert!(!store.operation_pending(&job.operation_id).unwrap());
            assert_eq!(
                store.operation(&job.operation_id).unwrap().submission,
                "BROADCAST_REQUESTED"
            );
        }
    }

    #[test]
    fn unsigned_negative_and_proven_undisclosed_quotes_do_not_watch_for_refunds() {
        use crate::rotation::near::SwapStatus;
        for outcome in [SwapStatus::Failed, SwapStatus::Refunded] {
            let (_dir, mut store, job) = fixture();
            let quote = serde_json::to_vec(
                &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
            )
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            store
                .record_provider_outcome(&job.id, &job.operation_id, &outcome, 1)
                .unwrap();
            assert!(!store.treasury_observation_needed(&[]).unwrap());
            assert!(store.funding_refund_page("").unwrap().is_empty());
            store.close_unprepared_funding(&job.id).unwrap();
            assert!(!store.treasury_observation_needed(&[]).unwrap());
            assert!(store.funding_refund_page("").unwrap().is_empty());
        }
    }

    #[test]
    fn refunded_source_replacement_requires_receipt_current_snapshot_and_unused_claim() {
        use crate::rotation::near::SwapStatus;
        for veto in [
            "none",
            "credit",
            "success",
            "disabled",
            "failed",
            "pending_source",
        ] {
            let (_dir, mut store, job) = fixture();
            let refund = crate::rotation::near::test_shielded_refund(&store.network().chain());
            let quote = serde_json::to_vec(&serde_json::json!({
                "request":{"amount":"10","recipient":job.recipient,"refundTo":refund},
                "response":{}, "input":50, "deadline":1000
            }))
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            submit_source_for_status(&mut store, &job);
            if veto != "pending_source" {
                store.confirm_spend(&job.operation_id).unwrap();
            }
            let raw = store.prepared_bytes(&job.operation_id).unwrap();
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Failed, 1)
                .unwrap();
            assert!(store.treasury_observation_needed(&[]).unwrap());
            assert!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed()
            );
            let revision = store.snapshot().unwrap().0;
            assert!(
                !store
                    .observe_funding_refund(&job.id, "wrong-operation", revision, true)
                    .unwrap()
            );
            assert!(
                !store
                    .observe_funding_refund(&job.id, &job.operation_id, revision - 1, true)
                    .unwrap()
            );
            assert!(
                !store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap()
            );
            store
                .observe_funding_refund(&job.id, &job.operation_id, revision, false)
                .unwrap();
            assert!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .refund_observation_needed()
            );
            // Receipt alone cannot settle a FAILED provider outcome.
            store
                .observe_funding_refund(&job.id, &job.operation_id, revision, true)
                .unwrap();
            assert!(
                !store
                    .funding_retry_allowed(&job.id, &job.operation_id)
                    .unwrap()
            );
            assert!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .status_needed()
            );
            if veto != "failed" {
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Refunded, 2)
                    .unwrap();
            }
            if veto == "credit" {
                store
                    .record_destination_readiness(&job.id, "1", "block", 1)
                    .unwrap();
            }
            if veto == "success" {
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 3)
                    .unwrap();
            }
            if veto == "disabled" {
                store.disable_pool("pool").unwrap();
            }
            let result = store.reauthorize_closed_funding_for_operation(&job.id, &job.operation_id);
            assert_eq!(result.is_ok(), veto == "none", "{veto}");
            assert_eq!(store.prepared_bytes(&job.operation_id).unwrap(), raw);
            assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
            if veto == "none" {
                let current = store.funding_job(&job.id).unwrap().unwrap();
                assert_ne!(current.operation_id, job.operation_id);
                assert_eq!(current.phase, FundingPhase::Allocated);
                assert!(store.funding_quote(&job.id).is_err());
                assert!(
                    !store
                        .observe_funding_refund(&job.id, &job.operation_id, revision, true)
                        .unwrap()
                );
                let original: Vec<u8> = store
                    .db
                    .query_row(
                        "SELECT quote FROM funding_recovery WHERE operation_id=?1",
                        [&job.operation_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    !original.is_empty(),
                    "original encrypted quote remains archived"
                );
            }
        }
    }

    #[test]
    fn negative_terminal_confirmed_source_cannot_reauthorize_under_current_claim() {
        use crate::rotation::{
            config::{ReserveConfig, ReservesConfig},
            near::SwapStatus,
        };
        for ranged in [false, true] {
            for terminal in [SwapStatus::Failed, SwapStatus::Refunded] {
                let (dir, mut store, job) = fixture();
                let output = if ranged { "12" } else { "10" };
                if ranged {
                    store
                        .ensure_capacity_group(
                            "pool",
                            &ReservesConfig {
                                small: ReserveConfig {
                                    funding_amount_usdc: None,
                                    min_funding_amount_usdc: Some("0.000010".into()),
                                    max_funding_amount_usdc: Some("0.000020".into()),
                                },
                                large: None,
                            },
                            Some(U256::from(1_000_000)),
                            0,
                        )
                        .unwrap();
                }
                store
                    .select_quote_terms(&job.id, &job.operation_id, &job.target, output)
                    .unwrap();
                let terms = store.quote_terms_snapshot(&job.id).unwrap();
                let quote = serde_json::to_vec(&serde_json::json!({
                    "request":{"amount":output,"recipient":job.recipient}
                }))
                .unwrap();
                store.save_funding_quote(&job.id, &quote).unwrap();
                submit_source_for_status(&mut store, &job);
                let raw = store.prepared_bytes(&job.operation_id).unwrap();
                store.confirm_spend(&job.operation_id).unwrap();
                store
                    .record_provider_outcome(&job.id, &job.operation_id, &terminal, 1)
                    .unwrap();
                let identity = store.id().to_owned();
                for restart in [false, true] {
                    if restart {
                        drop(store);
                        store = Store::open(
                            &dir.path().join("state"),
                            &dir.path().join("key"),
                            &identity,
                        )
                        .unwrap();
                    }
                    assert!(
                        !store
                            .funding_retry_allowed(&job.id, &job.operation_id)
                            .unwrap()
                    );
                    assert!(
                        store
                            .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                            .is_err()
                    );
                    assert!(
                        store
                            .reauthorize_closed_funding_for_operation(&job.id, "stale-operation")
                            .is_err()
                    );
                    assert!(
                        store
                            .reselect_quote_terms(&job.id, &job.operation_id, &job.target, output)
                            .is_err()
                    );
                    assert!(
                        store
                            .refresh_unprepared_quote_for_operation(&job.id, &job.operation_id)
                            .is_err()
                    );
                    assert!(
                        store
                            .require_unstarted_preparation(&job.operation_id)
                            .is_err()
                    );
                    let current = store.funding_job(&job.id).unwrap().unwrap();
                    assert_eq!(current.operation_id, job.operation_id);
                    assert_eq!(current.target, job.target);
                    assert_eq!(current.accepted_output.as_deref(), Some(output));
                    assert_eq!(store.quote_terms_snapshot(&job.id).unwrap(), terms);
                    assert_eq!(store.funding_quote(&job.id).unwrap().as_slice(), quote);
                    assert_eq!(store.prepared_bytes(&job.operation_id).unwrap(), raw);
                    assert_eq!(
                        store.operation(&job.operation_id).unwrap().submission,
                        "CONFIRMED"
                    );
                    assert_eq!(store.operation(&job.operation_id).unwrap().attempts, 1);
                    assert_eq!(
                        store.funding_job(&job.id).unwrap().unwrap().operation_id,
                        job.operation_id
                    );
                    assert!(!store.status().unwrap().outgoing_pending);
                }
                // Unreadable advisory flags cannot manufacture replacement authority.
                store.db.execute("UPDATE funding_progress SET provider_failed='broken',provider_refunded=x'00' WHERE job_id=?1", [&job.id]).unwrap();
                assert!(
                    !store
                        .funding_retry_allowed(&job.id, &job.operation_id)
                        .unwrap()
                );
                assert!(
                    store
                        .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                        .is_err()
                );
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().operation_id,
                    job.operation_id
                );
                assert_eq!(
                    store.funding_job(&job.id).unwrap().unwrap().operation_id,
                    job.operation_id
                );
            }
        }
    }

    #[test]
    fn later_negative_reports_preserve_facts_without_vetoing_success() {
        use crate::rotation::near::SwapStatus;
        let (_dir, mut store, job) = fixture();
        store
            .save_funding_quote(
                &job.id,
                &serde_json::to_vec(
                    &serde_json::json!({"request":{"amount":"10","recipient":job.recipient}}),
                )
                .unwrap(),
            )
            .unwrap();
        submit_source_for_status(&mut store, &job);
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 1)
            .unwrap();
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .status_needed()
        );
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 2)
            .unwrap();
        store
            .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Refunded, 3)
            .unwrap();
        let (success, refunded, phase): (bool,bool,String) = store.db.query_row("SELECT provider_success,provider_refunded,phase FROM funding_progress WHERE job_id=?1",[&job.id], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert!(success && refunded);
        assert_eq!(
            serde_json::from_str::<FundingPhase>(&phase).unwrap(),
            FundingPhase::VerifyingCredit
        );
        assert!(
            !store
                .finish_funding_if_proven(&job.id, &job.operation_id)
                .unwrap()
        );
        assert!(
            store
                .record_provider_outcome(&job.id, "another-operation", &SwapStatus::Success, 4)
                .is_err()
        );
    }
}

#[cfg(test)]
mod recovery_classification_tests {
    use super::*;

    #[test]
    fn recovery_eligibility_uses_bound_closure_not_mutable_diagnostics() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"fixture")?;
        let identity = store.id().to_owned();
        super::super::test_support::declare_two_reserves(
            &mut store,
            "recovery",
            "1",
            Some(U256::from(10)),
            0,
        )?;
        let jobs = store.funding_jobs()?;
        let unknown = &jobs[0];
        store.accept_preparation(&unknown.operation_id, Some(&unknown.pool_id), 10, None)?;
        store.advance_funding(
            &unknown.id,
            FundingPhase::Preparing,
            FundingPhase::RecoveryRequired,
        )?;
        for diagnostic in [
            None,
            Some("quote_refresh_exhausted; no preparation started"),
            Some("funding_quote_failed; forged"),
            Some("funding_attempt_closed; forged"),
        ] {
            store.defer_funding(&unknown.id, 0, diagnostic, false)?;
            let job = store.funding_job(&unknown.id)?.unwrap();
            let facts = store.funding_facts(&job.id, &job.operation_id)?;
            assert!(!can_recover_facts(&facts));
            assert!(!facts.archived && facts.preparation_accepted);
            assert!(store.close_unprepared_funding(&job.id).is_err());
            assert_eq!(
                store.funding_job(&job.id).unwrap().unwrap().operation_id,
                job.operation_id
            );
            assert_eq!(
                store.funding_job(&job.id)?.unwrap().operation_id,
                job.operation_id
            );
        }
        let closed = &jobs[1];
        store.close_unprepared_funding(&closed.id)?;
        // Legacy archives may lack the nondisclosure classification marker.
        store.db.execute(
            "DELETE FROM funding_quote_refreshes WHERE operation_id=?1",
            [&closed.operation_id],
        )?;
        for diagnostic in [
            None,
            Some("funding_recovery_requires_operator; conflicting_transaction_or_input_evidence"),
            Some("arbitrary annotation"),
        ] {
            store.db.execute(
                "UPDATE funding_progress SET last_error=?2 WHERE job_id=?1",
                params![closed.id, diagnostic],
            )?;
            let job = store.funding_job(&closed.id)?.unwrap();
            let facts = store.funding_facts(&job.id, &job.operation_id)?;
            assert!(facts.source_closed && can_recover_facts(&facts));
            store.close_unprepared_funding(&job.id)?;
            assert!(store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
            params![job.id, job.operation_id], |r| r.get::<_, bool>(0)
        ).unwrap());
        }
        drop(store);
        let mut store = Store::open(&state, &key, &identity)?;
        let job = store.funding_job(&closed.id)?.unwrap();
        assert!(
            store
                .funding_facts(&job.id, &job.operation_id)?
                .source_closed
        );
        let bytes = seal(
            &store.key,
            &format!(
                "v1:{}:{}:preparation:{}",
                store.id,
                store.network.name(),
                job.operation_id
            ),
            &serde_json::to_vec(&super::preparation::PreparationIntent {
                pool: Some(job.pool_id.clone()),
                cost_zatoshis: 10,
                calculation: None,
            })?,
        )?;
        store.db.execute(
            "UPDATE operation_network SET operation_id=?1,preparation=?2 WHERE operation_id=?3",
            params![job.operation_id, bytes, unknown.operation_id],
        )?;
        assert!(
            !store
                .funding_facts(&job.id, &job.operation_id)?
                .source_closed
        );
        assert!(store.close_unprepared_funding(&job.id).is_err());
        assert!(store.reauthorize_closed_funding(&job.id).is_err());
        assert_eq!(
            store.funding_job(&job.id)?.unwrap().operation_id,
            job.operation_id
        );
        store.db.execute(
            "DELETE FROM operation_network WHERE operation_id=?1",
            [&job.operation_id],
        )?;
        store.deny_new_funding();
        assert!(store.reauthorize_closed_funding(&job.id).is_err());
        assert_eq!(
            store.funding_job(&job.id)?.unwrap().operation_id,
            job.operation_id
        );
        assert!(store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
            params![job.id, job.operation_id], |r| r.get::<_, bool>(0)
        ).unwrap());
        // An archive under a different job is not provenance for this operation.
        store.db.execute(
            "UPDATE funding_recovery SET job_id=?2 WHERE operation_id=?1",
            params![job.operation_id, unknown.id],
        )?;
        let error = store.funding_facts(&job.id, &job.operation_id).unwrap_err();
        assert!(error.is::<super::super::scheduling::FundingDecodeFailure>());
        assert_eq!(
            store.funding_job(&job.id)?.unwrap().operation_id,
            job.operation_id
        );
        assert!(store.close_unprepared_funding(&job.id).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod quote_selection_tests {
    use super::*;
    use crate::rotation::config::{ReserveConfig, ReservesConfig};

    fn scenario(
        minimum: Option<&str>,
        maximum: Option<&str>,
        target: Option<&str>,
    ) -> (tempfile::TempDir, Store, FundingJob) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let reserves = ReservesConfig {
            small: ReserveConfig {
                funding_amount_usdc: target.map(str::to_owned),
                min_funding_amount_usdc: minimum.map(str::to_owned),
                max_funding_amount_usdc: maximum.map(str::to_owned),
            },
            large: None,
        };
        let pool = store
            .ensure_capacity_group("pool", &reserves, Some(U256::from(1_000_000)), 0)
            .unwrap();
        store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)
            .unwrap();
        let job = store.funding_jobs().unwrap().remove(0);
        (dir, store, job)
    }

    #[test]
    fn randomized_choices_are_reused_and_provider_redraws_replace_them() {
        let (dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        let treasury = store.id().to_owned();
        let first = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "3000000")
            .unwrap();
        assert_eq!(first.target, U256::from(3_000_000));
        let reused = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "4000000")
            .unwrap();
        assert_eq!(reused.target, U256::from(3_000_000));
        let redrawn = store
            .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4500000")
            .unwrap();
        assert_eq!(redrawn.target, U256::from(4_500_000));
        drop(store);
        store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        let after_restart = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "4000000")
            .unwrap();
        assert_eq!(after_restart.target, U256::from(4_500_000));
        let second_redraw = store
            .reselect_quote_terms(&job.id, &job.operation_id, "4800000", "4900000")
            .unwrap();
        assert_eq!(second_redraw.target, U256::from(4_900_000));
        drop(store);
        store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert_eq!(
            store
                .select_quote_terms(&job.id, &job.operation_id, "2000000", "4000000")
                .unwrap()
                .target,
            U256::from(4_900_000)
        );
        let saved: (String, String) = store
            .db
            .query_row(
                "SELECT quote_target,quote_ceiling FROM funding_progress WHERE job_id=?1",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved, ("4900000".into(), "5000000".into()));
    }

    #[test]
    fn attempt_selection_preserves_current_claim_despite_unclassified_history() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        let first = store
            .select_quote_terms_for_attempt(&job.id, &job.operation_id, "3500000")
            .unwrap();
        assert_eq!(first.target, U256::from(3_500_000));
        assert_eq!(first.ceiling, U256::from(5_000_000));
        let reused = store
            .select_quote_terms_for_attempt(&job.id, &job.operation_id, "4000000")
            .unwrap();
        assert_eq!(reused.target, U256::from(3_500_000));
        store
            .db
            .execute(
                "INSERT INTO funding_recovery(operation_id,job_id,phase) VALUES (?1,?2,'\"QUOTED\"')",
                params![uuid::Uuid::new_v4().to_string(), job.id],
            )
            .unwrap();
        let allowed = store
            .select_quote_terms_for_attempt(&job.id, &job.operation_id, "4000000")
            .unwrap();
        assert_eq!(allowed.target, U256::from(3_500_000));
    }

    #[test]
    fn repeated_closed_reauthorization_retains_history_across_reopen() {
        let (dir, mut store, original) = scenario(Some("2"), Some("5"), None);
        let treasury = store.id().to_owned();
        let mut archived = Vec::new();
        for attempt in 0..8 {
            let job = store.funding_job(&original.id).unwrap().unwrap();
            let selected = store
                .select_quote_terms_for_attempt(&job.id, &job.operation_id, "3500000")
                .unwrap();
            assert_eq!(selected.target, U256::from(3_500_000));
            let quote = serde_json::to_vec(&serde_json::json!({
                "request": {"amount":"3500000", "recipient":job.recipient}
            }))
            .unwrap();
            store.save_funding_quote(&job.id, &quote).unwrap();
            store.close_unprepared_funding(&job.id).unwrap();
            if attempt % 2 == 0 {
                // Older archives lack the optional nondisclosure classification.
                store
                    .db
                    .execute(
                        "DELETE FROM funding_quote_refreshes WHERE operation_id=?1",
                        [&job.operation_id],
                    )
                    .unwrap();
            }
            drop(store);
            store = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury,
            )
            .unwrap();
            let group = store
                .startup_groups(std::slice::from_ref(&job.pool_name))
                .unwrap()
                .remove(0);
            let path = store
                .startup_claim_paths(&job.pool_id, &group.claims)
                .unwrap()
                .into_iter()
                .find(|path| path.job.id == job.id)
                .unwrap();
            assert!(path.facts.source_closed);
            assert_eq!(
                path.disposition(),
                super::super::bootstrap::StartupDisposition::Actionable
            );
            store.require_funding_attempt(&job.id).unwrap();
            store
                .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
                .unwrap();
            let current = store.funding_job(&job.id).unwrap().unwrap();
            assert_ne!(current.operation_id, job.operation_id);
            assert_eq!(current.wallet_id, original.wallet_id);
            assert_eq!(current.phase, FundingPhase::Allocated);
            archived.push((job.operation_id, quote));
            for (operation, accepted_quote) in &archived {
                assert_eq!(
                    store
                        .funding_status_quote(&job.id, operation)
                        .unwrap()
                        .as_slice(),
                    accepted_quote.as_slice()
                );
                assert!(store.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
                    params![job.id, operation], |r| r.get::<_, bool>(0),
                ).unwrap());
            }
            assert!(store.status().unwrap().treasury_operations.is_empty());
            assert!(!store.status().unwrap().outgoing_pending);
            assert!(store.preparation_intent(&current.operation_id).is_err());
            assert_eq!(store.funding_jobs().unwrap().len(), 1);
        }
    }

    #[test]
    fn saved_choice_outside_current_bounds_is_repaired() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "2500000")
            .unwrap();
        let reconfigure = |store: &mut Store, min: &str, max: &str| {
            store
                .ensure_capacity_group(
                    "pool",
                    &ReservesConfig {
                        small: ReserveConfig {
                            funding_amount_usdc: None,
                            min_funding_amount_usdc: Some(min.into()),
                            max_funding_amount_usdc: Some(max.into()),
                        },
                        large: None,
                    },
                    Some(U256::from(1_000_000)),
                    0,
                )
                .unwrap();
        };
        reconfigure(&mut store, "3", "4");
        let above_floor = store
            .select_quote_terms(&job.id, &job.operation_id, "3000000", "3500000")
            .unwrap();
        assert_eq!(above_floor.target, U256::from(3_500_000));
        reconfigure(&mut store, "2", "3");
        let above_ceiling = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "2000000")
            .unwrap();
        assert_eq!(above_ceiling.target, U256::from(2_000_000));
        assert_eq!(
            store.quote_terms_snapshot(&job.id).unwrap(),
            Some(("2000000".into(), "3000000".into()))
        );
    }

    #[test]
    fn preferred_outside_current_claim_is_repaired_to_bounds() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        let high = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "9000000")
            .unwrap();
        assert_eq!(high.target, U256::from(5_000_000));
        let low = store
            .reselect_quote_terms(&job.id, &job.operation_id, "3000000", "1000000")
            .unwrap();
        assert_eq!(low.target, U256::from(3_000_000));
    }

    #[test]
    fn provider_redraw_does_not_create_recovery_history() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        store
            .select_quote_terms_for_attempt(&job.id, &job.operation_id, "3000000")
            .unwrap();
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT COUNT(*) FROM funding_recovery WHERE job_id=?1",
                    [&job.id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        store
            .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4500000")
            .unwrap();
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT COUNT(*) FROM funding_recovery WHERE job_id=?1",
                    [&job.id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn fixed_mode_reuses_its_bridge_adjusted_choice_within_bounds() {
        let (_dir, mut store, job) = scenario(None, Some("5"), Some("2"));
        store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "2000000")
            .unwrap();
        assert_eq!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4000000")
                .unwrap()
                .target,
            U256::from(4_000_000)
        );
        let reused = store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "2000000")
            .unwrap();
        assert_eq!(reused.target, U256::from(4_000_000));
    }

    #[test]
    fn range_choice_survives_fixed_and_range_bound_changes() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        assert_eq!(
            store
                .select_quote_terms_for_attempt(&job.id, &job.operation_id, "3000000")
                .unwrap()
                .target,
            U256::from(3_000_000)
        );
        let reconfigure = |store: &mut Store, target: Option<&str>, min: &str, max: &str| {
            store
                .ensure_capacity_group(
                    "pool",
                    &ReservesConfig {
                        small: ReserveConfig {
                            funding_amount_usdc: target.map(str::to_owned),
                            min_funding_amount_usdc: target.is_none().then(|| min.to_owned()),
                            max_funding_amount_usdc: Some(max.to_owned()),
                        },
                        large: None,
                    },
                    Some(U256::from(1_000_000)),
                    0,
                )
                .unwrap();
        };
        reconfigure(&mut store, Some("2"), "2", "5");
        assert_eq!(
            store
                .select_quote_terms_for_attempt(&job.id, &job.operation_id, "4000000")
                .unwrap()
                .target,
            U256::from(3_000_000)
        );
        reconfigure(&mut store, None, "3", "4");
        assert_eq!(
            store
                .select_quote_terms_for_attempt(&job.id, &job.operation_id, "3500000")
                .unwrap()
                .target,
            U256::from(3_000_000)
        );
        reconfigure(&mut store, None, "4", "5");
        assert_eq!(
            store
                .select_quote_terms_for_attempt(&job.id, &job.operation_id, "4500000")
                .unwrap()
                .target,
            U256::from(4_500_000)
        );
    }

    #[tokio::test]
    async fn concurrent_selection_serializes_and_reuses_the_first_draw() {
        let (_dir, store, job) = scenario(Some("2"), Some("5"), None);
        let (store, _owner) = crate::rotation::store::StoreHandle::spawn(store);
        let (job_a, job_b) = (job.clone(), job.clone());
        let (first, second) = tokio::join!(
            store.call(move |s| {
                Ok(
                    s.select_quote_terms_for_attempt(&job_a.id, &job_a.operation_id, "3000000")?
                        .target,
                )
            }),
            store.call(move |s| {
                Ok(
                    s.select_quote_terms_for_attempt(&job_b.id, &job_b.operation_id, "4000000")?
                        .target,
                )
            })
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first, second);
        assert!((U256::from(3_000_000)..=U256::from(5_000_000)).contains(&first));
    }

    #[test]
    fn accepted_quote_closes_the_unsigned_redraw_boundary() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "3000000")
            .unwrap();
        let quote = serde_json::to_vec(&serde_json::json!({
            "request":{"amount":"3000000","recipient":job.recipient}
        }))
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        assert!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4500000")
                .is_err()
        );
        assert_eq!(
            store.quote_terms_snapshot(&job.id).unwrap(),
            Some(("3000000".into(), "5000000".into()))
        );
    }

    #[test]
    fn provider_redraw_cannot_change_a_refreshed_operation() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "3000000")
            .unwrap();
        let quote = serde_json::to_vec(&serde_json::json!({
            "request":{"amount":"3000000","recipient":job.recipient}
        }))
        .unwrap();
        store.save_funding_quote(&job.id, &quote).unwrap();
        store.refresh_unprepared_quote(&job.id).unwrap();
        assert!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4500000")
                .is_err()
        );
        assert_eq!(store.quote_terms_snapshot(&job.id).unwrap(), None);
    }

    #[test]
    fn redraw_revalidates_current_pool_authority() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        store
            .select_quote_terms(&job.id, &job.operation_id, "2000000", "3000000")
            .unwrap();
        store.disable_pool(&job.pool_name).unwrap();
        assert!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "4000000", "4500000")
                .is_err()
        );
        assert_eq!(
            store.quote_terms_snapshot(&job.id).unwrap(),
            Some(("3000000".into(), "5000000".into()))
        );
    }

    #[test]
    fn provider_floor_above_the_configured_ceiling_is_not_written() {
        let (_dir, mut store, job) = scenario(Some("2"), Some("5"), None);
        assert!(
            store
                .reselect_quote_terms(&job.id, &job.operation_id, "6000000", "6000000")
                .is_err()
        );
    }
}
