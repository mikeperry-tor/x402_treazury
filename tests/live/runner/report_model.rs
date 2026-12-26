//! One presentation model over the existing factual validators. Never grants authority.
use crate::manifest::{Manifest, TorMode};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Completed,
    Failed,
    Incomplete,
    NotAttempted,
    Unobserved,
    Disabled,
    NotRequested,
    Unknown,
}
impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
            Self::NotAttempted => "not attempted",
            Self::Unobserved => "unobserved",
            Self::Disabled => "disabled",
            Self::NotRequested => "not requested",
            Self::Unknown => "unknown",
        }
    }
}
fn state(value: &Value) -> State {
    match value.as_str() {
        Some("completed" | "COMPLETED" | "passed" | "PASSED" | "qualified") => State::Completed,
        Some("failed" | "FAILED") => State::Failed,
        Some(
            "incomplete"
            | "cancelled"
            | "PENDING"
            | "RESERVED"
            | "DISPATCHING"
            | "TRANSPORT_UNCERTAIN"
            | "RESPONSE_SAVED"
            | "manual_review_required"
            | "invalid"
            | "invalid_or_incomplete",
        ) => State::Incomplete,
        Some("UNATTEMPTED" | "not_started" | "not_executed" | "SKIPPED_TARGET_REACHED") => {
            State::NotAttempted
        }
        Some("not_observed" | "unobserved" | "UNOBSERVED") | None => State::Unobserved,
        Some("disabled") => State::Disabled,
        Some("not_required" | "not_requested") => State::NotRequested,
        _ => State::Unknown,
    }
}
#[derive(Serialize, Deserialize)]
pub struct Observation {
    pub scope: String,
    pub state: State,
    pub http_status: Option<u16>,
}
#[derive(Serialize, Deserialize)]
pub struct CaseOutcome {
    pub case: String,
    pub execution: State,
    pub mcp: State,
    pub semantics: State,
    pub payment: State,
    /// Only a canonical debit proof supplies an amount. Missing is never zero.
    pub verified_atomic: Option<u64>,
}
#[derive(Serialize, Deserialize)]
pub struct Provider {
    pub source: String,
    pub catalog: Vec<Observation>,
    pub help: Vec<Observation>,
    pub cases: Vec<CaseOutcome>,
}
#[derive(Serialize, Deserialize)]
pub struct SourceFunding {
    pub saved_accounting: State,
    pub observations: usize,
    pub reserved_jobs: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkEvidence {
    Direct,
    ExternalProxyOnly,
    OwnedControlAuditRequired,
}
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub source_inventory_complete: bool,
    pub providers: Vec<Provider>,
    pub source_funding: SourceFunding,
    pub lifecycle: Vec<Observation>,
    pub network: NetworkEvidence,
}
fn rows<'a>(r: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    r[key]
        .as_array()
        .with_context(|| format!("missing report section {key}"))
}
fn numeric(r: &Value, key: &str) -> Result<u64> {
    r[key]
        .as_u64()
        .with_context(|| format!("invalid report amount {key}"))
}
fn observation(scope: String, outcome: &Value, code: &Value) -> Result<Observation> {
    let http_status = if code.is_null() {
        None
    } else {
        let code = code.as_u64().context("invalid stage HTTP status")?;
        ensure!((100..=999).contains(&code), "invalid stage HTTP status");
        Some(code as u16)
    };
    Ok(Observation {
        scope,
        state: state(outcome),
        http_status,
    })
}
fn empty_observation(state: State) -> Vec<Observation> {
    vec![Observation {
        scope: "no_observation".into(),
        state,
        http_status: None,
    }]
}
// Keep stage reads lazy and ordered: malformed unused sections must not change
// which source/case first reports an error.
fn catalog_observations(source: &str, r: &Value) -> Result<Vec<Observation>> {
    let mut catalog = Vec::new();
    for phase in rows(r, "catalog_stages")? {
        for row in rows(phase, "sources")?
            .iter()
            .filter(|c| c["source"] == source)
        {
            catalog.push(observation(
                phase["phase"]
                    .as_str()
                    .context("catalog phase missing")?
                    .into(),
                &row["state"],
                &row["http_status"],
            )?);
        }
    }
    if catalog.is_empty() {
        catalog = empty_observation(State::Unobserved);
    }
    Ok(catalog)
}

