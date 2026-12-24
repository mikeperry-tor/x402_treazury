fn wallet(id: &str, n: u64, role: &str) -> Value {
    json!({"id":id,"address":format!("0x{n:040x}"),"balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"destination_recorded":false,"role":role,"target":"2000000"})
}
fn capacity_fixture() -> (Value, Value) {
    let before = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"treasury","source_operations":[],"pools":[{
        "id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,
        "addresses":[wallet("old",1,"ACTIVE"),
            {"id":"ready","address":format!("0x{:040x}",2),"balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"role":"READY","target":"2000000","destination_recorded":true}],
        "reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":4,"wallet_id":"ready","destination_ready":true}]
    }],"funding_jobs":[]});
    let after = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"treasury","source_operations":[],"pools":[{
        "id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,
        "addresses":[wallet("old",1,"RETAINED"),wallet("ready",2,"ACTIVE"),wallet("new",3,"ALLOCATED")],
        "reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":5,"wallet_id":"new","destination_ready":false}]
    }],"funding_jobs":[{"id":"replacement","pool_id":"p","pool_name":"pool","wallet_id":"new","recipient":format!("0x{:040x}",3),"target":"2000000","operation_id":"op","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}]});
    (before, after)
}

fn capacity_vacant() -> (Value, Value) {
    let (before, mut after) = capacity_fixture();
    after["pools"][0]["addresses"].as_array_mut().unwrap().pop();
    after["pools"][0]["reserve_claims"][0]["wallet_id"] = Value::Null;
    after["funding_jobs"] = json!([]);
    (before, after)
}

#[test]
fn capacity_group_claim_and_inventory_rejections_keep_exact_errors() {
    for (side, pointer, value, error) in [
        (
            0,
            "/schema_version",
            json!(1),
            "unsupported lifecycle evidence version",
        ),
        (
            1,
            "/schema_version",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            1,
            "/treasury_id",
            json!("other"),
            "capacity lifecycle schema/treasury mismatch",
        ),
        (0, "/pools", json!([]), "previous pool missing"),
        (1, "/pools", json!([]), "current pool missing"),
        (
            1,
            "/pools/0/name",
            json!("other"),
            "capacity group identity changed",
        ),
        (
            1,
            "/pools/0/generation",
            json!(1),
            "capacity group identity changed",
        ),
        (
            1,
            "/pools/0/addresses/2/role",
            json!("ACTIVE"),
            "duplicate lifecycle wallet role",
        ),
        (
            1,
            "/pools/0/addresses/1/id",
            json!("unknown"),
            "new payer was not existing inventory",
        ),
        (
            0,
            "/pools/0/addresses/1/role",
            json!("ALLOCATED"),
            "new payer did not consume funded reserve inventory",
        ),
        (
            0,
            "/pools/0/addresses/1/destination_recorded",
            json!(false),
            "new payer did not consume funded reserve inventory",
        ),
        (
            0,
            "/pools/0/reserve_claims",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            1,
            "/pools/0/reserve_claims",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/slot",
            json!("other"),
            "invalid reserve slot",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/wallet_id",
            json!("other"),
            "consumed payer has no original claim",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/enabled",
            json!(false),
            "consumed reserve was not ready",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/destination_ready",
            json!(false),
            "consumed reserve was not ready",
        ),
        (
            1,
            "/pools/0/reserve_claims",
            json!([]),
            "consumed reserve slot disappeared",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/generation",
            json!(u64::MAX),
            "invalid lifecycle snapshot",
        ),
        (
            0,
            "/pools/0/reserve_claims/0/generation",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            1,
            "/pools/0/reserve_claims/0/generation",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            1,
            "/pools/0/reserve_claims/0/enabled",
            json!(false),
            "replacement claim generation mismatch",
        ),
        (
            1,
            "/pools/0/addresses/0/id",
            json!("changed"),
            "consumption lost wallet",
        ),
        (
            1,
            "/pools/0/addresses/0/address",
            json!("changed"),
            "consumption changed immutable wallet identity",
        ),
        (
            1,
            "/pools/0/addresses/0/target",
            json!("1"),
            "consumption changed immutable wallet identity",
        ),
        (
            1,
            "/pools/0/addresses/0/role",
            json!("READY"),
            "unexpected consumption role transition",
        ),
    ] {
        let (before, after) = capacity_fixture();
        let mut states = [before, after];
        *states[side].pointer_mut(pointer).unwrap() = value;
        assert_eq!(
            consumed_reserve(&states[0], &states[1], "p")
                .unwrap_err()
                .to_string(),
            error,
            "{side} {pointer}"
        );
    }
    for side in [0, 1] {
        for (pointer, error) in [
            ("/pools", "duplicate lifecycle identity"),
            ("/pools/0/addresses", "duplicate lifecycle identity"),
            ("/pools/0/reserve_claims", "duplicate reserve slot"),
        ] {
            let (before, after) = capacity_fixture();
            let mut states = [before, after];
            let rows = states[side]
                .pointer_mut(pointer)
                .unwrap()
                .as_array_mut()
                .unwrap();
            rows.push(rows[0].clone());
            assert_eq!(
                consumed_reserve(&states[0], &states[1], "p")
                    .unwrap_err()
                    .to_string(),
                error
            );
        }
    }
}

#[test]
fn capacity_preserves_unrelated_claims() {
    let (mut before, mut after) = capacity_fixture();
    let other = json!({"slot":"large","target_atomic":"100","maximum_output_atomic":"2000000","enabled":false,"generation":7,"wallet_id":null,"destination_ready":false});
    after["pools"][0]["reserve_claims"]
        .as_array_mut()
        .unwrap()
        .push(other.clone());
    // Extra new claims are not interpreted as a change to an old claim.
    assert_eq!(
        consumed_reserve(&before, &after, "p").unwrap(),
        Some("replacement".into())
    );
    before["pools"][0]["reserve_claims"]
        .as_array_mut()
        .unwrap()
        .push(other);
    assert_eq!(
        consumed_reserve(&before, &after, "p").unwrap(),
        Some("replacement".into())
    );
    after["pools"][0]["reserve_claims"][1]["enabled"] = json!(true);
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "unrelated reserve changed during measured consumption"
    );
}

