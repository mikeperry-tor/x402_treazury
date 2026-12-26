//! Durable original direct-swap terms; no remote I/O or spending occurs here.
use super::*;
use serde_json::Value;
mod send;
pub use send::{DirectSendAction, DirectSendAuthority, DirectSendBinding, DirectSourceCondition};

/// Read only the indexed principals with durable direct work. This supplies
/// startup ownership hints; encrypted status access still authenticates its owner.
pub(crate) fn direct_operation_owners(
    dir: &Path,
    expected_id: Option<&str>,
) -> Result<std::collections::BTreeSet<String>> {
    if !dir.join("state.sqlite").try_exists()? {
        return Ok(Default::default());
    }
    StoreSnapshot::open(dir, expected_id.into(), |StoreSnapshot { db, .. }| {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='direct_operations')",
            [], |row| row.get(0),
        )?;
        if !exists {
            return Ok(Default::default());
        }
        let owners = db
            .prepare("SELECT DISTINCT owner FROM direct_operations")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<std::collections::BTreeSet<String>>>()?;
        Ok(owners)
    })
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectRoute {
    #[default]
    Near,
    Native,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DirectOperation {
    pub id: String,
    #[serde(default)]
    pub route: DirectRoute,
    pub owner: String,
    pub kind: String,
    pub request_id: String,
    pub terms: Value,
    #[serde(default)]
    pub authority: Option<DirectSendAuthority>,
    #[serde(default)]
    pub source_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_closure: Option<DirectSourceClosure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_disclosure_veto: Option<DirectDisclosureVeto>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) bound_send_success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_receive_success: Option<DirectReceiveSuccess>,
    pub address: Option<String>,
    pub quote: Option<Value>,
    pub status: Option<Value>,
    /// Reservation without a saved response cannot authorize another quote creation.
    pub state: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DirectSourceClosure {
    InterruptedBeforePublication,
    QuoteExpiredBeforePreparation,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DirectDisclosureVeto {
    Success,
    Failed,
    Refunded,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct DirectReceiveSuccess {
    revision: Option<i64>,
    observed_at: Option<u64>,
    completed: bool,
}

impl DirectOperation {
    fn close_source(&mut self, reason: DirectSourceClosure) {
        self.source_closure = Some(reason);
        self.source_error = None;
    }

    fn send_succeeded(&self) -> bool {
        self.kind == "send"
            && self.route == DirectRoute::Near
            && (self.bound_send_success
                || self.first_disclosure_veto == Some(DirectDisclosureVeto::Success)
                || provider_state(self) == Some("SUCCESS"))
    }

    fn disclosure_veto(&self) -> Option<DirectDisclosureVeto> {
        self.first_disclosure_veto
            .or_else(|| match provider_state(self) {
                Some("SUCCESS") => Some(DirectDisclosureVeto::Success),
                Some("FAILED") => Some(DirectDisclosureVeto::Failed),
                Some("REFUNDED") => Some(DirectDisclosureVeto::Refunded),
                _ => None,
            })
    }

    pub(crate) fn direct_quote(&self) -> Result<crate::direct_swap::route::DirectQuote> {
        let value = self.quote.as_ref().context("direct source quote missing")?;
        Ok(crate::config_io::decode_json(value)?)
    }
}

#[derive(Debug)]
struct DirectDecodeFailure;
impl std::fmt::Display for DirectDecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("saved direct operation is corrupt or incompatible")
    }
}
impl std::error::Error for DirectDecodeFailure {}

impl StoreHandle {
    pub(crate) async fn publish_direct_status(
        &self,
        operation: DirectOperation,
        status: Value,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<bool> {
        let (work, reply) = Self::work(
            move |s| s.publish_direct_status(&operation, status),
            FailureDisposition::Retrying,
        );
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("direct provider observation stopped"),
            result = crate::limits::send_capacity(&self.sender, work, "store_queue_full", 32) => {
                result.map_err(|_| WorkerStopped)?;
            }
        }
        // Admission transfers the write to the Store, even during shutdown.
        reply.await.map_err(|_| WorkerStopped)?
    }
    pub(crate) fn direct_changes(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.direct_changes.clone()
    }
}
impl Store {
    pub(super) fn direct_aad(&self, id: &str) -> String {
        format!("v1:{}:{}:direct:{id}", self.id, self.network.name())
    }
    fn direct_by_id(&self, id: &str) -> Result<DirectOperation> {
        let bytes = self
            .db
            .query_row(
                "SELECT payload FROM direct_operations WHERE id=?1",
                [id],
                |r| Ok(r.get_ref(0)?.as_blob().ok().map(<[u8]>::to_vec)),
            )
            .optional()?
            .context("unknown direct operation")?
            .ok_or(DirectDecodeFailure)?;
        let decode = || -> Result<DirectOperation> {
            let record: DirectOperation =
                crate::strict_json::from_slice(&unseal(&self.key, &self.direct_aad(id), &bytes)?)?;
            ensure!(record.id == id, "direct operation identity mismatch");
            Ok(record)
        };
        decode().map_err(|_| DirectDecodeFailure.into())
    }
    fn direct_inventory_record(&self, id: &str) -> Result<Option<DirectOperation>> {
        match self.direct_by_id(id) {
            Ok(record) => Ok(Some(record)),
            Err(error) if error.is::<DirectDecodeFailure>() => {
                tracing::debug!(category = "direct_operation_unreadable", operation_id = ?Uuid::parse_str(id).ok(),
                    "A saved payment operation cannot be read. Its terms and provider status are unavailable; the treasury can still reconcile an intact signed transaction");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    pub fn direct_operation(&self, owner: &str, id: &str) -> Result<DirectOperation> {
        // Authorize before decoding or returning any owned terms.
        let owned: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM direct_operations WHERE id=?1 AND owner=?2)",
            params![id, owner],
            |r| r.get(0),
        )?;
        ensure!(owned, "unknown direct operation");
        let record = self.direct_by_id(id)?;
        ensure!(record.owner == owner, "direct operation owner mismatch");
        Ok(record)
    }
    pub fn direct_request(
        &self,
        owner: &str,
        kind: &str,
        request_id: &str,
    ) -> Result<DirectOperation> {
        self.lookup_direct_request(owner, kind, request_id)?
            .context("unknown direct operation")
    }
    fn lookup_direct_request(
        &self,
        owner: &str,
        kind: &str,
        request_id: &str,
    ) -> Result<Option<DirectOperation>> {
        let existing: Option<String> = self
            .db
            .query_row(
                "SELECT id FROM direct_operations WHERE owner=?1 AND kind=?2 AND request_id=?3",
                params![owner, kind, request_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = existing else { return Ok(None) };
        let record = self.direct_operation(owner, &id)?;
        ensure!(
            record.kind == kind && record.request_id == request_id,
            "direct request identity mismatch"
        );
        Ok(Some(record))
    }
    #[cfg(test)]
    pub(crate) fn reserve_direct(
        &mut self,
        owner: &str,
        kind: &str,
        request_id: &str,
        terms: Value,
    ) -> Result<(DirectOperation, bool)> {
        self.reserve_direct_checked(owner, kind, request_id, terms, || Ok(()))
    }
    /// Validate fresh admission after resolving exact retries, before reserving any new work.
    pub(crate) fn reserve_direct_checked(
        &mut self,
        owner: &str,
        kind: &str,
        request_id: &str,
        terms: Value,
        validate_new: impl FnOnce() -> Result<()>,
    ) -> Result<(DirectOperation, bool)> {
        let (record, created, ()) = self.reserve_direct_route(
            owner,
            kind,
            request_id,
            terms,
            DirectRoute::Near,
            |saved| {
                if saved.is_none() {
                    validate_new()?;
                }
                Ok(())
            },
        )?;
        Ok((record, created))
    }
    pub fn reserve_native(
        &mut self,
        owner: &str,
        kind: &str,
        request_id: &str,
        terms: Value,
    ) -> Result<(DirectOperation, bool)> {
        let (record, created, ()) =
            self.reserve_direct_route(owner, kind, request_id, terms, DirectRoute::Native, |_| {
                Ok(())
            })?;
        Ok((record, created))
    }
    /// Resolve matching saved terms before admission and insert only after fresh admission succeeds.
    pub(crate) fn reserve_direct_route<T>(
        &mut self,
        owner: &str,
        kind: &str,
        request_id: &str,
        terms: Value,
        route: DirectRoute,
        admit: impl FnOnce(Option<&DirectOperation>) -> Result<T>,
    ) -> Result<(DirectOperation, bool, T)> {
        if route == DirectRoute::Native {
            native_amount(&terms)?;
        }
        ensure!(
            !owner.is_empty() && !request_id.is_empty(),
            "direct operation owner and request ID are required"
        );
        ensure!(
            matches!(kind, "receive" | "send"),
            "unknown direct operation kind"
        );
        if let Some(record) = self.lookup_direct_request(owner, kind, request_id)? {
            ensure!(
                record.terms == terms && record.route == route,
                "request ID already used with different terms"
            );
            let admission = admit(Some(&record))?;
            return Ok((record, false, admission));
        }
        let admission = admit(None)?;
        let record = DirectOperation {
            id: Uuid::new_v4().to_string(),
            route,
            owner: owner.into(),
            kind: kind.into(),
            request_id: request_id.into(),
            terms,
            authority: None,
            source_error: None,
            source_closure: None,
            first_disclosure_veto: None,
            bound_send_success: false,
            first_receive_success: None,
            address: None,
            quote: None,
            status: None,
            state: if route == DirectRoute::Native {
                "reserved"
            } else {
                "unknown_create"
            }
            .into(),
        };
        let payload = seal(
            &self.key,
            &self.direct_aad(&record.id),
            &serde_json::to_vec(&record)?,
        )?;
        self.db.execute("INSERT INTO direct_operations(id,owner,kind,request_id,payload) VALUES (?1,?2,?3,?4,?5)", params![record.id, owner, kind, request_id, payload])?;
        Ok((record, true, admission))
    }
    fn save_direct(&mut self, record: &DirectOperation) -> Result<()> {
        if self.write_direct(record)? {
            self.treasury_changes.notify_one();
        }
        Ok(())
    }

    fn write_direct(&self, record: &DirectOperation) -> Result<bool> {
        let payload = seal(
            &self.key,
            &self.direct_aad(&record.id),
            &serde_json::to_vec(record)?,
        )?;
        let terminal = matches!(provider_state(record), Some("FAILED" | "REFUNDED"));
        // Legacy column name now indexes receive, direct source, and direct send refund work.
        let observe = if record.kind == "send" {
            self.direct_send_observes(record)?
                || record
                    .first_receive_success
                    .as_ref()
                    .is_some_and(|first| !first.completed)
        } else {
            record.kind == "receive"
                && match record.route {
                    DirectRoute::Near => {
                        record.quote.is_some()
                            && record
                                .first_receive_success
                                .as_ref()
                                .map_or(!terminal, |first| !first.completed)
                    }
                    DirectRoute::Native => record.address.is_some() && record.state != "confirmed",
                }
        };
        self.db.execute(
            "UPDATE direct_operations SET payload=?2,observe_receive=?3 WHERE id=?1",
            params![record.id, payload, observe],
        )?;
        Ok(observe)
    }
    pub fn save_direct_quote(&mut self, id: &str, quote: Value) -> Result<()> {
        let mut record = self.direct_by_id(id)?;
        ensure!(
            record.route == DirectRoute::Near,
            "native operations have no provider quote"
        );
        if let Some(original) = &record.quote {
            ensure!(*original == quote, "direct operation quote is immutable");
            return Ok(());
        }
        ensure!(
            record.address.is_some(),
            "direct address must be persisted before quote"
        );
        record.quote = Some(quote);
        record.state = "pending".into();
        self.save_direct(&record)?;
        self.direct_changes.notify_one();
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn save_direct_status(&mut self, id: &str, status: Value) -> Result<()> {
        let record = self.direct_by_id(id)?;
        self.publish_direct_status(&record, status).map(|_| ())
    }

    fn publish_direct_status(
        &mut self,
        captured: &DirectOperation,
        mut status: Value,
    ) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        let mut record = self.direct_operation(&captured.owner, &captured.id)?;
        ensure!(
            record.route == DirectRoute::Near
                && record.quote.is_some()
                && record.quote == captured.quote,
            "direct provider binding changed"
        );
        let id = &record.id;
        let previously_terminal = provider_terminal(&record);
        let previously_owed_scan = record.first_receive_success.is_some()
            || (record.kind == "receive" && provider_state(&record) == Some("SUCCESS"));
        let previous_veto = record.disclosure_veto();
        let previous_success = record.send_succeeded();
        if record.kind == "send" && record.authority.is_some() {
            self.binding_for_record(&record)?;
        }
        if record.kind == "receive" && record.first_receive_success.is_none() {
            if let Some(mut first) = legacy_receive_success(&record) {
                first.completed = !tx.query_row(
                    "SELECT observe_receive FROM direct_operations WHERE id=?1",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?;
                record.first_receive_success = Some(first);
            } else if status["provider"]["status"] == "SUCCESS" {
                record.first_receive_success = Some(DirectReceiveSuccess {
                    revision: Some(tx.query_row(
                        "SELECT revision FROM snapshots ORDER BY revision DESC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )?),
                    observed_at: status["observed_at"].as_u64(),
                    completed: false,
                });
            }
        }
        if record.kind == "send"
            && record.route == DirectRoute::Near
            && record.first_receive_success.is_none()
            && status["provider"]["status"] == "REFUNDED"
        {
            record.first_receive_success = Some(DirectReceiveSuccess {
                revision: Some(tx.query_row(
                    "SELECT revision FROM snapshots ORDER BY revision DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )?),
                observed_at: status["observed_at"].as_u64(),
                completed: false,
            });
        }
        if let Some(revision) = record
            .first_receive_success
            .as_ref()
            .and_then(|first| first.revision)
        {
            status
                .as_object_mut()
                .context("invalid direct status")?
                .insert("after_snapshot_revision".into(), revision.into());
        }
        record.status = Some(status);
        if record.kind == "send" {
            record.first_disclosure_veto = previous_veto.or_else(|| record.disclosure_veto());
            record.bound_send_success = previous_success || record.send_succeeded();
        }
        let terminal = provider_terminal(&record);
        let observe = self.write_direct(&record)?;
        let resolved = record.send_succeeded()
            && tx.execute(
                "UPDATE outgoing SET state='RESOLVED' WHERE id=?1 AND state='PREPARED'",
                [id],
            )? > 0;
        tx.commit()?;
        if resolved {
            self.note_spendability_changed();
        }
        let newly_owed_scan = !previously_owed_scan && record.first_receive_success.is_some();
        if resolved
            || newly_owed_scan
            || (record.kind == "receive" && terminal != previously_terminal)
        {
            self.treasury_changes.notify_one();
        }
        if observe && previously_terminal && !terminal {
            self.direct_changes.notify_one();
        }
        Ok(terminal)
    }
    #[cfg(test)]
    pub(crate) fn save_native_status(&mut self, id: &str, receipt: Value) -> Result<()> {
        self.record_native_status(id, receipt).map(|_| ())
    }

    pub(crate) fn record_native_status(&mut self, id: &str, receipt: Value) -> Result<bool> {
        let mut record = self.direct_by_id(id)?;
        ensure!(
            record.route == DirectRoute::Native
                && record.kind == "receive"
                && record.address.is_some(),
            "native receive address is unavailable"
        );
        let revision = receipt
            .get("snapshot_revision")
            .and_then(Value::as_i64)
            .context("native receipt snapshot revision is required")?;
        let previous = record
            .status
            .as_ref()
            .and_then(|status| status.get("receipt"));
        if previous
            .and_then(|receipt| receipt.get("snapshot_revision"))
            .and_then(Value::as_i64)
            .is_some_and(|saved| saved > revision)
            || previous == Some(&receipt)
        {
            return Ok(record.state == "confirmed");
        }
        let was_confirmed = record.state == "confirmed";
        let confirmed = receipt
            .get("confirmed_zatoshis")
            .and_then(Value::as_u64)
            .context("invalid native receipt")?;
        record.state = if confirmed >= native_amount(&record.terms)? {
            "confirmed"
        } else {
            "pending"
        }
        .into();
        record.status = Some(serde_json::json!({"receipt":receipt}));
        self.save_direct(&record)?;
        if was_confirmed && record.state == "pending" {
            self.direct_changes.notify_one();
        }
        Ok(record.state == "confirmed")
    }
    pub(crate) fn native_receive_binding(&self, id: &str) -> Result<String> {
        let record = self.direct_by_id(id)?;
        ensure!(
            record.route == DirectRoute::Native && record.kind == "receive",
            "operation is not a native receive"
        );
        record
            .address
            .context("native receive address is unavailable")
    }
    pub(crate) fn supported_receive(&self, record: &DirectOperation) -> bool {
        let Some(address) = record.address.as_deref() else {
            return false;
        };
        crate::treasury::native_recipient(&self.network().chain(), address).is_ok()
            && (record.route == DirectRoute::Native
                || record
                    .quote
                    .as_ref()
                    .and_then(|quote| quote["request"]["recipient"].as_str())
                    == Some(address))
    }
    pub(crate) fn supports_status_details(&self, record: &DirectOperation) -> bool {
        if record.kind == "receive" {
            return self.supported_receive(record);
        }
        if record.kind == "send" && record.authority.is_some() {
            return self.binding_for_record(record).is_ok();
        }
        let chain = self.network().chain();
        match record.route {
            DirectRoute::Near => record.address.as_deref().is_none_or(|address| {
                crate::rotation::near::require_shielded_refund(&chain, address).is_ok()
            }),
            DirectRoute::Native => record.terms["recipient"]
                .as_str()
                .is_none_or(|address| crate::treasury::native_recipient(&chain, address).is_ok()),
        }
    }

    pub(crate) fn direct_provider_capture(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<(DirectOperation, crate::network::IsolationId)> {
        let record = self.direct_operation(owner, id)?;
        ensure!(
            record.route == DirectRoute::Near
                && record.quote.is_some()
                && self.supports_status_details(&record),
            "saved swap has no supported provider binding"
        );
        Ok((
            record,
            crate::network::IsolationId::direct_swap(self.id(), id),
        ))
    }

    /// Repair the existing observation index from exact journal rows on watcher startup.
    pub(crate) fn restore_direct_observer_demand(&self) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let ids = {
            let mut statement = tx.prepare(
                "SELECT d.id FROM direct_operations d WHERE d.kind='send' AND d.observe_receive=0
                 AND (EXISTS(SELECT 1 FROM outgoing x WHERE x.id=d.id)
                    OR EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=d.id))",
            )?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for id in ids {
            let Some(record) = self.direct_inventory_record(&id)? else {
                continue;
            };
            if record.route == DirectRoute::Near
                && record.source_closure.is_some()
                && self.direct_send_observes(&record)?
                && self.direct_inventory_binding(&record).is_some()
            {
                tx.execute(
                    "UPDATE direct_operations SET observe_receive=1 WHERE id=?1",
                    [&id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Exact remote operations still awaiting a provider outcome, or native receipt.
    pub fn direct_pending(&self) -> Result<Vec<DirectOperation>> {
        let mut statement = self
            .db
            .prepare(
                "SELECT id,1 FROM direct_operations WHERE observe_receive=1
                 UNION SELECT d.id,d.observe_receive=1 OR EXISTS(
                     SELECT 1 FROM treasury_operations t
                     WHERE t.id=x.id AND t.submission='PREPARED' AND t.attempts=0)
                 FROM outgoing x INDEXED BY outgoing_pending
                 CROSS JOIN direct_operations d ON d.id=x.id WHERE x.state='PREPARED' AND d.kind='send'",
            )?;
        let mut records = Vec::new();
        for entry in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })? {
            let (id, observes_or_awaits_first_broadcast) = entry?;
            let Some(record) = self.direct_inventory_record(&id)? else {
                continue;
            };
            if !observes_or_awaits_first_broadcast && record.route == DirectRoute::Native {
                continue;
            }
            if record.kind == "receive" && !self.supported_receive(&record) {
                continue;
            }
            if record.kind == "send" && record.authority.is_some() {
                if self.direct_send_observes(&record)?
                    && self.direct_inventory_binding(&record).is_some()
                {
                    records.push(record);
                }
                continue;
            }
            if (record.route == DirectRoute::Native
                && record.kind == "receive"
                && record.state != "confirmed")
                || (record.route == DirectRoute::Near
                    && record.quote.is_some()
                    && !matches!(
                        provider_state(&record),
                        Some("SUCCESS" | "FAILED" | "REFUNDED")
                    ))
            {
                records.push(record);
            }
        }
        Ok(records)
    }
    pub(super) fn direct_receive_needed(&self, foreign_observer: bool) -> Result<bool> {
        let sync = self.treasury_sync_state()?.sync;
        let ready = sync.as_ref().filter(|sync| sync.phase == SyncPhase::Ready);
        let mut statement = self.db.prepare(
            "SELECT id FROM direct_operations WHERE observe_receive=1 AND kind IN ('receive','send')",
        )?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut needed = false;
        for id in ids {
            let Some(record) = self.direct_inventory_record(&id)? else {
                continue;
            };
            if record.kind == "send" {
                if let Some(first) = record.first_receive_success.clone() {
                    if first.completed {
                        continue;
                    }
                    if ready.is_some_and(|scan| first.completed_by(scan)) {
                        if let Err(error) = self.clear_completed_receive(record, first)
                            && !database_busy(&error)
                        {
                            return Err(error);
                        }
                    } else {
                        needed = true;
                    }
                }
                continue;
            }
            if !self.supported_receive(&record) {
                continue;
            }
            if record.route == DirectRoute::Native {
                needed |= record.state != "confirmed";
                continue;
            }
            let first = record
                .first_receive_success
                .clone()
                .or_else(|| legacy_receive_success(&record));
            match first {
                Some(first) if first.completed => {}
                Some(first) if ready.is_some_and(|scan| first.completed_by(scan)) => {
                    if let Err(error) = self.clear_completed_receive(record, first)
                        && !database_busy(&error)
                    {
                        return Err(error);
                    }
                }
                Some(_) => needed = true,
                None => needed |= foreign_observer && !provider_terminal(&record),
            }
        }
        Ok(needed)
    }
    fn clear_completed_receive(
        &self,
        mut record: DirectOperation,
        mut first: DirectReceiveSuccess,
    ) -> Result<()> {
        first.completed = true;
        record.first_receive_success = Some(first);
        self.write_direct(&record)?;
        Ok(())
    }
    pub(crate) fn direct_address(&self, id: &str) -> Result<Option<String>> {
        Ok(self.direct_by_id(id)?.address)
    }
    pub(crate) fn save_direct_address(
        &mut self,
        id: &str,
        address: &str,
        expected: i64,
        snapshot: &[u8],
    ) -> Result<i64> {
        let mut record = self.direct_by_id(id)?;
        ensure!(record.address.is_none(), "direct address is immutable");
        record.address = Some(address.into());
        let native_receive = record.route == DirectRoute::Native && record.kind == "receive";
        if native_receive {
            record.state = "pending".into();
        }
        let payload = seal(
            &self.key,
            &self.direct_aad(id),
            &serde_json::to_vec(&record)?,
        )?;
        let revision = self.save_bound_snapshot(
            expected,
            snapshot,
            None,
            None,
            Some((id, payload, native_receive)),
        )?;
        if native_receive {
            self.treasury_changes.notify_one();
            self.direct_changes.notify_one();
        }
        Ok(revision)
    }
}

fn native_amount(terms: &Value) -> Result<u64> {
    let amount: u64 = terms
        .get("amount")
        .and_then(Value::as_str)
        .context("native amount is required")?
        .parse()
        .context("invalid native amount")?;
    ensure!(amount > 0, "native amount must be positive");
    zcash_protocol::value::Zatoshis::from_u64(amount)
        .context("native amount exceeds SDK monetary range")?;
    Ok(amount)
}

impl DirectReceiveSuccess {
    fn completed_by(&self, scan: &SyncObservation) -> bool {
        match self.revision {
            Some(revision) => scan
                .started_snapshot_revision
                .is_some_and(|start| start > revision),
            None => self
                .observed_at
                .zip(scan.checked_at)
                .is_some_and(|(seen, scanned)| scanned > seen),
        }
    }
}

fn legacy_receive_success(record: &DirectOperation) -> Option<DirectReceiveSuccess> {
    let status = record.status.as_ref()?;
    (provider_state(record) == Some("SUCCESS")).then(|| DirectReceiveSuccess {
        revision: status["after_snapshot_revision"].as_i64(),
        observed_at: status["observed_at"].as_u64(),
        completed: false,
    })
}

fn provider_terminal(record: &DirectOperation) -> bool {
    matches!(
        provider_state(record),
        Some("SUCCESS" | "FAILED" | "REFUNDED")
    )
}

fn provider_state(record: &DirectOperation) -> Option<&str> {
    record
        .status
        .as_ref()?
        .get("provider")?
        .get("status")?
        .as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::store::test_support::fixture;
    use serde_json::json;
    #[tokio::test]
    async fn concurrent_requests_reserve_one_original_and_reject_changed_terms() {
        let (_dir, store) = fixture(b"initial");
        let (handle, worker) = StoreHandle::spawn(store);
        let left = handle.call(|s| {
            s.reserve_direct(
                "owner",
                "receive",
                "same",
                json!({"amount":"123456789012345678901234567890"}),
            )
        });
        let right = handle.call(|s| {
            s.reserve_direct(
                "owner",
                "receive",
                "same",
                json!({"amount":"123456789012345678901234567890"}),
            )
        });
        let (left, right) = tokio::join!(left, right);
        let (left, fresh_left) = left.unwrap();
        let (right, fresh_right) = right.unwrap();
        assert_eq!(left, right);
        assert_ne!(fresh_left, fresh_right);
        assert_eq!(left.state, "unknown_create");
        assert!(
            handle
                .call(|s| s.reserve_direct("owner", "receive", "same", json!({"amount":"2"})))
                .await
                .is_err()
        );
        let id = left.id;
        assert!(
            handle
                .call(move |s| s.direct_operation("other", &id))
                .await
                .is_err()
        );
        drop(handle);
        worker.await.unwrap();
    }
    #[tokio::test]
    async fn quote_commit_wakes_its_owner_after_lost_store_ack_without_consuming_treasury_event() {
        use futures_util::FutureExt;
        let (_dir, mut store) = fixture(b"initial");
        let (op, _) = store
            .reserve_direct("owner", "receive", "lost-ack", json!({}))
            .unwrap();
        store
            .save_direct_address(&op.id, "shielded", 1, b"address")
            .unwrap();
        let (handle, worker) = StoreHandle::spawn(store);
        let direct = handle.direct_changes();
        let treasury = handle.treasury_changes();
        let accepted = handle.clone();
        let id = op.id.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let caller = tokio::spawn(async move {
            accepted
                .call(move |s| {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                    s.save_direct_quote(&id, json!({"deposit":"foreign"}))
                })
                .await
        });
        started.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        let id = op.id;
        handle
            .call(move |s| {
                assert!(s.direct_operation("owner", &id)?.quote.is_some());
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            direct.notified().now_or_never().is_some(),
            "durable quote publication survives reply loss"
        );
        assert!(
            treasury.notified().now_or_never().is_some(),
            "direct owner cannot steal the treasury observation wakeup"
        );
        assert!(direct.notified().now_or_never().is_none());
        drop(handle);
        worker.await.unwrap();
    }
    #[test]
    fn address_snapshot_commit_is_atomic_encrypted_and_survives_restart() {
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let address = crate::rotation::near::test_shielded_refund(&store.network().chain());
        let (op, _) = store
            .reserve_direct(
                "owner",
                "receive",
                "invoice",
                json!({"secret_terms":"payer-refund"}),
            )
            .unwrap();
        assert!(
            store
                .save_direct_address(&op.id, &address, 0, b"new")
                .is_err()
        );
        assert_eq!(store.snapshot().unwrap().0, 1);
        assert!(store.direct_address(&op.id).unwrap().is_none());
        store
            .save_direct_address(&op.id, &address, 1, b"new")
            .unwrap();
        store
            .save_direct_quote(
                &op.id,
                json!({"depositAddress":"foreign","request":{"recipient":address}}),
            )
            .unwrap();
        assert!(store.treasury_observation_needed(&[]).unwrap());
        let encrypted: Vec<u8> = store
            .db
            .query_row("SELECT payload FROM direct_operations", [], |r| r.get(0))
            .unwrap();
        assert!(
            !encrypted
                .windows(b"payer-refund".len())
                .any(|v| v == b"payer-refund")
        );
        assert_eq!(store.snapshot().unwrap().1.as_slice(), b"new");
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert_eq!(
            store
                .direct_operation("owner", &op.id)
                .unwrap()
                .address
                .as_deref(),
            Some(address.as_str())
        );
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"REFUNDED"},"observed_at":1}),
            )
            .unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.treasury_observation_needed(&[]).unwrap());
        assert!(store.funding_jobs().unwrap().is_empty());
        assert!(!store.status().unwrap().outgoing_pending);
    }
    fn sync_observation(phase: SyncPhase) -> SyncObservation {
        SyncObservation {
            phase,
            last_error: None,
            snapshot_revision: 0,
            started_snapshot_revision: Some(3),
            checked_at: Some(100),
            checkpoint_at: 100,
            scanned_blocks: 1,
            target_height: Some(1),
            height: Some(1),
            observed_tip_height: Some(1),
            confirmations: 1,
            confirmed_pool_balances_zatoshis: None,
            confirmed_shielded_zatoshis: 0,
            spendable_shielded_zatoshis: 0,
        }
    }
    #[test]
    fn receive_success_requires_a_completed_later_snapshot_even_with_same_second_timestamps() {
        let (dir, mut store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        let (op, _) = store
            .reserve_direct("owner", "receive", "same-second", json!({"amount":"1"}))
            .unwrap();
        let address = crate::rotation::near::test_shielded_refund(&store.network().chain());
        store
            .save_direct_address(&op.id, &address, 1, b"address")
            .unwrap();
        store
            .save_direct_quote(
                &op.id,
                json!({"deposit":"foreign","request":{"recipient":address}}),
            )
            .unwrap();
        assert!(store.direct_receive_needed(true).unwrap());
        assert!(!store.direct_receive_needed(false).unwrap());
        let before = store
            .save_sync_snapshot(
                2,
                b"pre-success scan",
                Some(sync_observation(SyncPhase::Ready)),
            )
            .unwrap();
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"SUCCESS"},"observed_at":100}),
            )
            .unwrap();
        assert_eq!(
            store
                .direct_operation("owner", &op.id)
                .unwrap()
                .status
                .unwrap()["after_snapshot_revision"],
            before
        );
        assert!(
            store.direct_receive_needed(false).unwrap(),
            "same-second earlier scan cannot finish receive observation"
        );
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"REFUNDED"},"observed_at":101}),
            )
            .unwrap();
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert!(store.direct_receive_needed(false).unwrap());
        let old_completion = store
            .save_sync_snapshot(
                before,
                b"old scan finishes after success",
                Some(sync_observation(SyncPhase::Ready)),
            )
            .unwrap();
        assert!(
            store.direct_receive_needed(true).unwrap(),
            "a later final checkpoint cannot renew an earlier scan start"
        );
        let mut newer_scan = sync_observation(SyncPhase::Syncing);
        newer_scan.started_snapshot_revision = Some(old_completion + 1);
        let checkpoint = store
            .save_sync_snapshot(old_completion, b"progress", Some(newer_scan.clone()))
            .unwrap();
        assert!(
            store.direct_receive_needed(true).unwrap(),
            "progress is not scan completion"
        );
        newer_scan.phase = SyncPhase::Failed;
        let failed = store
            .save_sync_snapshot(checkpoint, b"failed", Some(newer_scan.clone()))
            .unwrap();
        assert!(
            store.direct_receive_needed(true).unwrap(),
            "failed scan is not completion"
        );
        newer_scan.phase = SyncPhase::Ready;
        store
            .save_sync_snapshot(failed, b"post-success completed", Some(newer_scan))
            .unwrap();
        assert!(!store.direct_receive_needed(true).unwrap());
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"SUCCESS"},"observed_at":102}),
            )
            .unwrap();
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"REFUNDED"},"observed_at":103}),
            )
            .unwrap();
        drop(store);
        let store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        assert!(!store.direct_receive_needed(true).unwrap());
        assert_eq!(
            store
                .direct_operation("owner", &op.id)
                .unwrap()
                .status
                .unwrap()["after_snapshot_revision"],
            before
        );
    }
    #[test]
    fn historical_sync_observation_decodes_without_scan_start_revision() {
        let mut old = serde_json::to_value(sync_observation(SyncPhase::Ready)).unwrap();
        old.as_object_mut()
            .unwrap()
            .remove("started_snapshot_revision");
        let decoded: SyncObservation = serde_json::from_value(old).unwrap();
        assert_eq!(decoded.started_snapshot_revision, None);
        assert_eq!(decoded.checked_at, Some(100));
    }
    #[test]
    fn encrypted_owner_binding_rejects_a_substituted_lookup_owner() {
        let (_dir, mut store) = fixture(b"initial");
        let (op, _) = store
            .reserve_direct("owner", "receive", "bound", json!({"amount":"1"}))
            .unwrap();
        store
            .db
            .execute(
                "UPDATE direct_operations SET owner='other' WHERE id=?1",
                [&op.id],
            )
            .unwrap();
        assert!(store.direct_operation("other", &op.id).is_err());
    }
    #[test]
    fn direct_owner_inspection_is_read_only_compatible_and_checks_treasury_identity() {
        let missing = tempfile::tempdir().unwrap();
        let state = missing.path().join("absent");
        assert!(
            direct_operation_owners(&state, Some("unknown"))
                .unwrap()
                .is_empty()
        );
        assert!(!state.exists());
        let (dir, mut store) = fixture(b"initial");
        let state = dir.path().join("state");
        let id = store.id().to_owned();
        store
            .reserve_direct("owner-a", "receive", "a", json!({}))
            .unwrap();
        store
            .reserve_direct("owner-a", "receive", "b", json!({}))
            .unwrap();
        store
            .reserve_direct("owner-b", "receive", "c", json!({}))
            .unwrap();
        assert_eq!(
            direct_operation_owners(&state, Some(&id)).unwrap(),
            ["owner-a".to_owned(), "owner-b".to_owned()].into()
        );
        assert!(direct_operation_owners(&state, Some("different-treasury")).is_err());
        store
            .db
            .execute_batch("DROP TABLE direct_operations")
            .unwrap();
        assert!(
            direct_operation_owners(&state, Some(&id))
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='direct_operations')",
                    [],
                    |row| row.get::<_, bool>(0)
                )
                .unwrap()
        );
        assert!(direct_operation_owners(&state, Some("different-treasury")).is_err());
    }
    #[test]
    fn foreign_invoice_with_legacy_address_is_retained_without_observation() {
        let (_dir, mut store) = fixture(b"initial");
        let (invoice, _) = store
            .reserve_direct("owner", "receive", "old-foreign", json!({"amount":"1"}))
            .unwrap();
        let address = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        store
            .save_direct_address(&invoice.id, address, 1, b"address")
            .unwrap();
        store
            .save_direct_quote(
                &invoice.id,
                json!({"deposit":"foreign","request":{"recipient":address}}),
            )
            .unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.direct_receive_needed(true).unwrap());
        assert_eq!(
            store
                .direct_operation("owner", &invoice.id)
                .unwrap()
                .address
                .as_deref(),
            Some(address)
        );
    }

    #[test]
    fn saved_transparent_native_receive_does_not_create_observation_demand() {
        let (_dir, mut store) = fixture(b"initial");
        let (record, _) = store
            .reserve_native("owner", "receive", "old", json!({"amount":"1"}))
            .unwrap();
        let address = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        store
            .save_direct_address(&record.id, address, 1, b"address")
            .unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.direct_receive_needed(true).unwrap());
        assert_eq!(
            store.direct_address(&record.id).unwrap().as_deref(),
            Some(address)
        );
    }

    #[test]
    fn native_reservation_address_and_partial_receipt_are_durable_without_provider_quotes() {
        let (dir, mut store) = fixture(b"initial");
        let id = store.id().to_owned();
        let terms = json!({"amount":"40000"});
        let (reserved, fresh) = store
            .reserve_native("owner", "receive", "native", terms.clone())
            .unwrap();
        assert!(fresh);
        assert_eq!(reserved.state, "reserved");
        assert!(store.direct_pending().unwrap().is_empty());
        drop(store);
        let mut store =
            Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
        let (resumed, fresh) = store
            .reserve_native("owner", "receive", "native", terms.clone())
            .unwrap();
        assert!(!fresh);
        assert_eq!(reserved, resumed);
        assert!(
            store
                .reserve_direct("owner", "receive", "native", terms)
                .is_err()
        );
        let address = crate::rotation::near::test_shielded_refund(&store.network().chain());
        store
            .save_direct_address(&reserved.id, &address, 1, b"native-address")
            .unwrap();
        assert_eq!(store.native_receive_binding(&reserved.id).unwrap(), address);
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        assert!(store.treasury_observation_needed(&[]).unwrap());
        assert!(store.save_direct_quote(&reserved.id, json!({})).is_err());
        store
            .save_native_status(
                &reserved.id,
                json!({"confirmed_zatoshis":20000,"spendable_zatoshis":20000,"snapshot_revision":2}),
            )
            .unwrap();
        assert_eq!(
            store.direct_operation("owner", &reserved.id).unwrap().state,
            "pending"
        );
        assert_eq!(store.direct_pending().unwrap().len(), 1);
        store
            .save_native_status(
                &reserved.id,
                json!({"confirmed_zatoshis":50000,"spendable_zatoshis":0,"snapshot_revision":3}),
            )
            .unwrap();
        assert_eq!(
            store.direct_operation("owner", &reserved.id).unwrap().state,
            "confirmed"
        );
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.treasury_observation_needed(&[]).unwrap());
        assert!(store.funding_jobs().unwrap().is_empty());
    }
    #[test]
    fn native_receipt_publication_preserves_newer_sdk_facts_and_reopens_reorg_demand() {
        use futures_util::FutureExt;
        let (_dir, mut store) = fixture(b"initial");
        let (op, _) = store
            .reserve_native("owner", "receive", "ordered", json!({"amount":"40000"}))
            .unwrap();
        let address = crate::rotation::near::test_shielded_refund(&store.network().chain());
        store
            .save_direct_address(&op.id, &address, 1, b"address")
            .unwrap();
        let partial = json!({"confirmed_zatoshis":20000,"snapshot_revision":4});
        store.save_native_status(&op.id, partial.clone()).unwrap();
        store
            .save_native_status(
                &op.id,
                json!({"confirmed_zatoshis":50000,"snapshot_revision":3}),
            )
            .unwrap();
        assert_eq!(
            store
                .direct_operation("owner", &op.id)
                .unwrap()
                .status
                .unwrap()["receipt"],
            partial
        );
        let paid = json!({"confirmed_zatoshis":50000,"snapshot_revision":5});
        store.save_native_status(&op.id, paid.clone()).unwrap();
        store.save_native_status(&op.id, partial).unwrap();
        let record = store.direct_operation("owner", &op.id).unwrap();
        assert_eq!(record.status.unwrap()["receipt"], paid);
        assert_eq!(record.state, "confirmed");
        let _ = store.direct_changes.notified().now_or_never();
        let _ = store.treasury_changes.notified().now_or_never();
        store
            .save_native_status(
                &op.id,
                json!({"confirmed_zatoshis":0,"snapshot_revision":6}),
            )
            .unwrap();
        assert_eq!(
            store.direct_operation("owner", &op.id).unwrap().state,
            "pending"
        );
        assert!(store.direct_receive_needed(true).unwrap());
        assert!(store.direct_changes.notified().now_or_never().is_some());
        assert!(store.treasury_changes.notified().now_or_never().is_some());
    }
    #[test]
    fn corrupt_direct_payload_cannot_stop_valid_sibling_observation_or_release_its_record() {
        let (_dir, mut store) = fixture(b"initial");
        let (bad, _) = store
            .reserve_native("owner", "receive", "corrupt", json!({"amount":"1"}))
            .unwrap();
        store
            .save_direct_address(&bad.id, "bad-address", 1, b"bad-address")
            .unwrap();
        let (valid, _) = store
            .reserve_native("owner", "receive", "valid", json!({"amount":"1"}))
            .unwrap();
        let address = crate::rotation::near::test_shielded_refund(&store.network().chain());
        store
            .save_direct_address(&valid.id, &address, 2, b"valid-address")
            .unwrap();
        store
            .db
            .execute(
                "UPDATE direct_operations SET payload=X'0102' WHERE id=?1",
                [&bad.id],
            )
            .unwrap();
        let revision = store.snapshot().unwrap().0;
        assert_eq!(
            store
                .direct_pending()
                .unwrap()
                .iter()
                .map(|record| &record.id)
                .collect::<Vec<_>>(),
            vec![&valid.id]
        );
        assert!(store.direct_receive_needed(true).unwrap());
        assert!(store.treasury_observation_needed(&[]).unwrap());
        assert!(
            store
                .direct_operation("owner", &bad.id)
                .unwrap_err()
                .is::<DirectDecodeFailure>()
        );
        store
            .save_native_status(
                &valid.id,
                json!({"confirmed_zatoshis":1,"snapshot_revision":revision}),
            )
            .unwrap();
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.direct_receive_needed(true).unwrap());
        assert!(!store.treasury_observation_needed(&[]).unwrap());
        let (payload, observe): (Vec<u8>, bool) = store
            .db
            .query_row(
                "SELECT payload,observe_receive FROM direct_operations WHERE id=?1",
                [&bad.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(payload, vec![1, 2]);
        assert!(observe);
        assert_eq!(store.snapshot().unwrap().0, revision);
        assert!(store.funding_jobs().unwrap().is_empty());
        assert!(!store.status().unwrap().outgoing_pending);
    }
    #[test]
    fn indexed_requests_must_match_saved_identity() -> Result<()> {
        for (kind, request) in [("send", "first"), ("receive", "other")] {
            let (_dir, mut store) = fixture(b"initial");
            let terms = json!({"amount":"1"});
            let (original, _) = store.reserve_native("owner", "receive", "first", terms.clone())?;
            store.db.execute(
                "UPDATE direct_operations SET kind=?1,request_id=?2 WHERE id=?3",
                params![kind, request, original.id],
            )?;
            let before = store.db.total_changes();
            assert!(store.direct_request("owner", kind, request).is_err());
            assert!(store.reserve_native("owner", kind, request, terms).is_err());
            assert_eq!(before, store.db.total_changes());
            assert_eq!(
                store.direct_operation("owner", &original.id)?.request_id,
                "first"
            );
        }
        Ok(())
    }
    #[test]
    fn caller_request_lookup_is_scoped_to_owner_and_operation_kind() {
        let (_dir, mut store) = fixture(b"initial");
        let (receive, _) = store
            .reserve_native("owner", "receive", "same", json!({"amount":"1"}))
            .unwrap();
        let (send, _) = store
            .reserve_native("owner", "send", "same", json!({"amount":"1"}))
            .unwrap();
        let (other, _) = store
            .reserve_native("other", "receive", "same", json!({"amount":"2"}))
            .unwrap();
        assert_eq!(
            store.direct_request("owner", "receive", "same").unwrap().id,
            receive.id
        );
        assert_eq!(
            store.direct_request("owner", "send", "same").unwrap().id,
            send.id
        );
        assert_eq!(
            store.direct_request("other", "receive", "same").unwrap().id,
            other.id
        );
        assert!(store.direct_request("unknown", "receive", "same").is_err());
        assert!(store.direct_request("other", "send", "same").is_err());
    }
    #[test]
    fn old_direct_records_default_to_near_and_native_amounts_are_sdk_bounded() {
        let (_dir, mut store) = fixture(b"initial");
        let (operation, _) = store
            .reserve_direct("owner", "receive", "legacy", json!({}))
            .unwrap();
        let mut historical = serde_json::to_value(operation).unwrap();
        historical.as_object_mut().unwrap().remove("route");
        let decoded: DirectOperation = serde_json::from_value(historical).unwrap();
        assert_eq!(decoded.route, DirectRoute::Near);
        for amount in ["0", "2100000000000001", "18446744073709551616", "-1"] {
            assert!(
                store
                    .reserve_native("owner", "receive", amount, json!({"amount":amount}))
                    .is_err()
            );
        }
    }
    #[test]
    fn old_schema23_without_extension_opens_and_backups_preserve_records() {
        let (dir, store) = fixture(b"initial");
        let treasury = store.id().to_owned();
        store
            .db
            .execute_batch("DROP TABLE direct_operations")
            .unwrap();
        drop(store);
        let mut store = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )
        .unwrap();
        let (op, _) = store
            .reserve_direct("owner", "receive", "restored", json!({"amount":"1"}))
            .unwrap();
        let backup = dir.path().join("backup");
        store.backup(&backup).unwrap();
        drop(store);
        let restored = Store::open(&backup, &backup.join("key"), &treasury).unwrap();
        assert_eq!(restored.direct_operation("owner", &op.id).unwrap(), op);
    }

    #[test]
    fn refunded_direct_near_send_requests_one_completed_scan_without_reentering_pending() {
        let (_dir, mut store) = fixture(b"initial");
        let (op, _) = store
            .reserve_direct("owner", "send", "refunded-send", json!({"amount":"1"}))
            .unwrap();
        let refund = crate::rotation::near::test_shielded_refund(&store.network().chain());
        store
            .save_direct_address(&op.id, &refund, 1, b"refund-address")
            .unwrap();
        store
            .save_direct_quote(&op.id, json!({"depositAddress":"t1deposit"}))
            .unwrap();
        store
            .save_direct_status(
                &op.id,
                json!({"provider":{"status":"REFUNDED"},"observed_at":100}),
            )
            .unwrap();
        assert!(store.direct_receive_needed(false).unwrap());
        assert!(store.direct_pending().unwrap().is_empty());
        assert!(!store.direct_source_needed().unwrap());

        let revision = store.snapshot().unwrap().0;
        let next = revision + 1;
        store
            .save_sync_snapshot(
                revision,
                b"synced",
                Some(SyncObservation {
                    phase: SyncPhase::Ready,
                    last_error: None,
                    snapshot_revision: next,
                    started_snapshot_revision: Some(next),
                    checked_at: Some(120),
                    checkpoint_at: 120,
                    scanned_blocks: 1,
                    target_height: Some(10),
                    height: Some(10),
                    observed_tip_height: Some(10),
                    confirmations: 1,
                    confirmed_pool_balances_zatoshis: None,
                    confirmed_shielded_zatoshis: 0,
                    spendable_shielded_zatoshis: 0,
                }),
            )
            .unwrap();
        assert!(!store.direct_receive_needed(false).unwrap());
    }
}