fn case_observations(
    source: &str,
    m: &Manifest,
    r: &Value,
    cases: &BTreeMap<&str, &Value>,
    semantics: &[Value],
    proofs: &Value,
) -> Result<(Vec<Observation>, Vec<CaseOutcome>)> {
    let help_rows = rows(r, "help_stages")?;
    let help_degraded = help_rows
        .iter()
        .any(|h| h.get("case").is_none() && h["status"] == "invalid");
    let mut help = Vec::new();
    let mut outcomes = Vec::new();
    for case in m.cases.iter().filter(|c| c.source == source) {
        let row = cases
            .get(case.id.as_str())
            .context("manifest case missing from report")?;
        let execution = state(&row["execution"]);
        if let Some(h) = help_rows.iter().find(|h| h["case"] == case.id) {
            let mut observed =
                observation(case.id.clone(), &h["status"], &h["result"]["http_status"])?;
            if execution == State::NotAttempted {
                observed.state = State::NotAttempted;
            }
            help.push(observed);
        }
        let sem = semantics
            .iter()
            .find(|s| s["case"] == case.id)
            .context("provider semantic assessment missing")?;
        let verified_atomic = verified_debit(proofs, &case.id)?;
        let payment = if verified_atomic.is_some() {
            State::Completed
        } else if case.unsigned {
            State::NotRequested
        } else if execution == State::NotAttempted {
            State::NotAttempted
        } else {
            State::Incomplete
        };
        outcomes.push(CaseOutcome {
            case: case.id.clone(),
            execution,
            mcp: state(&row["semantic"]),
            semantics: state(&sem["status"]),
            payment,
            verified_atomic,
        });
    }
    if help_degraded {
        help.push(Observation {
            scope: "help_stages".into(),
            state: State::Incomplete,
            http_status: None,
        });
    } else if help.is_empty() {
        let unknown = m.cases.iter().any(|c| {
            c.source == source
                && c.unsigned
                && cases
                    .get(c.id.as_str())
                    .is_some_and(|r| r["execution"] != "UNATTEMPTED")
        });
        help = empty_observation(if unknown {
            State::Unobserved
        } else {
            State::NotAttempted
        });
    }
    Ok((help, outcomes))
}

fn verified_debit(proofs: &Value, case: &str) -> Result<Option<u64>> {
    let amount = &proofs["cases"][case];
    if proofs["status"] == "validated" && !amount.is_null() {
        Ok(Some(
            amount
                .as_str()
                .map(str::parse)
                .transpose()?
                .or_else(|| amount.as_u64())
                .context("invalid canonical debit amount")?,
        ))
    } else {
        Ok(None)
    }
}

