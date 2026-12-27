# Zingo integration and Pepper patches

The application and its SDK integration tests depend on upstream `zingolib`,
`zl-netutils`, and `zl-common` at Git revision
`4f38ffdbd2fd127bb693582b0df5ca66e5b6e74c` (v9.0.0) with no local checkout or
override. `pepper-sync` (0.8.0) from the same cohort remains patched in
`vendor/pepper-sync/` via a workspace path override.

- **Pinned Zcash cohort:** `zcash_client_backend` 0.26.0, `zcash_primitives`
  0.32.1, `zcash_proofs` 0.32.0, `zcash_protocol` 0.12.1, `zcash_keys` 0.18.1,
  `zcash_transparent` 0.13.1, `orchard` 0.17.0, `sapling-crypto` 0.10.1,
  `shardtree` 0.8.2, `pepper-sync` 0.8.0, `zl-netutils` 8.0.0, and `zl-common`
  0.1.0.
- **Mainnet NU7 and NU8 schedule:** NU7 activates at height 3,543,405 with
  branch ID `0x77190ad9`, and NU8 activates at height 3,685,000 with branch ID
  `0x42e13092` (verified on both sides of activation by `tests/sdk_compat.rs`).
- **Patch verification:** `vendor/pepper-sync-sources.json` pins the upstream
  archive hash, retained files, ordered patches, and license notice. Run
  `python3 vendor/verify_pepper.py` to reverse all patches into a temporary
  tree and confirm an exact match against the pinned upstream source. Never
  edit Cargo caches or reference checkouts to patch dependencies. See
  [checkout retirement tracking](../vendor/README.md#checkout-retirement-tracking)
  for remaining blockers.

| Patch | Files covered | Purpose |
| --- | --- | --- |
| `pepper-sync-manifest.patch` | `Cargo.toml` | Minimal manifest adjustments for the workspace path dependency. |
| `pepper-sync-progress.patch` | `client.rs`, `client/fetch.rs`, `lib.rs`, `protocol.rs`, `scan/task.rs`, `sync.rs` | Adds the stream-agnostic `SyncClient` / `SyncStream` entrypoint (`sync_with_client`), removes complete-message stream timers, preserves worker drain on shutdown, and logs redacted resource-status warnings. |
| `pepper-sync-diagnostics.patch` | `client/fetch.rs`, `error.rs`, `sync.rs`, `wallet/traits.rs`, `witness.rs` | Retains typed pool and operation context on merge and rollback failures, exposes `LocatedTreeData::from_parts`, and keeps fetch spans and mempool errors redacted at `DEBUG`. |
| `pepper-sync-reorg.patch` | `error.rs`, `scan/transactions.rs`, `sync.rs`, `sync/state.rs`, `wallet/traits.rs` | Keeps upstream's 1,000-block rolling horizon while repairing derived chain state when rollback boundaries are missing or chains diverge beyond the horizon. |
| `pepper-sync-ironwood-privacy.patch` | `scan.rs`, `scan/task.rs`, `scan/transactions.rs`, `sync.rs`, `sync/spend.rs`, `sync/state.rs` | Suppresses compact transparent scanning, transparent spend tracking, and saved txid hints on scan tasks when transparent address discovery is disabled, and scopes `pending_spends` to Ironwood nullifiers. |

## Adapted application code and attribution

`src/network/indexer.rs` retains a local adapter derived from `zl-netutils`
v8.0.0 at Zingolib v9 revision `4f38ffdbd2fd127bb693582b0df5ca66e5b6e74c`:

- **Origin:** `GrpcIndexer` and `Indexer` (`crates/netutils/src/lib.rs`) plus
  `TransparentIndexer` (`crates/netutils/src/globally_public.rs`).
- **Behavior:** Delegates shielded RPC methods through `src/network.rs`'s
  identity-bound SOCKS and progress transport, implements `pepper_sync::SyncClient`
  for `sync_with_client`, and fails all six transparent query methods locally
  without opening a connection.
- **Attribution:** `src/network/indexer.rs` carries the upstream copyright and
  revision header, and [`vendor/ZINGO-LICENSE-MIT`](../vendor/ZINGO-LICENSE-MIT)
  retains the upstream MIT notice independently of `vendor/pepper-sync/`.

## Ironwood-only policy

Ironwood is the only supported Zcash shielded pool for managed funding, direct
swaps, and wallet administration.

- **Unsupported pools and addresses:** Sapling, legacy Orchard, and
  transparent holdings never count as spendable capital. Application code
  rejects transparent Zcash addresses and Unified Addresses with transparent
  components for wallet receiving, native sending, refund receipt checks,
  shielding, and address-based discovery. This applies to imported and
  reopened wallets, saved refund bindings, and returned balances. Older data
  grants no compatibility path. Retain accepted signed bytes and records for
  local confirmation and expiry checks. Submission and rebroadcast require
  supported signed inputs and outputs.
- **Address format:** New addresses are Unified Addresses containing only the
  Orchard-format receiver used by Ironwood (no Sapling or transparent
  receivers). Transaction proposals use the backend's Ironwood-only policy and
  validate Ironwood outputs and fees before accepting input ownership.
- **Sole transparent-output exception:** A NEAR-issued transparent deposit
  address bound to an accepted swap quote, paid from Ironwood inputs. All six
  `TransparentIndexer` methods fail locally. Creation, import, reopen, and
  reconstruction disable gap discovery, clear the runtime address index, and
  disable Pepper's transparent tracking. This omits transparent compact data
  and skips address and outpoint tracking in full transactions. The SDK
  ignores saved transparent spend matches, retains shielded
  targets and rediscovers ambiguous transaction targets from compact blocks.
- **No Sapling prover or embedded parameters:** Backend transaction APIs require
  Sapling prover trait types, so a parameter-free adapter supplies those types
  and fails closed if ever called. Enabling `zingolib`'s
  `runtime-sapling-params` feature skips upstream `build.rs` parameter
  downloads and omits embedded Sapling parameter bytes from the binary. The
  application has no runtime Sapling parameter parser, cache, or downloader.
- **SDK decoding boundary:** The pinned SDK still derives unused keys and can
  decode older wallet formats or unsupported outputs while scanning. Raw
  snapshots and accepted journals stay intact, while application balance
  summaries and `wallet notes` project Ironwood only.

## Application SDK boundaries

`LightClient` is constructed and restored offline and stays offline throughout
its lifetime. The application never calls SDK online constructors, URI setters,
sync launchers, migration transmitters, price fetchers, or nym workers.

### Indexer transport (`src/network/indexer.rs`)

- `src/network.rs` is the sole constructor of `network::GrpcIndexer`. Clones
  share the identity-bound channel.
- Shielded RPC methods keep generated request defaults, streaming types, and
  deprecated aliases called by Pepper, and `impl pepper_sync::SyncClient`
  adapts raw `tonic::Streaming` responses for `pepper_sync::sync_with_client`.
  All six transparent query methods return a fixed local error without network
  I/O.
- Nonzero submission codes map to `Status::Unknown` with the original message;
  successful txids strip surrounding quotes safely and validate against the
  journaled transaction.
- Legacy total-timeout arguments are ignored; the transport strips
  `grpc-timeout` metadata and measures per-response inactivity below protobuf
  decoding. See [network egress](network-egress.md).

### Sync engine (`src/treasury/mod.rs`)

- Runs one public Pepper engine task inside an isolated Tokio runtime with
  `shutdown_on_completion = true`.
- Because Pepper can hold the wallet write lock across asynchronous recovery
  fetches, the engine stays independently polled while periodic encrypted
  checkpoints wait for that lock.
- Successful scans call `capture_migration_witnesses` before final tip
  validation. Cancellation destroys the sync runtime and joins blocking workers
  before saving the final snapshot. Both join boundaries replace panic payloads
  with a fixed diagnostic (`tests/treasury_sync.rs`).

### Offline transaction calculation (`src/treasury/send.rs`)

- Validates the public Ironwood-only proposal, journals accepted inputs, and
  calls `create_proposed_transactions` by reference inside one dedicated
  blocking owner that survives caller drop and normal runtime teardown.
- Supplies explicit NU7-aware consensus expiry
  (`wallet::expiry::tx_expiry_height(chain, proposal.min_target_height().into())`:
  40 blocks before NU7, 120 blocks afterward) rather than the offline
  high-level API's epoch-end expiry.
- Uses an empty change memo rather than the SDK's advisory full-UA serializer,
  and calls `clear_proposal` after releasing the wallet guard.
- Retries only local Store publication on transient failure (never recalculating
  or disclosing without a committed outgoing journal). After a crash, exclusive
  offline reconstruction can close an unpublished calculation when the
  outgoing journal, factual transaction, and prior confirmation or expiry
  records are absent. It marks the reset in `funding_quote_refreshes`.

## Remaining Pepper responsibilities

### Progress, worker drain, and diagnostics

- **Task publication:** Upstream `pepper-sync` 0.8.0 adopted `ScanTaskRunner`
  and `LoadKey` tracking in `scan/task.rs`, retiring our former
  `task_publication.rs` shim.
- **Drain and resource codes:** Loader and scan workers drain on shutdown with
  periodic stage diagnostics rather than aborting on a timeout. `OutOfRange`
  and `ResourceExhausted` log `WARN` with fixed stage and numeric status codes
  on initial RPC responses and finite streams before recovery can replace the
  error (mid-stream mempool errors are an accepted exception noted below).
- **Typed failure context:** Merge and rollback errors keep pool (`sapling`,
  `orchard`, `ironwood`) and operation (`scan_merge`, `reorg_rollback`,
  `pool_recovery_rollback`) labels without exposing tree positions, hashes, or
  upstream prose. Rollback, pool reset, and mempool retries stay at `DEBUG`.
  Run the merge-conflict regression via:

  ```sh
  make test CARGO_ARGS='--test sdk_compat' TEST_ARGS='sdk_merge::scan_merge_conflict_preserves_pool_context --exact'
  ```

### Reorgs, rollback horizons, and transaction identity

- **Rolling 1,000-block horizon:** Upstream's 1,000-block window is a cache
  policy, not consensus finality. Recovery depth uses the previous session's
  chain height.
- **Shortened endpoints and divergence checks:** If an endpoint reports a tip
  below protected wallet facts (retained blocks, scanned ranges, or confirmed
  transactions), Pepper compares a retained block served by the endpoint (using
  the computed header hash when a valid full header is present, else an exact
  32-byte compact hash). A mismatch triggers recovery; matching or non-overlapping
  heights preserve wallet observations and report a recoverable sync failure.
  Unscanned scheduled tails beyond the tip are trimmed without lowering the
  scan floor or touching tree leaves, roots, or witnesses.
- **Full clear and activation floor:** When a chain diverges outside the
  retained horizon or a required checkpoint or boundary block is missing, full
  clear resets the effective scan floor to supported Sapling activation (even
  if the new tip is above the declared birthday) so credits mined below the
  birthday are still found. Keys, declared birthday, accepted input claims,
  signed bytes, and operation journals survive the rescan unchanged.
- **Transaction identity and ZIP 244:** Under
  [ZIP 244](https://zips.z.cash/zip-0244), valid v5 authorization-data variants
  share a txid while their serialized bytes can differ. Canonical confirmation
  matches computed transaction effects and txid at configured depth, while
  journaled bytes, expiry, and input bindings remain immutable.
- **Unfinished source expiry:** Validates the authenticated original
  transaction and signed finite expiry against one completed canonical SDK tip
  scan at configured depth. Pepper expires pending originals and releases only
  their own spend links; full clear can drop SDK pending records, so the
  application retains its own pending-source fence until closure. Bound NEAR
  `SUCCESS` closes swap source work without requiring local confirmation or
  reopening after later reorgs.
- **Wallet and database formats:** Application storage requires database schema
  23 and SDK wallet format 45 (independent of JSON output versions; see
  [versioned output](wallet-cli.md#versioned-capacity-output)). Server
  lightwallet protocol >= 0.5.0 is independent of the Rust crate version.

### Accepted known upstream `pepper-sync` issues

The following pre-existing behaviors in pinned upstream `pepper-sync` revision
`4f38ffdbd2fd127bb693582b0df5ca66e5b6e74c` are accepted without local patches
to avoid expanding our vendor patch stack:

- **Nullifier-only refetch intermediate block continuity (`scan.rs`):** When
  scanning a `ScannedWithoutMapping` range, `scan()` verifies the first and
  last block heights of the fetched batch but does not verify contiguous
  intermediate block heights. A misbehaving indexer that omits an intermediate
  block could cause a spend in that block to be missed while marking the range
  scanned.
- **Mempool shutdown channel backpressure (`sync.rs`):** The mempool monitor
  sends received transactions and `NewBlockMined` signals over a bounded
  channel. If the consumer stops draining (for example, after observing zero
  outstanding transactions during shutdown) while the producer fills the
  channel -- including via repeated empty mempool streams emitting
  `NewBlockMined` notifications that are not counted by the transaction counter
  -- waiting for the producer task to exit can stall shutdown.
- **Three-second mempool subscription reconnect poll (`client.rs`):** The
  mempool monitor polls for shutdown every 3 seconds by cancelling and
  recreating an in-flight `GetMempoolStream` subscription attempt, which can
  prevent stream establishment over transports whose handshake exceeds 3
  seconds.
- **Mid-stream mempool resource-status warning boundary (`sync.rs`):** Upstream
  `mempool_monitor` reads `mempool_stream.next()` directly rather than through
  `client::next_stream_item`, and `pepper-sync-diagnostics.patch` logs mempool
  loop errors at `DEBUG` to avoid unredacted prose. Consequently, local
  structured resource-status `WARN` logging covers initial RPC responses and
  finite streams, not mid-stream `OutOfRange` or `ResourceExhausted` errors on
  the mempool subscription.
- **`GetTransaction` height validation and sentinel handling (`scan/transactions.rs`, `client.rs`):**
  Upstream `scan_transactions()` checks the returned transaction ID but records
  `ConfirmationStatus::Confirmed` using the height reported by `GetTransaction`
  without checking it against the compact-block height, and
  `parse_raw_transaction()` converts `raw_transaction.height` with an unchecked
  `u32::try_from(...).expect(...)` that panics the scan task on lightwalletd's
  `u64::MAX` unmined/forked sentinel (caught by the sync supervisor as a scan
  failure).

## Build-time parameter downloads

The root `Cargo.toml` enables `zingolib`'s `runtime-sapling-params` feature so
upstream `build.rs` neither downloads nor embeds `SAPLING_SPEND_PARAMS` or
`SAPLING_OUTPUT_PARAMS`.

- `zcash_proofs` 0.32.0 (`download-params`) remains in `zingolib`'s upstream
  `[build-dependencies]` table in `Cargo.lock` even though `build.rs` skips
  invoking it under `runtime-sapling-params`; its build-time advisory
  disposition is tracked in
  [dependency disposition](development.md#locked-graph-advisory-disposition).
- Legacy `vendor/zingolib/zcash-params/*.params` files remain ignored and
  unused.

## Refund receivers and seed recovery

### Query suppression and refund derivation

- Every generated, imported, reopened, and reconstructed wallet enforces
  `TransparentAddressDiscovery::disabled()`, preventing known-address RPCs and
  gap scans so a refund address disclosed to NEAR cannot be correlated via
  transparent-address queries to the Zcash indexer.
- New refund addresses use
  `generate_unified_address(ReceiverSelection::orchard_only(), AccountId::ZERO)`
  (Ironwood's Orchard-format receiver only, no Sapling or transparent
  components) and commit with the SDK snapshot and job binding before quoting.
  The [Ironwood-only policy](#ironwood-only-policy) also governs saved refund
  bindings. An unsupported receiver creates no refund scan demand.
- SDK regressions in
  [`src/treasury/lifecycle_tests/refund_addresses.rs`](../src/treasury/lifecycle_tests/refund_addresses.rs)
  assert zero transparent RPC calls across all six transaction-history,
  balance, and UTXO methods and verify seed-only recovery of distant shielded
  refunds via account viewing keys (no address list or gap scan required).
  Preserve these negative controls on SDK upgrades.
- Public bridge references (`bridge-sdk-rs`
  `d1361ac1c68fa579ed1a498d30f2124bc16e09cc`, `zcash.rs` L612 and
  `get_orchard_raw_with_memo`) and Zodl's shielded-UA usage show format support
  for Orchard-only UAs on refunds and shielded withdrawals, though dry quotes
  alone do not qualify live funded settlement. See
  [refund policy](wallet-rotation.md#refunds-state-and-recovery).

### Direct sends, previews, and receives

- **Native sends:** Accept shielded-only recipients and verify one positive
  OVK-recovered Ironwood output against the recipient and amount (`OvkPolicy::Sender`
  excludes implicit change from outgoing inventory). Optional `max_send_zec`
  checks principal plus SDK network fee at proposal and publication.
- **Previews:** Reuse the Ironwood-only input exclusions and SDK `total_fee`,
  then discard the proposal without saving snapshots or reserving inputs.
  When the proposal reports `ScanRequired`, preview reports
  unknown spendability instead of the SDK's fallback zero. Foreign previews
  estimate fees against an internal transparent-output shape and an existing
  shielded refund receiver without creating persistent bindings.
- **Native receives:** Derive one fresh shielded-only UA per new request ID
  with no NEAR traffic or transparent discovery, matching incoming Ironwood
  note receivers against SDK confirmations and spent links.

## Release descriptor inputs

The upstream SDK build script computes `git_description.txt` from the checkout
revision, matching tags, and Git dirty state (falling back to crate version or
`_dirty` when Git metadata is absent). The release runner records the resolved
SDK source, revision, tags, `diff-index`, and generated `git_description.txt`
for each isolated build rather than mutating caches to force a match.
