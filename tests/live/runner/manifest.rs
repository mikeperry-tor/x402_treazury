use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub run_id: String,
    pub treasury_id: String,
    pub deployment: PathBuf,
    pub binary: PathBuf,
    pub evidence_dir: PathBuf,
    pub registry_authorization: String,
    pub start: Start,
    pub network: Network,
    pub limits: Limits,
    pub catalog: Catalog,
    pub windows: Vec<Window>,
    pub cases: Vec<Case>,
    pub phases: Vec<Phase>,
}
pub use x402_treazury::qualification::contract::{
    Catalog, Confinement, Limits, Network, Start, StartMode, TorMode,
};

impl Manifest {
    pub fn inputs(
        &self,
        confined: bool,
    ) -> x402_treazury::qualification::contract::QualificationInputs {
        x402_treazury::qualification::contract::QualificationInputs {
            treasury_id: self.treasury_id.clone(),
            start: self.start.clone(),
            network: self.network.clone(),
            limits: self.limits.clone(),
            catalog: self.catalog.clone(),
            confined,
            unsigned: self.cases.iter().all(|c| c.unsigned),
            outage: self
                .phases
                .iter()
                .any(|p| matches!(p.scenario, Scenario::TorOutage { .. })),
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub id: String,
    pub not_before: u64,
    pub not_after: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub server: String,
    pub source: String,
    pub tool: String,
    pub arguments: Map<String, Value>,
    pub reserve_usdc: String,
    pub reviewed_read_only: bool,
    #[serde(default)]
    pub unsigned: bool,
    /// Reviewed provider-body assertions; omission never certifies provider semantics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<crate::semantics::Check>,
    /// Successful help response must use this cache path; never grants a new request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_cache: Option<crate::help::ExpectedCache>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Phase {
    pub id: String,
    pub window: String,
    pub cases: Vec<String>,
    pub pools: Vec<String>,
    pub required: bool,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub scenario: Scenario,
}
// Nested tagged enum keeps scenario-specific unknown fields strictly rejected
// and routes variant payloads through records::decode so positional arrays fail.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scenario {
    Smoke {},
    Unsigned {},
    TorOutage {
        warm_case: String,
        cached_case: String,
        uncached_case: String,
    },
    ProviderSweep {},
    Concurrency {
        batches: Vec<Vec<String>>,
    },
    Rotation {
        refill_slots: u32,
        rounds: Vec<RotationRound>,
    },
    RefillService {
        refill_slots: u32,
        rounds: Vec<RotationRound>,
    },
    Lifecycle {
        refill_slots: u32,
        restart: Restart,
        rounds: Vec<RotationRound>,
    },
    Reliability {
        min_spacing_seconds: u64,
        later_utc_day: bool,
    },
}
impl<'de> Deserialize<'de> for Scenario {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Empty {}
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TorOutage {
            warm_case: String,
            cached_case: String,
            uncached_case: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Concurrency {
            batches: Vec<Vec<String>>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Rotation {
            refill_slots: u32,
            rounds: Vec<RotationRound>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Lifecycle {
            refill_slots: u32,
            restart: Restart,
            rounds: Vec<RotationRound>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reliability {
            min_spacing_seconds: u64,
            later_utc_day: bool,
        }
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let kind = map
            .remove("kind")
            .ok_or_else(|| D::Error::missing_field("kind"))?;
        let kind = kind
            .as_str()
            .ok_or_else(|| D::Error::custom("scenario kind must be a string"))?;
        let payload = Value::Object(map);
        let decode = |allowed: &[&str]| {
            let has_unknown = payload
                .as_object()
                .is_some_and(|obj| obj.keys().any(|key| !allowed.contains(&key.as_str())));
            move |_| {
                D::Error::custom(if has_unknown {
                    "unknown field"
                } else {
                    "invalid scenario payload"
                })
            }
        };
        match kind {
            "smoke" => {
                let _: Empty = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&[]))?;
                Ok(Self::Smoke {})
            }
            "unsigned" => {
                let _: Empty = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&[]))?;
                Ok(Self::Unsigned {})
            }
            "tor_outage" => {
                let v: TorOutage = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["warm_case", "cached_case", "uncached_case"]))?;
                Ok(Self::TorOutage {
                    warm_case: v.warm_case,
                    cached_case: v.cached_case,
                    uncached_case: v.uncached_case,
                })
            }
            "provider_sweep" => {
                let _: Empty = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&[]))?;
                Ok(Self::ProviderSweep {})
            }
            "concurrency" => {
                let v: Concurrency = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["batches"]))?;
                Ok(Self::Concurrency { batches: v.batches })
            }
            "rotation" => {
                let v: Rotation = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["refill_slots", "rounds"]))?;
                Ok(Self::Rotation {
                    refill_slots: v.refill_slots,
                    rounds: v.rounds,
                })
            }
            "refill_service" => {
                let v: Rotation = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["refill_slots", "rounds"]))?;
                Ok(Self::RefillService {
                    refill_slots: v.refill_slots,
                    rounds: v.rounds,
                })
            }
            "lifecycle" => {
                let v: Lifecycle = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["refill_slots", "restart", "rounds"]))?;
                Ok(Self::Lifecycle {
                    refill_slots: v.refill_slots,
                    restart: v.restart,
                    rounds: v.rounds,
                })
            }
            "reliability" => {
                let v: Reliability = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["min_spacing_seconds", "later_utc_day"]))?;
                Ok(Self::Reliability {
                    min_spacing_seconds: v.min_spacing_seconds,
                    later_utc_day: v.later_utc_day,
                })
            }
            _ => Err(D::Error::custom("unknown scenario kind")),
        }
    }
}
/// Each round stops depletion at one observed promotion, then uses separate calls.
/// Price is a reviewed estimate only; production challenges and caps remain authoritative.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RotationRound {
    pub pool: String,
    pub expected_price_usdc: String,
    pub depletion_cases: Vec<String>,
    pub service_cases: Vec<String>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
    QueuedRefill,
    SubmittedDeposit,
}
impl Scenario {
    pub fn refill_slots(&self) -> u32 {
        match self {
            Self::Rotation { refill_slots, .. }
            | Self::RefillService { refill_slots, .. }
            | Self::Lifecycle { refill_slots, .. } => *refill_slots,
            _ => 0,
        }
    }
}
pub fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub fn unique<'a>(values: impl IntoIterator<Item = &'a str>, label: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for value in values {
        ensure!(
            identifier(value) && seen.insert(value),
            "invalid/duplicate {label}"
        );
    }
    Ok(())
}
pub fn usdc(s: &str) -> Result<u64> {
    let n = x402_treazury::payment::SpendPolicy::dollars(s)?
        .max_atomic
        .context("finite USDC amount required")?;
    let n = u64::try_from(n)?;
    ensure!(n <= i64::MAX as u64, "USDC amount exceeds registry range");
    Ok(n)
}
impl Manifest {
    pub async fn load(path: &Path) -> Result<Self> {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        tokio::fs::File::open(path)
            .await?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= 4 * 1024 * 1024,
            "manifest exceeds 4194304 byte limit"
        );
        let mut m: Self = x402_treazury::config_io::parse_toml(std::str::from_utf8(&bytes)?)?;
        let file = std::fs::canonicalize(path)?;
        let parent = file.parent().context("manifest parent missing")?;
        for p in [&mut m.deployment, &mut m.binary, &mut m.evidence_dir] {
            if p.is_relative() {
                *p = parent.join(&*p);
            }
        }
        if let Some(p) = &mut m.network.tor_binary
            && p.is_relative()
        {
            *p = parent.join(&*p);
        }
        m.validate()?;
        Ok(m)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1
                && identifier(&self.run_id)
                && identifier(&self.registry_authorization),
            "unsupported version or invalid run/authorization identifier"
        );
        ensure!(
            !x402_treazury::config_io::treasury_id(&self.treasury_id)?.is_nil(),
            "treasury UUID must not be nil"
        );
        unique(self.start.pools.iter().map(String::as_str), "starting pool")?;
        ensure!(
            !self.cases.is_empty() && self.cases.len() <= 10000,
            "case count must be 1..10000"
        );
        ensure!(
            !self.phases.is_empty() && self.phases.len() <= 1000,
            "phase count must be 1..1000"
        );
        ensure!(
            !self.windows.is_empty() && self.windows.len() <= 1000,
            "window count must be 1..1000"
        );
        unique(self.cases.iter().map(|x| x.id.as_str()), "case")?;
        unique(self.phases.iter().map(|x| x.id.as_str()), "phase")?;
        unique(self.windows.iter().map(|x| x.id.as_str()), "window")?;
        for w in &self.windows {
            ensure!(
                w.not_before < w.not_after && w.not_after <= i64::MAX as u64,
                "window {} requires ordered nonzero end timestamps",
                w.id
            );
        }
        for c in &self.cases {
            ensure!(
                c.reviewed_read_only,
                "case {} requires explicit read-only review",
                c.id
            );
            unique([c.server.as_str()], "server")?;
            unique([c.source.as_str()], "source")?;
            ensure!(
                !c.tool.is_empty() && c.tool.len() <= 256,
                "invalid tool name"
            );
            let reserve = usdc(&c.reserve_usdc)?;
            crate::semantics::validate(&c.checks)?;
            ensure!(
                c.help_cache.is_none() || c.unsigned,
                "help_cache assertions require an unsigned case"
            );
            ensure!(
                (c.unsigned && reserve == 0) || (!c.unsigned && reserve > 0),
                "case {} unsigned/reservation mismatch",
                c.id
            );
        }
        let l = &self.limits;
        usdc(&l.total_test_budget_usdc)?;
        ensure!(
            (1..=64).contains(&l.max_in_flight) && l.new_funding_jobs <= 1000,
            "invalid concurrency/funding-job limits"
        );
        ensure!(
            (1..=604800).contains(&l.run_seconds),
            "run deadline must be 1..604800 seconds (seven days); no automatic extension"
        );
        for n in [l.phase_seconds, l.call_seconds, l.cleanup_seconds] {
            ensure!(
                (1..=86400).contains(&n),
                "call/phase/cleanup deadline must be 1..86400 seconds"
            );
        }
        ensure!(
            l.call_seconds <= l.phase_seconds && l.phase_seconds <= l.run_seconds,
            "call/phase/run deadlines must be ordered"
        );
        ensure!(
            l.post_batch_wait_ms <= 60_000 && l.post_batch_wait_ms <= l.phase_seconds * 1000,
            "post_batch_wait_ms must be 0..60000 and fit within the phase budget"
        );
        x402_treazury::qualification::contract::result_limit(l.result_bytes)?;
        match self.network.tor_mode {
            TorMode::Owned => ensure!(
                self.network.tor_binary.is_some(),
                "owned Tor requires executable reference"
            ),
            TorMode::Direct => ensure!(
                !self.network.require_isolation_evidence
                    && self.network.confinement == Confinement::None
                    && self.network.tor_binary.is_none(),
                "direct mode cannot claim Tor qualification"
            ),
            TorMode::External => ensure!(
                self.network.tor_binary.is_none(),
                "external Tor must not specify an owned executable"
            ),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scenario_rejects_positional_rotation_rounds_and_unknown_fields() {
        let valid = json!({
            "kind": "rotation",
            "refill_slots": 1,
            "rounds": [{
                "pool": "pool",
                "expected_price_usdc": "0.01",
                "depletion_cases": ["d0"],
                "service_cases": ["s0"]
            }]
        });
        assert!(x402_treazury::qualification::records::decode::<Scenario>(&valid).is_ok());

        for invalid in [
            json!({
                "kind": "rotation",
                "refill_slots": 1,
                "rounds": [["pool", "0.01", ["d0"], ["s0"]]]
            }),
            json!({
                "kind": "smoke",
                "unexpected": true
            }),
            json!(["smoke"]),
        ] {
            assert!(
                x402_treazury::qualification::records::decode::<Scenario>(&invalid).is_err(),
                "{invalid}"
            );
        }

        let toml_unknown = x402_treazury::config_io::parse_toml::<Scenario>(
            "kind = 'smoke'\nextra = 'SECRET_VALUE'\n",
        )
        .unwrap_err()
        .to_string();
        assert!(toml_unknown.contains("TOML unknown field"), "{toml_unknown}");
        assert!(!toml_unknown.contains("SECRET_VALUE"));
        assert!(!toml_unknown.contains("JSON"));
        assert!(
            x402_treazury::config_io::parse_toml::<Scenario>("refill_slots = 1\n").is_err()
        );
    }
}
