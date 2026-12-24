//! Constructor inventory tripwire; dependency review and OS enforcement remain separate.
use std::path::Path;
fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, files);
        } else if path.extension().is_some_and(|x| x == "rs") {
            files.push(path);
        }
    }
}
fn operational_sources(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = vec![
        root.join("tests/live/live_integration.rs"),
        root.join("tests/live/provider_preflight.rs"),
    ];
    for directory in [
        "src",
        "examples",
        "tests/live/runner",
        "tools/providers",
        "tools/diagnostics",
    ] {
        walk(&root.join(directory), &mut files);
    }
    files
}

#[test]
fn relocated_operational_sources_remain_in_constructor_inventory() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = operational_sources(root);
    for name in [
        "tests/live/live_integration.rs",
        "tests/live/provider_preflight.rs",
        "tests/live/runner/driver.rs",
        "tests/live/runner/tor/archive.rs",
        "tools/providers/snapshot_spec.rs",
        "tools/providers/snapshot_agentutility.rs",
        "tools/diagnostics/diagnose_credit.rs",
        "tools/diagnostics/quote_near.rs",
    ] {
        assert!(files.contains(&root.join(name)), "missing {name}");
    }
}

#[test]
fn runtime_egress_constructors_are_centralized() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in operational_sources(root) {
        let relative = path.strip_prefix(root).unwrap();
        // The consensus harness controls disposable nodes independently of the app.
        if relative == Path::new("src/network.rs")
            || relative == Path::new("src/treasury/regtest.rs")
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for forbidden in [
            "reqwest::Client::new(",
            "reqwest::Client::builder(",
            "reqwest::get(",
            "GrpcIndexer::new(",
            "GrpcIndexer::new_lazy(",
            "CompactTxStreamerClient::new(",
            "CompactTxStreamerClient::connect(",
            "CompactTxStreamerClient::with_origin(",
            "CompactTxStreamerClient::with_interceptor(",
            "set_indexer_uri(",
            "Endpoint::from_shared(",
            "TcpStream::connect(",
            "UnixStream::connect(",
            "UdpSocket::bind(",
            "lookup_host(",
        ] {
            assert!(
                !text.contains(forbidden),
                "{} bypasses network factory: {forbidden}",
                relative.display()
            );
        }
    }
}

#[test]
fn private_storage_and_untrusted_decoders_are_centralized() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in operational_sources(root) {
        let relative = path.strip_prefix(root).unwrap();
        if matches!(
            relative.to_str(),
            Some(
                "src/private_fs/sqlite.rs"
                    | "src/treasury/regtest.rs"
                    | "src/rotation/store/test_vfs.rs"
            )
        ) || relative.iter().skip(1).any(|part| {
            let name = part.to_string_lossy();
            let stem = name.trim_end_matches(".rs");
            stem == "tests" || stem.ends_with("_tests")
        }) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        // Skip individual top-level test items, including inline fixture modules.
        let mut fixture = false;
        let mut production = String::new();
        for line in text.lines() {
            fixture |=
                line == "#[cfg(test)]" || line.starts_with("#[cfg(all(test,") || line == "#[test]";
            if fixture {
                if line == "}" || (!line.starts_with(' ') && line.ends_with(';')) {
                    fixture = false;
                }
            } else {
                production.extend(line.split_whitespace());
            }
        }
        if relative != Path::new("src/config_io.rs") {
            for call in ["toml::from_str", "dotenvy::", "std::env::vars()"] {
                assert!(
                    !production.contains(call),
                    "{} must use config_io for {call}",
                    relative.display()
                );
            }
        }
        if matches!(
            relative.to_str(),
            Some(
                "tests/live/runner/execution_mcp.rs"
                    | "tests/live/runner/semantics.rs"
                    | "src/output.rs"
                    | "src/http_cache.rs"
                    | "src/rotation/store.rs"
                    | "src/rotation/store/reporting.rs"
                    | "src/rotation/store/treasury_reads.rs"
                    | "src/payment/challenge.rs"
                    | "src/payment/lifetime.rs"
                    | "src/payment/diagnostics.rs"
                    | "src/rotation/manager.rs"
                    | "src/rotation/base/transport.rs"
                    | "src/rotation/near.rs"
                    | "src/discovery_relay/adapters.rs"
                    | "src/discovery/store.rs"
                    | "src/discovery/mod.rs"
                    | "src/discovery/import.rs"
                    | "src/discovery/source_details.rs"
                    | "src/catalog.rs"
                    | "src/qualification.rs"
                    | "src/qualification/budget.rs"
            )
        ) || relative.starts_with("tests/live/runner")
            && relative
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().starts_with("registry"))
        {
            for decoder in [
                "serde_json::from_slice",
                "serde_json::from_str",
                "serde_json::from_reader",
            ] {
                assert!(
                    !production.contains(decoder),
                    "{} bypasses strict JSON",
                    relative.display()
                );
            }
        }
        assert!(
            !production.contains("Connection::open"),
            "{} bypasses private SQLite",
            relative.display()
        );
    }
}
