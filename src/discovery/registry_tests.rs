use super::*;

async fn open(configured: BTreeMap<String, ListenerConfig>) -> Result<Arc<Manager>> {
    let snapshot = CatalogSnapshot {
        views: configured
            .keys()
            .map(|owner| (owner.clone(), vec![]))
            .collect(),
        ..Default::default()
    };
    Manager::new(
        configured,
        BTreeMap::from([("shared".into(), payer())]),
        Arc::new(CatalogState::new(snapshot)),
        vec![],
    )
    .await
}

async fn register(manager: &Arc<Manager>, owner: &str) {
    seed_for(manager, owner).await;
    manager
        .invoke(
            owner,
            "x402_treazury_providers_add_remote",
            json!({
                "spec_url":"https://api.example.com/openapi.json", "name":"saved"
            }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn endpoint_files_restore_independently_and_ephemeral_sibling_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let writer = dir.path().join("writer.sqlite");
    let reader = dir.path().join("reader-registry.sqlite");
    let mut configured = with_registry(listeners(), Some(writer.clone()));
    configured
        .get_mut("hidden")
        .unwrap()
        .provider_management_local = true;
    configured
        .get_mut("hidden")
        .unwrap()
        .provider_management_remote = true;
    configured.get_mut("hidden").unwrap().raw_url_calls = true;
    let manager = open(configured.clone()).await.unwrap();
    for owner in ["writer", "reader", "hidden"] {
        register(&manager, owner).await;
    }
    assert_eq!(manager.inner.lock().unwrap().all_records().len(), 3);
    drop(manager);
    for (owner, file) in [("writer", &writer), ("reader", &reader)] {
        let state = store::Store::open(file, &[]).unwrap().load().unwrap();
        assert_eq!(state.records.len(), 1);
        assert!(state.records.values().all(|record| record.owner == owner));
    }
    let restored = open(configured).await.unwrap();
    assert_eq!(restored.inner.lock().unwrap().all_records().len(), 2);
    assert_eq!(restored.catalog.read().views["writer"].len(), 2);
    assert_eq!(restored.catalog.read().views["reader"].len(), 2);
    assert!(restored.catalog.read().views["hidden"].is_empty());
}

#[tokio::test]
async fn registry_crash_journals_recover_only_after_acceptance() {
    let directory = crate::private_fs::tempdir().unwrap();
    let manager = manager(Some(directory.path().join("seed.sqlite"))).await;
    register(&manager, "writer").await;
    let mut row = manager
        .inner
        .lock()
        .unwrap()
        .all_records()
        .into_iter()
        .next()
        .unwrap()
        .clone();
    let live = serde_json::to_string(&row).unwrap();
    row.remove();
    row.owner = "reader".into();
    row.targets = vec![row.owner.clone()];
    let tombstone = serde_json::to_string(&row).unwrap();
    let duplicate = format!(
        r#"{{"generation":1,"records":{{"{id}":{tombstone},"{id}":{live}}}}}"#,
        id = row.id
    );
    let invalid =
        r#"{"generation":1,"records":{"00000000-0000-0000-0000-000000000001":{"retired":true}}}"#;
    let empty = r#"{"generation":1,"records":{}}"#;
    for (wal, data) in [false, true]
        .into_iter()
        .flat_map(|wal| [empty, invalid, duplicate.as_str()].map(|data| (wal, data)))
    {
        let source = crate::private_fs::tempdir().unwrap();
        let path = source.path().join("writer.sqlite");
        drop(store::Store::open(&path, &[]).unwrap());
        let db = rusqlite::Connection::open(&path).unwrap();
        if wal {
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                .unwrap();
        }
        db.execute("INSERT INTO snapshot VALUES(1,?1)", [data])
            .unwrap();
        if !wal {
            db.execute_batch("BEGIN IMMEDIATE; DELETE FROM snapshot;")
                .unwrap();
            db.cache_flush().unwrap();
        }
        let frozen = crate::private_fs::tempdir().unwrap();
        let sidecar = if wal {
            "writer.sqlite-wal"
        } else {
            "writer.sqlite-journal"
        };
        let files = ["writer.sqlite", "writer.sqlite.owner.lock", sidecar];
        for file in files {
            let mut copy = crate::private_fs::create_file(&frozen.path().join(file)).unwrap();
            std::io::copy(
                &mut std::fs::File::open(source.path().join(file)).unwrap(),
                &mut copy,
            )
            .unwrap();
        }
        let contents = || files.map(|file| std::fs::read(frozen.path().join(file)).ok());
        let before = contents();
        assert!(!before[2].as_ref().unwrap().is_empty());
        let registry = frozen.path().join("writer.sqlite");
        // Stopped inspection must recover hot rollback journals privately and
        // inspect WAL registries without creating -shm or mutating originals,
        // even when .owner.lock is read-only (0o400).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                frozen.path().join("writer.sqlite.owner.lock"),
                std::fs::Permissions::from_mode(0o400),
            )
            .unwrap();
        }
        let reader =
            crate::private_fs::open_file(&frozen.path().join("writer.sqlite.owner.lock"), false)
                .unwrap();
        fs2::FileExt::try_lock_shared(&reader).unwrap();
        let inspected = store::inspect(&registry);
        drop(reader);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                frozen.path().join("writer.sqlite.owner.lock"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        if data == duplicate {
            assert!(inspected.is_err());
        } else {
            let shown = inspected.as_ref().unwrap();
            assert_eq!(shown["generation"], 1);
            if data == empty {
                assert_eq!(shown["sources"], serde_json::json!([]));
            } else {
                assert_eq!(shown["sources"][0]["tools_error"], "saved_record_invalid");
            }
        }
        assert!(
            contents() == before,
            "stopped inspection changed {sidecar} or its database"
        );
        assert!(!frozen.path().join("writer.sqlite-shm").exists());
        let configured = with_registry(listeners(), Some(registry.clone()));
        if data == empty {
            let _manager = open(configured).await.unwrap();
            assert_eq!(store::inspect(&registry).unwrap()["generation"], 1);
            continue;
        }
        let error = open(configured).await.err().unwrap();
        assert!(
            error.to_string().contains("corrupt source registry"),
            "{error:#}"
        );
        assert!(
            contents() == before,
            "rejection changed {sidecar} or its database"
        );
        assert!(!frozen.path().join("writer.sqlite-shm").exists());
        let after_rejection = store::inspect(&registry);
        if data == duplicate {
            assert!(after_rejection.is_err());
        } else {
            assert_eq!(after_rejection.unwrap(), inspected.unwrap());
        }
        assert!(contents() == before);
        assert!(!frozen.path().join("writer.sqlite-shm").exists());
    }
}

#[tokio::test]
async fn foreign_endpoint_file_is_rejected_without_changing_saved_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let manager = manager(Some(file.clone())).await;
    register(&manager, "writer").await;
    drop(manager);
    let before = std::fs::read(&file).unwrap();
    let mut configured = listeners();
    configured.get_mut("reader").unwrap().source_registry_file = Some(file.clone());
    let error = open(configured).await.err().unwrap();
    assert!(error.to_string().contains("another endpoint"));
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(
        store::Store::open(&file, &[])
            .unwrap()
            .load()
            .unwrap()
            .records
            .len(),
        1
    );
}

