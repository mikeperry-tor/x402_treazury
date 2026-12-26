//! Accepted SDK calculations and their exact input owner, never a capital ledger.
use super::*;
use pepper_sync::wallet::OutputId;
use serde_json::value::RawValue;
use std::collections::BTreeSet;
use zcash_protocol::{PoolType, TxId};
use zingolib::wallet::output::OutputRef;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputPool {
    Transparent,
    Sapling,
    Orchard,
    Ironwood,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct OwnedInput {
    pub pool: InputPool,
    pub txid: String,
    pub output_index: u32,
}

impl OwnedInput {
    fn output_ref(&self) -> Result<OutputRef> {
        let txid = TxId::from_hex(&self.txid).context("invalid accepted input transaction ID")?;
        let pool = match self.pool {
            InputPool::Transparent => PoolType::Transparent,
            InputPool::Sapling => PoolType::SAPLING,
            InputPool::Orchard => PoolType::ORCHARD,
            InputPool::Ironwood => PoolType::IRONWOOD,
        };
        Ok(OutputRef::new(OutputId::new(txid, self.output_index), pool))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct CalculationInputs {
    pub destination: String,
    pub inputs: Vec<OwnedInput>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct PreparationIntent {
    pub pool: Option<String>,
    pub cost_zatoshis: u64,
    pub calculation: Option<CalculationInputs>,
}

#[derive(Deserialize)]
struct InputManifest<'a> {
    #[serde(borrow)]
    calculation: Option<ManifestCalculation<'a>>,
}

#[derive(Deserialize)]
struct ManifestCalculation<'a> {
    #[serde(borrow)]
    inputs: Vec<&'a RawValue>,
}

#[derive(Default)]
pub(crate) struct InputExclusions {
    pub(crate) notes: BTreeSet<OutputRef>,
    pub(crate) unknown: bool,
    pub(crate) reconciliation_pending: bool,
    pub(crate) unknown_outgoing: Option<String>,
}

impl InputExclusions {
    pub(crate) fn blocks_spendability(&self) -> bool {
        self.unknown || self.reconciliation_pending
    }

    pub(crate) fn require_readable(&self) -> Result<()> {
        if self.unknown {
            let error = anyhow::Error::new(InputFenceError::UnreadableManifest);
            return Err(
                match self
                    .unknown_outgoing
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    Some(id) => error.context(super::super::error::SourceFenceOwner(id)),
                    None => error,
                },
            );
        }
        if self.reconciliation_pending {
            return Err(anyhow::Error::new(InputFenceError::ReconciliationPending));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum InputFenceError {
    UnreadableManifest,
    ReconciliationPending,
    AlreadyOwned,
}

impl std::fmt::Display for InputFenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnreadableManifest => "a treasury operation has an unreadable input manifest",
            Self::ReconciliationPending => {
                "confirmed treasury sources await post-scan input reconciliation"
            }
            Self::AlreadyOwned => "another treasury operation owns a selected input",
        })
    }
}

impl std::error::Error for InputFenceError {}

#[derive(Debug)]
pub(crate) struct SourceRecordDamage;

impl std::fmt::Display for SourceRecordDamage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("saved treasury source record is unreadable")
    }
}

impl std::error::Error for SourceRecordDamage {}

pub(super) struct SourceJournal {
    pub(super) intent: bool,
    pub(super) outgoing: bool,
    pub(super) factual: bool,
    pub(super) disposition: bool,
}

impl SourceJournal {
    pub(super) fn read(db: &Connection, id: &str) -> Result<Self> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL),
                    EXISTS(SELECT 1 FROM outgoing WHERE id=?1),
                    EXISTS(SELECT 1 FROM treasury_operations WHERE id=?1),
                    EXISTS(SELECT 1 FROM expired_operations WHERE id=?1)
                       OR EXISTS(SELECT 1 FROM source_disposition_history WHERE id=?1)",
            [id],
            |row| {
                Ok(Self {
                    intent: row.get(0)?,
                    outgoing: row.get(1)?,
                    factual: row.get(2)?,
                    disposition: row.get(3)?,
                })
            },
        )?)
    }

    pub(super) fn has_transaction(&self) -> bool {
        self.outgoing || self.factual || self.disposition
    }

    pub(super) fn has_any(&self) -> bool {
        self.intent || self.has_transaction()
    }
}

