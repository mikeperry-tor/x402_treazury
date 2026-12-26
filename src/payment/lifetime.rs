//! Sign only the validated offer and restore its exact v2 metadata.
use super::{
    V1ExactClient,
    challenge::{Offer, validate_signed},
    signer::EvmSigner,
};
use crate::rotation::{error::AdmissionError, store::Authorization};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, sync::Arc};
use x402_chain_eip155::{V2Eip155ExactClient, V2Eip155UptoClient};
use x402_types::{proto::PaymentRequired, scheme::client::PaymentSelector};

pub(crate) const MAX_AUTHORITY_SECONDS: u64 = 300;

impl Offer {
    pub(crate) async fn sign(
        &self,
        signer: Arc<EvmSigner>,
        payer: &str,
        required: &PaymentRequired,
    ) -> Result<(String, Option<Authorization>)> {
        let mut schemes = x402_reqwest::ClientSchemes::default();
        match (self.version, self.scheme()) {
            (1, _) => schemes.push(V1ExactClient::new(signer)),
            (2, "upto") => schemes.push(V2Eip155UptoClient::new(signer)),
            _ => schemes.push(V2Eip155ExactClient::new(signer)),
        }
        let candidates = schemes.candidates(required);
        let candidate = self
            .select(&candidates)
            .context(AdmissionError::UnsupportedPayment(
                "SDK rejected selected payment requirements",
            ))?;
        let mut bytes = STANDARD.decode(candidate.sign().await.context("x402 signing failed")?)?;
        if self.version == 2 {
            let mut payload: BTreeMap<String, Box<RawValue>> = crate::strict_json::raw(&bytes)?;
            payload.insert("accepted".into(), self.original.clone());
            bytes = serde_json::to_vec(&payload)?;
        }
        let auth = validate_signed(&bytes, self, payer)?;
        Ok((STANDARD.encode(bytes), auth))
    }
}
#[cfg(test)]
#[path = "lifetime_tests.rs"]
mod tests;
