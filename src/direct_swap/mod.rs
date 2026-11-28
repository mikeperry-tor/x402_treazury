//! First-party deposit-funded swaps. Provider settlement and SDK funds are separate facts.
mod receive;
#[cfg(test)]
mod receive_tests;
mod refresh;
pub(crate) mod route;
mod send;
#[cfg(test)]
mod tests;

use crate::rotation::{
    config::FundingConfig,
    near::NearClient,
    store::{DirectRoute, StoreHandle, direct_swap::DirectOperation},
};
use crate::treasury::actor::TreasuryHandle;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub receive: bool,
    #[serde(default)]
    pub send: bool,
    #[serde(default)]
    pub max_send_zec: Option<String>,
}
const STATUS: &str = "x402_treazury_swap_status";
const ASSETS: &str = "x402_treazury_swap_assets";
const RECEIVE: &str = "x402_treazury_payment_request_create";
const PREVIEW: &str = "x402_treazury_swap_preview";
const SEND: &str = "x402_treazury_swap_send";

impl Config {
    pub(crate) fn allows_tool(&self, name: &str) -> bool {
        match name {
            STATUS => true,
            ASSETS => self.enabled(),
            RECEIVE => self.receive,
            PREVIEW | SEND => self.send,
            _ => false,
        }
    }
    pub(crate) fn max_debit_zatoshis(&self) -> Result<Option<u64>> {
        match self.max_send_zec.as_deref() {
            None | Some("none") => Ok(None),
            Some(value) => Ok(Some(u64::try_from(
                crate::rotation::config::zatoshis_allow_zero(value)?,
            )?)),
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        self.max_debit_zatoshis().map(|_| ())
    }
    pub fn enabled(&self) -> bool {
        self.receive || self.send
    }
}

#[derive(Clone)]
pub struct Service {
    store: StoreHandle,
    backend: Option<Arc<Backend>>,
    wake: Arc<tokio::sync::Notify>,
    provider_refresh: Arc<refresh::ProviderRefresh>,
}

#[derive(Clone)]
struct Backend {
    treasury: TreasuryHandle,
    near: Option<NearSource>,
    poll_seconds: u64,
}
#[derive(Clone)]
struct NearSource {
    client: NearClient,
    funding: FundingConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    operation_id: Option<String>,
    request_id: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    refresh_provider: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assets {
    query: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub fn definitions(config: &Config) -> Vec<rmcp::model::Tool> {
    definitions_for(config, true)
}

fn definitions_for(config: &Config, foreign: bool) -> Vec<rmcp::model::Tool> {
    let text = |description: &str| json!({"type":"string","minLength":1,"description":description});
    let mut specs = vec![(
        STATUS,
        "Inspect a saved Zcash send or receive request, delivery and receipt evidence, and payment instructions. Use refresh_provider for the latest foreign swap outcome and any matching ZEC refund receipt. Recover a lost response using kind and request_id.",
        json!({"operation_id":text("Saved operation ID; omit when using kind and request_id."),"kind":{"type":"string","enum":["receive","send"],"description":"Operation kind when looking up request_id."},"request_id":text("Original caller request ID; requires kind and no operation_id."),"refresh_provider":{"type":"boolean","default":false,"description":"Check NEAR for this foreign swap and inspect the saved ZEC refund receiver when available."}}),
        vec![],
    )];
    if config.allows_tool(ASSETS) {
        specs.push((ASSETS, if foreign { "Search native Ironwood Zcash (ZEC) and supported foreign assets by symbol, chain, asset ID or available names. Case-insensitive literal matches rank before BM25 keyword matches; token support does not guarantee liquidity." } else { "Search the native Ironwood Zcash (ZEC) asset by symbol, chain, asset ID, or name. This listener serves native ZEC." }, json!({"query":text("Symbol, chain, asset ID or available name keywords; separate words with spaces."),"offset":{"type":"integer","minimum":0,"description":"Result offset; keep the same query."},"limit":{"type":"integer","minimum":1,"default":25,"description":"Number of assets to return."}}), vec![]));
    }
    let asset_fields = || {
        if foreign {
            json!({
                "asset_id": text("Full asset ID from swap_assets."),
                "chain": text("Exact blockchain from swap_assets."),
                "amount": text("Positive atomic amount as decimal digits. Native ZEC uses zatoshis."),
            })
        } else {
            json!({
                "asset_id": {"type":"string","const":route::ZEC},
                "chain": {"type":"string","const":"zec"},
                "amount": text("Positive amount in zatoshis as decimal digits."),
            })
        }
    };
    if config.allows_tool(RECEIVE) {
        let mut properties = asset_fields();
        properties["request_id"] = text("Unique caller request ID for these exact terms.");
        if foreign {
            properties["refund_address"] = text(
                "Required for foreign assets: payer-owned source-chain refund address. Omit for native ZEC; destination tags are unsupported.",
            );
            properties["refund_after_seconds"] = json!({
                "type":"integer","minimum":1,"default":7200,
                "description":"Foreign only: request refund handling after this many seconds (default two hours, not a NEAR maximum or refund-completion guarantee). Status shows actual deposit-address expiry separately."
            });
        }
        specs.push((
            RECEIVE,
            if foreign { "Receive native Ironwood Zcash (ZEC) or foreign assets into this treasury. Native ZEC gets a fresh shielded address per new request_id, without NEAR. Tell foreign payers to send the exact atomic amount once, paying network fees separately and including the required memo; a different amount can fail or refund. Swap receive addresses must never be reused: another payment requires a new request_id and fresh quote/address. Native ZEC addresses may be reused. Identical retries retrieve the original request only." } else { "Receive native Ironwood Zcash (ZEC) at a fresh shielded address. Identical request_id retries retrieve the original request. Native addresses may be reused." },
            properties,
            vec!["asset_id", "chain", "amount", "request_id"],
        ));
    }
    if config.allows_tool(SEND) {
        let mut properties = asset_fields();
        properties["recipient"] = text(
            "Destination address; native ZEC requires an Ironwood-capable unified address without a transparent receiver. Memos and destination tags are unsupported.",
        );
        let mut required = vec!["asset_id", "chain", "amount", "recipient"];
        specs.push((
            PREVIEW,
            if foreign { "Preview a native Ironwood Zcash (ZEC) payment or an exact-output foreign swap. Creates no payment authority. Report whether the payment fits the smaller of the optional send limit and spendable ZEC balance, including estimated network fees. Foreign fees estimate a standard NEAR deposit output; actual fees are checked during preparation." } else { "Preview a native Ironwood Zcash (ZEC) payment. Shows estimated network fees and whether the total fits the spendable balance and configured send limit. Creates no payment authority." },
            properties.clone(),
            required.clone(),
        ));
        properties["request_id"] = text(
            "Unique caller request ID for these exact terms; reuse only for identical retries.",
        );
        required.push("request_id");
        specs.push((
            SEND,
            if foreign { "Send native Ironwood Zcash or swap treasury ZEC for an exact foreign amount. Accepted work continues after disconnect. Identical request_id retries return the original operation; inspect swap_status for settlement." } else { "Send native Ironwood Zcash (ZEC) to a shielded address. Accepted work continues after disconnect. Identical request_id retries return the original operation. Inspect x402_treazury_swap_status for settlement." },
            properties,
            required,
        ));
    }
    specs
        .into_iter()
        .map(|(name, description, properties, required)| {
            rmcp::model::Tool::new(
                name,
                description,
                Arc::new(json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}).as_object().unwrap().clone()),
            )
        })
        .collect()
}

impl Service {
    pub fn new(
        store: StoreHandle,
        treasury: TreasuryHandle,
        near: NearClient,
        funding: FundingConfig,
    ) -> Self {
        let wake = store.direct_changes();
        Self {
            store,
            backend: Some(Arc::new(Backend {
                treasury,
                poll_seconds: funding.poll_seconds,
                near: Some(NearSource {
                    client: near,
                    funding,
                }),
            })),
            wake,
            provider_refresh: Arc::default(),
        }
    }
    pub fn native(store: StoreHandle, treasury: TreasuryHandle, poll_seconds: u64) -> Self {
        let wake = store.direct_changes();
        Self {
            store,
            backend: Some(Arc::new(Backend {
                treasury,
                near: None,
                poll_seconds,
            })),
            wake,
            provider_refresh: Arc::default(),
        }
    }
    pub fn status_only(store: StoreHandle) -> Self {
        let wake = store.direct_changes();
        Self {
            store,
            backend: None,
            wake,
            provider_refresh: Arc::default(),
        }
    }
    pub(crate) fn definitions(&self, config: &Config) -> Vec<rmcp::model::Tool> {
        definitions_for(self.available_config(config), self.supports_foreign())
    }