#[tokio::test]
async fn endpoints_cannot_open_the_same_registry_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("shared.sqlite");
    let mut configured = listeners();
    for owner in ["writer", "reader"] {
        configured.get_mut(owner).unwrap().source_registry_file = Some(file.clone());
    }
    let error = open(configured).await.err().unwrap();
    assert!(error.to_string().contains("source registry already owned"));
    assert!(store::Store::open(&file, &[]).is_ok());
}

#[test]
fn registry_paths_cannot_alias_another_endpoints_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = operator_config(dir.path(), &dir.path().join("one.sqlite"));
    let mut config: crate::deployment::MetaConfig =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let base = dir.path().join("one.sqlite");
    config
        .servers
        .get_mut("writer")
        .unwrap()
        .source_registry_file = Some(base.join("."));
    for suffix in [".owner.lock", "-wal", "-shm", "-journal", ""] {
        let mut other = config.servers["writer"].clone();
        let file = PathBuf::from(format!("{}{suffix}", base.display()));
        for path_to_check in [file.clone(), file.join("child.sqlite")] {
            other.source_registry_file = Some(path_to_check);
            config.servers.insert("reader".into(), other.clone());
            assert!(policy::validate_registry_path(&config, &path).is_err());
            assert!(!file.exists());
            assert!(!base.exists());
        }
    }
}

#[tokio::test]
async fn operator_removal_updates_only_the_selected_endpoints_file() {
    let dir = tempfile::tempdir().unwrap();
    let writer = dir.path().join("writer.sqlite");
    let reader = dir.path().join("reader-registry.sqlite");
    let configured = with_registry(listeners(), Some(writer.clone()));
    let manager = open(configured.clone()).await.unwrap();
    register(&manager, "writer").await;
    register(&manager, "reader").await;
    let id = manager
        .inner
        .lock()
        .unwrap()
        .all_records()
        .into_iter()
        .find(|record| record.owner == "writer")
        .unwrap()
        .id
        .clone();
    drop(manager);
    let before = std::fs::read(&reader).unwrap();
    let path = operator_config(dir.path(), &writer);
    let mut config: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["servers"].as_table_mut().unwrap().insert(
        "reader".into(),
        toml::Value::try_from(&configured["reader"]).unwrap(),
    );
    for capability in [
        "provider_management_local",
        "provider_management_remote",
        "raw_url_calls",
    ] {
        config["servers"]["writer"][capability] = toml::Value::Boolean(false);
    }
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    maintain_cli(&path, "writer", &id, false).await.unwrap();
    assert_eq!(std::fs::read(&reader).unwrap(), before);
    assert!(
        store::Store::open(&writer, &[])
            .unwrap()
            .load()
            .unwrap()
            .records[&id]
            .removed()
    );
    let restored = open(configured).await.unwrap();
    assert!(restored.catalog.read().views["writer"].is_empty());
    assert_eq!(restored.catalog.read().views["reader"].len(), 2);
}

fn saved_record(number: u128, name: &str) -> Record {
    let document = spec().to_string();
    Record {
        built: None,
        id: Uuid::from_u128(number).to_string(),
        owner: "writer".into(),
        candidate: serde_json::from_value(candidate(name, "persistent")).unwrap(),
        targets: vec!["writer".into()],
        revision: 1,
        hash: hash(document.as_bytes()),
        document,
        format: FORMAT,
        accepted_at: 1,
        updated_at: 1,
        disabled: None,
    }
}

