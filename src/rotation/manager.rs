//! Shared pool ownership and atomic signed admission after a valid challenge.
use super::error::{AdmissionError, WalletSignerFailure};
use super::{
    base::{BaseRpc, now},
    store::{Authorization, StoreHandle},
};
use crate::payment::signer::EvmSigner;
use crate::payment::{SpendPolicy, USDC, diagnostics};
use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;
use x402_chain_eip155::V2Eip155ExactClient;
use x402_types::scheme::client::{PaymentCandidate, PaymentSelector, X402SchemeClient};

pub(crate) const OMITTED_EXTENSIONS: &str = "Managed payment omitted advertised x402 extensions; this does not establish the cause of failure. A submitted authorization may still charge. Only the built-in recognized insufficient-funds traversal may repeat the request";

#[derive(Clone, Debug)]
pub struct PaymentCandidateHandle {
    pub wallet: String,
    pub address: String,
}
#[derive(Debug)]
pub(crate) struct PayerHandoff(pub PaymentCandidateHandle);
impl std::fmt::Display for PayerHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsigned payer handoff required")
    }
}
impl std::error::Error for PayerHandoff {}
/// Direct Rust callers retain this value while consuming the response body.
/// Mark its cover lease complete only after successful output consumption.
pub struct ManagedResponse {
    pub response: reqwest::Response,
    pub extensions_omitted: bool,
    pub cover: Option<crate::cover::runtime::Call>,
}
pub(crate) struct AdmissionObservation<'a> {
    pub observed_price: Option<&'a mut Option<crate::output::ObservedPrice>>,
    pub through: i64,
    pub attempted: &'a [String],
    pub progress: &'a crate::payment::SubmissionProgress,
    pub hint: Option<(
        crate::pricing::runtime::OperationKey,
        crate::pricing::runtime::Receipt,
    )>,
    pub promotion: Option<(
        &'a Arc<crate::network::HttpTransport>,
        &'a Arc<crate::network::HttpTransport>,
    )>,
}
#[cfg(test)]
mod admission_tests;
mod maintenance;
mod retirement;
mod selection;

#[cfg(test)]
#[derive(Clone)]
enum AdmissionTestStage {
    Acquired,
    Journaled,
    Signed { nonce: String, valid_before: u64 },
}
#[cfg(test)]
type AdmissionTestHook =
    Arc<dyn Fn(AdmissionTestStage) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
