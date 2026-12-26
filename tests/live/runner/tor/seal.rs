//! The scope and completion records independently name the same interval.
use super::{archive, control::Observed};
use crate::files;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const ARTIFACTS: [&str; 8] = [
    "tor-events.log",
    "tor.process.json",
    "tor-binary.sha256",
    "confinement.json",
    "client.sb",
    "identities.json",
    "identities-final.json",
    "http-scopes.json",
];
const MANIFEST: &str = "interval-manifest.json";

pub(super) fn complete(dir: &Path, events: &Observed, anchor: Option<&str>) -> Result<()> {
    let marker = completion_marker(&events.digest, events.lines.len(), anchor);
    files::publish(
        &dir.join("control-completion.json"),
        &serde_json::to_vec_pretty(&marker)?,
    )
}

pub(super) fn completion_marker(digest: &str, count: usize, anchor: Option<&str>) -> Value {
    let mut marker =
        json!({"version":1,"complete":true,"event_count":count,"events_sha256":digest});
    if let Some(anchor) = anchor {
        marker["interval_sha256"] = json!(anchor);
    }
    marker
}

fn manifest(
    dir: &Path,
    run: &str,
    sessions: &BTreeSet<String>,
    digests: BTreeMap<&str, String>,
) -> Result<Value> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid interval name")?;
    Ok(json!({"version":1,"run":run,"interval":name,"sessions":sessions,"artifacts":digests}))
}

pub(super) fn publish(
    dir: &Path,
    run: &str,
    sessions: &BTreeSet<String>,
    events: &Observed,
    expected: &BTreeMap<&str, String>,
) -> Result<()> {
    ensure!(
        !sessions.is_empty(),
        "Tor interval has no registered application sessions"
    );
    let mut digests = BTreeMap::new();
    for name in ARTIFACTS {
        let digest = files::hash_private(&dir.join(name))?;
        if let Some(original) = expected.get(name) {
            ensure!(
                original == &digest,
                "Tor artifact changed before completion"
            );
        }
        digests.insert(name, digest);
    }
    ensure!(
        digests["tor-events.log"] == events.digest,
        "Tor event log changed before completion"
    );
    let bytes = serde_json::to_vec_pretty(&manifest(dir, run, sessions, digests)?)?;
    let anchor = files::hash(&bytes);
    files::publish(&dir.join(MANIFEST), &bytes)?;
    let scope =
        json!({"version":2,"catalogs_fetched":false,"sessions":sessions,"interval_sha256":anchor});
    files::publish(
        &dir.join("session-scope.json"),
        &serde_json::to_vec_pretty(&scope)?,
    )?;
    complete(dir, events, Some(&anchor))
}

pub(super) fn scoped(dir: &Path) -> Result<bool> {
    for name in [
        "session-scope.json",
        MANIFEST,
        "identities-final.json",
        "http-scopes.json",
    ] {
        let path = dir.join(name);
        if path.try_exists()? || path.is_symlink() {
            return Ok(true);
        }
    }
    let marker = dir.join("control-completion.json");
    Ok(marker.is_symlink()
        || (marker.try_exists()? && archive::document(&marker)?.get("interval_sha256").is_some()))
}

pub(super) struct Verified {
    pub ids: BTreeSet<String>,
    pub client_sb_sha256: String,
    pub events: Vec<String>,
    pub identities: super::audit::Identities,
    pub scopes: Vec<x402_treazury::network::ScopeObservation>,
}
pub(super) fn verify(dir: &Path, run: &str) -> Result<Verified> {
    use x402_treazury::config_io::{decode_json, parse_json};
    let scope = archive::document(&dir.join("session-scope.json"))?;
    let marker = archive::document(&dir.join("control-completion.json"))?;
    let raw = files::read_private(&dir.join(MANIFEST))?;
    let anchor = files::hash(&raw);
    let ids: BTreeSet<String> = decode_json(&scope["sessions"])?;
    ensure!(
        !ids.is_empty(),
        "Tor interval has no registered application sessions"
    );
    ensure!(
        scope
            == json!({"version":2,"catalogs_fetched":false,"sessions":ids,"interval_sha256":anchor}),
        "Tor interval anchor mismatch"
    );
    let mut digests = BTreeMap::new();
    let mut retained = BTreeMap::new();
    for name in ARTIFACTS {
        let bytes = files::read_private(&dir.join(name))?;
        digests.insert(name, files::hash(&bytes));
        if !matches!(name, "identities.json" | "client.sb" | "tor-binary.sha256") {
            retained.insert(name, bytes);
        }
    }
    let client_sb_sha256 = digests["client.sb"].clone();
    ensure!(
        parse_json::<Value>(&raw)? == manifest(dir, run, &ids, digests)?,
        "Tor interval differs from retained artifacts"
    );
    let process: Value = parse_json(&retained["tor.process.json"])?;
    ensure!(
        process["success"] == true
            && process["valid_output"] == true
            && process["forced_kill"] == false,
        "incomplete Tor shutdown"
    );
    ensure!(
        parse_json::<Value>(&retained["confinement.json"])?["status"] == "qualified",
        "incomplete confinement"
    );
    let log = &retained["tor-events.log"];
    let events = archive::parse_events(log)?;
    ensure!(
        marker == completion_marker(&files::hash(log), events.len(), Some(&anchor)),
        "invalid scoped Tor completion marker"
    );
    Ok(Verified {
        ids,
        client_sb_sha256,
        events,
        identities: parse_json(&retained["identities-final.json"])?,
        scopes: parse_json(&retained["http-scopes.json"])?,
    })
}