fn write_records(file: &std::path::Path, records: Vec<Record>) {
    let state = State {
        generation: 7,
        records: records
            .into_iter()
            .map(|record| (record.id.clone(), record))
            .collect(),
    };
    store::Store::open(file, &[]).unwrap().save(&state).unwrap();
}

fn read_records(file: &std::path::Path) -> State {
    store::Store::open(file, &[]).unwrap().load().unwrap()
}

#[tokio::test]
async fn inspection_checks_tombstone_ownership_and_hides_rejected_schema_references() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let config = operator_config(dir.path(), &file);
    let live = saved_record(1, "active");
    let mut old = saved_record(2, "active");
    old.remove();
    let mut foreign = saved_record(3, "foreign");
    foreign.owner = "reader".into();
    foreign.targets = vec!["reader".into()];
    foreign.remove();
    let mut invalid = saved_record(4, "invalid");
    invalid.candidate.source = import::CandidateSource::Bundled {
        provider: Box::new(AcceptedProvider::new(
            "fixture",
            crate::catalog::Config {
                spec: "https://user:PRIVATE_SCHEMA_SENTINEL@api.example.com/spec".into(),
                ..Default::default()
            },
        )),
    };
    write_records(&file, vec![live, old, foreign, invalid]);
    let before = std::fs::read(&file).unwrap();
    let report = inspect_registries(&config).await.unwrap();
    let rows = &report["writer"]["sources"];
    assert!(!rows[0]["tools"].as_array().unwrap().is_empty());
    assert_eq!(rows[1]["tools"], json!([]));
    for index in [2usize, 3] {
        assert!(rows[index]["tools"].is_null());
        assert_eq!(rows[index]["tools_error"], "saved_catalog_invalid");
    }
    assert!(!rows.to_string().contains("PRIVATE_SCHEMA_SENTINEL"));
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

#[tokio::test]
async fn disabled_provider_repeats_do_not_publish_saved_schema_credentials() {
    for scheme in ["https", "HTTPS"] {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("writer.sqlite");
        let mut bad = saved_record(1, "rejected");
        let mut provider = AcceptedProvider::current("netintel").unwrap();
        provider.settings.spec =
            format!("{scheme}://user:PRIVATE_SCHEMA_SENTINEL@api.example.com/spec");
        bad.candidate.source = import::CandidateSource::Bundled {
            provider: Box::new(provider),
        };
        write_records(&file, vec![bad]);
        let m = manager(Some(file.clone())).await;
        let result = m
            .add_source("writer", json!({"provider_id":"netintel"}))
            .await
            .unwrap();
        assert_eq!(result["status"], "disabled");
        assert!(result.get("schema").is_none());
        assert!(!result.to_string().contains("PRIVATE_SCHEMA_SENTINEL"));
        assert!(
            !store::inspect(&file)
                .unwrap()
                .to_string()
                .contains("PRIVATE_SCHEMA_SENTINEL")
        );
        assert!(m.fetches.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn removal_by_saved_name_handles_disabled_registration_and_preserves_identity() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let config = operator_config(dir.path(), &file);
    let mut record = saved_record(1, "Saved_Name");
    record.disabled = Some("catalog_format_changed".into());
    let id = record.id.clone();
    write_records(&file, vec![record]);
    let before = std::fs::read(&file).unwrap();
    let error = maintain_cli(&config, "writer", "saved_name", false)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source_not_manageable"),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before);
    maintain_cli(&config, "writer", "Saved_Name", false)
        .await
        .unwrap();
    let state = read_records(&file);
    assert_eq!(state.records.len(), 1);
    let removed = &state.records[&id];
    assert_eq!(removed.candidate.name, "Saved_Name");
    assert_eq!(removed.revision, 2);
    assert!(removed.removed());
    assert!(removed.document.is_empty());
}

#[tokio::test]
async fn refresh_by_saved_name_keeps_id_and_replaces_accepted_bundled_contract() {
    for (local, remote, raw) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("writer.sqlite");
        let config = operator_config(dir.path(), &file);
        let mut preferences: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        preferences["servers"]["writer"]["provider_management_local"] = toml::Value::Boolean(local);
        preferences["servers"]["writer"]["provider_management_remote"] =
            toml::Value::Boolean(remote);
        preferences["servers"]["writer"]["raw_url_calls"] = toml::Value::Boolean(raw);
        std::fs::write(&config, toml::to_string(&preferences).unwrap()).unwrap();
        let provider = crate::providers::all()
            .iter()
            .find(|provider| provider.local_schema.is_some())
            .unwrap();
        let mut record = saved_record(1, "saved_local");
        let mut accepted = AcceptedProvider::current(provider.id).unwrap();
        accepted.settings.instructions_text = Some("Previously accepted instructions".into());
        record.candidate.source = import::CandidateSource::Bundled {
            provider: Box::new(accepted),
        };
        record.disabled = Some("explicit_refresh_required".into());
        let id = record.id.clone();
        write_records(&file, vec![record]);
        if !local && !remote {
            let before = serde_json::to_value(read_records(&file)).unwrap();
            let before_file = std::fs::read(&file).unwrap();
            let error = maintain_cli(&config, "writer", "saved_local", true)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("provider_management_disabled"));
            assert_eq!(serde_json::to_value(read_records(&file)).unwrap(), before);
            assert_eq!(std::fs::read(&file).unwrap(), before_file);
            continue;
        }
        maintain_cli(&config, "writer", "saved_local", true)
            .await
            .unwrap();
        let state = read_records(&file);
        assert_eq!(state.records.len(), 1);
        let refreshed = &state.records[&id];
        assert_eq!(refreshed.candidate.name, "saved_local");
        assert_eq!(refreshed.revision, 2);
        assert!(refreshed.disabled.is_none());
        assert!(!refreshed.removed());
        assert_eq!(refreshed.document, provider.local_schema.unwrap());
        assert_eq!(refreshed.hash, hash(refreshed.document.as_bytes()));
        assert_eq!(
            refreshed
                .candidate
                .provider()
                .unwrap()
                .settings
                .instructions_text,
            AcceptedProvider::current(provider.id)
                .unwrap()
                .settings
                .instructions_text
        );
    }
}