pub fn build(m: &Manifest, config: &Value, r: &Value) -> Result<Report> {
    // Older config-only archives may lack the source inventory. Keep their known
    // case sources visible and explicitly avoid an exhaustive-inventory claim.
    let source_inventory_complete = config["sources"].is_object();
    let mut sources: BTreeSet<String> = config["sources"]
        .as_object()
        .map(|s| s.keys().cloned().collect())
        .unwrap_or_default();
    sources.extend(m.cases.iter().map(|c| c.source.clone()));
    ensure!(
        sources.len() <= 10000,
        "provider report exceeds 10000 sources; no partial report"
    );
    let cases: BTreeMap<_, _> = rows(r, "cases")?
        .iter()
        .map(|c| Ok((c["case"].as_str().context("case identity missing")?, c)))
        .collect::<Result<_>>()?;
    ensure!(
        cases.len() == m.cases.len(),
        "report case inventory mismatch"
    );
    let semantics = rows(r, "provider_semantics")?;
    let proofs = &r["canonical_api_debits"];
    let mut providers = Vec::new();
    for source in &sources {
        let catalog = catalog_observations(source, r)?;
        let (help, outcomes) = case_observations(source, m, r, &cases, semantics, proofs)?;
        providers.push(Provider {
            source: source.clone(),
            catalog,
            help,
            cases: outcomes,
        });
    }
    let lifecycle = rows(r, "rotation")?
        .iter()
        .enumerate()
        .map(|(i, row)| observation(format!("rotation_{i}"), &row["status"], &Value::Null))
        .collect::<Result<_>>()?;
    let accounting = &r["treasury_accounting"];
    Ok(Report {
        version: 2,
        source_inventory_complete,
        providers,
        source_funding: SourceFunding {
            saved_accounting: if accounting["status"] == "recorded" {
                State::Completed
            } else {
                state(&accounting["status"])
            },
            observations: accounting["observations"].as_array().map_or(0, Vec::len),
            reserved_jobs: numeric(r, "funding_jobs_reserved")?,
        },
        lifecycle,
        network: match m.network.tor_mode {
            TorMode::Direct => NetworkEvidence::Direct,
            TorMode::External => NetworkEvidence::ExternalProxyOnly,
            TorMode::Owned => NetworkEvidence::OwnedControlAuditRequired,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn provider_failure_payment_and_missing_stages_remain_independent() {
        let m = crate::tests::manifest();
        let config = json!({"sources":{"api":{},"unused":{}}});
        let mut r = json!({"cases":[{"case":"call","execution":"COMPLETED","semantic":"PASSED"}],
            "provider_semantics":[{"case":"call","status":"failed"}],
            "canonical_api_debits":{"status":"validated","cases":{"call":"14000"}},
            "catalog_stages":[{"phase":"initial_inspection","sources":[{"source":"api","state":"failed","http_status":429},{"source":"unused","state":"not_started"}]}],
            "help_stages":[],"rotation":[],
            "treasury_accounting":{"status":"unobserved"},"source_reserved_zatoshis":20,"funding_jobs_reserved":1});
        let report = build(&m, &config, &r).unwrap();
        let p = &report.providers[0];
        assert_eq!(p.catalog[0].http_status, Some(429));
        assert_eq!(p.help[0].state, State::NotAttempted);
        assert_eq!(p.cases[0].semantics, State::Failed);
        assert_eq!(p.cases[0].payment, State::Completed);
        assert_eq!(report.source_funding.saved_accounting, State::Unobserved);
        assert_eq!(report.providers[1].catalog[0].state, State::NotAttempted);
        assert!(report.providers[1].cases.is_empty());
        r["canonical_api_debits"]["cases"] = json!({});
        let report = build(&m, &config, &r).unwrap();
        assert_eq!(report.providers[0].cases[0].verified_atomic, None);
        assert_eq!(report.providers[0].cases[0].payment, State::Incomplete);
        r["cases"][0]["execution"] = json!("UNATTEMPTED");
        assert_eq!(
            build(&m, &config, &r).unwrap().providers[0].cases[0].payment,
            State::NotAttempted
        );
    }

    fn input() -> Value {
        json!({"cases":[{"case":"call","execution":"COMPLETED","semantic":"PASSED"}],
            "provider_semantics":[{"case":"call","status":"failed"}],
            "canonical_api_debits":{"status":"incomplete","cases":{}},
            "catalog_stages":[],"help_stages":[],"rotation":[],
            "treasury_accounting":{"status":"recorded","observations":[{}]},
            "source_reserved_zatoshis":20,"funding_jobs_reserved":1})
    }

    fn unobserved(value: &str) -> Value {
        json!([{"scope":"no_observation","state":value,"http_status":null}])
    }

    #[test]
    fn full_report_preserves_legacy_defaults_and_network_evidence() {
        let mut m = crate::tests::manifest();
        m.cases[0].unsigned = true;
        let r = input();
        for (mode, expected) in [
            (TorMode::Direct, "direct"),
            (TorMode::External, "external_proxy_only"),
            (TorMode::Owned, "owned_control_audit_required"),
        ] {
            m.network.tor_mode = mode;
            let report = serde_json::to_value(build(&m, &json!({}), &r).unwrap()).unwrap();
            assert_eq!(
                report,
                json!({
                    "version":2,"source_inventory_complete":false,
                    "providers":[{"source":"api","catalog":unobserved("unobserved"),
                        "help":unobserved("unobserved"),
                        "cases":[{"case":"call","execution":"completed","mcp":"completed",
                            "semantics":"failed","payment":"not_requested","verified_atomic":null}]}],
                    "source_funding":{"saved_accounting":"completed","observations":1,
                        "reserved_jobs":1},
                    "lifecycle":[],"network":expected
                })
            );
        }
        let report = build(&m, &json!({"sources":{"z_unused":{},"a_unused":{}}}), &r).unwrap();
        assert!(report.source_inventory_complete);
        assert_eq!(
            report
                .providers
                .iter()
                .map(|p| p.source.as_str())
                .collect::<Vec<_>>(),
            vec!["a_unused", "api", "z_unused"]
        );
        assert_eq!(report.providers[0].help[0].state, State::NotAttempted);
    }

    #[test]
    fn duplicate_evidence_selection_and_verified_zero_are_preserved() {
        let m = crate::tests::manifest();
        let mut r = input();
        r["cases"] = json!([
            {"case":"call","execution":"FAILED","semantic":"FAILED"},
            {"case":"call","execution":"UNATTEMPTED","semantic":"PASSED"}]);
        r["provider_semantics"] = json!([
            {"case":"call","status":"failed"},{"case":"call","status":"passed"}]);
        r["help_stages"] = json!([
            {"case":"call","status":"completed","result":{"http_status":204}},
            {"case":"call","status":"failed","result":{"http_status":9999}}]);
        r["catalog_stages"] = json!([{"phase":"first","sources":[
            {"source":"api","state":"failed","http_status":429},
            {"source":"api","state":"completed","http_status":200}]}]);
        for zero in [json!("0"), json!(0)] {
            r["canonical_api_debits"] = json!({"status":"validated","cases":{"call":zero}});
            let report = serde_json::to_value(build(&m, &json!({}), &r).unwrap()).unwrap();
            assert_eq!(
                report["providers"][0],
                json!({"source":"api",
                "catalog":[
                    {"scope":"first","state":"failed","http_status":429},
                    {"scope":"first","state":"completed","http_status":200}],
                "help":[{"scope":"call","state":"not_attempted","http_status":204}],
                "cases":[{"case":"call","execution":"not_attempted","mcp":"completed",
                    "semantics":"failed","payment":"completed","verified_atomic":0}]})
            );
        }
        r["canonical_api_debits"] = json!({"status":"incomplete","cases":{"call":"invalid"}});
        let report = build(&m, &json!({}), &r).unwrap();
        assert_eq!(report.providers[0].cases[0].payment, State::NotAttempted);
        assert_eq!(report.providers[0].cases[0].verified_atomic, None);
    }

    #[test]
    fn report_rejects_malformed_evidence_in_original_evaluation_order() {
        let m = crate::tests::manifest();
        let config = json!({"sources":{"api":{}}});
        let mut r = input();
        r["catalog_stages"] = json!([{"phase":"load","sources":[
            {"source":"api","state":"failed","http_status":99}]}]);
        r["help_stages"] = Value::Null;
        let error = |r: &Value| build(&m, &config, r).err().unwrap().to_string();
        assert_eq!(error(&r), "invalid stage HTTP status");
        r["catalog_stages"] = json!([]);
        assert_eq!(error(&r), "missing report section help_stages");
        r["help_stages"] = json!([]);
        r["provider_semantics"] = json!([]);
        assert_eq!(error(&r), "provider semantic assessment missing");
        r["provider_semantics"] = input()["provider_semantics"].clone();
        r["canonical_api_debits"] = json!({"status":"validated","cases":{"call":-1}});
        assert_eq!(error(&r), "invalid canonical debit amount");
        r["canonical_api_debits"] = json!({"status":"incomplete"});
        r["funding_jobs_reserved"] = json!("20");
        assert_eq!(error(&r), "invalid report amount funding_jobs_reserved");
        r["cases"] = json!([{ "case":"different" }]);
        assert_eq!(error(&r), "manifest case missing from report");
        r["cases"] = json!([]);
        assert_eq!(error(&r), "report case inventory mismatch");
    }

    #[test]
    fn source_limit_accepts_complete_boundary_and_rejects_overflow() {
        let mut m = crate::tests::manifest();
        m.cases.clear();
        let mut r = input();
        r["cases"] = json!([]);
        let sources: serde_json::Map<String, Value> = (0..10000)
            .map(|i| (format!("source_{i:05}"), json!({})))
            .collect();
        let mut config = json!({"sources": sources});
        let report = build(&m, &config, &r).unwrap();
        assert_eq!(report.providers.len(), 10000);
        config["sources"]["overflow"] = json!({});
        assert_eq!(
            build(&m, &config, &r).err().unwrap().to_string(),
            "provider report exceeds 10000 sources; no partial report"
        );
    }
}
