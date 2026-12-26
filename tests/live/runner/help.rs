//! Help retrieval/cache evidence, independent of outer MCP success.
use crate::events::QualificationEvent as Event;
use crate::manifest::Manifest;
use crate::registry::{
    decisions::{Assessment, Check, Status},
    projection::CurrentEvent,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedCache {
    Fetch,
    Hit,
    Shared,
}

pub(crate) fn assess(
    m: &Manifest,
    events: &[CurrentEvent],
    claim_count: Option<usize>,
) -> Result<Vec<Check>> {
    let cases: BTreeMap<_, _> = m.cases.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut claims = BTreeMap::new();
    let mut closed = BTreeSet::new();
    let mut starts = BTreeMap::new();
    let mut ends = BTreeMap::new();
    for record in events {
        match &record.detail {
            Event::ApplicationClaim(e) => {
                ensure!(
                    claims.insert(e.case.as_str(), e.as_ref()).is_none(),
                    "duplicate help claim"
                );
            }
            Event::ApplicationFinished(e) => {
                closed.insert(e.case.as_str());
            }
            Event::ApplicationHelp(e) => {
                let id = e.case.as_str();
                ensure!(cases.contains_key(id), "unknown help case");
                let claim = claims.get(id).context("help observation before claim")?;
                ensure!(
                    !closed.contains(id) && claim.session == e.session,
                    "help event outside claimed session/interval"
                );
                let at = e.observed_micros;
                ensure!(
                    claim.started_micros <= at,
                    "help observation precedes claim time"
                );
                match e.result["status"].as_str() {
                    Some("started") => {
                        ensure!(
                            e.cache.is_none() && starts.insert(id, e.as_ref()).is_none(),
                            "invalid/duplicate help start"
                        );
                    }
                    Some("succeeded" | "failed") => {
                        let start = starts.get(id).context("help result lacks start")?;
                        ensure!(
                            start.observed_micros <= at && ends.insert(id, e.as_ref()).is_none(),
                            "invalid/duplicate help completion"
                        );
                        ensure!(
                            matches!(e.cache.as_deref(), Some("fetch" | "hit" | "shared")),
                            "invalid help cache outcome"
                        );
                        if e.result["status"] == "succeeded" {
                            ensure!(e.result["bytes"].as_u64().is_some(), "help size missing");
                        } else {
                            ensure!(
                                e.cache.as_deref() == Some("fetch")
                                    && matches!(
                                        e.result["failure_category"].as_str(),
                                        Some(
                                            "http_connect"
                                                | "http_timeout"
                                                | "http_status"
                                                | "other"
                                        )
                                    ),
                                "invalid help failure outcome"
                            );
                            ensure!(
                                e.result["http_status"].is_null()
                                    || e.result["http_status"]
                                        .as_u64()
                                        .is_some_and(|code| (100..=999).contains(&code)),
                                "invalid help HTTP status code"
                            );
                        }
                    }
                    _ => anyhow::bail!("unknown help stage status"),
                }
            }
            _ => (),
        }
    }
    let valid = claim_count == Some(claims.len());
    let rows: Vec<_> = m
        .cases
        .iter()
        .filter(|c| c.help_cache.is_some() || starts.contains_key(c.id.as_str()))
        .map(|c| {
            let end = ends.get(c.id.as_str()).copied();
            let expected = c.help_cache.map(|v| serde_json::to_value(v).expect("enum"));
            let cache_val = end.and_then(|e| e.cache.as_deref()).map(|s| json!(s));
            let status = match end.filter(|_| valid) {
                None => Status::Incomplete,
                Some(end)
                    if end.result["status"] == "failed"
                        || expected.as_ref().is_some_and(|v| Some(v) != cache_val.as_ref()) =>
                {
                    Status::Failed
                }
                Some(_) => Status::Passed,
            };
            Check {
                case: c.id.clone(),
                required: expected.is_some(),
                assessment: Assessment::new(
                    status,
                    json!({"expected_cache":expected,
                        "cache":end.filter(|_|valid).map(|e| json!(e.cache)),
                        "result":end.filter(|_|valid).map(|e| e.result.clone()),
                        "meaning":"Application cache-path observation, not proof of Tor stream isolation or same-channel reuse."}),
                ),
            }
        })
        .collect();
    Ok(rows)
}
#[cfg(test)]
fn report(m: &Manifest, r: &Value) -> Result<Value> {
    let raw = r["runtime_events"]
        .as_array()
        .context("help runtime events missing")?;
    let events = CurrentEvent::from_values(raw)?;
    Ok(serde_json::to_value(assess(
        m,
        &events,
        r["application_evidence"]["claims"]
            .as_u64()
            .map(|n| n as usize),
    )?)?)
}
#[cfg(test)]
fn qualification(r: &Value, selected: Option<&[String]>) -> Result<(bool, bool)> {
    let checks = crate::registry::decisions::Scenarios::fixture(
        &json!({"provider_semantics":[],"help_stages":r["help_stages"]}),
    )?;
    Ok(checks.qualification(selected))
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Manifest, Value) {
        let mut m = crate::tests::manifest();
        m.cases[0].help_cache = Some(ExpectedCache::Hit);
        let r = json!({"application_evidence":{"claims":1},"runtime_events":[
            {"kind":"application_claim","detail":{"case":"call","session":"s","server":"main","source":"api","tool":"api_read","mode":"unsigned","started_micros":1}},
            {"kind":"application_help","detail":{"case":"call","session":"s","observed_micros":2,"cache":null,"result":{"status":"started"}}},
            {"kind":"application_help","detail":{"case":"call","session":"s","observed_micros":3,"cache":"hit","result":{"status":"succeeded","bytes":100}}}]});
        (m, r)
    }
    #[test]
    fn expectations_gate_success_and_preserve_missing_evidence() {
        let (mut m, mut r) = fixture();
        assert_eq!(report(&m, &r).unwrap()[0]["status"], "passed");
        m.cases[0].help_cache = Some(ExpectedCache::Fetch);
        assert_eq!(report(&m, &r).unwrap()[0]["status"], "failed");
        r["runtime_events"].as_array_mut().unwrap().pop();
        assert_eq!(report(&m, &r).unwrap()[0]["status"], "incomplete");
        r["runtime_events"] = json!([]);
        assert_eq!(report(&m, &r).unwrap()[0]["status"], "incomplete");
        r["help_stages"] = report(&m, &r).unwrap();
        assert_eq!(qualification(&r, None).unwrap(), (false, false));
        assert_eq!(
            qualification(&r, Some(&["different".into()])).unwrap(),
            (true, true)
        );
    }
    #[test]
    fn errors_and_bad_correlations_cannot_qualify_cache_reuse() {
        let (m, r) = fixture();
        for (field, value) in [("session", json!("other")), ("observed_micros", json!(0))] {
            let mut bad = r.clone();
            bad["runtime_events"][2]["detail"][field] = value;
            assert!(report(&m, &bad).is_err());
        }
        let mut bad = r.clone();
        let duplicate = bad["runtime_events"][2].clone();
        bad["runtime_events"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        assert!(report(&m, &bad).is_err());
        let mut unknown = r.clone();
        unknown["application_evidence"] = json!({"status":"invalid_or_incomplete"});
        assert_eq!(report(&m, &unknown).unwrap()[0]["status"], "incomplete");
        let mut failed = r;
        failed["runtime_events"][2]["detail"]["cache"] = json!("fetch");
        failed["runtime_events"][2]["detail"]["result"] =
            json!({"status":"failed","failure_category":"http_timeout"});
        assert_eq!(report(&m, &failed).unwrap()[0]["status"], "failed");
    }
}