#[tokio::test]
async fn remove_all_tombstones_active_and_disabled_sources_and_preserves_sibling_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let other_file = dir.path().join("reader.sqlite");
    let config = operator_config(dir.path(), &file);
    let active = saved_record(1, "active");
    let mut disabled = saved_record(2, "disabled");
    disabled.disabled = Some("invalid_catalog".into());
    let mut tombstone = saved_record(3, "removed");
    tombstone.remove();
    tombstone.document.clear();
    tombstone.revision = 5;
    write_records(&file, vec![active, disabled, tombstone.clone()]);
    let mut sibling = saved_record(4, "reader_source");
    sibling.owner = "reader".into();
    sibling.targets = vec!["reader".into()];
    write_records(&other_file, vec![sibling]);
    let mut value: toml::Value =
        toml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let mut listener = value["servers"]["writer"].clone();
    listener["source_registry_file"] = toml::Value::try_from(&other_file).unwrap();
    listener["listen"] = toml::Value::String("127.0.0.1:0".into());
    value["servers"]
        .as_table_mut()
        .unwrap()
        .insert("reader".into(), listener);
    std::fs::write(&config, toml::to_string(&value).unwrap()).unwrap();
    let sibling_before = std::fs::read(&other_file).unwrap();
    remove_all_cli(&config, "writer").await.unwrap();
    assert_eq!(std::fs::read(&other_file).unwrap(), sibling_before);
    let state = read_records(&file);
    assert_eq!(state.generation, 8);
    assert_eq!(state.records.len(), 3);
    assert!(state.records.values().all(|record| record.removed()));
    for number in [1, 2] {
        let removed = &state.records[&Uuid::from_u128(number).to_string()];
        assert_eq!(removed.revision, 2);
        assert!(removed.document.is_empty());
        assert!(removed.candidate.provider().is_none());
    }
    assert_eq!(
        serde_json::to_value(&state.records[&tombstone.id]).unwrap(),
        serde_json::to_value(&tombstone).unwrap()
    );
    let after = std::fs::read(&file).unwrap();
    remove_all_cli(&config, "writer").await.unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), after);
    assert_eq!(read_records(&file).generation, 8);
}

#[tokio::test]
async fn remove_all_revision_overflow_cannot_persist_partial_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let config = operator_config(dir.path(), &file);
    let first = saved_record(1, "first");
    let mut exhausted = saved_record(2, "exhausted");
    exhausted.revision = u64::MAX;
    write_records(&file, vec![first, exhausted]);
    let before = std::fs::read(&file).unwrap();
    let error = remove_all_cli(&config, "writer").await.unwrap_err();
    assert!(
        error.to_string().contains("revision exhausted"),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(
        read_records(&file)
            .records
            .values()
            .all(|record| !record.removed())
    );
}

