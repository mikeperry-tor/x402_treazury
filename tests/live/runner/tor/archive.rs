//! Offline interpretation of retained authenticated control evidence. No execution authority.
use super::{audit, identities};
use crate::{files, registry::Registry};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn document(path: &Path) -> Result<Value> {
    Ok(x402_treazury::config_io::parse_json(&files::read_private(
        path,
    )?)?)
}
pub(super) fn read_events(directory: &Path) -> Result<(Vec<u8>, Vec<String>)> {
    let event_path = directory.join("tor-events.log");
    let bytes = files::read_private(&event_path)?;
    let events = parse_events(&bytes)?;
    Ok((bytes, events))
}
pub(super) fn parse_events(bytes: &[u8]) -> Result<Vec<String>> {
    ensure!(
        bytes.is_empty() || bytes.ends_with(b"\n"),
        "incomplete trailing Tor event line"
    );
    let events: Vec<_> = std::str::from_utf8(bytes)?
        .lines()
        .map(str::to_owned)
        .collect();
    Ok(events)
}
pub(super) fn complete(marker: Option<&Value>, bytes: &[u8], count: usize) -> Result<bool> {
    let Some(marker) = marker else {
        return Ok(false);
    };
    ensure!(
        *marker == super::seal::completion_marker(&files::hash(bytes), count, None),
        "Tor control completion marker disagrees with retained events"
    );
    Ok(true)
}
fn initial_identities(initial: &audit::Identities, current: &audit::Identities) -> Result<()> {
    ensure!(
        current
            .iter()
            .all(|(label, identity)| identity.kind == "evm" || initial.contains_key(label)),
        "discovery/treasury identity set differs from original observation"
    );
    for (label, old) in initial {
        let new = current
            .get(label)
            .context("original identity disappeared")?;
        ensure!(
            old.user == new.user && old.password == new.password && old.kind == new.kind,
            "retained identity credentials differ from production derivation"
        );
        if old.kind != "evm" {
            ensure!(
                old.targets == new.targets,
                "configured observation endpoints differ from original identity export"
            );
        }
    }
    Ok(())
}
pub fn audit_run(state: &Path, run: &str, output: &Path) -> Result<u8> {
    let registry = Registry::open(state, true)?;
    // Do not race a serving owner or read its incomplete wallet transitions.
    let treasury = files::lock(&state.join("owner.lock"))?;
    let manifest = registry.observed_manifest(run)?;
    let pins = registry.pins(run)?;
    let catalogs = pins
        .catalogs
        .as_ref()
        .context("run has no frozen catalog evidence")?;
    let (snapshot, _) = catalogs.verify_archive(&manifest)?;
    ensure!(
        manifest.network.tor_mode == crate::manifest::TorMode::Owned,
        "offline Tor audit requires an originally owned-Tor run"
    );
    x402_treazury::config_io::decode_json::<x402_treazury::deployment::MetaConfig>(
        &snapshot["deployment"],
    )
    .context("unsupported archived deployment")?;
    let directory = manifest.evidence_dir.join(format!("{run}-tor-run"));
    files::directory(&directory)?;
    let status = x402_treazury::rotation::store::status_owned(
        state,
        &treasury,
        x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&manifest.treasury_id),
    )?;
    let pinned_client_sb = catalogs.files.get("client.sb").map(String::as_str);
    if super::seal::scoped(&directory)? {
        let pinned_client_sb =
            pinned_client_sb.context("scoped Tor archive lacks pinned client.sb")?;
        let report = registry.network_evidence(run)?;
        let count = super::resume::verify_intervals(
            &status,
            &manifest,
            &report,
            &snapshot,
            pinned_client_sb,
        )?;
        let result = json!({"version":1,"run":run,"qualification":"qualified","tor_intervals":count,
            "scope":"offline session-scoped Tor stream and confinement evidence only; no payment, cover or complete unlinkability claim"});
        files::publish(output, &serde_json::to_vec_pretty(&result)?)?;
        output!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(0);
    }

    if let Some(expected_sb) = pinned_client_sb {
        ensure!(
            files::hash_private(&directory.join("client.sb"))? == expected_sb,
            "retained Tor confinement profile differs from registry pin"
        );
    }

    let process = document(&directory.join("tor.process.json"))?;
    ensure!(
        process["success"] == true
            && process["valid_output"] == true
            && process["forced_kill"] == false,
        "owned Tor process did not retain complete clean shutdown evidence"
    );
    let confinement = document(&directory.join("confinement.json"))?;
    ensure!(
        confinement["status"] == "qualified",
        "original confinement checks incomplete"
    );
    let report = registry.network_evidence(run)?;
    let payments = super::scope::Sessions::default()
        .project(&manifest, &report)?
        .payments;
    let fetched = !manifest.start.pools.is_empty();
    let expected = identities::for_interval_status(
        &manifest,
        &snapshot,
        &status,
        |name| std::env::var(name).ok(),
        &payments,
        fetched,
    )?;
    let initial_bytes = files::read_private(&directory.join("identities.json"))?;
    let initial: audit::Identities = x402_treazury::config_io::parse_json(&initial_bytes)?;
    initial_identities(&initial, &expected)?;
    let (bytes, events) = read_events(&directory)?;
    let marker_path = directory.join("control-completion.json");
    let marker = if marker_path.try_exists()? || marker_path.is_symlink() {
        Some(document(&marker_path)?)
    } else {
        None
    };
    let complete = complete(marker.as_ref(), &bytes, events.len())?;
    let result = json!({"version":1,"run":run,"mode":"offline_reaudit",
        "events_sha256":files::hash(&bytes),"event_count":events.len(),
        "catalog_snapshot_sha256":catalogs.files["snapshot.json"],
        "initial_identities_sha256":files::hash(&initial_bytes),
        "control_evidence_complete":complete,"stream_checks":audit::verify(&expected,&events)?,
        "status":if complete {"stream_evidence_verified"} else {"observed_streams_only"},
        "scope":"Later read-only Tor stream audit; no execution, payment, scenario-completion or complete-unlinkability claim"});
    files::publish(output, &serde_json::to_vec_pretty(&result)?)?;
    if !complete {
        diagnostic!(
            "Tor re-audit: recorded streams pass, but the original run lacks a typed control-completion marker; whole-session isolation remains unqualified"
        );
    }
    output!("{}", serde_json::to_string_pretty(&result)?);
    Ok(if complete { 0 } else { 3 })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omitted_near_discovery_is_rejected_even_for_an_existing_destination() {
        let origin = x402_treazury::rotation::near::ORIGIN;
        let label = format!("discovery_{}", files::hash(origin));
        let target = "1click.chaindefuser.com:443".to_owned();
        let wallet = audit::Identity {
            user: "user".into(),
            password: "wallet".into(),
            kind: "evm".into(),
            targets: [target].into(),
            permitted: true,
            required: false,
            required_targets: Default::default(),
        };
        let initial = audit::Identities::from([("evm_pool_wallet".into(), wallet.clone())]);
        let mut current = initial.clone();
        current.insert(
            label,
            audit::Identity {
                password: "production-derived-discovery".into(),
                kind: "discovery".into(),
                ..wallet
            },
        );
        assert!(initial_identities(&initial, &current).is_err());
        initial_identities(&current, &current).unwrap();
    }
    #[test]
    fn reaudit_preserves_original_tokens_and_endpoint_constraints() {
        let identity = audit::Identity {
            user: "user".into(),
            password: "token".into(),
            kind: "treasury".into(),
            targets: ["indexer.example:443".into()].into(),
            required: true,
            required_targets: Default::default(),
            permitted: true,
        };
        let initial = audit::Identities::from([("treasury".into(), identity)]);
        initial_identities(&initial, &initial).unwrap();
        let mut changed = initial.clone();
        changed.get_mut("treasury").unwrap().password = "different".into();
        assert!(initial_identities(&initial, &changed).is_err());
        let mut changed = initial.clone();
        changed
            .get_mut("treasury")
            .unwrap()
            .targets
            .insert("new.example:443".into());
        assert!(initial_identities(&initial, &changed).is_err());
        assert!(initial_identities(&initial, &audit::Identities::new()).is_err());
    }
    #[test]
    fn missing_or_changed_completion_evidence_cannot_qualify_a_session() {
        let bytes = b"650 CIRC 1 BUILT\n";
        assert!(!complete(None, bytes, 1).unwrap());
        let marker =
            json!({"version":1,"complete":true,"event_count":1,"events_sha256":files::hash(bytes)});
        assert!(complete(Some(&marker), bytes, 1).unwrap());
        assert!(complete(Some(&marker), b"650 CIRC 2 BUILT\n", 1).is_err());
        assert!(complete(Some(&marker), bytes, 2).is_err());
        let mut extra = marker;
        extra["other"] = json!(false);
        assert!(complete(Some(&extra), bytes, 1).is_err());
    }
}

#[cfg(test)]
#[path = "archive_category_tests.rs"]
mod category_tests;