#[test]
fn capacity_requires_a_proven_generation_advance() {
    for (mut before, mut after) in [capacity_fixture(), capacity_vacant()] {
        for state in [&mut before, &mut after] {
            state["pools"][0]["reserve_claims"][0]
                .as_object_mut()
                .unwrap()
                .remove("generation");
        }
        assert!(consumed_reserve(&before, &after, "p").is_err());
        for (generation, replacement) in [
            (Value::Null, Value::Null),
            (json!("4"), json!("5")),
            (json!(-1), json!(0)),
            (json!(u64::MAX), Value::Null),
            (json!(i64::MAX), json!(1u64 << 63)),
        ] {
            let error=if generation==json!(-1){"replacement claim generation mismatch"}else{"invalid lifecycle snapshot"};
            before["pools"][0]["reserve_claims"][0]["generation"] = generation;
            after["pools"][0]["reserve_claims"][0]["generation"] = replacement;
            assert_eq!(
                consumed_reserve(&before, &after, "p")
                    .unwrap_err()
                    .to_string(),
                error
            );
        }
        before["pools"][0]["reserve_claims"][0]["generation"] = json!(i64::MAX - 1);
        after["pools"][0]["reserve_claims"][0]["generation"] = json!(i64::MAX);
        consumed_reserve(&before, &after, "p").unwrap();
    }
}