#[tokio::test]
async fn saved_names_must_be_unambiguous_and_live_ids_take_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("writer.sqlite");
    let config = operator_config(dir.path(), &file);
    let first = saved_record(1, "duplicate");
    let second = saved_record(2, "duplicate");
    let collision = saved_record(3, &first.id);
    let first_id = first.id.clone();
    let collision_id = collision.id.clone();
    write_records(&file, vec![first, second, collision]);
    let before = std::fs::read(&file).unwrap();
    let error = maintain_cli(&config, "writer", "duplicate", false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ambiguous"), "{error:#}");
    assert_eq!(std::fs::read(&file).unwrap(), before);
    maintain_cli(&config, "writer", &first_id, false)
        .await
        .unwrap();
    let state = read_records(&file);
    assert!(state.records[&first_id].removed());
    assert!(!state.records[&collision_id].removed());
    assert_eq!(state.records[&collision_id].revision, 1);
    let before_repeat = std::fs::read(&file).unwrap();
    let error = maintain_cli(&config, "writer", &first_id, false)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source_not_manageable"),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before_repeat);
    assert!(!read_records(&file).records[&collision_id].removed());
}

#[test]
fn v1_provider_defaults_are_independent_of_runtime_settings() {
    let minimal = json!({"id":"example","settings":{"spec":"schema.json"}});
    let mut provider: AcceptedProvider = serde_json::from_value(minimal.clone()).unwrap();
    assert_eq!(serde_json::to_value(&provider).unwrap(), minimal);
    let settings = &mut provider.settings;
    assert_eq!(settings.overrides, json!({}));
    assert!(
        settings.prefer_post && !settings.http_cache_enabled && !settings.use_recommended_tools
    );
    assert_eq!(
        (
            settings.max_response_bytes,
            settings.max_help_bytes,
            settings.max_spec_bytes
        ),
        (16777216, 4194304, 33554432)
    );
    assert_eq!(
        settings.catalog_cache_ttl_seconds,
        crate::catalog::CacheLifetime::Indefinite
    );
    let limits = &settings.image_limits;
    assert_eq!(
        (
            limits.max_image_bytes,
            limits.max_total_bytes,
            limits.max_images
        ),
        (4194304, 8388608, 4)
    );

    // A future runtime default of six images still needs an explicit v1 value.
    settings.image_limits.max_images = 6;
    settings.prefer_post = false;
    settings.max_spec_bytes = 42;
    let saved = serde_json::to_value(&provider).unwrap();
    assert_eq!(
        saved["settings"],
        json!({"spec":"schema.json","image_limits":{"max_images":6},"prefer_post":false,"max_spec_bytes":42})
    );
    let restored: AcceptedProvider = serde_json::from_value(saved).unwrap();
    assert_eq!(restored.settings.image_limits.max_images, 6);

    let full = json!({"id":"example","settings":{"spec":"schema.json",
    "pricing":{"source":"catalog","format":"payment-info"},
    "credit_pricing":{"credit_cost_key":"cost","usdc_per_credit":"1"},
    "response_mappings":{"read":{"images":[{"pointer":"/image"}]}}}});
    let decoded: AcceptedProvider = serde_json::from_value(full.clone()).unwrap();
    assert!(!decoded.settings.pricing.as_ref().unwrap().usd_as_usdc);
    assert!(matches!(
        decoded.settings.response_mappings["read"].images[0].encoding,
        crate::output::ImageEncoding::Base64
    ));
    assert_eq!(serde_json::to_value(decoded).unwrap(), full);
    for path in [
        "",
        "/pricing",
        "/credit_pricing",
        "/response_mappings/read",
        "/response_mappings/read/images/0",
    ] {
        let mut invalid = full.clone();
        invalid["settings"].pointer_mut(path).unwrap()["unknown"] = true.into();
        assert!(serde_json::from_value::<AcceptedProvider>(invalid).is_err());
    }
    for shipped in crate::providers::all() {
        let original = AcceptedProvider::current(shipped.id).unwrap();
        let saved = serde_json::to_vec(&original).unwrap();
        let restored: AcceptedProvider = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            serde_json::to_value(original.settings).unwrap(),
            serde_json::to_value(restored.settings).unwrap(),
            "{}",
            shipped.id
        );
    }
    for unprepared in [
        crate::catalog::Config {
            spec: "schema.json".into(),
            http_cache_enabled: true,
            ..Default::default()
        },
        crate::catalog::Config {
            spec: "schema.json".into(),
            http_cache_enabled: false,
            use_recommended_tools: true,
            ..Default::default()
        },
        crate::catalog::Config {
            spec: "schema.json".into(),
            http_cache_enabled: false,
            cover_traffic: Some(crate::cover::example_config()),
            ..Default::default()
        },
    ] {
        let provider = AcceptedProvider {
            id: "example".into(),
            settings: unprepared,
        };
        assert!(serde_json::to_value(&provider).is_err());
    }
}

#[tokio::test]
async fn mixed_v1_registry_restores_accepted_settings_and_selectors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.sqlite");
    let mut records = serde_json::Map::new();
    for (n, name) in [
        (1, "curated"),
        (2, "generic"),
        (3, "disabled"),
        (4, "removed"),
    ] {
        let id = Uuid::from_u128(n).to_string();
        let mut candidate = json!({"name":name,"lifetime":"persistent"});
        if n == 1 {
            candidate["provider"] = json!({"id":"fixture","settings":{"spec":"local.json","recommended_tools":["fixture_read"],"exclude_tools":["fixture_write"]}});
        } else {
            candidate["spec_url"] = json!(format!("https://api.example.com/{name}.json"));
            candidate["selection"] = json!({"exclude_tools":[format!("dyn_{name}__write")]});
        }
        let document = if n == 4 {
            String::new()
        } else {
            spec().to_string()
        };
        records.insert(id.clone(),json!({"id":id,"owner":"writer","targets":["writer"],"revision":n+4,
        "format":1,"candidate":candidate,"hash":hash(document.as_bytes()),"document":document,
        "accepted_at":1,"updated_at":2,"removed":n==4,"disabled":if n==3 {Some("invalid_source_name")}else{None}}));
    }
    let id = |n| Uuid::from_u128(n).to_string();
    records[&id(3)]["candidate"]["name"] = "invalid name".into();
    let vector = json!({"generation":17,"records":records});
    let mut removed_bundle = vector.clone();
    removed_bundle["records"][id(4)]["candidate"]["spec_url"] = json!("");
    let restored: State = serde_json::from_value(removed_bundle).unwrap();
    let tombstone = &restored.records[&id(4)];
    assert!(tombstone.removed());
    assert!(tombstone.candidate.remote_spec().is_none());
    let encoded = serde_json::to_value(tombstone).unwrap();
    assert!(encoded["candidate"].get("spec_url").is_none());
    assert_eq!(
        encoded["candidate"]["selection"]["exclude_tools"],
        json!(["dyn_removed__write"])
    );
    assert!(serde_json::from_value::<Record>(encoded).unwrap().removed());
    let mut invalid = vector.clone();
    invalid["records"][id(1)]["candidate"]["provider"]["settings"]["image_limits"] =
        json!({"unknown":true});
    assert!(serde_json::from_value::<State>(invalid).is_err());
    let state: State = serde_json::from_value(vector).unwrap();
    store::Store::open(&path, &[])
        .unwrap()
        .save(&state)
        .unwrap();
    let shown = store::inspect(&path).unwrap();
    assert_eq!(shown["generation"], 17);
    assert_eq!(shown["sources"][0]["tools"][0]["name"], "dyn_curated__read");
    assert_eq!(
        shown["sources"][1]["tools"],
        json!([{"name":"dyn_generic__read","method":"GET","path":"/read"}])
    );
    assert_eq!(shown["sources"][2]["disabled"], "invalid_source_name");
    assert_eq!(shown["sources"][3]["removed"], true);
    let manager = open(with_registry(listeners(), Some(path))).await.unwrap();
    assert_eq!(manager.catalog.read().views["writer"].len(), 2);
    let inner = manager.inner.lock().unwrap();
    let saved = &inner.states["writer"].records;
    assert_eq!(saved.len(), 4);
    for (key, r) in &state.records {
        let current = &saved[key];
        assert_eq!(
            (
                &current.id,
                current.revision,
                &current.owner,
                &current.targets,
                current.removed(),
                &current.disabled
            ),
            (
                &r.id,
                r.revision,
                &r.owner,
                &r.targets,
                r.removed(),
                &r.disabled
            )
        );
    }
    let settings = &saved[&id(1)].candidate.provider().unwrap().settings;
    assert_eq!(settings.recommended_tools, ["fixture_read"]);
    assert!(!settings.use_recommended_tools);
}

