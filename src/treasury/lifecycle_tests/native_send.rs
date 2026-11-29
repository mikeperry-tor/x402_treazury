//! Native direct sends use real SDK proofs and the same durable source owner.
use super::*;
use crate::rotation::store::DirectSendAuthority;
use serde_json::json;

fn native_request(id: String, recipient: String, amount: u64) -> PrepareRequest {
    PrepareRequest {
        managed_funding: None,
        operation_id: id,
        pool_id: None,
        deadline: None,
        recipient,
        amount_zatoshis: amount,
    }
}
async fn accept(
    owner: &Treasury,
    recipient: String,
    request_id: &'static str,
    cap: Option<u64>,
) -> String {
    owner
        .store
        .call(move |s| {
            let operation = s
                .reserve_native(
                    "owner",
                    "send",
                    request_id,
                    json!({"asset_id":crate::direct_swap::route::ZEC,"chain":"zec",
                "amount":"50000","recipient":recipient}),
                )?
                .0;
            let operation = s.accept_direct_send(
                &operation.id,
                None,
                DirectSendAuthority {
                    max_debit_zatoshis: cap,
                },
            )?;
            assert!(operation.quote.is_none());
            Ok(operation.id)
        })
        .await
        .unwrap()
}
async fn fee(owner: &Treasury, recipient: &str) -> u64 {
    let payment = zcash_client_backend::zip321::Payment::new(
        recipient.parse().unwrap(),
        Some(zcash_protocol::value::Zatoshis::from_u64(50_000).unwrap()),
        None,
        None,
        None,
        vec![],
    )
    .unwrap();
    let preview = owner
        .client
        .as_ref()
        .unwrap()
        .preview_send(
            zcash_client_backend::zip321::TransactionRequest::new(vec![payment]).unwrap(),
            zip32::AccountId::ZERO,
        )
        .await
        .unwrap();
    zingolib::data::proposal::total_fee(&preview)
        .unwrap()
        .into_u64()
}