pub struct ManagedPool {
    direct_work: crate::server::work::Work,
    store: StoreHandle,
    pool: String,
    base: BaseRpc,
    policy: SpendPolicy,
    gate: Arc<Mutex<()>>,
    reconciliation: Arc<Mutex<()>>,
    #[cfg(test)]
    reconciliation_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    reconciliation_startup_test_hook: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    test_admission_hook: Option<AdmissionTestHook>,
}
struct Offer {
    version: u8,
    raw: Value,
    amount: U256,
    payee: Address,
}
impl PaymentSelector for Offer {
    fn select<'a>(&self, candidates: &'a [PaymentCandidate]) -> Option<&'a PaymentCandidate> {
        candidates.iter().find(|c| {
            c.x402_version == self.version
                && c.scheme == "exact"
                && c.chain_id.to_string() == "eip155:8453"
                && c.asset.eq_ignore_ascii_case(USDC)
                && c.amount == self.amount
                && c.pay_to.parse::<Address>().ok() == Some(self.payee)
        })
    }
}
impl ManagedPool {
    pub(crate) fn has_finite_payment_limit(&self) -> bool {
        self.policy.max_atomic.is_some()
    }
    pub(crate) async fn startup_funding_ready(
        pools: &[(Arc<Self>, Option<Arc<Self>>)],
    ) -> Result<bool> {
        let Some(first) = pools.first() else {
            return Ok(true);
        };
        let pools: Vec<_> = pools
            .iter()
            .map(|(pool, bootstrap)| {
                (
                    pool.pool.clone(),
                    bootstrap.as_ref().map(|pool| pool.pool.clone()),
                )
            })
            .collect();
        first
            .0
            .store
            .call(move |store| {
                for (destination, bootstrap) in pools {
                    let pool = match bootstrap {
                        Some(bootstrap) if !store.has_initial_credit(&destination)? => bootstrap,
                        _ => destination,
                    };
                    if !store.payment_estimate_covers_limit(&pool)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
            .await
    }

    pub(crate) async fn capture_effective(
        self: &Arc<Self>,
        bootstrap: &Arc<Self>,
        activate: bool,
    ) -> Result<Arc<Self>> {
        let destination = self.pool.clone();
        let credited = self
            .store
            .call(move |store| {
                let credited = store.has_initial_credit(&destination)?;
                if activate && !credited {
                    store.activate_bootstrap_demand(&destination)?;
                }
                Ok(credited)
            })
            .await?;
        let selected = if credited { self } else { bootstrap };
        tracing::debug!(destination_group=%self.pool, effective_group=%selected.pool,
            payment_limit_atomic=?selected.policy.max_atomic,
            "Captured managed payment authority");
        Ok(selected.clone())
    }

    pub fn new(
        store: StoreHandle,
        pool: String,
        base: BaseRpc,
        policy: SpendPolicy,
    ) -> Result<Self> {
        Ok(Self {
            direct_work: Default::default(),
            gate: store.group_gate(&pool)?,
            reconciliation: store.reconciliation_gate(&pool)?,
            #[cfg(test)]
            reconciliation_test_hook: None,
            #[cfg(test)]
            reconciliation_startup_test_hook: None,
            #[cfg(test)]
            test_admission_hook: None,
            store,
            pool,
            base,
            policy,
        })
    }
    #[cfg(test)]
    pub(crate) fn reconciliation_startup_completion(&mut self) -> Arc<tokio::sync::Notify> {
        let ready = Arc::new(tokio::sync::Notify::new());
        self.reconciliation_startup_test_hook = Some(ready.clone());
        ready
    }
    #[cfg(test)]
    async fn admission_test_stage(&self, stage: AdmissionTestStage) {
        if let Some(hook) = &self.test_admission_hook {
            hook(stage).await;
        }
    }
    #[cfg(test)]
    pub(crate) fn group_name(&self) -> &str {
        &self.pool
    }
    async fn acquire_view(&self, query: super::base::ChainQuery) -> Result<super::base::ChainView> {
        let result = self
            .base
            .shared_balance_view(query, self.store.clone())
            .await;
        match result {
            Ok(view) => Ok(view),
            Err(error) => {
                let guard = Arc::new(self.gate.clone().lock_owned().await);
                self.store
                    .call_with_guard(guard, move |store| {
                        store.record_base_failure(&error)?;
                        Err(error)
                    })
                    .await
            }
        }
    }
    pub(crate) async fn documentation_address(&self) -> Result<String> {
        let pool = self.pool.clone();
        self.store
            .call(move |s| s.documentation_address(&pool))
            .await
    }

    pub(crate) async fn inventory_boundary(&self) -> Result<i64> {
        let pool = self.pool.clone();
        self.store.call(move |s| s.wallet_boundary(&pool)).await
    }
    pub(crate) async fn next_candidate(
        &self,
        selection_amount: Option<U256>,
        through: i64,
        attempted: &[String],
    ) -> Result<Option<PaymentCandidateHandle>> {
        let pool = self.pool.clone();
        let attempted = attempted.to_vec();
        self.store
            .call(move |s| s.advisory_candidate(&pool, selection_amount, None, through, &attempted))
            .await
    }
    pub(crate) async fn note_insufficient(&self, wallet: String) -> Result<()> {
        let pool = self.pool.clone();
        // The caller handles advisory failure separately from payment admission.
        self.store
            .call(move |s| Ok(s.low_balance(&pool, &wallet)))
            .await
            .and_then(|result| result)
            .inspect_err(|_| {
                tracing::debug!(
                    category = "payment_balance_refresh_not_queued",
                    "Could not mark the wallet for balance refresh"
                );
            })
    }
    pub(crate) async fn report_funding_outage(
        &self,
        rejected: Vec<String>,
        trigger: crate::rotation::store::HealthTrigger,
    ) {
        let pool = self.pool.clone();
        let _ = self
            .store
            .call(move |s| s.report_group_health(&pool, &rejected, trigger))
            .await;
    }
    pub(crate) fn notify_funding_changes(&self) {
        self.store.funding_changes().notify_one();
    }
    pub async fn candidate(&self) -> Result<PaymentCandidateHandle> {
        let pool = self.pool.clone();
        self.store.call(move |s| s.payment_candidate(&pool)).await
    }
    pub(crate) async fn discovery_changes(&self) -> Result<Arc<tokio::sync::Notify>> {
        let pool = self.pool.clone();
        self.store
            .call(move |s| Ok(s.capacity_changes(&pool)))
            .await
    }
    pub(crate) async fn discovery_requires_creation(&self) -> Result<bool> {
        let pool = self.pool.clone();
        self.store
            .call(move |s| s.payment_identity_requires_creation(&pool))
            .await
    }
    pub(crate) async fn discovery_funding_obstruction(
        &self,
        funding_stopped: bool,
    ) -> Result<Option<&'static str>> {
        let pool = self.pool.clone();
        self.store
            .call(move |s| s.relay_funding_obstruction(&pool, funding_stopped))
            .await
    }
    pub(crate) async fn discovery_ready(&self) -> Result<bool> {
        let pool = self.pool.clone();
        self.store
            .call(move |s| s.relay_payer_available(&pool))
            .await
    }
    pub async fn pay(
        &self,
        http: &reqwest::Client,
        expected: PaymentCandidateHandle,
        retry: reqwest::Request,
        response: reqwest::Response,
    ) -> Result<(reqwest::Response, bool)> {
        let owned = self
            .pay_with_cover(http, expected, retry, response, None)
            .await?;
        Ok((owned.response, owned.extensions_omitted))
    }
    /// Low-level dispatch for an already bound transport/challenge. Use
    /// `PaidClient::managed` for logical calls with identity-bound traversal.
    #[tracing::instrument(level = "warn", name = "direct_payment", skip_all, fields(call_id = %uuid::Uuid::new_v4()))]
    pub async fn pay_with_cover(
        &self,
        http: &reqwest::Client,
        expected: PaymentCandidateHandle,
        retry: reqwest::Request,
        response: reqwest::Response,
        mut cover: Option<crate::cover::runtime::Call>,
    ) -> Result<ManagedResponse> {
        crate::network::provider_url(retry.url().as_str())?;
        let pool = self.clone();
        let http = http.clone();
        crate::payment::ownership::run(
            &self.direct_work,
            diagnostics::scope(async move {
                diagnostics::stage("challenge_preparation");
                let progress = crate::payment::SubmissionProgress::default();
                let result: Result<ManagedResponse> = async {
                    let through = pool.inventory_boundary().await?;
                    let response = if response.headers().contains_key("payment-required") {
                        response
                    } else {
                        crate::payment::bound_challenge(
                            response,
                            crate::limits::RESPONSE_BYTES,
                            None,
                        )
                        .await?
                    };
                    let (response, extensions_omitted, _) = pool
                        .pay_with_cover_observed(
                            &http,
                            expected,
                            retry,
                            response,
                            cover.as_ref(),
                            AdmissionObservation {
                                observed_price: None,
                                progress: &progress,
                                hint: None,
                                promotion: None,
                                through,
                                attempted: &[],
                            },
                        )
                        .await?;
                    if let Some(call) = &mut cover {
                        call.protocol(response.version());
                        call.rejected_padding(response.status());
                        call.response_headers();
                    }
                    Ok(ManagedResponse {
                        response,
                        extensions_omitted,
                        cover,
                    })
                }
                .await;
                match &result {
                    Ok(owned) => diagnostics::finish_response(&owned.response, &progress),
                    Err(_) => diagnostics::finish(&result, &progress, false),
                }
                result
            }),
        )
        .await?
    }
    /// Close direct payment admission and retain its accepted signing/dispatch
    /// work through completion. PaidClient owns its encompassing output lifecycle.
    pub async fn drain_direct_payments(&self) {
        self.direct_work.drain().await;
    }
    pub(crate) async fn pay_with_cover_observed(
        &self,
        http: &reqwest::Client,
        expected: PaymentCandidateHandle,
        mut retry: reqwest::Request,
        response: reqwest::Response,
        cover: Option<&crate::cover::runtime::Call>,
        observation: AdmissionObservation<'_>,
    ) -> Result<(reqwest::Response, bool, U256)> {
        let AdmissionObservation {
            observed_price,
            progress,
            hint,
            promotion,
            through,
            attempted,
        } = observation;
        let facts = crate::payment::ResponseFacts::provider(response.status());
        diagnostics::stage("challenge_preparation");
        let (challenge, offer, omitted) =
            prepare_challenge(&response, &self.policy).context(facts)?;
        if let Some(observed_price) = observed_price {
            *observed_price = Some(crate::output::ObservedPrice {
                amount: offer.amount,
            });
        }
        if let Some((selected, transport)) = promotion {
            crate::network::global().promote_http(selected, transport);
        }
        // Learning follows complete envelope validation, before financial admission.
        // An insufficient balance does not erase a valid observed price.
        if let Some((key, receipt)) = hint {
            key.learn(offer.amount, receipt);
        }
        let requirements_hash =
            keccak256(serde_json::to_vec(&offer.raw).context(facts)?).to_string();
        let qualification = crate::qualification::payment_context().context(facts)?;
        diagnostics::stage("wallet_admission");
        {
            let selected = self
                .acquire_candidate(&expected, Some(offer.amount), through, attempted)
                .await
                .context(facts)?
                .context(AdmissionError::WalletNotReady(
                    "no eligible payment identity",
                ))
                .context(facts)?;
            if selected.wallet != expected.wallet {
                return Err(anyhow::Error::new(PayerHandoff(selected)).context(facts));
            }
        }
        #[cfg(test)]
        self.admission_test_stage(AdmissionTestStage::Acquired)
            .await;
        diagnostics::signer_wallet(&expected.wallet);
        let attempt_id = {
            let pool = self.pool.clone();
            let hash = requirements_hash.clone();
            let amount = offer.amount;
            let bound = expected.clone();
            let prepared = self
                .store
                .call(move |s| s.prepare_advisory_payment(&pool, amount, &hash, &bound))
                .await
                .context(facts)?;
            diagnostics::stage("signing");
            let (signature, auth) = sign_authorization(&prepared, &offer, &challenge)
                .await
                .context(facts)?;
            // Complete the owned request before accepting financial liability.
            // Direct Rust callers can supply a full HTTP header map; inserting
            // the actual version's signature is the only capacity check needed.
            let header = if offer.version == 1 {
                "x-payment"
            } else {
                "payment-signature"
            };
            retry
                .headers_mut()
                .try_insert(header, signature.parse().context(facts)?)
                .map_err(|error| facts.attach(crate::catalog::headers::capacity_error(error)))?;
            #[cfg(test)]
            self.admission_test_stage(AdmissionTestStage::Signed {
                nonce: auth.nonce.clone(),
                valid_before: auth.valid_before,
            })
            .await;
            let attempt_id = prepared.id.clone();
            let context = qualification.clone();
            // Lost journal acknowledgement must never imply no accepted intent.
            diagnostics::stage("authorization_journal");
            progress.mark_possible();
            self.store
                .call(move |s| s.journal_authorization(&prepared, auth, context.as_ref()))
                .await
                .context(facts)?;
            attempt_id
        };
        #[cfg(test)]
        self.admission_test_stage(AdmissionTestStage::Journaled)
            .await;
        let mut padding = cover.and_then(|c| c.pad(&mut retry, true));
        if let Some(p) = &mut padding {
            p.dispatched();
        }
        // This bound attempt owns its own signature. A seller response never erases it.
        let signed_request_started = qualification.as_ref().map(|c| c.elapsed_micros());
        diagnostics::stage("signed_request");
        let result = http.execute(retry).await.map_err(|_| {
            anyhow::anyhow!(AdmissionError::OutcomeUnknown(
                "signed request transport failed"
            ))
        });
        if let Ok(response) = &result {
            diagnostics::response(response);
        }
        if let Some(context) = qualification {
            let observed = result
                .as_ref()
                .ok()
                .map(|response| crate::payment::ResponseFacts::provider(response.status()));
            let response_observed = context.elapsed_micros();
            let observer = context.clone();
            let lifecycle = self.store.call(move |s| {
                let state = s.qualification_lifecycle()?;
                Ok(serde_json::json!({"observed_micros":observer.elapsed_micros(),"state":state}))
            }).await;
            context
                .record_response(
                    attempt_id,
                    signed_request_started
                        .context("qualification request timing missing")
                        .map_err(|error| match observed {
                            Some(facts) => error.context(facts),
                            None => error,
                        })?,
                    response_observed,
                    lifecycle,
                    &result,
                )
                .await
                .map_err(|error| match observed {
                    Some(facts) => error.context(facts),
                    None => error,
                })?;
        }
        let response = if omitted {
            result.context(OMITTED_EXTENSIONS)?
        } else {
            result?
        };
        Ok((response, omitted, offer.amount))
    }
}

fn prepare_challenge(
    response: &reqwest::Response,
    policy: &SpendPolicy,
) -> Result<(x402_types::proto::PaymentRequired, Offer, bool)> {
    let header =
        response
            .headers()
            .get("payment-required")
            .context(AdmissionError::UnsupportedPayment(
                "payment challenge required",
            ))?;
    let mut challenge: Value = serde_json::from_slice(&STANDARD.decode(header.as_bytes())?)?;
    let omitted = strip_extensions(&mut challenge)?;
    let offer = select_offer(&challenge, policy)?;
    challenge["accepts"] = serde_json::json!([offer.raw.clone()]);
    if let Some(desc) = challenge.pointer_mut("/resource/description")
        && let Some(text) = desc.as_str()
    {
        if text.chars().count() > 500 {
            tracing::debug!(
                limit_chars = 500,
                "x402 challenge description truncated for facilitator protocol compatibility"
            );
        }
        *desc = Value::String(text.chars().take(500).collect());
    }
    // Parse once; the SDK signs this exact selected envelope on each
    // permitted unpublished attempt, without reconstructing HTTP responses.
    let challenge = if offer.version == 1 {
        let envelope: x402_types::proto::v1::PaymentRequired<x402_types::proto::OriginalJson> =
            serde_json::from_value(challenge)
                .map_err(|_| AdmissionError::UnsupportedPayment("malformed v1 envelope"))?;
        x402_types::proto::PaymentRequired::V1(envelope)
    } else {
        let envelope: x402_types::proto::v2::PaymentRequired<x402_types::proto::OriginalJson> =
            serde_json::from_value(challenge)
                .map_err(|_| AdmissionError::UnsupportedPayment("malformed v2 envelope"))?;
        x402_types::proto::PaymentRequired::V2(envelope)
    };
    Ok((challenge, offer, omitted))
}

pub(super) fn managed_signer(key: &[u8], address: &str) -> Result<EvmSigner> {
    let signer = EvmSigner::from_slice(key).context(WalletSignerFailure::InvalidKey)?;
    ensure!(
        signer.address().to_string() == address,
        WalletSignerFailure::AddressMismatch
    );
    Ok(signer)
}

async fn sign_authorization(
    prepared: &super::store::PreparedPayment,
    offer: &Offer,
    challenge: &x402_types::proto::PaymentRequired,
) -> Result<(String, Authorization)> {
    let signer = Arc::new(managed_signer(&prepared.key, &prepared.address)?);
    let candidates = if offer.version == 1 {
        crate::payment::BoundedClient(crate::payment::V1ExactClient::new(signer)).accept(challenge)
    } else {
        crate::payment::BoundedClient(V2Eip155ExactClient::new(signer)).accept(challenge)
    };
    let candidate = offer
        .select(&candidates)
        .context("managed SDK rejected selected requirements")?;
    let signature = candidate.sign().await.context("managed signing failed")?;
    let payload: Value = serde_json::from_slice(&STANDARD.decode(&signature)?)?;
    ensure!(
        payload
            .get("extensions")
            .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
        "managed signer unexpectedly emitted extensions"
    );
    let auth = validate_payload(&payload, offer, &prepared.address)?;
    Ok((signature, auth))
}

fn strip_extensions(challenge: &mut Value) -> Result<bool> {
    let Some(extensions) = challenge.get("extensions") else {
        return Ok(false);
    };
    let extensions = extensions
        .as_object()
        .context(AdmissionError::UnsupportedPayment(
            "malformed extensions: expected an object",
        ))?;
    let omitted = !extensions.is_empty();
    if omitted {
        diagnostics::omitted_extensions(extensions);
        tracing::debug!(
            stage = "challenge_preparation",
            "Managed payment omitted advertised extensions; a provider may require them"
        );
    }
    challenge
        .as_object_mut()
        .expect("challenge object")
        .remove("extensions");
    Ok(omitted)
}
fn select_offer(challenge: &Value, policy: &SpendPolicy) -> Result<Offer> {
    let version = match challenge["x402Version"].as_u64() {
        Some(1) => 1u8,
        Some(2) => 2u8,
        _ => anyhow::bail!(AdmissionError::UnsupportedPayment(
            "only v1/v2 exact Base USDC is supported"
        )),
    };
    ensure!(
        challenge
            .get("extensions")
            .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
        AdmissionError::UnsupportedPayment("extensions require explicit support")
    );
    let mut price_rejected = false;
    let mut selected: Option<Offer> = None;
    for raw in challenge["accepts"]
        .as_array()
        .context(AdmissionError::UnsupportedPayment("missing offers"))?
    {
        let parsed = (|| -> Result<Offer> {
            ensure!(raw.is_object(), "malformed offer");
            // Preserve opaque annotations. Admission follows the fields consumed
            // by the pinned SDK, not the names of unrelated metadata keys.
            let amount_raw = if version == 1 {
                ensure!(
                    raw["network"] == "base"
                        && raw["resource"].is_string()
                        && raw["description"].is_string()
                        && raw
                            .get("mimeType")
                            .is_none_or(|v| v.is_null() || v.is_string()),
                    "unsupported offer"
                );
                &raw["maxAmountRequired"]
            } else {
                ensure!(raw["network"] == "eip155:8453", "unsupported offer");
                &raw["amount"]
            };
            ensure!(
                raw["scheme"] == "exact"
                    && raw["asset"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(USDC)),
                "unsupported offer"
            );
            let extra = raw["extra"].as_object().context("missing USDC domain")?;
            if version == 2 {
                // This extra field really selects the v2 signing mechanism.
                // The SDK's untagged parser otherwise treats unknown tags as
                // implicit EIP-3009; do not silently reinterpret that request.
                ensure!(
                    extra
                        .get("assetTransferMethod")
                        .is_none_or(|v| v == "eip3009"),
                    "unsupported transfer method"
                );
            }
            ensure!(
                extra.get("name").is_some_and(|v| v == "USD Coin")
                    && extra.get("version").is_some_and(|v| v == "2"),
                "wrong USDC domain"
            );
            let amount = atomic(amount_raw)?;
            ensure!(amount > U256::ZERO, "zero amount");
            let payee: Address = raw["payTo"].as_str().context("missing payee")?.parse()?;
            ensure!(payee != Address::ZERO, "zero payee");
            let timeout = raw["maxTimeoutSeconds"]
                .as_u64()
                .context("invalid payment timeout")?;
            ensure!(timeout > 0, "invalid payment timeout");
            Ok(Offer {
                version,
                raw: raw.clone(),
                amount,
                payee,
            })
        })();
        if let Ok(offer) = parsed {
            if policy.max_atomic.is_some_and(|cap| offer.amount > cap) {
                price_rejected = true;
                continue;
            }
            // Keep the original exact offer, and retain challenge order on ties.
            if selected
                .as_ref()
                .is_none_or(|old| offer.amount < old.amount)
            {
                selected = Some(offer);
            }
        }
    }
    if let Some(offer) = selected {
        return Ok(offer);
    }
    if price_rejected {
        anyhow::bail!(AdmissionError::PriceLimit(
            "no offer fits configured API payment ceiling"
        ));
    }
    anyhow::bail!(AdmissionError::UnsupportedPayment(
        "no compatible EIP-3009 offer"
    ))
}
fn atomic(value: &Value) -> Result<U256> {
    let s = value.as_str().context("invalid atomic amount")?;
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "invalid atomic amount"
    );
    Ok(U256::from_str_radix(s, 10)?)
}
fn validate_payload(payload: &Value, offer: &Offer, payer: &str) -> Result<Authorization> {
    if offer.version == 1 {
        ensure!(
            payload["x402Version"] == 1
                && payload["scheme"] == "exact"
                && payload["network"] == "base",
            "payment payload requirements mismatch"
        );
    } else {
        ensure!(
            payload["x402Version"] == 2 && payload["accepted"] == offer.raw,
            "payment payload requirements mismatch"
        );
    }
    let auth = &payload["payload"]["authorization"];
    let address = |key: &str| -> Result<Address> {
        Ok(auth[key]
            .as_str()
            .context("missing authorization address")?
            .parse()?)
    };
    ensure!(
        address("from")? == payer.parse::<Address>()?
            && address("to")? == offer.payee
            && atomic(&auth["value"])? == offer.amount,
        "payment payload payer or amount mismatch"
    );
    let nonce: B256 = auth["nonce"].as_str().context("missing nonce")?.parse()?;
    let after = u64::try_from(atomic(&auth["validAfter"])?)?;
    let before = u64::try_from(atomic(&auth["validBefore"])?)?;
    let clock = now()?;
    ensure!(
        after <= clock
            && before > clock
            && before
                <= clock
                    .checked_add(
                        offer.raw["maxTimeoutSeconds"]
                            .as_u64()
                            .unwrap()
                            .min(crate::payment::MAX_AUTHORITY_SECONDS)
                    )
                    .context("timeout overflow")?
            && after < before,
        "invalid signed validity interval"
    );
    ensure!(
        payload["payload"].get("permit2Authorization").is_none(),
        "unexpected Permit2 payload"
    );
    Ok(Authorization {
        payer: payer.into(),
        payee: offer.payee.to_string(),
        nonce: nonce.to_string(),
        valid_after: after,
        valid_before: before,
    })
}

#[cfg(test)]
mod offer_tests {
    use super::*;
    fn offer(amount: &str, payee: u8) -> Value {
        serde_json::json!({"scheme":"exact","network":"eip155:8453","asset":USDC,
            "amount":amount,"payTo":format!("0x{payee:040x}"),"maxTimeoutSeconds":60,
            "extra":{"name":"USD Coin","version":"2"},"annotation":{"opaque":true}})
    }
    #[tokio::test]
    async fn managed_sdk_lifetime_is_bounded_without_changing_selected_authority() {
        let signer = Arc::new(EvmSigner::from_slice(&[91; 32]).unwrap());
        for version in [1, 2] {
            for timeout in [30, 3600, u64::MAX] {
                let mut raw = offer("1", 1);
                raw["maxTimeoutSeconds"] = timeout.into();
                if version == 1 {
                    raw["network"] = "base".into();
                    raw["maxAmountRequired"] =
                        raw.as_object_mut().unwrap().remove("amount").unwrap();
                    raw["resource"] = "https://example.com/pay".into();
                    raw["description"] = "test".into();
                    raw["mimeType"] = "application/json".into();
                }
                let envelope = serde_json::json!({"x402Version":version,
                    "resource":{"url":"https://example.com/pay"},"accepts":[raw.clone()]});
                let response = reqwest::Response::from(
                    axum::http::Response::builder()
                        .status(402)
                        .header("payment-required", STANDARD.encode(envelope.to_string()))
                        .body(Vec::<u8>::new())
                        .unwrap(),
                );
                let (challenge, selected, _) =
                    prepare_challenge(&response, &SpendPolicy { max_atomic: None }).unwrap();
                assert_eq!(selected.raw, raw);
                let candidates = if version == 1 {
                    crate::payment::BoundedClient(crate::payment::V1ExactClient::new(
                        signer.clone(),
                    ))
                    .accept(&challenge)
                } else {
                    crate::payment::BoundedClient(V2Eip155ExactClient::new(signer.clone()))
                        .accept(&challenge)
                };
                let start = now().unwrap();
                let signed = selected.select(&candidates).unwrap().sign().await.unwrap();
                let mut payload: Value =
                    serde_json::from_slice(&STANDARD.decode(signed).unwrap()).unwrap();
                let accepted =
                    validate_payload(&payload, &selected, &signer.address().to_string()).unwrap();
                assert!(
                    accepted.valid_before
                        >= start + timeout.min(crate::payment::MAX_AUTHORITY_SECONDS)
                );
                assert!(
                    accepted.valid_before
                        <= now().unwrap() + timeout.min(crate::payment::MAX_AUTHORITY_SECONDS)
                );
                payload["payload"]["authorization"]["validBefore"] =
                    (now().unwrap() + 3600).to_string().into();
                assert!(
                    validate_payload(&payload, &selected, &signer.address().to_string()).is_err()
                );
            }
        }
    }