pub(super) fn outgoing_pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outgoing WHERE state='PREPARED')",
        [],
        |r| r.get(0),
    )?)
}

impl Store {
    pub(super) fn preparation_intent(&self, id: &str) -> Result<PreparationIntent> {
        let bytes: Vec<u8> = self.db.query_row(
            "SELECT preparation FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL UNION ALL SELECT preparation FROM outgoing WHERE id=?1",
            [id], |r| r.get(0),
        ).optional()?.context("accepted preparation missing")?;
        self.decode_preparation(id, &bytes)
    }

    fn decode_preparation(&self, id: &str, bytes: &[u8]) -> Result<PreparationIntent> {
        let plain = self.unseal_preparation(id, bytes)?;
        crate::strict_json::from_slice(&plain).context("invalid accepted preparation")
    }

    fn unseal_preparation(&self, id: &str, bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        unseal(
            &self.key,
            &format!("v1:{}:{}:preparation:{id}", self.id, self.network.name()),
            bytes,
        )
    }

    pub fn record_source_input_reconciliation(&mut self, unresolved: Option<BTreeSet<String>>) {
        let reconciled = unresolved.is_some();
        self.source_input_reconciliation = unresolved;
        if reconciled {
            self.funding_conditions.retain(|_, (_, condition)| {
                !matches!(
                    condition,
                    super::super::error::FundingCondition::SourceFence(_)
                )
            });
            self.funding_changes.notify_one();
            self.notify_all_capacity_changed();
        }
    }

    pub(crate) fn source_input_reconciliation_pending(&self) -> bool {
        self.source_input_reconciliation.is_none()
    }

