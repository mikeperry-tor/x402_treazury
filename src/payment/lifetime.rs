//! Bound newly signed authority without changing the seller's accepted offer.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use x402_types::{
    proto::{OriginalJson, PaymentRequired},
    scheme::{
        X402SchemeId,
        client::{PaymentCandidate, PaymentCandidateSigner, X402Error, X402SchemeClient},
    },
};

pub(crate) const MAX_AUTHORITY_SECONDS: u64 = 300;

pub(crate) struct BoundedClient<C>(pub(crate) C);

impl<C: X402SchemeId> X402SchemeId for BoundedClient<C> {
    fn x402_version(&self) -> u8 {
        self.0.x402_version()
    }
    fn namespace(&self) -> &str {
        self.0.namespace()
    }
    fn scheme(&self) -> &str {
        self.0.scheme()
    }
}

impl<C: X402SchemeClient> X402SchemeClient for BoundedClient<C> {
    fn accept(&self, required: &PaymentRequired) -> Vec<PaymentCandidate> {
        let offers = match required {
            PaymentRequired::V1(value) => &value.accepts,
            PaymentRequired::V2(value) => &value.accepts,
        };
        let mut candidates = Vec::new();
        let mut challenge = match required {
            PaymentRequired::V1(value) => PaymentRequired::V1(value.clone()),
            PaymentRequired::V2(value) => PaymentRequired::V2(value.clone()),
        };
        // Process offers independently: identical payment fields may carry distinct
        // opaque metadata, and each resulting signer must retain its own original.
        for original in offers {
            let Ok(mut offer) = crate::strict_json::raw::<BTreeMap<String, Box<RawValue>>>(
                original.0.get().as_bytes(),
            ) else {
                continue;
            };
            let Some(timeout) = offer
                .get("maxTimeoutSeconds")
                .and_then(|value| crate::strict_json::from_str::<u64>(value.get()).ok())
                .filter(|value| *value > 0)
            else {
                continue;
            };
            if let Some(extra) = offer.get_mut("extra") {
                let Some(filtered) = signing_extra(extra, self.scheme(), self.x402_version())
                else {
                    continue;
                };
                *extra = filtered;
            } else if self.scheme() == "exact" {
                continue;
            }
            offer.insert(
                "maxTimeoutSeconds".into(),
                serde_json::value::to_raw_value(&timeout.min(MAX_AUTHORITY_SECONDS))
                    .expect("integer serialization"),
            );
            let bounded = OriginalJson(
                serde_json::value::to_raw_value(&offer).expect("JSON value serialization"),
            );
            match &mut challenge {
                PaymentRequired::V1(value) => {
                    value.accepts = vec![bounded];
                }
                PaymentRequired::V2(value) => {
                    value.accepts = vec![bounded];
                }
            };
            for mut candidate in self.0.accept(&challenge) {
                candidate.signer = Box::new(OriginalOfferSigner {
                    inner: candidate.signer,
                    original: match required {
                        PaymentRequired::V1(_) => None,
                        PaymentRequired::V2(_) => Some(original.clone()),
                    },
                });
                candidates.push(candidate);
            }
        }
        candidates
    }
}

// The pinned SDK decodes extra through an intermediate numeric value and
// can treat an unknown explicit method as implicit EIP-3009. Keep only the
// fields each client reads, validating the selector before SDK admission.
fn signing_extra(raw: &RawValue, scheme: &str, version: u8) -> Option<Box<RawValue>> {
    let mut fields: BTreeMap<String, &RawValue> =
        crate::strict_json::raw(raw.get().as_bytes()).ok()?;
    if scheme == "exact" {
        // Only v2 defines a transfer selector. The v1 SDK otherwise signs
        // with an empty domain when the seller omits the token metadata.
        if version == 1 {
            fields.remove("assetTransferMethod");
        }
        let string =
            |key: &str| crate::strict_json::from_str::<String>(fields.get(key)?.get()).ok();
        let method = fields
            .get("assetTransferMethod")
            .map(|raw| crate::strict_json::from_str::<String>(raw.get()))
            .transpose()
            .ok()?;
        match method.as_deref() {
            Some("permit2") => {}
            None | Some("eip3009")
                if string("name")? == "USD Coin" && string("version")? == "2" => {}
            _ => return None,
        }
        fields.retain(|key, _| matches!(key.as_str(), "assetTransferMethod" | "name" | "version"));
    } else {
        fields.retain(|key, _| {
            matches!(
                key.as_str(),
                "facilitatorAddress" | "extensions" | "name" | "version"
            )
        });
    }
    serde_json::value::to_raw_value(&fields).ok()
}

struct OriginalOfferSigner {
    inner: Box<dyn PaymentCandidateSigner + Send + Sync>,
    original: Option<OriginalJson>,
}

#[async_trait::async_trait]
impl PaymentCandidateSigner for OriginalOfferSigner {
    async fn sign_payment(&self) -> Result<String, X402Error> {
        let signed = self.inner.sign_payment().await?;
        let Some(original) = &self.original else {
            return Ok(signed);
        };
        // accepted is envelope metadata, outside the signed authorization. Restore
        // its raw JSON, including opaque numbers; the SDK owns all signed fields.
        let bytes = STANDARD
            .decode(signed)
            .map_err(|_| X402Error::SigningError("invalid SDK payment encoding".into()))?;
        let mut payload: BTreeMap<String, Box<RawValue>> = crate::strict_json::raw(&bytes)?;
        payload.insert("accepted".into(), original.0.clone());
        Ok(STANDARD.encode(serde_json::to_vec(&payload)?))
    }
}

#[cfg(test)]
#[path = "lifetime_tests.rs"]
mod tests;