    #[tokio::test]
    async fn sdk_payload_validation_rejects_changed_authority_and_validity() {
        // One public, unfunded signer; no Store, RPC or HTTP dispatch is needed
        // to exercise the boundary between SDK output and journal acceptance.
        let signer = Arc::new(EvmSigner::from_slice(&[91; 32]).unwrap());
        let payer = signer.address().to_string();
        let challenge = serde_json::json!({
            "x402Version":2,
            "resource":{"url":"https://example.com/pay"},
            "accepts":[offer("1", 1)]
        });
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(402)
                .header("payment-required", STANDARD.encode(challenge.to_string()))
                .body(Vec::<u8>::new())
                .unwrap(),
        );
        let (challenge, selected, _) =
            prepare_challenge(&response, &SpendPolicy { max_atomic: None }).unwrap();
        let candidates = V2Eip155ExactClient::new(signer).accept(&challenge);
        let signed = selected.select(&candidates).unwrap().sign().await.unwrap();
        let payload: Value = serde_json::from_slice(&STANDARD.decode(signed).unwrap()).unwrap();
        let accepted = validate_payload(&payload, &selected, &payer).unwrap();
        assert_eq!(accepted.payer, payer);
        assert_eq!(accepted.payee, selected.payee.to_string());
        assert!(accepted.valid_after < accepted.valid_before);

