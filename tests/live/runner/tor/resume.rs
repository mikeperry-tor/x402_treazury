//! Read-only verification of retained Tor intervals, including historical continuations.
use super::{
    archive::{complete, document, read_events},
    audit, identities, scope,
};
use crate::{files, manifest::Manifest};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

fn validate_identity(old: &audit::Identities, derived: &audit::Identities) -> Result<()> {
    for (name, entry) in old {
        let expected = derived
            .get(name)
            .context("prior Tor identity is not derived from this deployment")?;
        ensure!(
            entry.user == expected.user
                && entry.password == expected.password
                && entry.kind == expected.kind
                && entry.targets == expected.targets
                && entry.permitted == expected.permitted
                && entry.required == expected.required
                && entry.required_targets == expected.required_targets,
            "prior Tor credentials or destinations differ from production derivation"
        );
    }
    ensure!(
        derived
            .iter()
            .filter(|(_, v)| v.kind != "evm" || v.required)
            .all(|(name, _)| old.contains_key(name)),
        "prior Tor map omitted a discovery, treasury, or required wallet identity"
    );
    Ok(())
}
fn interval(
    path: &Path,
    status: &x402_treazury::rotation::store::Status,
    m: &Manifest,
    report: &Value,
    snapshot: &Value,
) -> Result<BTreeSet<String>> {
    files::directory(path)?;
    let scope = document(&path.join("session-scope.json"))?;
    ensure!(
        scope["version"] == 1,
        "prior Tor interval lacks supported session scope; observation only"
    );
    ensure!(
        scope["catalogs_fetched"] == false,
        "Tor interval catalog scope differs from its preparation kind"
    );
    let raw_ids: Vec<String> = serde_json::from_value(scope["sessions"].clone())?;
    let ids: BTreeSet<String> = raw_ids.iter().cloned().collect();
    ensure!(ids.len() == raw_ids.len(), "duplicate Tor interval session");
    let projected = scope::Sessions::including(report, &ids)?.project(m, report)?;
    let derived = identities::for_interval_status(
        &projected.manifest,
        snapshot,
        status,
        |name| std::env::var(name).ok(),
        &projected.payments,
        false,
    )?;
    let process = document(&path.join("tor.process.json"))?;
    ensure!(
        process["success"] == true
            && process["valid_output"] == true
            && process["forced_kill"] == false,
        "prior Tor process lacks complete clean shutdown evidence"
    );
    ensure!(
        document(&path.join("confinement.json"))?["status"] == "qualified",
        "prior confinement was not qualified"
    );
    let map_path = path.join("identities-final.json");
    let map: audit::Identities = x402_treazury::config_io::parse_json(&files::read_private(&map_path)?)?;
    validate_identity(&map, &derived)?;
    let (bytes, events) = read_events(path)?;
    let marker = document(&path.join("control-completion.json"))?;
    complete(Some(&marker), &bytes, events.len())?;
    let scopes = super::http_scopes::from_report(report, &ids)?;
    let scope_path = path.join("http-scopes.json");
    if scope_path.try_exists()? || scope_path.is_symlink() {
        let archived: Vec<x402_treazury::network::ScopeObservation> =
            serde_json::from_value(document(&scope_path)?)?;
        ensure!(
            archived == scopes,
            "prior HTTP scopes differ from registered session evidence"
        );
    } else {
        ensure!(scopes.is_empty(), "prior HTTP scope evidence is missing");
    }
    audit::verify_with_scopes(&map, &scopes, &events)?;
    Ok(ids)
}
fn is_interval(run: &str, name: &str) -> bool {
    name == format!("{run}-tor-run")
        || name
            .strip_prefix(&format!("{run}-tor-resume_"))
            .is_some_and(|suffix| {
                uuid::Uuid::parse_str(suffix).is_ok_and(|id| id.to_string() == suffix)
            })
}
pub fn verify_intervals(
    status: &x402_treazury::rotation::store::Status,
    m: &Manifest,
    report: &Value,
    snapshot: &Value,
) -> Result<usize> {
    let sessions = scope::Sessions::prior(report)?;
    let mut count = 0usize;
    let mut covered = BTreeSet::new();
    for entry in std::fs::read_dir(&m.evidence_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("non-UTF8 Tor evidence path")?;
        if is_interval(&m.run_id, name) {
            count += 1;
            ensure!(
                count <= 1000,
                "resume exceeds 1000 prior Tor intervals; no evidence omitted"
            );
            let ids = interval(&entry.path(), status, m, report, snapshot)?;
            for id in ids {
                ensure!(
                    covered.insert(id),
                    "application session claimed by two Tor intervals"
                );
            }
        }
    }
    ensure!(
        count > 0,
        "paid Tor resume has no prior supervision evidence"
    );
    ensure!(
        &covered == sessions.ids(),
        "prior application sessions lack complete Tor interval coverage"
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    #[test]
    fn other_runs_with_similar_names_are_not_adopted_as_intervals() {
        let suffix = "11111111-1111-4111-8111-111111111111";
        assert!(is_interval("run", "run-tor-run"));
        assert!(is_interval("run", &format!("run-tor-resume_{suffix}")));
        assert!(!is_interval("run", "run-tor"));
        assert!(!is_interval("run", &format!("run-tor-resume_{suffix}-tor")));
        assert!(!is_interval("run", "run-tor-resume_not_a_uuid"));
        assert!(!is_interval("run", "other-tor"));
    }
    #[test]
    fn unsigned_interval_reaudit_uses_registered_scope_and_keyless_permissions() {
        unsigned_interval("help.test");
    }

    #[test]
    fn unsigned_interval_reaudit_uses_the_lonestar_rates_origin() {
        unsigned_interval("rates.lonestaroracle.xyz");
    }

    fn unsigned_interval(host: &str) {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = x402_treazury::rotation::store::Store::create(
            &state,
            &dir.path().join("key"),
            1,
            b"public fixture",
        )
        .unwrap();
        let mut m = crate::tests::manifest();
        let status = store.status().unwrap();
        m.treasury_id = status.treasury_id.clone();
        m.start.pools.clear();
        m.cases.iter_mut().for_each(|case| case.unsigned = true);
        let mut snapshot = json!({"deployment":{"network":{"mode":"tor","socks_endpoint":"127.0.0.1:19050"}},
            "sources":{"api":{"settings":{"help_url":"https://help.test/llms.txt"}}},
            "inventory":[{"server":"main","tools":[{"source":"api","name":"api_read","help_url":"https://help.test/llms.txt"}]}]});
        if host == "rates.lonestaroracle.xyz" {
            identities::use_lonestar_rates(&mut m, &mut snapshot);
        }
        let identities_for = |payments: &[Value]| {
            identities::for_interval_status(&m, &snapshot, &status, |_| None, payments, false)
        };
        let map = identities_for(&[]).unwrap();
        assert!(identities_for(&[json!({"case":m.cases[0].id,"wallet":"w1"})]).is_err());
        let discovery = map
            .values()
            .find(|identity| identity.targets.contains(&format!("{host}:443")))
            .unwrap();
        assert!(discovery.required);
        assert!(
            map.values()
                .all(|id| !id.targets.contains("lonestaroracle.xyz:443") || !id.required)
        );
        let scope = x402_treazury::network::ScopeObservation {
            canonical: (discovery.user.clone(), discovery.password.clone()),
            scope: ("scope-user".into(), "public-scope-fixture".into()),
            origin: format!("https://{host}"),
        };
        let report = json!({"runtime_events":[
            {"kind":"application_session","detail":{"session":"session"}},
            {"kind":"application_claim","detail":{"session":"session","case":m.cases[0].id,"server":"main","source":"api","tool":m.cases[0].tool}},
            {"kind":"application_network_scope","detail":{"session":"session","observation":scope}}
        ]});
        let evidence = dir.path().join("evidence");
        files::create_dir(&evidence).unwrap();
        let publish = |name: &str, value: Value| {
            files::publish(&evidence.join(name), &serde_json::to_vec(&value).unwrap()).unwrap()
        };
        publish(
            "session-scope.json",
            json!({"version":1,"catalogs_fetched":false,"sessions":["session"]}),
        );
        publish("identities-final.json", serde_json::to_value(&map).unwrap());
        publish("http-scopes.json", json!([scope]));
        publish(
            "tor.process.json",
            json!({"success":true,"valid_output":true,"forced_kill":false}),
        );
        publish("confinement.json", json!({"status":"qualified"}));
        let events = format!(
            "650 STREAM 1 NEW 0 {host}:443 PURPOSE=USER SOCKS_USERNAME=scope-user SOCKS_PASSWORD=public-scope-fixture\n650 STREAM 1 SUCCEEDED 11 {host}:443\n"
        );
        files::publish(&evidence.join("tor-events.log"), events.as_bytes()).unwrap();
        publish(
            "control-completion.json",
            json!({"version":1,"complete":true,"event_count":2,"events_sha256":files::hash(events.as_bytes())}),
        );
        assert_eq!(
            interval(&evidence, &status, &m, &report, &snapshot).unwrap(),
            BTreeSet::from(["session".into()])
        );
        if host == "rates.lonestaroracle.xyz" {
            let mut gateway = snapshot.clone();
            gateway["inventory"][0]["tools"][0]["request_url"] = Value::Null;
            assert!(interval(&evidence, &status, &m, &report, &gateway).is_err());
        }
        // Deliberately tamper with this temporary archive; production evidence
        // publication correctly refuses to overwrite any existing file.
        #[cfg(unix)]
        {
            let log = evidence.join("tor-events.log");
            let original = evidence.join("original.log");
            std::fs::rename(&log, &original).unwrap();
            std::os::unix::fs::symlink(&original, &log).unwrap();
            assert!(interval(&evidence, &status, &m, &report, &snapshot).is_err());
            std::fs::rename(original, log).unwrap();
        }
        let partial = events.trim_end().as_bytes();
        std::fs::write(evidence.join("tor-events.log"), partial).unwrap();
        assert!(read_events(&evidence).is_err());
        std::fs::write(evidence.join("tor-events.log"), events).unwrap();
        std::fs::write(evidence.join("http-scopes.json"), b"[]").unwrap();
        assert!(
            interval(&evidence, &status, &m, &report, &snapshot).is_err(),
            "archive mappings must match registered session"
        );
        std::fs::write(
            evidence.join("http-scopes.json"),
            serde_json::to_vec(&json!([scope])).unwrap(),
        )
        .unwrap();
        let mut changed = report;
        changed["runtime_events"][2]["detail"]["session"] = json!("unknown");
        assert!(interval(&evidence, &status, &m, &changed, &snapshot).is_err());
    }
    #[test]
    fn retained_maps_cannot_widen_destinations_or_change_credentials() {
        let identity = audit::Identity {
            user: "user".into(),
            password: "password".into(),
            kind: "evm".into(),
            targets: BTreeSet::from(["api.test:443".into()]),
            required: true,
            required_targets: BTreeSet::new(),
            permitted: true,
        };
        let derived = audit::Identities::from([("payer".into(), identity)]);
        validate_identity(&derived, &derived).unwrap();
        let mut optional = derived.clone();
        optional.get_mut("payer").unwrap().required = false;
        validate_identity(&audit::Identities::new(), &optional).unwrap();
        optional.get_mut("payer").unwrap().kind = "discovery".into();
        assert!(validate_identity(&audit::Identities::new(), &optional).is_err());
        for field in ["host", "password", "permission", "required"] {
            let mut changed = derived.clone();
            let payer = changed.get_mut("payer").unwrap();
            match field {
                "host" => {
                    payer.targets.insert("other.test:443".into());
                }
                "password" => payer.password = "changed".into(),
                "required" => payer.required = false,
                _ => payer.permitted = false,
            }
            assert!(validate_identity(&changed, &derived).is_err());
        }
        assert!(validate_identity(&derived, &audit::Identities::new()).is_err());
        assert!(validate_identity(&audit::Identities::new(), &derived).is_err());
    }
}