    pub(crate) fn input_exclusions(&self) -> Result<InputExclusions> {
        let mut exclusions = InputExclusions::default();
        let orphan_without_manifest: bool = self.db.query_row(
            "SELECT
               EXISTS(SELECT 1 FROM treasury_operations t
                      WHERE NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=t.id)
                        AND NOT EXISTS(SELECT 1 FROM operation_network n
                                       WHERE n.operation_id=t.id AND n.preparation IS NOT NULL))
               OR EXISTS(SELECT 1 FROM expired_operations e
                         WHERE NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=e.id)
                           AND NOT EXISTS(SELECT 1 FROM operation_network n
                                          WHERE n.operation_id=e.id AND n.preparation IS NOT NULL))
               OR EXISTS(SELECT 1 FROM source_disposition_history h
                         WHERE NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=h.id)
                           AND NOT EXISTS(SELECT 1 FROM operation_network n
                                          WHERE n.operation_id=h.id AND n.preparation IS NOT NULL))",
            [],
            |row| row.get(0),
        )?;
        exclusions.unknown |= orphan_without_manifest;
        let mut query = self.db.prepare(
            "WITH net_manifests(id,preparation,no_source_records) AS (
               SELECT n.operation_id,n.preparation,
                      NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=n.operation_id)
                      AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=n.operation_id)
                      AND NOT EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=n.operation_id)
                      AND NOT EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=n.operation_id)
               FROM operation_network n
               WHERE n.preparation IS NOT NULL
             ),
             manifests(id,preparation,check_direct) AS (
               SELECT id,preparation,0 FROM outgoing WHERE state='PREPARED'
               UNION ALL
               SELECT n.id,n.preparation,n.no_source_records
               FROM net_manifests n
               WHERE NOT (
                 n.no_source_records
                 AND EXISTS(SELECT 1 FROM funding_recovery r JOIN funding_quote_refreshes q
                            ON q.operation_id=r.operation_id WHERE r.operation_id=n.id
                            AND NOT EXISTS(SELECT 1 FROM funding_progress j
                                           WHERE j.operation_id=n.id AND j.job_id!=r.job_id))
               )
             )
             SELECT m.id,m.preparation,m.check_direct,q.operation_id IS NOT NULL,
                    EXISTS(SELECT 1 FROM outgoing x WHERE x.id=m.id AND
                       (x.state='PREPARED' OR (x.state='RESOLVED' AND EXISTS(
                          SELECT 1 FROM treasury_operations t WHERE t.id=x.id
                            AND t.submission='CONFIRMED'))))
             FROM manifests m LEFT JOIN quarantined_sources q ON q.operation_id=m.id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let Ok(id) = row.get_ref(0)?.as_str() else {
                exclusions.unknown = true;
                continue;
            };
            if row.get::<_, bool>(2)? && self.direct_source_never_disclosed(id)? {
                continue;
            }
            let complete =
                self.read_input_manifest(&mut exclusions.notes, id, row.get_ref(1)?.as_blob().ok());
            if !complete && !row.get::<_, bool>(3)? {
                exclusions.unknown = true;
                if exclusions.unknown_outgoing.is_none() && row.get::<_, bool>(4)? {
                    exclusions.unknown_outgoing = Some(id.to_owned());
                }
            }
        }
        let Some(unresolved) = &self.source_input_reconciliation else {
            exclusions.reconciliation_pending = true;
            return Ok(exclusions);
        };
        if unresolved.is_empty() {
            return Ok(exclusions);
        }
        let mut query = self.db.prepare(
            "SELECT x.preparation,q.operation_id IS NOT NULL
             FROM outgoing x JOIN treasury_operations t ON t.id=x.id
             LEFT JOIN quarantined_sources q ON q.operation_id=x.id
             WHERE x.id=?1 AND x.state='RESOLVED' AND t.submission='CONFIRMED'",
        )?;
        for id in unresolved {
            let mut rows = query.query([id])?;
            if let Some(row) = rows.next()? {
                let complete = self.read_input_manifest(
                    &mut exclusions.notes,
                    id,
                    row.get_ref(0)?.as_blob().ok(),
                );
                if !complete && !row.get::<_, bool>(1)? {
                    exclusions.unknown = true;
                    exclusions
                        .unknown_outgoing
                        .get_or_insert_with(|| id.clone());
                }
            }
        }
        Ok(exclusions)
    }

    // A damaged field or entry cannot erase other authenticated note identities.
    // This reader contributes exclusions only. Signing uses decode_preparation.
    fn read_input_manifest(
        &self,
        notes: &mut BTreeSet<OutputRef>,
        id: &str,
        bytes: Option<&[u8]>,
    ) -> bool {
        let Some(plain) = bytes.and_then(|bytes| self.unseal_preparation(id, bytes).ok()) else {
            return false;
        };
        let Some(calculation) = crate::strict_json::framed_decode::<InputManifest<'_>>(&plain)
            .ok()
            .and_then(|manifest| manifest.calculation)
            .filter(|calculation| !calculation.inputs.is_empty())
        else {
            return false;
        };
        let mut complete = true;
        for input in calculation.inputs {
            match crate::strict_json::from_str::<OwnedInput>(input.get())
                .map_err(anyhow::Error::from)
                .and_then(|input| input.output_ref())
            {
                Ok(note) => {
                    notes.insert(note);
                }
                Err(_) => complete = false,
            }
        }
        complete
    }

    /// The offline caller owns the exclusive Store lock. Only an outgoing
    /// source with unreadable inputs qualifies for this override.
    pub(crate) fn quarantine_source(&mut self, id: &str) -> Result<bool> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let complete = tx.query_row(
            "SELECT x.preparation,n.preparation
             FROM outgoing x LEFT JOIN operation_network n ON n.operation_id=x.id
             WHERE x.id=?1 AND
               (x.state='PREPARED' OR (x.state='RESOLVED' AND EXISTS(
                SELECT 1 FROM treasury_operations t WHERE t.id=x.id AND t.submission='CONFIRMED')))",
            [id],
            |row| {
                use rusqlite::types::ValueRef;
                let mut notes = BTreeSet::new();
                let outgoing = row.get_ref(0)?;
                let duplicate = row.get_ref(1)?;
                Ok(self.read_input_manifest(&mut notes, id, outgoing.as_blob().ok())
                    && (duplicate == ValueRef::Null
                        || self.read_input_manifest(&mut notes, id, duplicate.as_blob().ok())))
            },
        ).optional()?.context("operation has no open or confirmed outgoing source")?;
        ensure!(!complete, "outgoing source inputs are readable");
        let changed = tx.execute(
            "INSERT INTO quarantined_sources(operation_id) VALUES (?1) ON CONFLICT DO NOTHING",
            [id],
        )? != 0;
        tx.commit()?;
        Ok(changed)
    }

    /// The actual proposal cost and owned input identities are captured before
    /// SDK calculation, atomically with its funding preparation phase. An existing
    /// intent cannot authorize another calculation or reset its later phase.
    pub fn accept_preparation(
        &mut self,
        id: &str,
        pool: Option<&str>,
        cost: i64,
        calculation: Option<CalculationInputs>,
    ) -> Result<()> {
        ensure!(cost > 0, "invalid preparation cost");
        let intent = PreparationIntent {
            pool: pool.map(str::to_owned),
            cost_zatoshis: u64::try_from(cost)?,
            calculation,
        };
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let accepted: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM operation_network WHERE operation_id=?1 AND preparation IS NOT NULL) OR EXISTS(SELECT 1 FROM outgoing WHERE id=?1)", [id], |r| r.get(0))?;
        if accepted {
            ensure!(
                !self.direct_source_never_disclosed(id)?,
                "direct source closed before publication"
            );
            ensure!(self.preparation_intent(id)? == intent, "operation_conflict");
            return Ok(());
        }
        ensure!(
            !self.funding_evidence().claim_succeeded(&self.db, id)?,
            "swap already succeeded; new source calculation is closed"
        );
        self.require_operation_source_policy(id, "source_preparation_start")?;
        if let Some(binding) = self.require_direct_source_admission(id)? {
            ensure!(
                intent.pool.is_none(),
                "direct source cannot use a managed pool"
            );
            let calculation = intent
                .calculation
                .as_ref()
                .context("direct source input manifest is required")?;
            ensure!(
                calculation.destination == binding.recipient && !calculation.inputs.is_empty(),
                "direct source input binding mismatch"
            );
            let fee = intent
                .cost_zatoshis
                .checked_sub(binding.principal)
                .context("direct source cost below principal")?;
            self.require_direct_source_cost(id, binding.principal, fee)?;
        }
        if let Some(job) = funding::operation_job(&self.db, id)? {
            ensure!(
                !reserve_replacement::job_released(&self.db, &job)?,
                "released funding job cannot prepare source inputs"
            );
            let owner_pool: String = self
                .db
                .query_row(
                    "SELECT f.pool_id FROM funding_jobs f
                 JOIN funding_progress j ON j.job_id=f.id AND j.operation_id=?1
                 WHERE f.id=?2",
                    params![id, job],
                    |row| row.get(0),
                )
                .optional()?
                .context("archived funding attempt cannot prepare source inputs")?;
            let archived: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE operation_id=?1)",
                [id],
                |r| r.get(0),
            )?;
            ensure!(!archived, "funding attempt closed");
            ensure!(
                intent.pool.as_deref() == Some(owner_pool.as_str()),
                "funding source pool mismatch"
            );
            ensure!(
                capacity::funding_claim_present(&self.db, &job)?,
                "initial funding claim consumed or disabled"
            );
        }

        if let Some(pool) = pool {
            let enabled: bool =
                self.db
                    .query_row("SELECT enabled FROM pools WHERE id=?1", [pool], |r| {
                        r.get(0)
                    })?;
            ensure!(enabled, "pool disabled");
        }
        let bytes = seal(
            &self.key,
            &format!("v1:{}:{}:preparation:{id}", self.id, self.network.name()),
            &serde_json::to_vec(&intent)?,
        )?;
        let native_direct = self.direct_operation_identity(id)?.is_some()
            && self
                .direct_send_binding(id)?
                .is_some_and(|binding| binding.deadline.is_none());
        // Read exclusions in the same write transaction that acquires ownership.
        let exclusions = self.input_exclusions()?;
        exclusions.require_readable()?;
        if let Some(manifest) = &intent.calculation {
            ensure!(
                !manifest.inputs.is_empty(),
                "selected input inventory empty"
            );
            for input in &manifest.inputs {
                ensure!(
                    !exclusions.notes.contains(&input.output_ref()?),
                    InputFenceError::AlreadyOwned
                );
            }
        }
        self.check_operation_permit(id, intent.cost_zatoshis)?;
        tx.execute("INSERT INTO operation_network(operation_id,preparation) VALUES(?1,?2) ON CONFLICT(operation_id) DO UPDATE SET preparation=excluded.preparation",params![id,bytes])?;
        if native_direct {
            tx.execute(
                "UPDATE direct_operations SET observe_receive=0 WHERE id=?1 AND kind='send'",
                [id],
            )?;
        }
        tx.execute(
            "UPDATE funding_progress SET last_error=NULL WHERE operation_id=?1",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn prepared_inputs(&self, id: &str) -> Result<Vec<OwnedInput>> {
        self.preparation_intent(id)?
            .calculation
            .context("original selected input inventory missing")
            .map(|v| v.inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest(txid: &str, index: u32) -> CalculationInputs {
        CalculationInputs {
            destination: "original deposit".into(),
            inputs: vec![OwnedInput {
                pool: InputPool::Ironwood,
                txid: txid.into(),
                output_index: index,
            }],
        }
    }

    fn seal_manifest(store: &Store, id: &str, manifest: &serde_json::Value) -> Result<Vec<u8>> {
        seal(
            &store.key,
            &format!("v1:{}:{}:preparation:{id}", store.id, store.network.name()),
            &serde_json::to_vec(manifest)?,
        )
    }

    #[test]
    fn readable_inputs_in_a_damaged_record_allow_disjoint_group_preparation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )?;
        let txid = format!("{:064x}", 21);
        let original = manifest(&txid, 0);
        store.accept_preparation("first", None, 60, Some(original.clone()))?;
        store.prepare("first", 1, b"first snapshot", b"original signed bytes")?;
        let input = serde_json::to_string(&original.inputs[0])?;
        let duplicate = input.replacen('{', r#"{"extra":1,"extra":2,"#, 1);
        let damaged = format!(r#"{{"calculation":{{"inputs":[{input},{duplicate}]}}}}"#);
        let encrypted = seal(
            &store.key,
            &format!("v1:{}:{}:preparation:first", store.id, store.network.name()),
            damaged.as_bytes(),
        )?;
        let mut notes = BTreeSet::new();
        assert!(!store.read_input_manifest(&mut notes, "first", Some(&encrypted)));
        assert_eq!(notes, BTreeSet::from([original.inputs[0].output_ref()?]));
        let broken = seal_manifest(
            &store,
            "first",
            &serde_json::json!({
                "cost_zatoshis": "broken",
                "calculation": {"destination": false, "inputs":original.inputs},
            }),
        )?;
        for sql in [
            "UPDATE outgoing SET preparation=?1 WHERE id='first'",
            "UPDATE operation_network SET preparation=?1 WHERE operation_id='first'",
        ] {
            store.db.execute(sql, [&broken])?;
        }
        assert!(store.preparation_intent("first").is_err());
        assert!(store.quarantine_source("first").is_err());
        let exclusions = store.input_exclusions()?;
        assert!(!exclusions.unknown);
        assert_eq!(
            exclusions.notes,
            BTreeSet::from([original.inputs[0].output_ref()?])
        );
        let pool = store.ensure_capacity_group(
            "sibling",
            &crate::rotation::test_capacity::small_reserve("2"),
            Some(alloy_primitives::U256::ONE),
            0,
        )?;
        store.allocate_capacity_kind(&pool, AllocationKind::Small, true)?;
        let job = store.funding_jobs()?.remove(0);
        assert!(matches!(
            store
                .accept_preparation(&job.operation_id, Some(&pool), 60, Some(original))
                .unwrap_err()
                .downcast_ref(),
            Some(InputFenceError::AlreadyOwned)
        ));
        store.accept_preparation(&job.operation_id, Some(&pool), 60, Some(manifest(&txid, 1)))?;
        assert_eq!(&*store.prepared_bytes("first")?, b"original signed bytes");
        assert!(store.operation_pending("first")?);
        assert!(!store.operation_pending(&job.operation_id)?);
        Ok(())
    }

    #[test]
    fn quarantine_preserves_readable_inputs_and_trusted_restore_replaces_only_manifests()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"initial")?;
        let id = store.id().to_owned();
        let txid = format!("{:064x}", 21);
        let first = manifest(&txid, 0);
        let sibling = manifest(&txid, 1);
        let hidden = manifest(&txid, 2);
        let mut original = first.clone();
        original.inputs.extend(hidden.inputs);
        store.accept_preparation("first", None, 60, Some(original.clone()))?;
        store.prepare("first", 1, b"first snapshot", b"original signed bytes")?;
        store.accept_preparation("sibling", None, 60, Some(sibling.clone()))?;
        store.prepare("sibling", 2, b"sibling snapshot", b"sibling signed bytes")?;
        let path = dir.path().join("backup");
        store.backup(&path)?;
        let backup = Store::open(&path, &path.join("key"), &id)?;
        let sibling_bytes: Vec<u8> = backup.db.query_row(
            "SELECT preparation FROM outgoing WHERE id='sibling'",
            [],
            |row| row.get(0),
        )?;
        let partial = seal_manifest(
            &store,
            "first",
            &serde_json::json!({"calculation": {"inputs":[first.inputs[0],false]}}),
        )?;
        store.db.execute(
            "UPDATE outgoing SET preparation=?1 WHERE id='first'",
            [&partial],
        )?;
        store.db.execute(
            "UPDATE operation_network SET preparation=?1 WHERE operation_id='first'",
            [&sibling_bytes],
        )?;
        let exclusions = store.input_exclusions()?;
        assert!(exclusions.unknown);
        assert_eq!(exclusions.unknown_outgoing.as_deref(), Some("first"));
        assert_eq!(exclusions.notes.len(), 2);
        let disjoint = manifest(&txid, 3);
        assert!(matches!(
            store
                .accept_preparation("disjoint", None, 60, Some(disjoint.clone()))
                .unwrap_err()
                .downcast_ref(),
            Some(InputFenceError::UnreadableManifest)
        ));
        assert!(store.quarantine_source("missing").is_err());
        assert!(store.quarantine_source("sibling").is_err());
        assert!(store.quarantine_source("first")?);
        assert!(!store.quarantine_source("first")?);
        assert!(!store.input_exclusions()?.unknown);
        assert_eq!(store.input_exclusions()?.notes, exclusions.notes);
        assert!(store.preparation_intent("first").is_err());
        store.db.execute(
            "INSERT INTO operation_network(operation_id,preparation) VALUES ('other-owner',?1)",
            [&sibling_bytes],
        )?;
        assert!(store.input_exclusions()?.unknown);
        assert!(store.quarantine_source("other-owner").is_err());
        store.db.execute(
            "DELETE FROM operation_network WHERE operation_id='other-owner'",
            [],
        )?;
        store.record_source_input_reconciliation(None);
        assert!(store.input_exclusions()?.reconciliation_pending);
        assert!(!store.input_exclusions()?.unknown);
        store.record_source_input_reconciliation(Some(BTreeSet::new()));
        drop(store);
        let mut store = Store::open(&state, &key, &id)?;
        assert!(!store.input_exclusions()?.unknown);
        assert_eq!(store.input_exclusions()?.notes, exclusions.notes);
        store.accept_preparation("disjoint", None, 60, Some(disjoint))?;
        assert!(!store.operation_pending("disjoint")?);
        Ok(())
    }

    #[test]
    fn disjoint_accepted_inputs_can_publish_while_other_bytes_remain_pending() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"initial")?;
        let txid = TxId::from_bytes(core::array::from_fn(|index| index as u8));
        let first = manifest(&txid.to_string(), 0);
        let second = manifest(&txid.to_string(), 1);
        store.accept_preparation("first", None, 60, Some(first.clone()))?;
        let collision = store
            .accept_preparation(
                "collision",
                None,
                60,
                Some(manifest(&txid.to_string().to_uppercase(), 0)),
            )
            .unwrap_err();
        assert!(matches!(
            collision.downcast_ref(),
            Some(InputFenceError::AlreadyOwned)
        ));
        store.require_unstarted_preparation("collision")?;
        store.accept_preparation("second", None, 60, Some(second.clone()))?;
        store.prepare("first", 1, b"first snapshot", b"first signed result")?;
        assert!(
            store
                .prepare("second", 1, b"stale snapshot", b"second signed result")
                .is_err()
        );
        store.prepare("second", 2, b"second snapshot", b"second signed result")?;
        let owner = store.id().to_owned();
        drop(store);

        let mut store = Store::open(&state, &key, &owner)?;
        for (id, manifest, raw) in [
            ("first", first, b"first signed result".as_slice()),
            ("second", second, b"second signed result".as_slice()),
        ] {
            assert!(store.operation_pending(id)?);
            assert_eq!(store.prepared_inputs(id)?, manifest.inputs);
            assert_eq!(store.prepared_bytes(id)?.as_slice(), raw);
        }
        let fence = store.input_exclusions()?;
        assert!(!fence.unknown);
        assert_eq!(
            fence.notes,
            BTreeSet::from([
                OutputRef::new(OutputId::new(txid, 0), PoolType::IRONWOOD),
                OutputRef::new(OutputId::new(txid, 1), PoolType::IRONWOOD),
            ])
        );
        store.confirm_spend("first")?;
        let fence = store.input_exclusions()?;
        assert_eq!(
            fence.notes,
            BTreeSet::from([OutputRef::new(OutputId::new(txid, 1), PoolType::IRONWOOD)])
        );
        assert!(!fence.unknown);
        Ok(())
    }

    #[test]
    fn unauthenticated_and_missing_manifests_fence_new_inputs_without_dropping_owners() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )?;
        let original = manifest(&format!("{:064x}", 11), 0);
        let disjoint = manifest(&format!("{:064x}", 12), 0);
        store.accept_preparation("first", None, 60, Some(original.clone()))?;
        store.accept_preparation("pending", None, 60, Some(disjoint.clone()))?;
        store.prepare("pending", 1, b"pending snapshot", b"pending signed result")?;

        // Copy a sealed manifest to an operation with a different authenticated identity.
        store.db.execute(
            "INSERT INTO operation_network(operation_id,preparation)
             SELECT 'forged',preparation FROM operation_network WHERE operation_id='first'",
            [],
        )?;
        let fence = store.input_exclusions()?;
        assert!(fence.unknown);
        assert_eq!(fence.notes.len(), 2);
        assert!(matches!(
            store
                .accept_preparation(
                    "third",
                    None,
                    60,
                    Some(manifest(&format!("{:064x}", 13), 0))
                )
                .unwrap_err()
                .downcast_ref(),
            Some(InputFenceError::UnreadableManifest)
        ));
        store.require_unstarted_preparation("third")?;
        // Publishing an existing owner does not acquire a new note or drop its bytes.
        store.prepare("first", 2, b"first snapshot", b"first signed result")?;
        assert_eq!(store.prepared_inputs("first")?, original.inputs);
        assert_eq!(store.prepared_inputs("pending")?, disjoint.inputs);
        store.db.execute(
            "DELETE FROM operation_network WHERE operation_id='forged'",
            [],
        )?;
        assert!(!store.input_exclusions()?.unknown);

        // An orphan factual journal cannot establish which original notes it owns.
        store.db.execute_batch("PRAGMA foreign_keys=OFF;")?;
        store.db.execute(
            "INSERT INTO treasury_operations VALUES ('orphan','{}','PREPARED',0)",
            [],
        )?;
        assert!(store.input_exclusions()?.unknown);
        assert_eq!(
            store.prepared_bytes("first")?.as_slice(),
            b"first signed result"
        );
        Ok(())
    }

    #[test]
    fn unresolved_confirmation_keeps_only_its_authenticated_notes_reserved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )?;
        let original = manifest(&format!("{:064x}", 11), 0);
        store.accept_preparation("first", None, 60, Some(original.clone()))?;
        store.prepare_with_facts(
            "first",
            1,
            b"first snapshot",
            crate::rotation::store::test_support::transaction_raw(20).as_slice(),
            Some(TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(20),
                expiry_height: 20,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: None,
            }),
        )?;
        store.confirm_spend("first")?;
        assert!(store.input_exclusions()?.notes.is_empty());
        store.record_source_input_reconciliation(None);
        assert!(store.input_exclusions()?.reconciliation_pending);
        assert!(!store.input_exclusions()?.unknown);
        store.record_source_input_reconciliation(Some(BTreeSet::from(["first".into()])));
        assert!(!store.input_exclusions()?.unknown);
        assert!(matches!(
            store
                .accept_preparation("overlap", None, 60, Some(original))
                .unwrap_err()
                .downcast_ref(),
            Some(InputFenceError::AlreadyOwned)
        ));
        store.accept_preparation(
            "disjoint",
            None,
            60,
            Some(manifest(&format!("{:064x}", 12), 0)),
        )?;
        assert_eq!(store.operation("first")?.submission, "CONFIRMED");
        assert!(!store.operation_pending("first")?);
        assert_eq!(store.operation("first")?.attempts, 0);
        store.db.execute(
            "UPDATE outgoing SET preparation=X'FACE' WHERE id='first'",
            [],
        )?;
        assert!(store.input_exclusions()?.unknown);
        assert!(store.quarantine_source("first")?);
        assert!(!store.input_exclusions()?.unknown);
        assert_eq!(store.input_exclusions()?.notes.len(), 1);
        Ok(())
    }

    #[test]
    fn accepted_owner_survives_policy_change_reopen_and_byte_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"initial")?;
        let owner = store.id().to_owned();
        let manifest = CalculationInputs {
            destination: "original-deposit".into(),
            inputs: vec![OwnedInput {
                pool: InputPool::Orchard,
                txid: format!("{:064x}", 1),
                output_index: 2,
            }],
        };
        store.accept_preparation("operation", None, 60, Some(manifest.clone()))?;
        let before = serde_json::json!(store.qualification_state()?);
        assert_eq!(
            before["pending_source_operations"],
            serde_json::json!(["operation"])
        );
        assert!(store.abandon_unprepared("operation").is_err());
        store.require_preparation_available()?;
        drop(store);
        let mut store = Store::open(&state, &key, &owner)?;
        store.deny_new_funding();
        let facts = TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(0),
            expiry_height: 0,
            amount_zatoshis: 50,
            fee_zatoshis: 10,
            deadline: None,
        };
        assert_eq!(
            store.prepare_with_facts(
                "operation",
                1,
                b"calculated",
                crate::rotation::store::test_support::transaction_raw(0).as_slice(),
                Some(facts.clone())
            )?,
            2
        );
        assert_eq!(
            store.prepare_with_facts(
                "operation",
                1,
                b"calculated",
                crate::rotation::store::test_support::transaction_raw(0).as_slice(),
                Some(facts)
            )?,
            2
        );
        assert_eq!(store.prepared_inputs("operation")?, manifest.inputs);
        let after = serde_json::json!(store.qualification_state()?);
        assert_eq!(
            before["source_preparations"][0]["preparation_sha256"],
            after["source_preparations"][0]["preparation_sha256"]
        );
        assert!(before["source_preparations"][0]["prepared_record_sha256"].is_null());
        assert!(after["source_preparations"][0]["prepared_record_sha256"].is_string());
        assert_eq!(
            after["pending_source_operations"],
            serde_json::json!(["operation"])
        );
        assert!(store.request_broadcast("operation", 1, 1, false).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod shielding_identity_tests {
    use super::*;
    use crate::rotation::transaction::PreparedTransaction;
    #[test]
    fn historical_shielding_has_no_network_identity_after_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"fixture")?;
        let owner = store.id().to_owned();
        let address = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        store.accept_preparation(
            "shield",
            None,
            100,
            Some(CalculationInputs {
                destination: address.into(),
                inputs: vec![OwnedInput {
                    pool: InputPool::Transparent,
                    txid: format!("{:064x}", 1),
                    output_index: 0,
                }],
            }),
        )?;
        store.prepare_with_facts(
            "shield",
            1,
            b"next",
            crate::rotation::store::test_support::transaction_raw(100).as_slice(),
            Some(TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(100),
                expiry_height: 100,
                amount_zatoshis: 0,
                fee_zatoshis: 100,
                deadline: None,
            }),
        )?;
        assert!(
            PreparedTransaction::load(&store, "shield")?
                .network_identity()
                .is_err()
        );
        drop(store);
        let store = Store::open(&state, &key, &owner)?;
        assert!(
            PreparedTransaction::load(&store, "shield")?
                .network_identity()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn completing_source_input_reconciliation_clears_source_fence_conditions() -> Result<()> {
        use futures_util::FutureExt;

        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )?;
        let funding_notify = store.funding_changes.clone();
        let _ = funding_notify.notified().now_or_never();
        store.funding_conditions.insert(
            "job-1".into(),
            (
                "op-1".into(),
                crate::rotation::error::FundingCondition::SourceFence(None),
            ),
        );
        store.funding_conditions.insert(
            "job-2".into(),
            (
                "op-2".into(),
                crate::rotation::error::FundingCondition::AuthenticationRequired,
            ),
        );
        store.record_source_input_reconciliation(Some(BTreeSet::new()));
        assert!(!store.funding_conditions.contains_key("job-1"));
        assert!(store.funding_conditions.contains_key("job-2"));
        assert!(funding_notify.notified().now_or_never().is_some());
        Ok(())
    }
}