        // Independent mutations of a known-valid payload isolate each refusal.
        // Extreme timestamps avoid a wall-clock boundary or sleeps. The final
        // after < before operand is implied by the preceding clock checks.
        for (pointer, replacement, reason) in [
            (
                "/x402Version",
                serde_json::json!(1),
                "payment payload requirements mismatch",
            ),
            (
                "/accepted/amount",
                serde_json::json!("2"),
                "payment payload requirements mismatch",
            ),
            (
                "/payload/authorization/from",
                serde_json::json!(format!("0x{:040x}", 2)),
                "payment payload payer or amount mismatch",
            ),
            (
                "/payload/authorization/to",
                serde_json::json!(format!("0x{:040x}", 2)),
                "payment payload payer or amount mismatch",
            ),
            (
                "/payload/authorization/value",
                serde_json::json!("2"),
                "payment payload payer or amount mismatch",
            ),
            (
                "/payload/authorization/validAfter",
                serde_json::json!(u64::MAX.to_string()),
                "invalid signed validity interval",
            ),
            (
                "/payload/authorization/validBefore",
                serde_json::json!("1"),
                "invalid signed validity interval",
            ),
            (
                "/payload/authorization/validBefore",
                serde_json::json!(u64::MAX.to_string()),
                "invalid signed validity interval",
            ),
        ] {
            let mut changed = payload.clone();
            *changed.pointer_mut(pointer).unwrap() = replacement;
            let error = validate_payload(&changed, &selected, &payer).err().unwrap();
            assert_eq!(error.to_string(), reason, "{pointer}");
        }
        let mut permit2 = payload;
        permit2["payload"]["permit2Authorization"] = serde_json::json!({});
        assert_eq!(
            validate_payload(&permit2, &selected, &payer)
                .err()
                .unwrap()
                .to_string(),
            "unexpected Permit2 payload"
        );
    }
    #[test]
    fn successful_description_truncation_is_debug_only() {
        if crate::test_log_capture::run_in_child(
            "rotation::manager::offer_tests::successful_description_truncation_is_debug_only",
        ) {
            return;
        }
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(log.reopen().unwrap())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let original_offer = offer("1", 1);
        let challenge = serde_json::json!({
            "x402Version":2,
            "resource":{"url":"https://example.com/pay","description":"秘".repeat(501)},
            "accepts":[original_offer.clone()]
        });
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(402)
                .header("payment-required", STANDARD.encode(challenge.to_string()))
                .body(Vec::<u8>::new())
                .unwrap(),
        );
        let (prepared, selected, _) =
            prepare_challenge(&response, &SpendPolicy { max_atomic: None }).unwrap();
        let x402_types::proto::PaymentRequired::V2(prepared) = prepared else {
            panic!("expected v2 challenge");
        };
        let prepared = serde_json::to_value(prepared).unwrap();
        assert_eq!(
            prepared["resource"]["description"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            500
        );
        assert_eq!(selected.raw, original_offer);
        let logs = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            logs.contains("DEBUG") && logs.contains("description truncated"),
            "{logs}"
        );
        assert!(!logs.contains("WARN") && !logs.contains('秘'), "{logs}");
    }
    #[tokio::test]
    async fn body_only_v1_uses_the_owning_response_limit_once() {
        let v1 = serde_json::json!({"x402Version":1,"accepts":[{
            "scheme":"exact","network":"base","asset":USDC,"maxAmountRequired":"1",
            "resource":"http://localhost/pay","description":"legacy fixture","mimeType":"application/json",
            "payTo":format!("0x{:040x}",1),"maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}
        }]});
        // Whitespace makes the wire body exceed the default without inventing
        // a large offer or changing the amount authority.
        let mut body = vec![b' '; crate::limits::RESPONSE_BYTES + 1];
        body.extend_from_slice(v1.to_string().as_bytes());
        let response = |body: Vec<u8>| {
            reqwest::Response::from(
                axum::http::Response::builder()
                    .status(402)
                    .body(body)
                    .unwrap(),
            )
        };
        let error = crate::payment::bound_challenge(
            response(body.clone()),
            crate::limits::RESPONSE_BYTES,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("payment challenge rejected before signing")
        );
        let normalized = crate::payment::bound_challenge(response(body.clone()), body.len(), None)
            .await
            .unwrap();
        let (_, selected, _) = prepare_challenge(
            &normalized,
            &SpendPolicy {
                max_atomic: Some(U256::from(1)),
            },
        )
        .unwrap();
        assert_eq!(selected.version, 1);
        assert_eq!(selected.amount, U256::from(1));
        assert_eq!(selected.raw, v1["accepts"][0]);
    }
    #[test]
    fn sole_offer_ceiling_is_inclusive_and_unlimited_keeps_asset_validation() {
        let challenge = serde_json::json!({"x402Version":2,"accepts":[offer("100",1)]});
        assert_eq!(
            select_offer(
                &challenge,
                &SpendPolicy {
                    max_atomic: Some(U256::from(100))
                }
            )
            .unwrap()
            .amount,
            U256::from(100)
        );
        assert!(matches!(
            select_offer(
                &challenge,
                &SpendPolicy {
                    max_atomic: Some(U256::from(99))
                }
            )
            .err()
            .unwrap()
            .downcast_ref::<AdmissionError>(),
            Some(AdmissionError::PriceLimit(_))
        ));
        let mut large =
            serde_json::json!({"x402Version":2,"accepts":[offer(&U256::MAX.to_string(),1)]});
        assert_eq!(
            select_offer(&large, &SpendPolicy { max_atomic: None })
                .unwrap()
                .amount,
            U256::MAX
        );
        large["accepts"][0]["asset"] =
            serde_json::json!("0x0000000000000000000000000000000000000001");
        assert!(matches!(
            select_offer(&large, &SpendPolicy { max_atomic: None })
                .err()
                .unwrap()
                .downcast_ref::<AdmissionError>(),
            Some(AdmissionError::UnsupportedPayment(_))
        ));
    }
    #[test]
    fn lowest_supported_offer_wins_and_equal_prices_keep_exact_challenge_order() {
        let first = offer("100", 1);
        let second = offer("20", 2);
        let equal = offer("20", 3);
        let challenge = serde_json::json!({"x402Version":2,"accepts":[first,second,equal]});
        let selected = select_offer(
            &challenge,
            &SpendPolicy {
                max_atomic: Some(U256::from(100)),
            },
        )
        .unwrap();
        assert_eq!(selected.amount, U256::from(20));
        assert_eq!(selected.raw, challenge["accepts"][1]);
        assert_eq!(
            selected.payee,
            format!("0x{:040x}", 2).parse::<Address>().unwrap()
        );
    }
    #[test]
    fn unsupported_and_over_cap_offers_cannot_teach_an_affordable_price() {
        let mut unsupported = offer("1", 1);
        unsupported["scheme"] = serde_json::json!("upto");
        let challenge = serde_json::json!({"x402Version":2,"accepts":[unsupported,offer("101",2)]});
        let error = select_offer(
            &challenge,
            &SpendPolicy {
                max_atomic: Some(U256::from(100)),
            },
        );
        assert!(matches!(
            error.err().unwrap().downcast_ref::<AdmissionError>(),
            Some(AdmissionError::PriceLimit(_))
        ));
        let mut challenge = challenge;
        challenge["accepts"]
            .as_array_mut()
            .unwrap()
            .push(offer("50", 3));
        assert_eq!(
            select_offer(
                &challenge,
                &SpendPolicy {
                    max_atomic: Some(U256::from(100))
                },
            )
            .unwrap()
            .raw,
            challenge["accepts"][2]
        );
    }
    #[test]
    fn malformed_cheaper_or_equal_offer_does_not_hide_valid_exact_terms() {
        let mut cheap = offer("1", 1);
        cheap["extra"]["name"] = serde_json::json!("wrong domain");
        let mut equal = offer("20", 2);
        equal["maxTimeoutSeconds"] = serde_json::json!(0);
        let expected = offer("20", 3);
        let challenge = serde_json::json!({"x402Version":2,"accepts":[cheap,equal,expected]});
        let selected = select_offer(&challenge, &SpendPolicy { max_atomic: None }).unwrap();
        assert_eq!(selected.raw, challenge["accepts"][2]);
    }
    #[test]
    fn v2_legacy_amount_metadata_never_selects_or_limits_the_authorized_amount() {
        for legacy in [
            serde_json::json!("1"),
            serde_json::json!("5000001"),
            serde_json::json!("display only"),
            serde_json::json!(1),
            serde_json::json!(null),
            serde_json::json!({"maximum": "5000001"}),
        ] {
            let mut raw = offer("1", 1);
            raw["maxAmountRequired"] = legacy;
            let challenge = serde_json::json!({"x402Version":2,"accepts":[raw]});
            let selected = select_offer(
                &challenge,
                &SpendPolicy {
                    max_atomic: Some(U256::from(1)),
                },
            )
            .unwrap();
            assert_eq!(selected.amount, U256::from(1));
            assert_eq!(selected.raw, challenge["accepts"][0]);
        }
        for amount in [
            serde_json::json!(null),
            serde_json::json!(1),
            serde_json::json!("invalid"),
            serde_json::json!("0"),
            serde_json::json!("2"),
        ] {
            let mut raw = offer("1", 1);
            raw["amount"] = amount;
            raw["maxAmountRequired"] = serde_json::json!("1");
            let challenge = serde_json::json!({"x402Version":2,"accepts":[raw]});
            assert!(
                select_offer(
                    &challenge,
                    &SpendPolicy {
                        max_atomic: Some(U256::from(1))
                    }
                )
                .is_err()
            );
        }
    }
    #[test]
    fn v1_offer_uses_its_protocol_amount_and_preserves_ignored_metadata() {
        let valid_v1 = serde_json::json!({
            "scheme": "exact",
            "network": "base",
            "asset": USDC,
            "maxAmountRequired": "50000",
            "resource": "https://api.relayshield.net/v1/payg/phone-reputation",
            "description": "Phone reputation check",
            "mimeType": "application/json",
            "payTo": format!("0x{:040x}", 1),
            "maxTimeoutSeconds": 300,
            "amount": "1",
            "extra": {"name": "USD Coin", "version": "2", "maxAmountRequired":"1"},
            "outputSchema": {"input": {"type": "http"}}
        });
        let mut bad_mime = valid_v1.clone();
        bad_mime["maxAmountRequired"] = serde_json::json!("1");
        bad_mime["mimeType"] = serde_json::json!(123);
        let challenge = serde_json::json!({
            "x402Version": 1,
            "accepts": [bad_mime, valid_v1]
        });
        let selected = select_offer(
            &challenge,
            &SpendPolicy {
                max_atomic: Some(U256::from(50000)),
            },
        )
        .unwrap();
        assert_eq!(selected.version, 1);
        assert_eq!(selected.amount, U256::from(50000));
        assert_eq!(selected.raw, challenge["accepts"][1]);
    }

    #[tokio::test]
    async fn sdk_ignores_annotations_when_signing_exact_usdc_authority() {
        let signer = Arc::new(EvmSigner::from_slice(&[91; 32]).unwrap());
        for version in [1, 2] {
            let mut raw = offer("1", 1);
            raw["assetTransferMethod"] = serde_json::json!("permit2");
            raw["outputSchema"] = serde_json::json!([null, "opaque", 42]);
            raw["extra"]["asset"] = serde_json::json!("USDC");
            raw["extra"]["network"] = serde_json::json!("eip155:1");
            raw["extra"]["payTo"] = serde_json::json!(format!("0x{:040x}", 2));
            raw["extra"]["amount"] = serde_json::json!("999999999");
            raw["extra"]["eip712Domain"] = serde_json::json!({
                "name":"wrong", "version":"9", "chainId":1,
                "verifyingContract":format!("0x{:040x}",2)
            });
            if version == 1 {
                raw["network"] = "base".into();
                raw["maxAmountRequired"] = "1".into();
                raw["amount"] = "999999999".into();
                raw["extra"]["assetTransferMethod"] = "permit2".into();
                raw["resource"] = "https://example.com/pay".into();
                raw["description"] = "test".into();
            } else {
                raw["extra"]["assetTransferMethod"] = "eip3009".into();
            }
            let envelope = serde_json::json!({"x402Version":version,
                "resource":{"url":"https://example.com/pay"},"accepts":[raw.clone()]});
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .status(402)
                    .header("payment-required", STANDARD.encode(envelope.to_string()))
                    .body(Vec::<u8>::new())
                    .unwrap(),
            );
            let (challenge, selected, _) = prepare_challenge(
                &response,
                &SpendPolicy {
                    max_atomic: Some(U256::from(1)),
                },
            )
            .unwrap();
            assert_eq!(selected.raw, raw);
            let candidates = if version == 1 {
                crate::payment::BoundedClient(crate::payment::V1ExactClient::new(signer.clone()))
                    .accept(&challenge)
            } else {
                crate::payment::BoundedClient(V2Eip155ExactClient::new(signer.clone()))
                    .accept(&challenge)
            };
            let signed = selected.select(&candidates).unwrap().sign().await.unwrap();
            let payload: Value = serde_json::from_slice(&STANDARD.decode(signed).unwrap()).unwrap();
            validate_payload(&payload, &selected, &signer.address().to_string()).unwrap();
            assert_eq!(payload["payload"]["authorization"]["value"], "1");
            assert_eq!(
                crate::test_signatures::recover_exact(&payload),
                signer.address()
            );
        }
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[tokio::test]
    async fn independently_constructed_pool_handles_share_the_store_group_gate() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = super::super::store::Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            state,
            "shared",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(crate::rotation::config::positive_usdc("5").unwrap()),
            0
        )
        .unwrap();
        let (store, worker) = StoreHandle::spawn(state);
        let make = || {
            ManagedPool::new(
                store.clone(),
                pool.clone(),
                BaseRpc::new("http://127.0.0.1:1").unwrap(),
                SpendPolicy::dollars("5").unwrap(),
            )
            .unwrap()
        };
        let first = make();
        let second = make();
        assert!(Arc::ptr_eq(&first.gate, &second.gate));
        assert!(Arc::ptr_eq(&first.reconciliation, &second.reconciliation));
        assert!(!Arc::ptr_eq(&first.gate, &first.reconciliation));
        let guard = first.gate.lock().await;
        assert!(second.gate.try_lock().is_err());
        drop(guard);
        assert!(second.gate.try_lock().is_ok());
        drop(first);
        drop(second);
        drop(store);
        worker.await.unwrap();
    }
}