#[test]
fn capacity_retirement_requires_exact_bounded_remainder_evidence() {
    let (before, mut after) = capacity_fixture();
    after["pools"][0]["addresses"][0]["role"] = json!("RETIRED");
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "retirement support missing"
    );
    for (confirmed, latest) in [("2", "3"), ("3", "2"), ("3", "3")] {
        after["pools"][0]["addresses"][0]["retirement"] = json!({"confirmed_height":1,"latest_height":1,"confirmed_hash":"c","latest_hash":"l","recorded_at":1,"confirmed_amount":confirmed,"latest_amount":latest,"observed_bound":"3","accepted_maximum":"3"});
        assert_eq!(
            consumed_reserve(&before, &after, "p").unwrap(),
            Some("replacement".into())
        );
    }
    for field in [
        "confirmed_amount",
        "latest_amount",
        "observed_bound",
        "accepted_maximum",
    ] {
        let mut bad = after.clone();
        bad["pools"][0]["addresses"][0]["retirement"][field] = Value::Null;
        assert_eq!(
            consumed_reserve(&before, &bad, "p")
                .unwrap_err()
                .to_string(),
            "invalid lifecycle snapshot"
        );
        bad["pools"][0]["addresses"][0]["retirement"][field] = json!("invalid");
        assert!(consumed_reserve(&before, &bad, "p").is_err());
    }
    for field in ["observed_bound", "accepted_maximum"] {
        let mut bad = after.clone();
        bad["pools"][0]["addresses"][0]["retirement"][field] = json!("2");
        assert_eq!(
            consumed_reserve(&before, &bad, "p")
                .unwrap_err()
                .to_string(),
            "retirement remainder support mismatch"
        );
    }
}

