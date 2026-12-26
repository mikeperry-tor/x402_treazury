//! Runtime API relay handoff; the existing call owns acquisition and conversion.
use super::{adapters::TargetRequest, sequence::Contract};
use crate::{
    network::acquisition::Failure,
    output::HttpOutput,
    payment::{PaidClient, SubmissionProgress},
};
use anyhow::Result;
use std::sync::Arc;

pub(crate) struct PreparedApi {
    client: PaidClient,
    target: TargetRequest,
    prepared: super::sequence::Prepared,
}

/// Keep the origin response until at least one adapter accepts the whole request.
pub(crate) fn prepare(
    client: &PaidClient,
    request: &reqwest::Request,
) -> Result<Option<PreparedApi>> {
    let client = client.relay_authority();
    if !client.has_document_authority() {
        return Ok(None);
    }
    let Some(relay) = client.request_relay() else {
        return Ok(None);
    };
    let body = match request.body() {
        Some(body) => match body.as_bytes() {
            Some(bytes) => Some(bytes.to_vec()),
            None => return Ok(None),
        },
        None => None,
    };
    let target = TargetRequest {
        method: request.method().clone(),
        url: request.url().clone(),
        headers: request.headers().clone(),
        body,
        allowed_origins: Vec::new(),
    };
    let prepared = relay.prepare(&target, client.response_limit())?;
    Ok((!prepared.is_empty()).then_some(PreparedApi {
        client,
        target,
        prepared,
    }))
}

pub(crate) fn rejects_destination(error: &anyhow::Error) -> bool {
    error.is::<super::adapters::PolicyViolation>()
}

pub(crate) async fn fallback(
    client: &PaidClient,
    request: &reqwest::Request,
    failure: Failure,
    progress: &SubmissionProgress,
    capacity: &[Arc<crate::network::DiscoveryCapacity>],
) -> Result<(HttpOutput, Option<crate::payment::ResponseFacts>)> {
    if failure.fallback
        && let Ok(Some(plan)) = prepare(client, request)
    {
        return plan.acquire(progress, capacity, failure.retry_after).await;
    }
    Err(failure.error)
}

impl PreparedApi {
    // Relay payment re-enters PaidClient with recursive fallback disabled.
    pub(crate) fn acquire<'a>(
        self,
        progress: &'a SubmissionProgress,
        capacity: &'a [Arc<crate::network::DiscoveryCapacity>],
        retry_after: Option<crate::network::RetryAfter>,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<(HttpOutput, Option<crate::payment::ResponseFacts>)>,
    > {
        Box::pin(async move {
            let Self {
                client,
                target,
                prepared,
            } = self;
            tracing::info!("Configured paid relay selected as fallback for this API request");
            let result = prepared
                .acquire(
                    client.clone(),
                    &super::sequence::AcquireRequest {
                        target: &target,
                        contract: if client.directory_response() {
                            Contract::Directory
                        } else {
                            Contract::Api
                        },
                        // PaidClient adds the charge warning with the original method.
                        failure_error: super::TargetFailure::diagnostic,
                        budget: super::sequence::AcquireBudget {
                            limit: client.response_limit(),
                            setting: "max_response_bytes",
                            outer_limit: Some(client.response_limit()),
                            help_limit: client.max_help_bytes(),
                            timeout: client.timeout(),
                        },
                        capacity,
                        initial_delay: retry_after,
                    },
                    None,
                )
                .await;
            if result.as_ref().is_ok_and(|r| r.payment_may_have_occurred)
                || result.as_ref().is_err_and(crate::payment::may_have_charged)
            {
                progress.mark_possible();
            }
            let response = Arc::unwrap_or_clone(result?);
            let mime_type = if target.method == reqwest::Method::HEAD {
                Some("text/plain".into())
            } else {
                response
                    .headers
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.split(';').next().unwrap().trim().to_ascii_lowercase())
            };
            let facts = crate::payment::ResponseFacts {
                provider: response.provider_status,
                destination: reqwest::StatusCode::from_u16(response.status).ok(),
                unsigned_target: true,
                ..Default::default()
            };
            Ok((
                HttpOutput {
                    observed_price: None,
                    bytes: response.body,
                    mime_type,
                    paid_submission: false,
                    relay_payment_may_have_occurred: response.payment_may_have_occurred,
                    advisories: Vec::new(),
                },
                Some(facts),
            ))
        })
    }
}