#[tokio::test]
async fn saved_selection_survives_sibling_registration_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.sqlite");
    let configured = with_registry(listeners(), Some(path.clone()));
    let mut first = saved_record(1, "first");
    first
        .candidate
        .set_url("https://api.example.com/first.json".into());
    first.candidate.selection_mut().exclude_tools = vec!["dyn_first__write".into()];
    let id = first.id.clone();
    write_records(&path, vec![first]);
    let manager = open(configured.clone()).await.unwrap();
    register(&manager, "writer").await;
    drop(manager);
    let state = read_records(&path);
    assert_eq!(state.records.len(), 2);
    assert_eq!(
        serde_json::to_value(&state.records[&id].candidate).unwrap(),
        json!({"name":"first","spec_url":"https://api.example.com/first.json","selection":{"exclude_tools":["dyn_first__write"]},"lifetime":"persistent"})
    );
    let second = state.records.values().find(|r| r.id != id).unwrap();
    assert_eq!(
        serde_json::to_value(&second.candidate).unwrap(),
        json!({"name":"saved","spec_url":"https://api.example.com/openapi.json","lifetime":"persistent"})
    );
    let reopened = open(configured).await.unwrap();
    assert_eq!(reopened.catalog.read().views["writer"].len(), 3);
    assert_eq!(reopened.inner.lock().unwrap().record(&id).revision, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn offline_registry_operations_reject_protected_aliases_before_writes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.sqlite");
    let config = operator_config(dir.path(), &file);
    let original = std::fs::read_to_string(&config).unwrap();
    drop(store::Store::open(&file, &[]).unwrap());
    let before = std::fs::read(&file).unwrap();
    std::os::unix::fs::symlink("registry.sqlite-wal", dir.path().join("dangling")).unwrap();
    std::fs::write(dir.path().join("provider.toml"), "spec='registry.sqlite'").unwrap();
    std::fs::write(dir.path().join("relay.toml"), "extends='provider.toml'").unwrap();
    for entry in [
        "[relay_fallback.relays]\nGET=['relay.toml']".into(),
        format!("[network]\ntrusted_ca_files=['{}']", file.display()),
        "[sources.api]\nspec='registry.sqlite'".into(),
        "[sources.api]\nextends='provider.toml'".into(),
        "[sources.api]\nspec='dangling'".into(),
    ] {
        std::fs::write(&config, format!("{original}\n{entry}\n")).unwrap();
        assert!(inspect_cli(&config).await.is_err());
        for operation in [Maintenance::Remove("id".into()), Maintenance::RemoveAll] {
            assert!(
                maintain_cli_owned(&config, "writer", operation, None)
                    .await
                    .is_err()
            );
        }
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }
}