#[test]
fn capacity_vacant_and_allocated_preserve_funding_history_and_scope() {
    for vacant in [false, true] {
        let (mut before, mut after) = if vacant {
            capacity_vacant()
        } else {
            capacity_fixture()
        };
        let history = json!({"id":"history","pool_id":"other","pool_name":"other","operation_id":"old","quoted":true,"source_status":"CONFIRMED","provider_outcome":null,"credit_recorded":true,"wallet_id":"historic","recipient":"opaque","target":"17","complete":true,"timed_out":false});
        before["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .push(history.clone());
        after["funding_jobs"].as_array_mut().unwrap().push(history);
        let expected = if vacant {
            None
        } else {
            Some("replacement".into())
        };
        assert_eq!(consumed_reserve(&before, &after, "p").unwrap(), expected);
        let index = usize::from(!vacant);
        for field in ["pool_id", "wallet_id", "recipient", "target"] {
            let mut bad = after.clone();
            bad["funding_jobs"][index][field] = json!("changed");
            assert_eq!(
                consumed_reserve(&before, &bad, "p")
                    .unwrap_err()
                    .to_string(),
                if vacant {
                    "vacant consumption changed funding identity"
                } else {
                    "funding identity changed"
                }
            );
        }
        let mut missing = after.clone();
        missing["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .remove(index);
        assert_eq!(
            consumed_reserve(&before, &missing, "p")
                .unwrap_err()
                .to_string(),
            if vacant {
                "vacant consumption lost funding history"
            } else {
                "consumption lost funding job"
            }
        );
        after["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"unrelated","pool_id":"other","pool_name":"other","operation_id":"other","quoted":false,"source_status":null,"provider_outcome":null,"credit_recorded":false,"target":"1","recipient":"x","wallet_id":"y","complete":false,"timed_out":false}));
        assert_eq!(consumed_reserve(&before, &after, "p").unwrap(), expected);
        after["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["pool_id"] = json!("p");
        assert_eq!(
            consumed_reserve(&before, &after, "p")
                .unwrap_err()
                .to_string(),
            if vacant {
                "vacant consumption unexpectedly allocated selected inventory"
            } else {
                "replacement funding correlation differs"
            }
        );
    }
    let (before, mut vacant) = capacity_vacant();
    vacant["pools"][0]["addresses"]
        .as_array_mut()
        .unwrap()
        .push(wallet("extra", 9, "ALLOCATED"));
    assert_eq!(
        consumed_reserve(&before, &vacant, "p")
            .unwrap_err()
            .to_string(),
        "vacant consumption changed inventory"
    );
    let (mut before, mut vacant) = capacity_vacant();
    before["pools"][0]["addresses"][0]["address"] = json!("opaque");
    vacant["pools"][0]["addresses"][0]["address"] = json!("opaque");
    assert_eq!(consumed_reserve(&before, &vacant, "p").unwrap(), None);
}

#[test]
fn capacity_replacement_identity_correlation_and_readiness_matrix() {
    for (pointer, value, error) in [
        (
            "/pools/0/reserve_claims/0/wallet_id",
            json!(7),
            "invalid lifecycle snapshot",
        ),
        (
            "/pools/0/reserve_claims/0/wallet_id",
            json!("missing"),
            "replacement wallet missing",
        ),
        (
            "/pools/0/reserve_claims/0/wallet_id",
            json!("old"),
            "consumption did not retain inventory and allocate exactly its replacement",
        ),
        (
            "/pools/0/addresses/2/address",
            Value::Null,
            "invalid lifecycle snapshot",
        ),
        (
            "/funding_jobs",
            json!([]),
            "replacement funding job missing",
        ),
        (
            "/funding_jobs/0/wallet_id",
            json!("other"),
            "replacement funding correlation differs",
        ),
        (
            "/funding_jobs/0/recipient",
            json!("other"),
            "replacement funding correlation differs",
        ),
        (
            "/funding_jobs/0/target",
            json!("1"),
            "replacement funding correlation differs",
        ),
        (
            "/pools/0/addresses/2/role",
            json!("RETIRED"),
            "invalid replacement role",
        ),
        (
            "/pools/0/addresses/2/role",
            json!("READY"),
            "replacement readiness lacks exact destination support",
        ),
    ] {
        let (before, mut after) = capacity_fixture();
        *after.pointer_mut(pointer).unwrap() = value;
        assert_eq!(
            consumed_reserve(&before, &after, "p")
                .unwrap_err()
                .to_string(),
            error,
            "{pointer}"
        );
    }
    let (before, mut after) = capacity_fixture();
    after["pools"][0]["addresses"][2]["address"] = json!("invalid");
    assert!(consumed_reserve(&before, &after, "p").is_err());
    let (before, mut after) = capacity_fixture();
    after["pools"][0]["addresses"]
        .as_array_mut()
        .unwrap()
        .push(wallet("extra", 9, "ALLOCATED"));
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "consumption did not retain inventory and allocate exactly its replacement"
    );
    for role in ["ALLOCATED", "READY"] {
        for recorded in [false, true] {
            for ready in [false, true] {
                let (before, mut after) = capacity_fixture();
                after["pools"][0]["addresses"][2]["role"] = json!(role);
                after["pools"][0]["addresses"][2]["destination_recorded"] = json!(recorded);
                after["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(ready);
                after["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
                if (role == "READY") == recorded && (role != "READY" || ready) {
                    assert_eq!(
                        consumed_reserve(&before, &after, "p").unwrap(),
                        Some("replacement".into())
                    );
                } else {
                    assert_eq!(
                        consumed_reserve(&before, &after, "p")
                            .unwrap_err()
                            .to_string(),
                        "replacement readiness lacks exact destination support"
                    );
                }
            }
        }
    }
}

#[test]
fn capacity_competing_failures_preserve_validation_order() {
    let (mut before, mut after) = capacity_fixture();
    before["schema_version"] = json!(1);
    after["pools"] = Value::Null;
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "unsupported lifecycle evidence version"
    );
    let (mut before, mut after) = capacity_fixture();
    before["pools"][0]["reserve_claims"][0]["enabled"] = json!(false);
    after["pools"][0]["addresses"][0]["address"] = json!("changed");
    after["pools"][0]["addresses"][2]["address"] = json!("invalid");
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "consumed reserve was not ready"
    );
    before["pools"][0]["reserve_claims"][0]["enabled"] = json!(true);
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "consumption changed immutable wallet identity"
    );
    let (mut before, mut after) = capacity_fixture();
    before["pools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"other","name":"other","generation":1,"reserve_claims":[],"enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"addresses":[wallet("history",3,"RETIRED")]}));
    after["funding_jobs"][0]["recipient"] = json!("wrong");
    after["pools"][0]["addresses"][2]["role"] = json!("READY");
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "replacement reused an address"
    );
    before["pools"][1]["addresses"][0] = wallet("history", 4, "RETIRED");
    assert_eq!(
        consumed_reserve(&before, &after, "p")
            .unwrap_err()
            .to_string(),
        "replacement funding correlation differs"
    );
}