    pub(crate) fn supports_foreign(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(|backend| backend.near.is_some())
    }

    pub(crate) fn available_config<'a>(&self, config: &'a Config) -> &'a Config {
        static STATUS_ONLY: Config = Config {
            receive: false,
            send: false,
            max_send_zec: None,
        };
        if self.backend.is_some() {
            config
        } else {
            &STATUS_ONLY
        }
    }
    fn backend(&self) -> Result<&Backend> {
        self.backend.as_deref().context("Direct payment admission unavailable; treasury SDK requires correction and restart. Saved status remains available")
    }
    fn near(&self) -> Result<&NearSource> {
        self.backend()?.near.as_ref().context("Foreign swaps unavailable; correct NEAR configuration and restart. Native ZEC remains available")
    }
    async fn identity(&self, id: &str) -> Result<crate::network::IsolationId> {
        let treasury = self.store.call(|s| Ok(s.id().to_owned())).await?;
        Ok(crate::network::IsolationId::direct_swap(&treasury, id))
    }
    pub async fn invoke(
        &self,
        owner: &str,
        config: &Config,
        name: &str,
        args: Value,
    ) -> Result<Value> {
        ensure!(
            config.allows_tool(name),
            "swap capability disabled or unknown tool"
        );
        if name != STATUS {
            self.backend()?;
        }
        match name {
            ASSETS => {
                let args: Assets = serde_json::from_value(args)?;
                let mut assets = vec![native_asset()];
                let mut foreign_available = false;
                if let Some(near) = &self.backend()?.near {
                    let identity = self.identity("assets").await?;
                    if let Ok(remote) = route::assets(&near.client, &identity).await {
                        assets.extend(
                            remote
                                .into_iter()
                                .filter(|asset| asset.asset_id != route::ZEC),
                        );
                        foreign_available = true;
                    }
                }
                let assets = route::rank_assets(assets, args.query.as_deref().unwrap_or_default());
                let offset = args.offset.unwrap_or(0);
                let limit = args.limit.unwrap_or(25);
                ensure!(limit > 0 && offset <= assets.len(), "invalid asset page");
                let end = offset.saturating_add(limit).min(assets.len());
                Ok(
                    json!({"assets":&assets[offset..end],"next_offset":(end<assets.len()).then_some(end),"total":assets.len(),"complete":foreign_available,"foreign_assets_available":foreign_available}),
                )
            }
            RECEIVE => self.receive(owner, serde_json::from_value(args)?).await,
            PREVIEW => {
                self.preview(owner, config, serde_json::from_value(args)?)
                    .await
            }
            SEND => {
                self.send(owner, config, serde_json::from_value(args)?)
                    .await
            }
            STATUS => {
                let args: Status = serde_json::from_value(args)?;
                self.status_reference(owner, args).await
            }
            _ => anyhow::bail!("unknown swap tool"),
        }
    }
    async fn status_reference(&self, owner: &str, reference: Status) -> Result<Value> {
        let id = match (reference.operation_id, reference.kind, reference.request_id) {
            (Some(id), None, None) => id,
            (None, Some(kind), Some(request_id)) if matches!(kind.as_str(), "receive" | "send") => {
                let owner_owned = owner.to_owned();
                let operation = self
                    .store
                    .call(move |s| s.direct_request(&owner_owned, &kind, &request_id))
                    .await?;
                operation.id
            }
            _ => anyhow::bail!("provide operation_id or kind plus request_id"),
        };
        self.status_with_refresh(owner, &id, reference.refresh_provider)
            .await
    }
    async fn status(&self, owner: &str, id: &str) -> Result<Value> {
        self.status_with_refresh(owner, id, false).await
    }

    async fn refresh_backend_status(
        &self,
        backend: &Backend,
        owner: &str,
        id: &str,
        refresh_provider: bool,
    ) -> Result<(
        Option<&'static str>,
        Option<crate::treasury::DirectRefundObservation>,
        bool,
        Option<(i64, Option<u64>)>,
    )> {
        let mut provider_refresh = None;
        let mut refund = None;
        let mut refresh_unavailable = true;
        let mut source_confirmation = None;
        let (saved_owner, saved_id) = (owner.to_owned(), id.to_owned());
        let (operation, revision) = self
            .store
            .call(move |s| {
                let operation = s.direct_operation(&saved_owner, &saved_id)?;
                let revision = if operation.route == DirectRoute::Native
                    && s.supports_status_details(&operation)
                    && (operation.kind == "receive" || s.source_observation(&saved_id)?.is_some())
                {
                    Some(s.treasury_sync_state()?.snapshot_revision)
                } else {
                    None
                };
                Ok((operation, revision))
            })
            .await?;
        if refresh_provider && operation.route == DirectRoute::Near {
            let (refresh, receipt) = self.refresh_foreign_status(backend, &operation).await;
            provider_refresh = Some(refresh);
            refund = receipt;
        }
        if let Some(revision) = revision {
            if operation.kind == "receive" {
                let result = self.refresh_native_at(&operation, revision).await;
                refresh_unavailable = result.is_err();
                if let Err(error) = result {
                    tracing::debug!(operation_id=%operation.id,category=%crate::rotation::base::safe_diagnostic(&error),"Native receipt refresh unavailable; returning saved snapshot evidence");
                }
            } else {
                source_confirmation = backend
                    .treasury
                    .native_source_confirmation(operation.id)
                    .await
                    .ok();
            }
        }
        Ok((
            provider_refresh,
            refund,
            refresh_unavailable,
            source_confirmation,
        ))
    }

    async fn status_with_refresh(
        &self,
        owner: &str,
        id: &str,
        refresh_provider: bool,
    ) -> Result<Value> {
        let (provider_refresh, refund, refresh_unavailable, source_confirmation) =
            if let Some(backend) = &self.backend {
                self.refresh_backend_status(backend, owner, id, refresh_provider)
                    .await?
            } else {
                (None, None, true, None)
            };
        let owner = owner.to_owned();
        let id = id.to_owned();
        let now = crate::rotation::base::now().ok();
        self.store
            .call(move |s| {
                project_status_json(
                    s,
                    &owner,
                    &id,
                    now,
                    refresh_provider,
                    provider_refresh,
                    refund,
                    refresh_unavailable,
                    source_confirmation,
                )
            })
            .await
    }
    async fn refresh_foreign_status(
        &self,
        backend: &Backend,
        operation: &DirectOperation,
    ) -> (
        &'static str,
        Option<crate::treasury::DirectRefundObservation>,
    ) {
        let result = if backend.near.is_some() && operation.quote.is_some() {
            self.refresh_provider(&operation.owner, &operation.id)
                .await
                .ok()
        } else {
            None
        };
        let refunded = match &result {
            Some(observation) => *observation == refresh::ProviderObservation::Refunded,
            None => operation
                .status
                .as_ref()
                .is_some_and(|status| status["provider"]["status"] == "REFUNDED"),
        };
        let refund = if operation.kind == "send" && refunded {
            tokio::select! {
                biased;
                _ = self.provider_reads_stopped().cancelled() => None,
                result = backend.treasury.direct_refund_receipt(operation.owner.clone(), operation.id.clone()) => result.ok().flatten(),
            }
        } else {
            None
        };
        (
            if result.is_some() {
                "updated"
            } else {
                "unavailable"
            },
            refund,
        )
    }

    async fn refresh_native(&self, operation: &DirectOperation) -> Result<bool> {
        let owner = operation.owner.clone();
        let id = operation.id.clone();
        let (saved, revision) = self
            .store
            .call(move |s| {
                Ok((
                    s.direct_operation(&owner, &id)?,
                    s.treasury_sync_state()?.snapshot_revision,
                ))
            })
            .await?;
        ensure!(
            saved.route == DirectRoute::Native
                && saved.kind == "receive"
                && saved.address == operation.address
                && saved.terms == operation.terms,
            "native receive binding changed"
        );
        self.refresh_native_at(&saved, revision).await
    }

    async fn refresh_native_at(&self, operation: &DirectOperation, revision: i64) -> Result<bool> {
        if operation
            .status
            .as_ref()
            .and_then(|s| s["receipt"]["snapshot_revision"].as_i64())
            == Some(revision)
        {
            return Ok(operation.state == "confirmed");
        }
        let receipt = self
            .backend()?
            .treasury
            .native_receipt(operation.id.clone())
            .await?;
        let id = operation.id.clone();
        self.store
            .call(move |s| s.record_native_status(&id, receipt))
            .await
    }
    pub async fn run(&self, stop: CancellationToken) -> Result<()> {
        let Some(backend) = &self.backend else {
            stop.cancelled().await;
            return Ok(());
        };
        let mut active = HashSet::new();
        let mut tasks = tokio::task::JoinSet::new();
        let mut restore_observer = backend.near.is_some();
        loop {
            let changed = self.wake.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let Some(pending) = crate::rotation::store::inventory::read_result(
                self.store
                    .call_retrying(move |s| {
                        if restore_observer {
                            s.restore_direct_observer_demand()?;
                        }
                        s.direct_pending()
                    })
                    .await,
                &mut None,
            )?
            else {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backend.poll_seconds)) => continue,
                }
            };
            restore_observer = false;
            for operation in pending {
                if active.contains(&operation.id) {
                    continue;
                }
                if operation.route == DirectRoute::Near
                    && (backend.near.is_none() || self.provider_reads_stopped().is_cancelled())
                    && (operation.kind != "send"
                        || matches!(
                            self.source_action(&operation.id).await,
                            Ok(crate::rotation::store::DirectSendAction::NoAutomaticAction)
                        ))
                {
                    continue;
                }
                active.insert(operation.id.clone());
                let service = self.clone();
                let stopped = stop.clone();
                tasks.spawn(async move {
                    let id = operation.id.clone();
                    service.run_operation(operation, stopped).await;
                    id
                });
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = &mut changed => {},
                joined = tasks.join_next(), if !tasks.is_empty() => {
                    match joined { Some(Ok(id)) => { active.remove(&id); }, Some(Err(_)) => anyhow::bail!("direct payment processing stopped; accepted work remains durable"), None => {} }
                }
            }
        }
        self.stop_provider_reads();
        while tasks.join_next().await.is_some() {}
        self.drain_provider_writes().await;
        Ok(())
    }
    async fn observe(&self, operation: DirectOperation, stop: CancellationToken) {
        let Some(backend) = &self.backend else {
            return;
        };
        let mut streak = 0u32;
        let jitter = operation.id.bytes().map(u64::from).sum::<u64>()
            % backend.poll_seconds.saturating_add(1);
        loop {
            if stop.is_cancelled()
                || (operation.route == DirectRoute::Near
                    && self.provider_reads_stopped().is_cancelled())
            {
                return;
            }
            let result = self.observe_once(&operation).await;
            let delay = match result {
                Ok(true) => return,
                Ok(false) => {
                    streak = 0;
                    backend.poll_seconds
                }
                Err(_) => {
                    tracing::debug!(operation_id=%operation.id,"Swap status observation unavailable; saved work remains pending");
                    streak = streak.saturating_add(1);
                    backend
                        .poll_seconds
                        .saturating_mul(1u64 << streak.min(6))
                        .clamp(60, 300)
                }
            };
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = self.provider_reads_stopped().cancelled(), if operation.route == DirectRoute::Near => return,
                _ = tokio::time::sleep(Duration::from_secs(delay.saturating_add(jitter))) => {}
            }
        }
    }
    async fn observe_once(&self, operation: &DirectOperation) -> Result<bool> {
        if operation.route == DirectRoute::Native {
            return self.refresh_native(operation).await;
        }
        if operation.kind == "send" {
            let id = operation.id.clone();
            if self
                .store
                .call_retrying(move |s| s.direct_source_never_disclosed(&id))
                .await?
            {
                return Ok(true);
            }
        }
        self.refresh_provider(&operation.owner, &operation.id)
            .await
            .map(refresh::ProviderObservation::terminal)
    }
}