#[tokio::test]
async fn independent_listeners_sharing_record_uuid_and_disabled_corrupt_registry_isolate_state() {
    let dir = tempfile::tempdir().unwrap();
    let writer = dir.path().join("writer.sqlite");
    let reader = dir.path().join("reader.sqlite");
    let corrupt = dir.path().join("disabled.sqlite");
    std::fs::write(&corrupt, b"not a database").unwrap();

    let seed = manager(Some(dir.path().join("seed.sqlite"))).await;
    register(&seed, "writer").await;
    let mut base_record = seed
        .inner
        .lock()
        .unwrap()
        .all_records()
        .into_iter()
        .next()
        .unwrap()
        .clone();
    drop(seed);

    let shared_id = base_record.id.clone();
    write_records(&writer, vec![base_record.clone()]);
    base_record.owner = "reader".into();
    base_record.targets = vec!["reader".into()];
    base_record.candidate.name = "reader-copy".into();
    write_records(&reader, vec![base_record]);

    let mut configured = listeners();
    configured.get_mut("writer").unwrap().source_registry_file = Some(writer.clone());
    configured.get_mut("reader").unwrap().source_registry_file = Some(reader.clone());
    let mut disabled = configured["writer"].clone();
    disabled.provider_management_local = false;
    disabled.provider_management_remote = false;
    disabled.raw_url_calls = false;
    disabled.source_registry_file = Some(corrupt.clone());
    configured.insert("disabled".into(), disabled);

    let restored = open(configured).await.unwrap();
    assert_eq!(restored.catalog.read().views["writer"].len(), 2);
    assert_eq!(restored.catalog.read().views["reader"].len(), 2);
    assert!(restored.catalog.read().views["disabled"].is_empty());
    let inner = restored.inner.lock().unwrap();
    assert_eq!(inner.states["writer"].records[&shared_id].owner, "writer");
    assert_eq!(inner.states["reader"].records[&shared_id].owner, "reader");
    assert_eq!(std::fs::read(&corrupt).unwrap(), b"not a database");
}

#[tokio::test]
async fn maintenance_remove_succeeds_over_live_document_limit_while_refresh_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.sqlite");
    let config = operator_config(dir.path(), &file);
    let provider = crate::providers::all()
        .iter()
        .find(|provider| provider.local_schema.is_some())
        .expect("bundled local-spec provider");
    let mut first = saved_record(1, "bundled_first");
    first.candidate.source = import::CandidateSource::Bundled {
        provider: Box::new(AcceptedProvider::current(provider.id).unwrap()),
    };
    let second = saved_record(2, "saved_second");
    let first_id = first.id.clone();
    let second_id = second.id.clone();
    let first_doc_len = first.document.len();
    assert!(first_doc_len > 1);
    write_records(&file, vec![first, second]);

    // Choose a cap strictly below the first record's document length so even
    // after removing the second record, live documents remain over the cap.
    let tight_limit = first_doc_len - 1;
    maintain_cli_owned_with_limit(
        &config,
        "writer",
        Maintenance::Remove(second_id.clone()),
        None,
        tight_limit,
    )
    .await
    .unwrap();
    let after_remove = read_records(&file);
    assert!(after_remove.records[&second_id].removed());
    assert!(!after_remove.records[&first_id].removed());

    let refresh_err = maintain_cli_owned_with_limit(
        &config,
        "writer",
        Maintenance::Refresh(first_id.clone()),
        None,
        tight_limit,
    )
    .await
    .unwrap_err();
    assert!(
        refresh_err.to_string().contains("registry_document_limit"),
        "expected registry_document_limit, got: {refresh_err:#}"
    );
    assert_eq!(read_records(&file).records[&first_id].revision, 1);
}