#[tokio::test(flavor = "current_thread")]
async fn native_self_payment_enforces_actual_total_cap_and_confirms() {
    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let recipient = owner
        .client
        .as_ref()
        .unwrap()
        .unified_addresses_json()
        .await[0]["encoded_address"]
        .as_str()
        .unwrap()
        .to_owned();
    let actual_fee = fee(&owner, &recipient).await;
    let total = 50_000 + actual_fee;
    let rejected = accept(&owner, recipient.clone(), "below-actual", Some(total - 1)).await;
    let error = owner
        .prepare(native_request(rejected.clone(), recipient.clone(), 50_000))
        .await
        .err()
        .unwrap();
    assert!(error.is::<PreparationDeferred>(), "{error:#}");
    owner
        .store
        .call(move |s| {
            s.require_unstarted_preparation(&rejected)?;
            assert!(!s.operation_pending(&rejected)?);
            assert!(s.operation_facts(&rejected)?.is_none());
            Ok(())
        })
        .await
        .unwrap();

    let id = accept(&owner, recipient.clone(), "accepted", Some(total)).await;
    let treasury_id = owner.status().await.unwrap().treasury_id;
    let expected_identity = crate::network::IsolationId::direct_swap(&treasury_id, &id);
    let prepared = owner
        .prepare(native_request(id.clone(), recipient, 50_000))
        .await
        .unwrap();
    assert_eq!(prepared.network_identity().unwrap(), expected_identity);
    assert_eq!(prepared.facts().unwrap().fee_zatoshis, actual_fee);
    assert_eq!(prepared.facts().unwrap().deadline, None);
    let original = prepared.bytes().to_vec();
    let transaction = submission::decode(&original).unwrap();
    assert!(transaction.transparent_bundle().is_none());
    assert!(transaction.ironwood_bundle().is_some());
    let saved = id.clone();
    owner
        .store
        .call(move |s| {
            assert!(!s.prepared_inputs(&saved)?.is_empty());
            assert!(s.funding_jobs()?.is_empty());
            assert!(s.direct_operation("owner", &saved)?.quote.is_none());
            Ok(())
        })
        .await
        .unwrap();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    assert_eq!(
        owner
            .submit_prepared(id.clone(), &mut sender, false, &CancellationToken::new())
            .await
            .unwrap(),
        SubmissionOutcome::Accepted
    );
    let before_inclusion = net.chain.read().await.tip();
    net.chain.write().await.mine_mempool();
    net.chain.write().await.mine_empty_blocks(1);
    owner.sync_once(&CancellationToken::new()).await.unwrap();
    assert!(matches!(
        owner
            .reconcile_for_observation(id.clone(), &mut sender, &CancellationToken::new())
            .await
            .unwrap(),
        TransactionPresence::Confirmed { .. }
    ));
    let saved = id.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(s.operation(&saved)?.submission, "CONFIRMED");
            assert_eq!(s.operation_facts(&saved)?.unwrap().deadline, None);
            assert!(s.funding_jobs()?.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    owner.startup_discovery = false;
    let store = owner.store_handle();
    let (handle, commands) = actor::channel();
    let service = crate::direct_swap::Service::native(store.clone(), handle.clone(), 5);
    let stop = CancellationToken::new();
    let actor = tokio::spawn(owner.run_commands(commands, sender, stop.clone()));
    let config = crate::direct_swap::Config::default();
    let status = || {
        service.invoke(
            "owner",
            &config,
            "x402_treazury_swap_status",
            json!({"operation_id":id}),
        )
    };
    let confirmed = status().await.unwrap();
    assert_eq!(confirmed["source"]["operation"]["submission"], "CONFIRMED");
    assert_eq!(
        confirmed["source"]["canonical_confirmation"]["height"],
        before_inclusion + 1
    );
    {
        let mut chain = net.chain.write().await;
        chain.reorg_to(before_inclusion);
        chain.mine_empty_blocks(2);
    }
    handle.sync().await.unwrap();
    let reorganized = status().await.unwrap();
    assert_eq!(reorganized["source"]["operation"]["submission"], "UNKNOWN");
    assert!(reorganized["source"]["canonical_confirmation"]["height"].is_null());
    store
        .call(move |s| {
            // Reorging away a confirmed direct send reopens its source journal
            // while preserving the original signed bytes and Ironwood input fence.
            assert_eq!(s.operation(&id)?.submission, "UNKNOWN");
            assert_eq!(s.prepared_bytes(&id)?.as_slice(), original);
            assert!(s.operation_pending(&id)?);
            assert!(!s.input_exclusions()?.notes.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    stop.cancel();
    drop((service, store, handle));
    actor.await.unwrap().unwrap();
}

#[tokio::test]
async fn damaged_direct_payload_cannot_keep_an_intact_signed_source_pending() {
    let (dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let recipient = owner.preview_address().await.unwrap();
    let id = accept(&owner, recipient.clone(), "damaged-payload", None).await;
    let prepared = owner
        .prepare(native_request(id.clone(), recipient, 50_000))
        .await
        .unwrap();
    let signed = prepared.bytes().to_vec();
    let expiry = prepared.facts().unwrap().expiry_height;
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    db.execute(
        "UPDATE direct_operations SET payload='damaged' WHERE id=?1",
        [&id],
    )
    .unwrap();
    drop(db);

    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    let stop = CancellationToken::new();
    assert!(
        owner
            .submit_prepared(id.clone(), &mut sender, false, &stop)
            .await
            .is_err()
    );
    {
        let mut chain = net.chain.write().await;
        let blocks = expiry + 2 - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    owner.sync_once(&stop).await.unwrap();
    owner
        .maintain_pending_sources(&mut sender, &stop)
        .await
        .unwrap();
    owner
        .store
        .call(move |s| {
            assert!(s.direct_operation("owner", &id).is_err());
            assert_eq!(s.operation(&id)?.submission, "EXPIRED");
            assert_eq!(s.operation(&id)?.attempts, 0);
            assert_eq!(s.prepared_bytes(&id)?.as_slice(), signed);
            assert!(!s.operation_pending(&id)?);
            s.require_preparation_available()
        })
        .await
        .unwrap();
    owner.close().await.unwrap();
}

#[tokio::test]
async fn native_invalid_recipient_and_unbound_work_fail_before_input_ownership() {
    let (_dir, mut owner) = unfunded_fixture().await;
    let native_ua = owner
        .client
        .as_ref()
        .unwrap()
        .unified_addresses_json()
        .await[0]["encoded_address"]
        .as_str()
        .unwrap()
        .to_owned();
    // Binding validation must run before any indexer request. A missing sync
    // configuration would reject for the wrong reason.
    owner.configure_sync(SyncSettings::new("http://127.0.0.1:1".into(), 2).unwrap());
    for (recipient, expected) in [
        (DEPOSIT.to_owned(), "native Zcash recipient requires"),
        (
            native_ua,
            "native send requires an accepted direct operation",
        ),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let error = owner
            .prepare(native_request(id.clone(), recipient, 50_000))
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        owner
            .store
            .call(move |s| {
                s.require_unstarted_preparation(&id)?;
                assert!(!s.operation_pending(&id)?);
                assert!(s.status()?.treasury_operations.is_empty());
                assert!(s.funding_jobs()?.is_empty());
                Ok(())
            })
            .await
            .unwrap();
    }
    owner.close().await.unwrap();
}
