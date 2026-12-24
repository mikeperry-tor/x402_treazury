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

// Test items in rustfmt output end with a top-level closing brace or
// a declaration terminator, which can be indented on continuation lines.
fn production_source(text: &str) -> String {
    let mut fixture = false;
    let mut body = false;
    let mut production = String::new();
    for line in text.lines() {
        fixture |=
            line == "#[cfg(test)]" || line.starts_with("#[cfg(all(test,") || line == "#[test]";
        if fixture {
            // Rustfmt closes a top-level block in column zero. Nested
            // braces, including those in macros and strings, do not end it.
            let line = line
                .match_indices("//")
                .map(|(offset, _)| line[..offset].trim_end())
                .find(|code| code.ends_with([';', '{', '}']))
                .unwrap_or(line);
            body |= line.ends_with('{') && !line.starts_with(' ');
            if matches!(line, "}" | "};") || (!body && (line.ends_with(';') || line.ends_with('}')))
            {
                fixture = false;
                body = false;
            }
        } else {
            production.extend(line.split_whitespace());
        }
    }
    production
}

#[test]
fn multiline_fixtures_do_not_hide_following_production() {
    for fixture in [
        "fn empty() {}",
        "type Hook =\n    Box<dyn Fn()>; // fixture",
        "mod tests { // helpers\n    fn fixture() {}\n} // tests",
        "const ORIGIN: &str = \"https://example.invalid\";",
        "const ORIGIN: &str = \"https://example.invalid\"; // fixture",
        "mod tests {\n    fn run() {\n        if ready() {}\n    }\n    fn second() {}\n}",
        "const ITEMS: &[Item] = &[\n    Item {\n        x: 1,\n    },\n];",
        "type Hook =\n    Box<dyn Fn()>;",
        "const NAME: &str =\n    \"{\";",
        "use crate::{\n    A, B,\n};",
        "mod tests {\n    fn run() {\n        let _ = { 1 };\n        call();\n    }\n}",
    ] {
        let source = format!("#[cfg(test)]\n{fixture}\nfn live() {{ inspect(); }}");
        assert_eq!(production_source(&source), "fnlive(){inspect();}");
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
                "src/rotation/store/test_support.rs"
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
        let mut production = production_source(&text);
        if relative != Path::new("src/config_io.rs") {
            for call in ["toml::from_str", "dotenvy::", "std::env::vars()"] {
                assert!(
                    !production.contains(call),
                    "{} must use config_io for {call}",
                    relative.display()
                );
            }
        }
        if relative != Path::new("src/strict_json.rs") {
            // Exclusion recovery frames borrowed entries and validates each
            // separately so a damaged entry cannot hide a known note.
            if relative == Path::new("src/rotation/store/preparation.rs") {
                production = production.replacen(
                    "serde_json::from_slice::<InputManifest<'_>>(&plain)",
                    "",
                    1,
                );
            }
            for decoder in [
                "serde_json::from_slice",
                "serde_json::from_str",
                "serde_json::from_reader",
                "serde_json::Deserializer",
            ] {
                assert!(
                    !production.contains(decoder),
                    "{} bypasses strict JSON",
                    relative.display()
                );
            }
        }
        assert!(
            relative == Path::new("src/private_fs/sqlite.rs")
                || !production.contains("Connection::open"),
            "{} bypasses private SQLite",
            relative.display()
        );
    }
}