#[tokio::test]
async fn baseline_main_v1_registry_upgrades_automatically_and_rejects_invalid_legacy_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.sqlite");
    let doc = spec().to_string();
    let doc_hash = hash(doc.as_bytes());
    let generic_id = Uuid::from_u128(101).to_string();
    let local_bundled_id = Uuid::from_u128(102).to_string();
    let remote_bundled_id = Uuid::from_u128(103).to_string();
    let removed_id = Uuid::from_u128(104).to_string();

    let empty_selection = json!({
        "tags": [],
        "exclude_tags": [],
        "include": [],
        "exclude": [],
        "include_tools": [],
        "exclude_tools": []
    });
    let main_settings = |spec_ref: &str, pricing_key: Option<&str>| {
        json!({
            "http_cache_enabled": false,
            "catalog_cache_ttl_seconds": 0,
            "allow_http1": false,
            "allow_tls12": false,
            "read_timeout_seconds": null,
            "max_response_bytes": 16 * 1024 * 1024,
            "max_help_bytes": 4 * 1024 * 1024,
            "max_spec_bytes": 32 * 1024 * 1024,
            "spec": spec_ref,
            "name": null,
            "description": null,
            "base_url": null,
            "prefix": null,
            "include": [],
            "exclude": [],
            "recommended_tools": [],
            "use_recommended_tools": false,
            "prefer_post": true,
            "tags": [],
            "exclude_tags": [],
            "pricing_key": pricing_key,
            "overrides": {},
            "additional_properties": null,
            "instructions_text": null,
            "help_url": null,
            "max_description_chars": null
        })
    };

    // Exact wire shape serialized by baseline `main` (`c074f313`).
    let main_snapshot = json!({
        "generation": 9,
        "records": {
            (generic_id.clone()): {
                "id": generic_id,
                "owner": "writer",
                "targets": ["writer"],
                "revision": 3,
                "format": 1,
                "candidate": {
                    "name": "legacy-generic",
                    "spec_url": "https://api.example.com/generic.json",
                    "base_url": null,
                    "selection": {
                        "tags": [],
                        "exclude_tags": [],
                        "include": [],
                        "exclude": [],
                        "include_tools": [],
                        "exclude_tools": ["dyn_legacy-generic__write"]
                    },
                    "visibility": "server",
                    "targets": [],
                    "lifetime": "persistent"
                },
                "hash": doc_hash,
                "document": doc,
                "accepted_at": 10,
                "updated_at": 20,
                "removed": false,
                "disabled": null
            },
            (local_bundled_id.clone()): {
                "id": local_bundled_id,
                "owner": "writer",
                "targets": ["writer"],
                "revision": 4,
                "format": 1,
                "candidate": {
                    "name": "legacy-local-bundled",
                    "spec_url": "",
                    "base_url": null,
                    "provider": {
                        "id": "fixture-local",
                        "settings": main_settings("local.json", Some("x-payment-info"))
                    },
                    "selection": empty_selection,
                    "visibility": "server",
                    "targets": [],
                    "lifetime": "persistent"
                },
                "hash": doc_hash,
                "document": doc,
                "accepted_at": 11,
                "updated_at": 21,
                "removed": false,
                "disabled": null
            },
            (remote_bundled_id.clone()): {
                "id": remote_bundled_id,
                "owner": "writer",
                "targets": ["writer"],
                "revision": 5,
                "format": 1,
                "candidate": {
                    "name": "legacy-remote-bundled",
                    "spec_url": "https://api.example.com/bundled-remote.json",
                    "base_url": null,
                    "provider": {
                        "id": "fixture-remote",
                        "settings": main_settings("https://api.example.com/bundled-remote.json", None)
                    },
                    "selection": empty_selection,
                    "visibility": "server",
                    "targets": [],
                    "lifetime": "persistent"
                },
                "hash": doc_hash,
                "document": doc,
                "accepted_at": 12,
                "updated_at": 22,
                "removed": false,
                "disabled": null
            },
            (removed_id.clone()): {
                "id": removed_id,
                "owner": "writer",
                "targets": ["writer"],
                "revision": 6,
                "format": 1,
                "candidate": {
                    "name": "legacy-removed",
                    "spec_url": "https://api.example.com/removed.json",
                    "base_url": null,
                    "selection": empty_selection,
                    "visibility": "server",
                    "targets": [],
                    "lifetime": "persistent"
                },
                "hash": hash(b""),
                "document": "",
                "accepted_at": 13,
                "updated_at": 23,
                "removed": true,
                "disabled": null
            }
        }
    });

    drop(store::Store::open(&path, &[]).unwrap());
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO snapshot(id,json) VALUES(1,?1)",
            [main_snapshot.to_string()],
        )
        .unwrap();
    }
    let mut store = store::Store::open(&path, &[]).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded.generation, 9);
    assert_eq!(loaded.records.len(), 4);
    assert!(loaded.records[&removed_id].removed());
    let local_pricing = loaded.records[&local_bundled_id]
        .candidate
        .provider()
        .unwrap()
        .settings
        .pricing
        .as_ref()
        .expect("legacy pricing_key must upgrade to catalog pricing");
    assert_eq!(local_pricing.source, "catalog");
    assert_eq!(
        local_pricing.format,
        crate::pricing::advertised::PricingFormat::PaymentInfo
    );
    assert_eq!(local_pricing.key.as_deref(), Some("x-payment-info"));
    assert_eq!(
        loaded.records[&remote_bundled_id].candidate.remote_spec(),
        Some("https://api.example.com/bundled-remote.json")
    );
    // Resaving writes the normalized v1 shape without legacy fields.
    store.save(&loaded).unwrap();
    drop(store);
    let resaved: Value = {
        let db = rusqlite::Connection::open(&path).unwrap();
        serde_json::from_str(
            &db.query_row("SELECT json FROM snapshot WHERE id=1", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
        )
        .unwrap()
    };
    for id in [
        &generic_id,
        &local_bundled_id,
        &remote_bundled_id,
        &removed_id,
    ] {
        let candidate = &resaved["records"][id]["candidate"];
        for retired in ["base_url", "visibility", "targets"] {
            assert!(candidate.get(retired).is_none(), "{id}: {retired}");
        }
        if let Some(settings) = candidate.pointer("/provider/settings") {
            for retired in [
                "http_cache_enabled",
                "use_recommended_tools",
                "cover_traffic",
                "pricing_key",
            ] {
                assert!(settings.get(retired).is_none(), "{id}: {retired}");
            }
        }
    }

    let restored = open(with_registry(listeners(), Some(path))).await.unwrap();
    // 1 generic tool (/read, /write excluded) + 2 local bundled + 2 remote bundled = 5 tools.
    assert_eq!(restored.catalog.read().views["writer"].len(), 5);

    // Invalid legacy values still fail decoding strictly.
    for mut bad in [
        {
            let mut v = main_snapshot.clone();
            v["records"][&remote_bundled_id]["candidate"]["spec_url"] =
                json!("https://other.example.com/mismatch.json");
            v
        },
        {
            let mut v = main_snapshot.clone();
            v["records"][&local_bundled_id]["candidate"]["provider"]["settings"]["use_recommended_tools"] =
                json!(true);
            v
        },
        {
            let mut v = main_snapshot.clone();
            v["records"][&local_bundled_id]["candidate"]["provider"]["settings"]["pricing"] =
                json!({"source":"catalog","format":"payment-info","key":"x-other"});
            v
        },
        {
            let mut v = main_snapshot.clone();
            v["records"][&local_bundled_id]["candidate"]["provider"]["settings"]["cover_traffic"] =
                json!({"enabled":true});
            v
        },
    ] {
        bad["generation"] = json!(10);
        assert!(serde_json::from_value::<State>(bad).is_err());
    }
}