#[allow(clippy::too_many_arguments)]
fn project_status_json(
    s: &crate::rotation::store::Store,
    owner: &str,
    id: &str,
    now: Option<u64>,
    refresh_provider: bool,
    provider_refresh: Option<&'static str>,
    refund: Option<crate::treasury::DirectRefundObservation>,
    refresh_unavailable: bool,
    source_confirmation: Option<(i64, Option<u64>)>,
) -> Result<Value> {
    let mut operation = s.direct_operation(owner, id)?;
    let native_receive = operation.route == DirectRoute::Native && operation.kind == "receive";
    let supported = s.supports_status_details(&operation);
    let saved = s.treasury_sync_state()?;
    let source = if operation.kind == "send" {
        let canonical = source_confirmation
            .filter(|(revision, _)| supported && *revision == saved.snapshot_revision);
        s.project_direct_source_status(&operation, canonical)
            .unwrap_or_else(|_| {
                json!({"unavailable":true, "binding_invalid":!supported && operation.authority.is_some()})
            })
    } else {
        Value::Null
    };
    if operation.kind == "send" && source["never_disclosed"].is_null() {
        operation.source_closure = None;
    }
    if !supported {
        operation.address = None;
        operation.quote = None;
        if operation.kind == "send" && operation.route == DirectRoute::Native {
            operation.terms["recipient"] = Value::Null;
        }
        operation.status = None;
    }
    let receipt = if operation.route == DirectRoute::Native {
        operation
            .status
            .as_ref()
            .map(|status| status["receipt"].clone())
            .unwrap_or(Value::Null)
    } else {
        json!({"attribution":"unknown"})
    };
    let matches_snapshot = receipt["snapshot_revision"].as_i64() == Some(saved.snapshot_revision);
    let instructions = if supported {
        receive::instructions(&operation, now)
    } else {
        Value::Null
    };
    let refund_scan_current = saved
        .sync
        .as_ref()
        .is_some_and(|scan| scan.is_current_tip_at(saved.snapshot_revision));
    let mut result = json!({"current_time_utc":now.and_then(receive::utc),"source":source,"operation":operation,"zec_receipt":receipt,"receipt_matches_saved_snapshot":native_receive.then_some(matches_snapshot),"receipt_refresh_unavailable":native_receive.then_some(refresh_unavailable && !matches_snapshot),"payment_instructions":instructions,"treasury_observation":saved.sync});
    if refresh_provider && operation.route == DirectRoute::Near {
        result["provider_refresh"] = json!(provider_refresh.unwrap_or("unavailable"));
        if supported
            && operation.kind == "send"
            && operation
                .status
                .as_ref()
                .is_some_and(|status| status["provider"]["status"] == "REFUNDED")
        {
            result["zec_refund"] = refund
                .filter(|refund| {
                    refund_scan_current && refund.matches(&operation, saved.snapshot_revision)
                })
                .map(|refund| refund.evidence)
                .unwrap_or_else(|| json!({"status":"unverified"}));
        }
    }
    Ok(result)
}

fn native_asset() -> route::Asset {
    route::Asset {
        asset_id: route::ZEC.into(),
        blockchain: "zec".into(),
        decimals: 8,
        symbol: "ZEC".into(),
        metadata: serde_json::Map::from_iter([
            ("native".into(), json!(true)),
            ("name".into(), json!("Zcash")),
        ]),
    }
}
fn native_amount(amount: &str) -> Result<u64> {
    let value = amount
        .parse::<u64>()
        .context("native ZEC amount must be atomic decimal digits")?;
    ensure!(value > 0, "amount must be positive");
    zcash_protocol::value::Zatoshis::from_u64(value)?;
    Ok(value)
}
