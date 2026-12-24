# Pre-merge structural consolidation

**Status** - Implementation, qualification, and pruning passed on
`structural_consolidation_pruned`. Finish documentation cleanup and final
review here. The original implementation remains at `c6e578ff` on
`structural_consolidation`. The checkpoint rows use the pruned history.
Checks in earlier rows refer to the original boundaries. Historical
baselines and the fix inventory below retain their original identifiers
for comparison.

The starting baseline for this plan is
`5b6b64381bc6a501bb15076782f183b22d32c867` (following retirement of the dead
code pruning plan at `15e0fb41feef8df165e352604d07e2165c2b6290` and the
rules and workflow update at `5b6b64381bc6a501bb15076782f183b22d32c867`). The
`deadcode_pruning` branch merge-base with `main` and `origin/main` is
`c074f3133ea985b45494596a82353536c8a7e301`.

During the dead code pruning effort, review passes uncovered 66 pre-existing
defects in `c074f313..15e0fb41` that landed as separate `fix(...)` commits.
Most of those commits patched symptoms across eight recurring structural
splits rather than removing the splits themselves: fragmented SQLite and
private-filesystem wrappers, raw `serde_json::Value` parsing at untrusted
boundaries, exit-only configuration error redaction, lossy `anyhow::Error`
payment markers and downcast ladders, dual static and managed challenge
pipelines, split identity and configuration entry points, multi-table rotation
store disposition rules, and untyped JSON interfaces with duplicated
validation across the qualification runner.

This plan consolidates those boundaries into four ordered slices before
merging `deadcode_pruning` to `main`, and defines which earlier `fix(...)`
commits in `c074f313..15e0fb41` can be folded into each slice during an
explicitly authorized pre-merge branch squash.

## Agent handoff protocol

Run these read-only commands from the repository root before resuming.

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline 5b6b64381bc6a501bb15076782f183b22d32c867..HEAD
git diff --stat 5b6b64381bc6a501bb15076782f183b22d32c867..HEAD
git ls-files docs/plans
```

Reconcile the checkpoint table with Git, [planning.md](../workflows/planning.md),
and [review.md](../workflows/review.md). Skip any row marked `Done` only if its
recorded commit SHA and validation evidence still match the checkout. Use the
commands under [Verification and review](#verification-and-review) rather than
reconstructing flags. Update rows in place after each boundary squash or
handoff.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| [D](#slices-and-phase-commit-boundaries) | Lock plan scope, invariants, and squash mapping | Plan commit | Links, anchors, ASCII, diff, 66/66 partition | Design clean | Done |
| [A1](#a1-unified-private-sqlite-opener-and-path-aliasing) | Shared `private_fs::sqlite` opener, aliasing checks, and audit | `d0c6c846` | Static, Clippy, 181 library and 377 integration passes | Reviewed UTF-8 byte limits, recovery and registry aliases | Done |
| [A2](#a2-strict-untrusted-json-decoder-and-audit) | Shared `strict_json` decoder across network and storage boundaries | `70965a8c` | Formatting, Clippy, 560 library and 173 integration passes | Reviewed exact numbers, duplicate keys and malformed challenge tokens | Done |
| [A3](#a3-parse-boundary-redaction-for-config-and-env-files) | Shared `config_io` parse-boundary redaction and audit | `98f66618` | Formatting, Clippy, 328 library and 428 integration passes after redesign | Reviewed identifier validation before policy errors, patch keys and saved registry diagnostics | Done |
| IA | Integration boundary A (A1 through A3) | `fe8aff2b`, `ba93de87`, `8212f678`, `65880658`, `5dcc0dff`, `08ecf6c3` | Static, Clippy, 32 compatibility, 1763 library and 573 integration passes. Logs in `target/structural-ia-*` | Reviewed trace isolation, qualification evidence, transaction facts, cache metadata and quote deadlines. Tree matched `e6b04d7b` after autosquash. Combined review passed | Done |
| [B1](#b1-typed-payment-error-model-and-method-retry-policy) | Typed `ExchangeError`, single `MethodRetryPolicy`, relay pre-check | `b5a0fb61` | Clippy, compatibility, 1766 library and 179 integration passes. Final relay phase tests passed 205 cases | Reviewed phase and charge risk, attribution, signer fallback, refresh, warnings and relay advancement | Done |
| [B2](#b2-unified-single-pass-challenge-to-offer-pipeline) | Single challenge-to-offer pipeline for static and managed payers | `451687e7` | Clippy, compatibility, 208 library and 356 integration passes before the final amount and pin tests in IB | Reviewed signing domains, original offers, extension forwarding, receipt Unicode, native amounts and padded observations | Done |
| IB | Integration boundary B (B1 through B2) | `451687e7` | Static, Clippy, 32 compatibility, 1775 library and 473 integration passes in `target/structural-ib-final-*` | Consolidation and combined reviews passed. Tree matched `2568bc9d` after autosquash | Done |
| [C1](#c1-store-identity-snapshots-and-single-parse-wallet-cli) | `StoreSnapshot` with singleton `instance` and `wallet_cli` `ConfigTier` | `56aba1b0` | Clippy, 32 compatibility, 581 library and 459 integration passes | Reviewed identity modes, keyed evidence, retry bindings and key errors | Done |
| [C2](#c2-discovery-candidate-sum-type-and-unified-validation) | `Candidate` sum type and shared listener record validation | `8c892d14` | Clippy, 241 library and 110 integration passes before the path fix in IC | Reviewed tombstones, aliases and schema reference disclosure in inspection and MCP results | Done |
| [C3](#c3-rotation-store-disposition-and-ownership-consolidation) | Shared disposition CTE helper, operation-scoped health, self-keyed `ChainView` | `05edf0b0` | Clippy, 585 library, 415 integration and 92 lifecycle passes | Reviewed legacy schema 23, late confirmations, archived callbacks, rekeyed balances and diagnostic isolation | Done |
| IC | Integration boundary C (C1 through C3) | `05edf0b0` | Static, Clippy, 32 compatibility, 450 library, 393 integration, 19 proving, 92 lifecycle and one codec pass in `target/structural-ic-verified-*` | Reviewed rejection of empty treasury paths before resolution. Tree matched `bb103110` after autosquash. Combined review passed | Done |
| [D1](#d1-shared-qualification-contract-and-host-predicate) | Shared `QualificationContract`, `HostPolicy::allows_address`, env list | `b9c25d49`, `3e1baa10`, `dc50b77b`, `dddef264` | Clippy, 304 library, 336 integration passes and 290 runner passes after port checks | Reviewed owned Tor ports and child mode | Done |
| [D2a](#d2-typed-qualification-events-and-lifecycle-snapshots) | Typed registry queries, Store output and archive adapter | `0fd36d9c`, `8db7838a`, `0e762023`, `aaabee61` | Clippy, 106 library and 291 runner passes | Reviewed event shapes, claim ownership, verified attempts and nonce conflicts | Done |
| [D2b](#d2-typed-qualification-events-and-lifecycle-snapshots) | Typed lifecycle consumers and continuity checks | `071205ce` | Clippy, 106 library and 292 runner passes | Reviewed missing health, changed bindings and restart continuity | Done |
| [D3](#d3-deterministic-event-projection-and-controller-split) | Transactional dispatch and settlement checks | `aaf5cd7d` | Clippy and 297 runner passes. Controller start scored 4 cognitive and 28 cyclomatic | Three rounds covered atomic reservations, restart order and polling. Completed in D3a | Done |
| [D4](#d4-content-bound-execution-and-unified-tor-auditing) | Child connection, frozen inputs, executable checks, Tor identities and interval seals | `e24962e1`, `8aa2ea7e`, `bb86218d` | Clippy, 225 library, one failover, 299 runner and 45 focused Tor passes. See `target/structural-seal*-*.log` | Reviewed contention, aliases, launch windows, control log privacy, early EOF and diagnostics. Completed in D4a | Done |
| [D3a](#d3a-typed-qualification-decisions) | Typed decisions and polling | `4207bbb4` | Clippy and 304 runner passes before ID | Reviewed reopening, readiness, reservation races, and original deadlines | Done |
| [D4a](#d4a-cancellation-and-admission) | Start transaction, launches and fault notification | `01a896e5` | Clippy, 225 library, 306 runner, and one failover pass | Reviewed outage deadlines and forced cleanup with broken diagnostics | Done |
| [D2c](#d2c-named-lifecycle-records) | Shared current lifecycle decoder | `ff8f60cf` | Clippy, 158 library, 307 runner, and one failover pass | Reviewed named lifecycle records, restart continuity, and service reservation rollback | Done |
| ID | Integration boundary D | `ff8f60cf` | Static checks and complexity against both bases | Reviewed attempt ownership, typed projections, and lifecycle records. Combined and standalone reviews passed. Tree matched `e161c085` after autosquash from published `d2dac308` | Done |
| F | Whole-branch combined review (`c074f313..HEAD`) | `2c47c830` | Static, Clippy, 32 compatibility, 2581 default, 19 proving, 92 lifecycle, and one codec pass | Reviewed job and operation agreement within each restart snapshot. Combined review passed | Done |
| [S](#pre-merge-branch-squash-mapping) | Fold only eligible standalone fixes | `f61d93a7` | Tree matches `c6e578ff`. Full offline checks passed again | Reviewed 41 folds, 85 retained commits in order, and unchanged existing refs | Done |
| C | Remove completed plan and review final plan-free branch | Pending | Links, anchors, `git diff --check` | Cleanup review | Pending |

#### Open findings and next action

- **Next action** - Carry the offline qualification result into the testing
  guide, update module links, remove this plan, and review the clean diff.
- **B1** - Payment and relay decisions share typed exchange facts.
  Original diagnostics and acquisition errors retain internal `anyhow`
  values to preserve source details. This differs from the edge-only target.
- **Validation** - See `target/structural-s-complete.log`. The ordered run
  passed static checks, Clippy, 32 compatibility, 2581 default, 19 proving,
  92 lifecycle, and one codec test. Linux, Docker consensus, and live
  qualification remain unverified. The host ran Rust 1.100.1. The release
  toolchain check requires Rust 1.99.1 and failed on this host.
- **History** - The retained sequence from `92b2c5e7` keeps both published
  D1 fixups and all plan and companion commits. The local mapping in
  `target/structural-pruned-map.txt` lists the original, rewritten, and
  folded commits per row. Twelve intermediate compile and Clippy checks
  used the same code before aligning documentation with implementation.
  See `target/structural-s-first-map.txt` and `target/structural-s-*.log`.

## Preserved invariants, pinned dependencies, and authority limits

All four slices preserve every contract in
[AGENTS.md](../../AGENTS.md#financial-and-network-boundaries):

- **Ironwood-only Zcash:** Reject Sapling, legacy Orchard, historical-pool
  fallback, transparent wallet receiving or shielding, and transparent-address
  RPC queries. Keep NEAR-issued transparent deposit addresses paid from
  Ironwood under a saved quote as the sole external-output exception.
- **Blockchain and SDK monetary truth:** Keep on-chain and SDK state
  authoritative for spendability, balances, and authorization outcomes. Never
  introduce parallel capital caps, ZEC budget mirrors, or automatic top-ups.
- **Journal before disclosure and narrow retries:** Persist accepted inputs,
  signed bytes, original identities, and liabilities before external
  disclosure. Preserve method restrictions, isolation boundaries, and zero
  automatic replay for uncertain signed outcomes.
- **Centralized egress and listener authority:** Keep all production HTTP and
  gRPC constructors inside `src/network.rs` with public-destination checks and
  Tor remote DNS. Preserve listener-local source ownership and startup socket
  binding ahead of funding.
- **State and format compatibility:** Preserve existing valid `state.sqlite`
  databases (including read-only inspection of unmigrated schema-23 files),
  `auto_v1_` pool names, Tor token domains, `X402_*` environment contracts,
  saved discovery registries, and historical qualification archive readers.
  Every new schema or format constraint must accept valid existing state
  without invalidating developer wallets or outstanding signed transactions.
- **Strict parsing and secret hygiene:** Reject unknown configuration fields
  (`#[serde(deny_unknown_fields)]`), reject duplicate keys and lossy numeric
  coercion in untrusted financial, security, and routing JSON, and never leak
  credentials, configuration values, or unredacted upstream prose into logs,
  caches, previews, or terminal errors.

### Pinned dependencies verified against Cargo.lock

This plan builds only on existing workspace dependencies verified in
`Cargo.lock` (no new crates and no vendoring or forking):

- `rusqlite = 0.41.1` (bundled SQLite)
- `serde_json = 1.0.154` (keep `arbitrary_precision` disabled in `Cargo.toml`
  because Cargo feature unification alters global `serde_json::Number`
  equality and conflicts with existing `#[serde(flatten)]` sites in
  `src/deployment.rs`, `src/catalog.rs`, and `src/direct_swap/route.rs`;
  Phase A2 enables `features = ["raw_value"]` explicitly in `Cargo.toml`
  without changing the `Cargo.lock` pin and uses a dedicated streaming and
  `RawValue` validator instead)
- `toml = 1.2.0+spec-1.1.0` (application crate; `0.8.23` is transitive only)
- `dotenvy = 0.15.7`
- `x402-reqwest = 2.0.2`, `x402-types = 2.0.2`, `x402-chain-eip155 = 2.0.2`
- `rmcp = 3.9.0`

### Authority limits and missing offline coverage

- This plan authorizes local commits and local-branch `--fixup` squashing
  within `5b6b64381bc6a501bb15076782f183b22d32c867..HEAD`.
- This plan does **not** authorize pushing, merging, dependency vendoring,
  live-funded qualification, or destructive changes to private wallet state.
- **Phase S** has user approval only for the new local branch. Preserve
  all existing refs, including the published history through `d2dac308`.
  Preserve `c074f313` and its ancestors on both branches.
- Offline checks on macOS do not qualify Linux CI behavior, Docker consensus
  regtest suites, live Tor routing, or live-funded settlement (tracked under
  [deferred live integration acceptance](deferred/live_integration_acceptance.md)).

## Active and deferred plan reconciliation

Checked all active and deferred plans under `docs/plans/` for shared-interface
overlaps:

- **[Unix configured-name authority assessment](portability_fixes.md) (U2):**
  Overlaps Slice A1 (`private_fs::sqlite`). Phase A1 must preserve legitimate
  system aliases such as macOS `/var` and sticky temporary directories, must
  not assume every ancestor directory is `0700`, and must not claim that
  canonicalization alone resolves U2's older-state alias threat.
- **[Deferred live integration acceptance](deferred/live_integration_acceptance.md):**
  Overlaps Slice D. Phases D1 through D4 preserve all two-round lifecycle,
  graceful restart, cover, Tor confinement, and cumulative budget acceptance
  rules without authorizing live runs or loosening checks.
- **[Deferred managed-wallet follow-ups](deferred/managed_wallet_followups.md):**
  Overlaps Slices B and C. Phase B2 keeps managed `upto` and `permit2`
  explicitly rejected while preserving static `upto` capability with verified
  domain checks; Phase B1 keeps seller receipt claims strictly
  non-authoritative.
- **[Artifact storage](artifact_storage.md):** Reads
  `PaidClient::execute_response` and `src/output.rs`. Phase B1 keeps
  `HttpOutput` and MCP output boundaries compatible while replacing internal
  `anyhow` marker structs.
- **[OpenAPI authentication](openapi_authentication.md):** Touches
  `src/payment.rs` submission and ownership paths and `src/discovery/raw.rs`.
  Phase B1 preserves direct invocation and ownership boundaries without adding
  speculative auth hooks.
- **[Discovery improvements](discovery_improvements.md):** Touches
  `src/discovery/` and `CatalogSnapshot`. Phase C2 keeps registration metadata
  and directory inspection structured so keyword and recommendation work builds
  cleanly on the `Candidate` sum type.
- **[Seed-based wallet recovery](seed_based_wallet_recovery.md):** Adjacent to
  Slice C in `src/rotation/store/` and key snapshot handling. Phases C1 and C3
  preserve existing encrypted snapshot and schema-23 layouts.
- **[Wallet merge sweeping](wallet_merge_sweeping.md):** Early design plan
  referencing `src/rotation/` and `src/rotation/near.rs`. Slices A2 and C
  preserve existing rotation store and NEAR client contracts without adding
  sweeping behavior.
- **[Complexity analyzer update](complexity_analyzer_update.md):** Independent
  tooling plan; unaffected by Slices A through D. Complexity checks continue
  against the pinned analyzer.

## Slices and phase commit boundaries

Each new module or type below replaces duplicated code across multiple sites
rather than adding speculative abstractions.

### Consolidation and test-weight discipline

Follow three guardrails during both implementation and review so slices stay
consolidated and validation stays fast:

- **Do not re-fragment owned boundaries:** Keep each shared trust boundary
  under one module or type parameterized by a small explicit enum or struct
  (such as `AccessMode` and `ParentPolicy` in `private_fs::sqlite`,
  `PayerCapabilities` in `payment::challenge`, `ConfigTier` in `wallet_cli`,
  and `QualificationContract` in `qualification::contract`). Never split a
  unified boundary back into per-caller or per-stage validators to handle a
  legitimate difference; model the difference explicitly in the shared type.
- **Keep tests fast, focused, and parameterized:** Exercise storage limits,
  corrupt artifacts, and replay edge cases with small parameterized bounds
  (for example, KiB-scale logical limits rather than >100 MiB disk fixtures)
  and lightweight offline synthetic directories (no unnecessary daemon or Tor
  subprocesses). Preserve existing regression tests from folded commits rather
  than writing duplicate suites.
- **Preserve documented asymmetries and valid persisted state:** Consolidation
  unifies plumbing and prevents silent cause erasure; it must not silently
  alter documented behavioral differences (such as method-specific retry rules
  or managed-only price hints) or reject valid persisted records (such as
  tombstoned bundled sources, unmigrated schema-23 databases, or large valid
  registries with rollback journals).

### Slice A -- Shared trust-boundary primitives and source-audit guardrails

#### A1. Unified private SQLite opener and path aliasing

- **Observed problem:** Five SQLite wrappers (`src/rotation/store.rs`,
  `src/discovery/store.rs`, `src/http_cache.rs`, `src/qualification.rs`, and
  `tests/live/runner/registry.rs`) compose locking, parent directory checks,
  `SQLITE_OPEN_NOFOLLOW`, sidecar checks, private hot-journal recovery, size
  caps, and path-aliasing checks inconsistently. Current gaps remain:
  - `src/discovery/store.rs:164` (`Store::open_and_load`) and
    `src/rotation/store.rs:425` (`Store::create_with_network`) use bare
    `Connection::open` without `SQLITE_OPEN_NOFOLLOW`; `Store::open_with_network`
    opens and drops an extra file descriptor at `src/rotation/store.rs:510`
    and omits `SQLITE_OPEN_NOFOLLOW` at `src/rotation/store.rs:522-525`.
  - `src/rotation/store.rs:1118-1156` (`inspect_state`) uses
    `preflight::snapshot` only on `SQLITE_READONLY_ROLLBACK`, not on a stopped
    WAL database missing `-shm`.
  - `src/rotation/store/preflight.rs:23-85` (`snapshot_named`) omits `-shm`
    validation, performs an unbounded `std::io::copy`, and creates temporary
    recovery directories inside the target directory during read-only reads.
  - `src/discovery/store.rs` and `src/qualification.rs` materialize full `TEXT`
    columns into Rust `String` values before enforcing size limits, unlike
    `src/http_cache.rs` (`PRAGMA max_page_count` and SQL `length(...)` checks).
  - `src/discovery/mod.rs` skips `policy::validate_registry_path` during
    `sources remove`, `remove-all`, and `inspect`; `protected_paths` omits
    `trusted_ca_files` and local provider `spec` paths; `normalized()` uses
    `path.exists()` and misses dangling symlinks.
- **Target design and files:**
  - Add `src/private_fs/sqlite.rs` owning one unified SQLite boundary with
    three explicit access modes rather than per-caller wrappers:
    - `open_exclusive` (owner-locked create or read-write for `rotation/store`,
      `discovery/store`, and writable `tests/live/runner/registry.rs`),
    - `open_shared` (shared existing-file and concurrent-worker access for
      `http_cache`, preserving its `CACHE_CREATE` creation serialization, and
      for `qualification` child writes), and
    - `open_readonly` (live read-only or private snapshot copy for stopped
      hot-journal and WAL databases).
  - Parameterize immediate-parent directory checks through one 2-variant
    `ParentPolicy` enum so existing deployments stay compatible without
    splitting into five bespoke permission policies:
    - `ParentPolicy::StrictPrivateDir` (`0700` owned directory with no ACLs,
      used by `state.sqlite`, `http_cache`, and `registry.sqlite`), and
    - `ParentPolicy::ExistingDirNoAcl` (owned or operator-placed parent
      directory with no risky ACLs, preserving existing valid
      `source_registry_file` locations in `discovery/store.rs`).
    Both variants preserve legitimate system aliases such as macOS `/var` and
    sticky temporary parents per `portability_fixes.md` U2.
  - Centralize parent canonicalization, stat-only (descriptor-free) validation
    of the database file and all three sidecars (`-journal`, `-wal`, `-shm`)
    to preserve POSIX `fcntl` locks, `SQLITE_OPEN_NOFOLLOW` on every open, and
    optional `PRAGMA max_page_count` enforcement (used where a physical DB
    bound already exists, such as `http_cache`'s `DATABASE_LIMIT`).
  - Keep **logical document limits** strictly separate from **physical
    snapshot copy bounds**: `MAX_REGISTRY_STATE_BYTES` (256 MiB) governs
    serialized JSON bytes (enforced in SQLite via
    `length(CAST(json AS BLOB))` for exact UTF-8 byte length rather than
    `length(json)` character count), because a valid near-limit registry
    undergoing replacement can legitimately have a rollback journal of similar
    size, and `state.sqlite` has no arbitrary physical byte cap. For read-only
    private snapshots (where callers already exclude writers via `owner.lock`),
    fall back to an atomically created `0700` temporary directory under
    `std::env::temp_dir()` when the target directory is read-only (validating
    ACLs on the created directory), and bound each copied file to its verified
    `metadata.len()` at open time (`std::io::Read::take` exact-size copy after
    regular-file, mode, link, and ACL checks) without introducing an arbitrary
    new physical byte cap.
  - Migrate all five SQLite wrappers to `private_fs::sqlite`, enforce
    `length(CAST(... AS BLOB))` before loading large JSON text in
    `discovery/store.rs` and `qualification.rs`, and extend `protected_paths`
    and `validate_registry_path` (covering dangling symlinks,
    `trusted_ca_files`, local `spec` files, and `sources remove`,
    `remove-all`, and `inspect`).
  - Add a source-audit test (alongside `tests/network_audit.rs`) rejecting
    direct `rusqlite::Connection::open*` calls outside `src/private_fs/sqlite.rs`
    and explicit test fixtures.
- **Owning guides:** [docs/development.md](../development.md),
  [docs/agent-sources.md](../agent-sources.md),
  [docs/wallet-cli.md](../wallet-cli.md),
  [docs/local-resource-limits.md](../local-resource-limits.md).
- **Acceptance evidence:** Existing SQLite lock-preservation, hot-journal,
  stopped WAL read-only inspection (including read-only parent directories),
  dangling-symlink aliasing, `ParentPolicy::ExistingDirNoAcl` compatibility,
  `http_cache` concurrent creation serialization, logical-vs-physical
  separation tested cheaply with a small parameterized logical limit (for
  example, a KiB-scale logical cap where a valid JSON document plus its
  rollback journal exceeds the logical cap, alongside a normal-sized treasury
  fixture rather than multi-hundred-MiB disk files), oversized logical payload
  rejection, and the source-audit test pass with nonzero execution counts.

#### A2. Strict untrusted JSON decoder and audit

- **Observed problem:** Untrusted network and storage JSON inputs still use
  raw `serde_json::from_slice::<Value>` or `BTreeMap` in security-critical
  paths, allowing silent last-key-wins overwrites on duplicate keys:
  - Paid relay response envelopes (`src/discovery_relay/adapters.rs:221`).
  - NEAR Intents bridge responses (`src/rotation/near.rs:438, 445`).
  - Base JSON-RPC responses (`src/rotation/base/transport.rs:236`).
  - Saved discovery snapshot decoding (`src/discovery/mod.rs:53, 186` and
    `src/discovery/store.rs:89, 198, 312-331`) and internal challenge passes
    (`src/payment/challenge.rs:230`, `src/payment/lifetime.rs:44, 99, 147`,
    `src/rotation/manager.rs:668`).
  - Untrusted OpenAPI routing documents (`src/discovery/import.rs:309-355`
    and `src/catalog.rs:1494-1507`) and qualification budget and authority
    records (`src/qualification/budget.rs:18-74`, until superseded by D2's
    typed event structs).
  - Without exact raw-number preservation, integers in `(u64::MAX, f64::MAX]`
    coerce silently to equal `f64` values in `serde_json::Value` and bypass
    `wide_offer_view` (`src/payment/challenge.rs:141-144`).
- **Target design and files:**
  - Add one small `src/strict_json.rs` module implementing a streaming and
    `RawValue`-based validator and AST that rejects duplicate object keys at
    every depth and preserves exact raw numeric tokens without enabling
    `serde_json/arbitrary_precision` globally. Replace the ad-hoc duplicate-key
    visitors in `src/payment/challenge.rs` and `src/discovery/store.rs`.
  - Route relay envelope decoding, NEAR Intents responses, Base JSON-RPC
    responses, x402 headers and bodies, discovery registry snapshots,
    untrusted OpenAPI routing documents (`src/discovery/import.rs`,
    `src/catalog.rs`), and qualification budget records
    (`src/qualification/budget.rs`) through `strict_json`, preserving
    documented best-effort skipping of unsupported external OpenAPI operations.
  - Add a source-audit test checking that designated untrusted network and
    storage trust-boundary modules do not call raw
    `serde_json::from_slice`, `serde_json::from_str`, or
    `serde_json::from_reader` directly (covering inferred-type `Value`,
    `BTreeMap`, `HashMap`, and `serde_json::Map` decoding rather than only
    turbofished `::<Value>` calls).
- **Owning guides:** [docs/architecture.md](../architecture.md),
  [docs/configuration.md](../configuration.md),
  [docs/wallet-rotation.md](../wallet-rotation.md),
  [docs/agent-sources.md](../agent-sources.md).
- **Acceptance evidence:** Duplicate-key regression tests for relay envelopes,
  NEAR responses, Base RPC responses, discovery snapshots, OpenAPI routing
  documents (verifying all bundled provider fixtures still load cleanly with
  best-effort skipping of unsupported operations), qualification budget
  records, and x402 challenges (including `(u64::MAX, f64::MAX]` integers)
  fail without the fix and pass with it, plus the source-audit test.

#### A3. Parse-boundary redaction for config and env files

- **Observed problem:** `src/lib.rs:73` (`terminal_error`) redacts only
  `toml::de::Error` at process exit. Any wrapped stringified error, custom
  `serde::de::Error` quoting a rejected value (from TOML, config JSON, URL,
  hex, or environment decoders), or another `dotenvy` call site can still echo
  credentials or configuration values to stderr.
- **Target design and files:**
  - Add `src/config_io.rs` exposing `parse_toml<T>(input)` and
    `parse_env_file(path)` (plus safe parse helpers for any non-TOML config
    JSON or direct secret-value parsers in config and CLI loaders) returning
    safe error types that record only the error category and byte offset or
    line index, never rejected input text or values.
  - Route all application and qualification-runner TOML and `.env` parsing
    through `config_io`, audit non-TOML config, URL, hex, and direct
    `std::env::var` secret-decoding sites so rejected values are redacted at
    their parse boundary, and keep `terminal_error` as defense in depth.
  - Add a source-audit test rejecting raw `toml::from_str` and `dotenvy::*`
    calls outside `src/config_io.rs` and test fixtures.
- **Owning guides:** [docs/development.md](../development.md).
- **Acceptance evidence:** CLI and runner negative tests with synthetic secrets
  in malformed TOML values, custom serde deserializers, non-TOML config or env
  value decoders, and malformed `.env` lines verify zero secret leakage on
  stderr, plus the source-audit test.

### Slice B -- Unified payment error model and single challenge-to-offer pipeline

#### B1. Typed payment error model and method retry policy

- **Observed problem:** Control flow across `src/network/acquisition.rs`,
  `src/discovery_relay/`, `src/payment.rs`, `src/payment/presentation.rs`,
  `src/payment/diagnostics.rs`, `src/rotation/manager.rs`, and `src/catalog.rs`
  relies on roughly 20 marker structs inserted into `anyhow::Error` and
  re-derived by seven drifted `downcast_ref` ladders, six parallel "may have
  charged" flags, three `Incomplete*` types, and four separate retry-method
  predicates. Concrete defects still present:
  - `RelayFailure::from_error` (`src/discovery_relay.rs:121-206`) drops
    `WalletSignerFailure` and `PrivatePayerHandoff`.
  - `payment::presentation::kind` (`src/payment/presentation.rs:153-224`)
    omits `PrivatePayerHandoff`, `IncompleteResponse::Relay`, and
    `IncompleteDocument`.
  - `SharedFailure::capture` (`src/discovery_relay/document.rs:168-206`)
    erases `reqwest::Error` transport reasons, `PinError`, `AdmissionError`,
    and `WalletSignerFailure`.
  - `RelayFailure::from_error` and `presentation::kind` invert priority
    between `reqwest::Error` and `AdmissionError`.
  - In `PaidClient::unsigned_stage` (`src/payment.rs:1326-1444`), configuring
    a GET-only relay causes an unsigned `POST 400` to discard its origin body
    before `api::fallback` sees no eligible relay, losing `ProviderFailure`.
  - `discovery_relay::api::fallback` (`src/discovery_relay/api.rs:43`)
    overwrites the origin error when `relay.prepare` fails with
    `PolicyViolation`.
  - `Entry::exchange` (`src/discovery_relay/sequence.rs:678-683`) overrides
    explicit `Failure.fallback == false` for non-retryable local, policy, or
    admission rejections via `|| http.is_some()` (while relay-service `402`
    and transient relay HTTP failures must continue advancing to the next
    relay per `docs/network-egress.md`).
  - `presentation::present` collapses `PossiblePayment` into the generic
    non-read retry message, while `src/discovery/coinbase.rs:117-122` attaches
    a "payment or side effects may have occurred" warning even when
    `PossiblePayment` is false.
  - `fallback_after_damaged_signer` (`src/payment.rs:878-905`) omits
    `PrivatePayerHandoff` under private routing, and
    `fallback_after_insufficient_funds` omits `report_funding_outage` when
    `!policy.payer_fallback`. (Blocking `PUT`, `PATCH`, and `DELETE` on
    damaged-signer fallback is intentional under `AGENTS.md`'s method rules,
    distinct from unrestricted validated price handoff.)
- **Target design and files:**
  - Introduce one internal `ExchangeError` struct (in `src/payment/error.rs`
    or `src/network/acquisition.rs`) with explicit typed fields carrying every
    signal currently consumed downstream: `attribution` (`Origin`,
    `RelayService`, `RelayTarget`), `phase` (`Unsigned`, `Signed`),
    `unsigned_target: bool`, `cause` (single enum unifying transport reason,
    incomplete body, download limit, structural limit, pin error, admission
    error, wallet signer failure, private payer handoff, HTTP status, and
    malformed content), separate `provider_status: Option<StatusCode>` and
    `destination_status: Option<StatusCode>` (required by
    `src/catalog_refresh.rs:73-95` so a relay `200` carrying a decoded target
    `405` is never flattened into one status),
    `provider_failure: Option<ProviderFailure>`,
    `retry_after: Option<RetryAfter>`, `definitive: bool` (required by
    `src/discovery_relay/sequence.rs` shared-work caching and resumption),
    `may_have_charged: bool`, and `non_read: bool`.
  - Convert `ExchangeError` to `anyhow::Error` only at the MCP and CLI edges,
    eliminating the 20 marker structs, the three `Incomplete*` duplicates, and
    all drifted `downcast_ref` ladders, and consolidating `transport_reason`
    classification into one shared helper used across acquisition, relays,
    presentation, and diagnostics.
  - Extract one `MethodRetryPolicy::for_method(method, private)` helper shared
    by unsigned replay, relay fallback, pre-signing handoff and damaged-signer
    fallback, signed insufficient-funds retry, and non-read warnings,
    explicitly encoding intentional documented distinctions rather than
    flattening them away:
    - Unrestricted validated price handoff (`PayerHandoff`) is permitted for
      every method (`docs/architecture.md#unsigned-x402-requests-and-post-retries`).
    - Damaged-signer fallback stops on non-replayable methods (`PUT`, `PATCH`,
      `DELETE`) and surfaces `PrivatePayerHandoff` under private routing.
    - Relay-service `402` advances to the next relay, whereas a decoded target
      `402` is terminal (`docs/network-egress.md#relay-fallback`).
    - Destination-policy rejection suppresses source refresh even if an
      earlier origin response would otherwise trigger it.
  - Check relay representability before dropping an unsigned origin body.
- **Owning guides:** [docs/architecture.md](../architecture.md),
  [docs/network-egress.md](../network-egress.md),
  [docs/wallet-rotation.md](../wallet-rotation.md),
  [docs/configuration.md](../configuration.md).
- **Acceptance evidence:** Focused regression tests covering every defect and
  preserved contract above (GET-only relay with `POST 400`, `PolicyViolation`
  origin preservation and refresh suppression, `WalletSignerFailure` through
  relays, `Entry::exchange` respecting `fallback == false` while advancing on
  relay-service `402` and terminating on decoded target `402`, distinct
  `provider_status` vs `destination_status` in `catalog_refresh`,
  `retry_after` and `definitive` preservation, distinct `PossiblePayment`
  presentation, `coinbase_search` warning accuracy, unrestricted price handoff
  on every method, and damaged-signer method/private-routing bounds), plus
  complexity review on touched modules.

#### B2. Unified single-pass challenge-to-offer pipeline

- **Observed problem:** Static (`src/payment.rs`, `src/payment/challenge.rs`,
  `src/payment/lifetime.rs`) and managed (`src/rotation/manager.rs`) payers
  run two separate 4-to-5-pass challenge pipelines with diverging behavior:
  - Static signing does not require `amount > 0` or `payTo != Address::ZERO`,
    picks the first match rather than lowest atomic price, omits post-signing
    validation, and collapses SDK rejections into generic errors.
  - Managed `prepare_challenge` (`src/rotation/manager.rs:466-486`) passes
    the challenge through `Value` before deserializing typed
    `x402_types::proto::v2::ResourceInfo` (which holds only `url`,
    `description`, and `mime_type` in pinned `x402-types = 2.0.2`), whereas
    static `sanitize_challenge` rejects out-of-range numbers inside `resource`
    upfront.
  - Malformed base64 in `payment-required` is silently ignored under a pinned
    `X402Version::V1` (`src/payment/challenge.rs:112-155`).
  - `decode_payment_header` (`src/payment/challenge.rs:244-246`) couples
    `payment-response` receipt decoding to `wide_offer_view`'s v2-challenge
    filter, dropping valid receipts with wide metadata numbers.
  - `src/qualification/payment/offers.rs` duplicates version and amount parsing
    and collapses `AmbiguousJson` into `"malformed_header"`.
- **Target design and files:**
  - Build one single-pass challenge decoder and offer selector in
    `src/payment/challenge.rs` using `strict_json` (from Phase A2), returning a
    typed `ParsedChallenge` that preserves original raw JSON slices for
    `accepts` entries without re-encoding through `Value`, and validates
    `resource` separately against `x402_types::proto::v2::ResourceInfo`'s
    string fields (`url`, `description`, `mime_type`, plus
    `truncate_description` and duplicate-key rejection).
  - Parameterize payer capabilities (`PayerCapabilities { allow_upto, allow_permit2, strip_extensions, selection_order, learn_price_hints }`) so
    static and managed payers share validation (`amount > 0`, `payTo != 0`,
    EIP-3009 USDC domain checks on EIP-3009 offers only, v1 copy equality on
    raw strict JSON, pinned-version header rejection, and structured
    `PriceLimit` and `UnsupportedPayment` errors) and share post-signing
    payload validation (`validate_signed`, rebuilt on `strict_json` instead of
    raw `BTreeMap` and parameterized by `PayerCapabilities` for `exact` versus
    static `upto` and Permit2 authorizations).
  - Respect pinned `x402-chain-eip155 = 2.0.2` signing domains accurately:
    ordinary `V2Eip155UptoClient` signs against the hardcoded `"Permit2"`
    domain (`verifying_contract: PERMIT2_ADDRESS`) using only
    `extra.facilitatorAddress`, while token `extra.name` and `extra.version`
    belong exclusively to optional `eip2612GasSponsoring` (disabled by our `()`
    provider per `docs/network-egress.md`). Enforce EIP-3009 USDC domain
    checks (`"USD Coin"` / `"2"`) only on EIP-3009 offers, and validate
    non-zero `extra.facilitatorAddress` and Permit2 payload fields on static
    `upto` offers without requiring token-domain metadata on ordinary `upto`.
  - Keep existing payer policy contracts explicit: static first-match vs
    managed lowest-price selection, managed `strip_extensions = true` vs
    static extension forwarding, managed `upto`/`permit2` rejection, and
    managed-only price-hint learning (`learn_price_hints` false for static
    unless intentionally changed in owning guides).
  - Decouple receipt decoding (`decode_receipt_header`) from v2 challenge
    normalization and have `src/qualification/payment/offers.rs` reuse the
    shared parser.
- **Owning guides:** [docs/architecture.md](../architecture.md),
  [docs/configuration.md](../configuration.md),
  [providers/CAVEATS.md](../../providers/CAVEATS.md).
- **Acceptance evidence:** Static and managed parity tests covering wide
  numbers in `accepts` and strict `resource` handling, v1 invalid base64 under
  V1 pin, zero amount and zero `payTo`, ordinary `upto` offers with
  `extra.facilitatorAddress` (without requiring EIP-3009 token-domain
  metadata) alongside EIP-3009 USDC domain checks, shared post-signing payload
  verification for both static and managed signers, receipt headers with wide
  metadata, and `qualification::payment::offers` duplicate-key preservation.

### Slice C -- Identity and configuration witnesses and store disposition consolidation

#### C1. Store identity snapshots and single-parse wallet CLI

- **Observed problem:**
  - `src/rotation/store/schema.sql:8` defines `instance(id TEXT PRIMARY KEY, ...)`
    without a singleton constraint, so single-instance safety relies on 10
    separate free read-only store functions remembering `read_identity`, and
    half of those functions omit `expected_id`.
  - `src/wallet_cli.rs:195-198`, `:289-307`, and `:1158` parse
    `deployment.toml` and call `network::install`, then discard the parsed
    settings and pass only the `PathBuf` so online handlers parse and install
    a second time.
  - `Action::Init` with `--birthday` is excluded from `local_only()`,
    `wallet recover` calls full `config.validate()`, and `show_status` swallows
    `inspect_status` errors into `preview_status`.
- **Target design and files:**
  - Enforce singleton `instance` at the database level on writable opens
    (migration-safe `BEFORE INSERT` trigger on `instance` rejecting a second
    row while preserving existing valid single-row databases) and route all
    read-only store readers (both unowned `StoreSnapshot::open` and lock-held
    `StoreSnapshot::open_owned`) through one handle using an explicit enum
    (`ExpectedIdentity::MustMatch(&str)` vs `ExpectedIdentity::Unbound`)
    rather than `Option<&str>`. The constructor always verifies
    single-instance identity, schema, and network inside its transaction, and
    enforces exact equality under `MustMatch`. Update `status`,
    `status_owned`, `qualification_state`, `qualification_state_owned`, and
    `static_ownership` so callers that already know the expected treasury ID
    (`src/deployment.rs:1010`, `tests/live/runner/execution_rotation.rs`,
    `execution_bootstrap.rs`, `registry_settlement.rs`, `registry.rs`,
    `registry_baseline.rs`, `registry_accounting.rs`, `receipt_recovery.rs`,
    `tor/archive.rs`, `tor/identities.rs`, and `tor/identities_managed.rs`)
    pass `ExpectedIdentity::MustMatch` inside the snapshot transaction rather
    than checking identity after the read.
  - Replace split config loaders in `src/wallet_cli.rs` with one typed
    `ConfigTier` (`OfflineTreasury`, `OnlineTreasury`, `FullServing`) parsed
    once and passed by value. Include offline `wallet init --birthday` in
    `OfflineTreasury`, preserve the documented `docs/wallet-cli.md` contract
    that local-only commands skip `--network-config`, keep `wallet recover`
    independent of unrelated listener, source, and provider serving errors
    while still resolving `funding.auto_fund` and managed-pool membership
    (`src/wallet_cli.rs:819-841`), and distinguish missing key files from key
    or snapshot corruption in `show_status`.
- **Owning guides:** [docs/wallet-cli.md](../wallet-cli.md),
  [docs/configuration.md](../configuration.md),
  [docs/wallet-rotation.md](../wallet-rotation.md).
- **Acceptance evidence:** Store integrity tests for multi-row `instance`
  insertion and inspection across every reader (with both
  `ExpectedIdentity::MustMatch` and `ExpectedIdentity::Unbound`), wallet CLI
  single-parse and offline decoupling tests (including `init --birthday`,
  `recover`, and `status` corruption), and existing compatibility tests.

#### C2. Discovery Candidate sum type and unified validation

- **Observed problem:** `src/discovery/import.rs:34-45` models `Candidate`
  with flat sibling fields (`spec_url`, `provider`, `selection`), allowing
  misplaced bundled selectors and simultaneous `provider` plus `spec_url`.
  Meanwhile, `sources refresh`, `remove`, `remove-all`, `inspect`, and
  `Manager::restore` parse `MetaConfig` three different ways and run different
  subsets of scope, selector, and tool validation (`store::inspect_source`
  skips tool and scope validation that `restore` and `refresh` enforce).
- **Target design and files:**
  - Replace flat source fields in `Candidate` with a sum type
    (`CandidateSource::Remote { spec_url, selection }`,
    `CandidateSource::Bundled { provider }`, and an explicit removed tombstone
    state for `removed == true`) while preserving existing saved registry JSON
    compatibility through a strict custom deserializer. Because bundled
    creation sets `spec_url = ""` (`src/discovery/mod.rs:987-995`) and
    `remove_sources` clears `provider = None` (`src/discovery/mod.rs:1414-1421`),
    persisted tombstones legitimately have both empty `spec_url` and
    `provider = None`; accept those valid tombstones while rejecting active
    records with conflicting or missing source fields (such as `provider` with
    non-empty `selection` or `spec_url`).
  - Share one `Record::validate_for_listener` check across `restore`,
    `refresh`, and `inspect` (with `inspect` surfacing invalid records
    explicitly rather than hiding validation failures), and route discovery
    CLI commands through one config and registry-path validator.
- **Owning guides:** [docs/agent-sources.md](../agent-sources.md).
- **Acceptance evidence:** Regression tests covering bundled records with
  `selection` or `spec_url`, cross-listener path aliasing on `remove` and
  `inspect`, and consistent inspection versus restoration validation.

#### C3. Rotation store disposition and ownership consolidation

- **Observed problem:**
  - Effective operation status is split across `treasury_operations.submission`,
    `expired_operations`, `outgoing.state`, and `source_disposition_history`,
    forcing six separate SQL queries to manually filter stale expiry rows
    whenever `submission = 'CONFIRMED'`.
  - `funding_health` is keyed by `job_id`, allowing an archived operation
    callback to mutate a successor operation's health state unless every write
    re-checks `funding_progress.operation_id`.
  - `ChainView` holds redundant parallel maps (`observations` and
    `balance_certificates`) keyed by wallet ID even though every certificate
    embeds its own observation and wallet ID.
- **Target design and files:**
  - Extract one shared Rust SQL CTE or predicate helper in
    `src/rotation/store/` encoding confirmation-over-expiry precedence once,
    and update `src/rotation/store.rs`, `src/rotation/store/refunds.rs`,
    scheduling, expiry, funding, reporting, and qualification queries to reuse
    it. Using a Rust SQL helper avoids adding a new database view that would
    break read-only inspection of unmigrated schema-23 databases.
  - Keep `funding_health(job_id)` schema-compatible and consolidate all
    `funding_health` writes inside one module-private owner in
    `src/rotation/store/` (leaving zero direct SQL writes to `funding_health`
    outside that owner), explicitly separating operation-scoped health updates
    (`store.rs:2278`, `funding.rs:2364`, and `scheduling.rs:458-464`, gated on
    `funding_progress.operation_id` inside the transaction) from job-lifecycle
    reset and archived-attempt stall-start writes (`funding.rs:323` and
    `reserve_replacement.rs:184-195`). This eliminates stale-operation
    callbacks without breaking stall-age persistence or requiring a schema
    migration.
  - Remove the redundant `ChainView.observations` map and construct `ChainView`
    through a validated constructor indexing each certificate by
    `certificate.observation().wallet`, while keeping uncertified diagnostic
    balance reads (`ChainView.balances`, consumed with empty `captures` by
    `tools/diagnostics/diagnose_credit.rs:80-95`) explicitly separate from
    verified store publication.
- **Owning guides:** [docs/wallet-rotation.md](../wallet-rotation.md).
- **Acceptance evidence:** Reorg and stale-expiry tests (including read-only
  inspection of unmigrated schema-23 fixtures), archived-operation health
  callback tests, rekeyed-balance tests, and `make check-lifecycle`.

### Slice D -- Qualification compiled contract, typed ABI, and content-bound execution

#### D1. Shared qualification contract and host predicate

- **Observed problem:** Preparation and serving validate the same deployment
  settings across five separate layers (`Manifest::validate`, `planner::build`,
  `preparation_catalogs`, `execution` and `tor::session`, and 14
  `crate::qualification::active()` branches in `src/deployment.rs`, 20 across
  `src/deployment.rs` and `src/deployment/*`) over untyped `show_config` JSON.
  Remaining drift includes `result_bytes` (64 MiB in
  `manifest.rs` vs 16 MiB in `preparation_catalogs.rs`), re-implemented
  `rmcp` host matching in `validate_listener`, silent disabling of
  `wallet_bootstrap` during qualification, and a manually mirrored managed
  env-var list in `tests/live/runner/execution.rs:907-950`.
- **Target design and files:**
  - Expose `HostPolicy::allows_address` in `src/server/host.rs`, expose a
    shared managed transport env-var inventory on `MetaConfig` (aggregating
    `TreasuryConfig`'s two env vars and `FundingConfig`'s four env vars), and
    add one shared typed
    `QualificationContract::validate(&MetaConfig, &ResolvedDeployment, &QualificationInputs)`
    (and shared constants such as the `16 MiB` `result_bytes` cap) in
    `src/qualification/contract.rs` called by both preparation and `serve`
    startup. Passing the small manifest and execution-mode inputs (`result_bytes`,
    confinement mode) into the single contract avoids splitting validation
    back into separate per-stage validators, leaving `Manifest::validate` with
    only pure planning-only checks (such as requested funding job counts) and
    zero duplicated deployment or serving rules.
  - Replace `Deployment::qualification_inputs`'s `serde_json::Value` payload
    with a typed struct, align `Manifest::validate` to `16 MiB`, and audit the
    20 `crate::qualification::active()` branches across `src/deployment.rs`
    and `src/deployment/*`: move silent-disable checks (including
    `wallet_bootstrap`) into `QualificationContract::validate` so preparation
    and `serve` reject them identically, leaving only clearly scoped
    qualification runtime-mode branches (such as frozen-catalog loading and
    evidence recording).
- **Owning guides:** [tests/live/INTEGRATION.md](../../tests/live/INTEGRATION.md),
  [tests/live/INTEGRATION_REFERENCE.md](../../tests/live/INTEGRATION_REFERENCE.md).
- **Acceptance evidence:** `integration_preparation` tests verifying that
  every contract rule rejected by `serve` is rejected identically by planning
  and preparation, including `result_bytes`, `HostPolicy`, managed env vars,
  and `wallet_bootstrap`.

#### D2. Typed qualification events and lifecycle snapshots

- **Observed problem:** SQLite's single `events(seq, run, kind, detail, at)`
  table mixes plain text (`"catalogs_prepared"`) with JSON, requiring 43
  `json_extract(CASE WHEN json_valid(detail) THEN detail END, ...)`
  expressions (68 `json_extract(` calls across qualification and runner code,
  61 non-test; 77 repository-wide) and 50k-row `Vec<Value>` scans.
  `Store::qualification_state` also emits an untyped JSON blob read via string
  keys across `src/qualification/lifecycle*.rs`, `funding/registry_state.rs`,
  and `tests/live/runner/`.
- **Target design and files:**
  - Define typed `enum QualificationEvent` (keyed by SQL's `kind` column so
    each variant serializes its flat detail struct directly into `events.detail`,
    migrating `"catalogs_prepared"` into a structured JSON object for new runs
    while retaining read support for legacy rows) and typed
    `QualificationState` and `LifecycleSnapshot` structs in
    `src/qualification/` shared by `src/rotation/store/qualification.rs` and
    `tests/live/runner/`. Preserve top-level `$.case` on `application_claim`
    and `$.attempt_id` on `application_payment` so existing SQLite `UNIQUE`
    expression indexes (`application_claim_once` and
    `application_payment_attempt_once` at `tests/live/runner/registry.rs:349-353`)
    continue enforcing durable claim and payment-attempt uniqueness across
    mixed historical and current runs. Enforce `#[serde(deny_unknown_fields)]`
    on current-run `QualificationEvent`, `QualificationState`, and
    `LifecycleSnapshot` decoding.
  - Isolate historical archive schema compatibility behind one versioned
    adapter module so current-run readers use strict typed decoding and active
    queries no longer depend on ad-hoc `json_extract(CASE WHEN json_valid(...))`
    SQL expressions or untyped `Vec<Value>` scans.
- **Owning guides:** [tests/live/INTEGRATION_REFERENCE.md](../../tests/live/INTEGRATION_REFERENCE.md).
- **Acceptance evidence:** Round-trip serialization tests for all event kinds
  and lifecycle snapshots, mixed historical/current unique-index enforcement
  tests, archive replay compatibility tests, removal of untyped `Value` key
  lookups in active lifecycle code, and preservation of existing regressions
  from `243dbd10`, `c261e5aa`, and `86a77f6e` (missing `timed_out`,
  current-evidence confirmed refills, and missing-generation comparisons).

#### D3. Deterministic event projection and controller split

- **Observed problem:** `Controller::start`
  (`tests/live/runner/execution_rotation.rs:55-225`, measured at cyclomatic
  complexity 41 during the pruning review) combines dispatch checks,
  inter-round settlement waits, full report generation, test hooks, snapshot
  reads, and polling. `wait_evidence` calls full `registry.report()` on every
  1-second poll tick; `reserve_batch` splits report-JSON prerequisite checks
  outside the SQLite transaction from SQL checks inside it;
  `rotation_report.rs` and `restart_report.rs` reconstruct transitions by
  hand-checking raw event array indices.
- **Target design and files:**
  - Add a deterministic
    `QualificationProjection::from_run(&[CaseRow], &[QualificationEvent])`
    fold over both case rows (`execution`, `semantic`, `settlement`) and typed
    events (including verified debits and validated skips, since
    `check_dependencies` at `tests/live/runner/registry_cases.rs:232-289`
    requires both tables) producing typed `PhaseReadiness`, `RoundState`, and
    `RestartState` values, and derive human report JSON strictly as a
    rendering step over that projection.
  - Route every report-driven control-flow consumer onto
    `QualificationProjection` (`execution_rotation.rs`,
    `execution_bootstrap.rs`, `registry_cases.rs`, `execution.rs` resumption
    eligibility, `receipt_recovery.rs`, `tor/session.rs`, and `tor/archive.rs`),
    leaving `driver.rs` as the sole human-report renderer.
  - Run prerequisite checks inside the `reserve_batch` transaction over the
    same projection logic (keeping SQL-side filtering limited to indexed
    relational columns such as `run`, `kind`, and `seq` rather than
    `json_extract` over `detail`), replace 1-second full-report polling in
    `wait_evidence` with targeted projection queries, and split
    `Controller::start` into small single-responsibility helpers (reducing
    cyclomatic complexity well below the warning threshold).
- **Owning guides:** [tests/live/INTEGRATION.md](../../tests/live/INTEGRATION.md),
  [tests/live/INTEGRATION_REFERENCE.md](../../tests/live/INTEGRATION_REFERENCE.md).
- **Acceptance evidence:** Rotation, restart, dependency gating, concurrent
  reservation, and settlement-wait tests in `integration_preparation`, plus
  verified complexity reduction on `Controller::start`.

#### D4. Content-bound execution and unified Tor auditing

- **Observed problem:** `src/qualification.rs:155-188` (`connection`) re-opens
  and re-validates `registry.sqlite` and its sidecars on every child event.
  `tests/live/runner/tor/session.rs:124` still re-opens the mutable original
  `&m.deployment`, `tests/live/runner/tor/owned.rs:195` closes and re-opens
  `tor-events.log` to hash it, `m.binary` and `tor_binary` are hashed by path
  and then spawned by path, Tor interval directories lack an integrity
  manifest across their seven output files,
  `tests/live/runner/tor/identities.rs:50-66` mirrors `ToolSpec::route` over
  JSON, and `unsigned_map_catalogs` and `identities_managed` build
  string-keyed identity maps separately with divergent duplicate-key and
  credential-alias rules (`unsigned_map_catalogs` silently drops targets on a
  matching credential alias and rejects duplicate labels, whereas
  `identities_managed::insert` merges targets on duplicate labels and rejects
  credential aliases across distinct labels).
- **Target design and files:**
  - Hold one persistent serialized SQLite connection (`Mutex<Connection>`,
    opened via `private_fs::sqlite`) in the qualification child instead of
    re-opening `registry.sqlite` per call. Keep transactions short and never
    hold the lock or a SQLite transaction across `.await`, preserving
    `busy_timeout` so concurrent async child calls cannot starve the parent
    supervisor's `BEGIN IMMEDIATE` writes under `journal_mode=DELETE`.
  - Load the verified frozen bundle once into an in-memory `VerifiedBundle`
    passed to both `tor::session` and `execution` without re-opening
    `&m.deployment`.
  - Compute `tor-events.log`'s SHA-256 incrementally while writing to the owned
    file descriptor, calling `flush()` and `sync_all()` on that file descriptor
    before writing `control-completion.json`, seal each Tor interval directory
    with one manifest listing its artifact digests, anchor the interval
    manifest digest in `session-scope.json` (and completion evidence), and
    require `tor/archive.rs` and `tor/resume.rs` replay to verify the anchored
    manifest digest and every listed artifact.
  - Pin `m.binary` and `tor_binary` by canonicalizing, validating, and
    computing each executable's digest **before** its initial `--version`
    invocation (`tests/live/runner/tor/owned.rs:51-77`) as well as before
    launch (rejecting symlinks or unexpected path swaps where portable), and
    explicitly document in `tests/live/INTEGRATION_REFERENCE.md` that macOS
    lacks portable descriptor-based `fexecve`, so executable launch remains
    path-based after digest verification rather than claiming
    descriptor-pinned execution.
  - Share `ToolSpec::target_origin()` from `src/catalog.rs` with Tor auditing
    and unify Tor identity map construction around a typed `IdentityKey` enum
    with one consistent collision rule (merge `targets` and `permitted` only
    for the exact same `IdentityKey` with matching `(user, password, kind)`,
    and reject credential aliases across distinct `IdentityKey`s).
- **Owning guides:** [tests/live/INTEGRATION_REFERENCE.md](../../tests/live/INTEGRATION_REFERENCE.md),
  [docs/architecture.md](../architecture.md).
- **Acceptance evidence:** Frozen-bundle tampering tests, persistent child
  connection contention tests alongside parent `BEGIN IMMEDIATE` writes, Tor
  identity collision and credential-alias tests covering both unsigned and
  managed builders, fast offline synthetic-directory tests for missing and
  mixed Tor interval artifacts in `tor/archive_category_tests.rs` (no Tor
  subprocess), Tor archive and routed-destination tests (including Lonestar
  rates), and `integration_preparation` full pass.

#### D3a. Typed qualification decisions

The original projection still read rendered status fields. Produce typed
outcomes at each evaluator and share them across reservation, polling,
resumption, execution summaries and report rendering. Preserve report formats
and readable invalid archive sections. Use one ordered restart transcript.
Distinguish verified rotation generation from case success and reliability
samples from group outcomes. Retain incomplete evidence ahead of observed
failure for the final exit code. Keep waiting for settlement independent of
unrelated failed cases.

Test the production polling path over successive observations. Change evidence
after readiness and verify that reservation rechecks it without consuming
budget or dispatching. Verify original deadlines, eligibility and report parity.

#### D4a. Cancellation and admission

Initial verification could consume the single start after cancellation.
Diagnostics could also delay cancellation on evidence loss. Check the stop
token inside the start transaction before inserting the start. Preserve every
admitted start and all accepted work. Check the applicable deadline and
cancellation after executable verification and immediately before spawning,
including confinement and receipt observers. Notify the supervisor before
best-effort diagnostics and release capture locks before writing.

Test cancellation before admission and after hashing, a failed diagnostic
writer, and preservation of accepted starts. An unstarted registry entry does
not authorize reuse of an existing Tor evidence directory.

Both slices retain their parent phase checks, complexity comparisons,
financial and network invariants and owning integration guides. Run fresh
implementation reviews before the combined boundary review.

#### D2c. Named lifecycle records

Serde accepted positional arrays for records. A funding job in the drained
snapshot could qualify a restart without named fields. The user authorized
this slice after three integration review rounds.

Use one qualification decoder over borrowed JSON values. Require objects
when decoding structs, including records nested in lists and optional
fields. Keep list order, nulls, ignored allocation status, and opaque JSON
intact. Preserve redacted errors, existing Store formats, and historical
report display. Scope this rule to current evidence so generic Store and
archive readers keep their contracts.

Route full and allocation snapshots, current job status, estimates, service
evidence, and restart checks through this decoder. Verify the original
drained job case, nested operations, claims, wallets, and valid list fields.
Malformed records must not prove reopening or release dependent work.
Update the [integration reference](../../tests/live/INTEGRATION_REFERENCE.md).
Run the D2 checks and complexity review, then fresh implementation and
integration reviews before squashing.

## Pre-merge branch squash mapping

The `deadcode_pruning` branch contains **66 `fix(...)` commits** strictly
after `c074f313` (`origin/main`) through `15e0fb41`. Because several kept
commits (`2ba30c24`, `92b2c5e7`, `52a386fa`, `05976306`, `8408bb20`, and
`26d44705`) build directly on earlier fixes, Phase S separates the 66 commits
into three concrete tiers rather than assuming conflict-free forward folding
across dependent commits.

### Tier 1: Independently foldable superseded fixes (41 commits)

These 41 commits landed after `92b2c5e7`, are directly superseded by Slices A
through D, and are not depended on by kept refactors or Tier 3 commits:

| Target phase | Fix commits to fold (41 total) | Notes and companion commits |
| --- | --- | --- |
| **A1** (4 fixes) | `f11497a2`, `1d8b2ea9`, `bafce9f6`, `153c44c1` | All follow kept `52a386fa` |
| **A2** (1 fix) | `4a0b4463` | - |
| **A3** (3 fixes) | `a66d194a`, `52ccad35`, `42d4d543` | - |
| **B1** (5 fixes) | `c632669f`, `a36d5ef8`, `b7ce0218`, `1123738b`, `83e31757` | Retained companion: `2e19ce9a` |
| **B2** (5 fixes) | `95174b15`, `1fda1ced`, `9c2f40c3`, `83760150`, `6c9d3ffd` | - |
| **C1** (2 fixes) | `6c347697`, `6962e4f7` | Retained companion: `a410836c` |
| **C2** (1 fix) | `94c2d4a7` | - |
| **C3** (2 fixes) | `a8478dbe`, `cd5e0c1f` | `a8478dbe` overlaps `52a386fa` on `src/rotation/store.rs` and `34076a46` on `funding.rs`; keep in place if rebase conflicts |
| **D1** (6 fixes) | `2d8a27b5`, `bcdb2f6a`, `dcf54570`, `4bbdbfdf`, `817bea3a`, `3eaafff5` | - |
| **D2** (1 fix) | `86a77f6e` | - |
| **D3** (8 fixes) | `58a3e7d9`, `32d11866`, `9b8f220b`, `c4a00701`, `e067adf5`, `50faa7ce`, `43eb7ca3`, `e32db4f4` | - |
| **D4** (3 fixes) | `19747061`, `8d626adb`, `db72defa` | - |

Where a later slice depends on an earlier fix, fold the fix into its
first consumer. In particular, A2 needs the related signing and retry
changes together. A3 needs the configuration and host checks.
`79c36050` needs the boolean dependency result and its polling support.
C1 needs both Tor wallet changes, and D2 needs the earlier replacement
allocation evidence. Keep every companion and checkpoint separate.

### Tier 2: Fixes interleaved with kept refactors or Tier 3 commits (13 commits)

These 13 commits are directly built upon by later kept commits (`2ba30c24`,
`92b2c5e7`, `52a386fa`, `05976306`, `8408bb20`, or `26d44705`). Keep them in
place during an incremental rebase so intermediate commits stay conflict-free
and bisectable; fold them into Slices A through D only if the user explicitly
authorizes a clean branch rebuild of `c074f313..HEAD` that also drops retired
checkpoint commits:

| Target phase (rebuild only) | Interleaved fix commits (13 total) | Dependency note |
| --- | --- | --- |
| **A1** (4 fixes) | `7852de8d`, `050f78a2`, `1de9490b`, `8b69feda` | `050f78a2`, `1de9490b`, and `8b69feda` are refactored directly by kept `52a386fa`; `7852de8d` sits between I2 and I3 |
| **B1** (2 fixes) | `506dd637`, `35f9f0d3` | Between I1b and I2 |
| **C1** (2 fixes) | `dd358c3b`, `4aa4f630` | `4aa4f630` precedes `92b2c5e7` on `store/qualification.rs` |
| **C2** (1 fix) | `efc52b27` | Directly depended on by `2ba30c24` and touches `docs/plans/deadcode_pruning.md` |
| **C3** (1 fix) | `dd7893f1` | Precedes `92b2c5e7` and `34076a46` on `funding.rs` |
| **D2** (2 fixes) | `243dbd10`, `c261e5aa` | Directly rewritten by `92b2c5e7` |
| **D4** (1 fix) | `6106855c` | Introduces `Deployment::read_config` called by kept `05976306` and precedes `8408bb20` and `26d44705` |

### Tier 3: Keep separate (12 orthogonal or non-superseded fix commits)

Keep these 12 `fix(...)` commits as distinct standalone commits because Slices
A through D do not supersede them:

- `69b4a51d` (`fix(coverage): require passing tests for every selection`) --
  coverage harness selection and log checks.
- `35ad53d4` (`fix(rotation): require verified chain evidence in unit builds`)
  -- removes test-only evidence bypass.
- `34076a46` (`fix(rotation): pause redundant balance reads after reserve release`)
  -- polling optimization for released wallets with positive balances.
- `58188ceb` (`fix(qualification): inherit Zcash endpoints in live templates`)
  -- live template endpoint defaults.
- `be2aefb1` (`fix(qualification): reserve both treasury-only refills for rotation`)
  -- scenario preset budget and pool binding.
- `8408bb20` (`fix(qualification): launch with the probed sandbox profile`) --
  inline `sandbox-exec -p` confinement handling outside D4's scope.
- `2f951060` (`fix(qualification): keep registered catalogs frozen after removal hints`)
  -- `src/deployment/deferred.rs` refresh guard outside D4's scope.
- `05976306` (`fix(qualification): inspect the planned deployment before catalog I/O`)
  -- `src/cli.rs`, `src/main.rs`, and `src/deployment.rs` digest inspection.
- `26d44705` (`fix(qualification): freeze relay providers and their local catalogs`)
  -- `src/discovery_relay/sequence.rs` relay freezing outside D4's scope.
- `6b6b3379` (`fix(qualification): preserve unstarted runs after budget exhaustion`)
  -- cumulative budget check inside `begin_execution` transaction.
- `ebbab48a` (`fix(qualification): describe advisory payer selection in plans`)
  -- rendered plan and guide wording.
- `7afa75bd` (`fix(qualification): explain challenge capture and signed admissions`)
  -- fee report and guide wording.

Also keep separate:

- **Core pruning refactors, tests, CI, and non-plan docs:** `13403f35`,
  `02c597fb`, `d6d3f434`, `748f72ec`, `fc9cb20e`, `28513770`, `2ba30c24`,
  `b1ac9ec0`, `4a585b94`, `e33eabc5`, `cb1d70db`, `16779e45`, `92b2c5e7`,
  `52a386fa`, `0d19c683`, `9a43a9a2`, `07f01ec5`, `7ce3e00f`, `b5c12481`,
  `c24fd705`, and `5b6b6438` (the rules and workflow update).
- **Dead code pruning plan and checkpoint commits (`67a714a9` through
  `15e0fb41`, excluding `c074f313` on `origin/main`):** Note that retaining
  post-`92b2c5e7` checkpoint commits while folding Tier 1 fixes forward leaves
  checkpoint SHA citations referring to moved commits. The user chose to
  retain these historical citations. The original commits stay reachable
  from `deadcode_pruning` and `structural_consolidation`.

### Phase S execution rules

1. The user authorized Tier 1 standalone bugfix folds on a new local
   `structural_consolidation_pruned` branch only. Keep Tier 2, Tier 3,
   companion commits and all plan history. Preserve `c074f313`, its
   ancestors and all existing refs. Do not publish the new branch.
2. Ensure every folded commit's regression tests survive in its target slice
   commit and every remaining commit stays buildable and bisectable.
3. Verify exact tree parity (`git diff <pre-squash-HEAD> HEAD` is empty),
   rerun invalidated checks per
   [validation order](../testing.md#validation-order-and-continuation), and
   run a fresh independent post-squash review before Cleanup C.

## Verification and review

Follow [validation order and continuation](../testing.md#validation-order-and-continuation),
[independent subagent review](../workflows/review.md), and
[complexity review](../../tests/COMPLEXITY.md#review-discipline):

- **Documentation-only commits (Plan D and Cleanup C):** Verify local Markdown
  links, heading anchors, ASCII compliance, and `git diff --check` without
  running Cargo suites.
- **Per-phase validation:** Run `make fmt-check`, `make check-clippy`, and the
  phase's targeted `make test` commands below, verifying nonzero test
  execution counts:

| Phase | Targeted `make test` commands |
| --- | --- |
| **A1** | `make test CARGO_ARGS='--lib' TEST_ARGS='private_fs::'` and `TEST_ARGS='discovery::store'` and `TEST_ARGS='http_cache::'` and `TEST_ARGS='rotation::store::preflight'` and `TEST_ARGS='qualification::'`; `make test CARGO_ARGS='--test network_audit --test integration_preparation --test cli_contracts --test startup --test snapshot_boundary'` |
| **A2** | `make test CARGO_ARGS='--lib' TEST_ARGS='strict_json::'` and `TEST_ARGS='payment::challenge'` and `TEST_ARGS='discovery_relay::'` and `TEST_ARGS='discovery::'` and `TEST_ARGS='catalog::'` and `TEST_ARGS='rotation::near'` and `TEST_ARGS='rotation::base'` and `TEST_ARGS='qualification::budget'`; `make test CARGO_ARGS='--test network_audit --test provider_catalogs --test catalog --test payments --test managed'` |
| **A3** | `make test CARGO_ARGS='--lib' TEST_ARGS='config_io::'`; `make test CARGO_ARGS='--test network_audit --test config --test cli_contracts --test managed_config --test integration_preparation'` |
| **B1** | `make check-compat`; `make test CARGO_ARGS='--lib' TEST_ARGS='payment::'` and `TEST_ARGS='discovery_relay::'` and `TEST_ARGS='catalog_refresh::'`; `make test CARGO_ARGS='--test payments --test network --test download_limits --test catalog --test managed'` |
| **B2** | `make check-compat`; `make test CARGO_ARGS='--lib' TEST_ARGS='payment::'` and `TEST_ARGS='rotation::manager'` and `TEST_ARGS='qualification::payment'`; `make test CARGO_ARGS='--test payments --test managed --test sdk_compat --test integration_preparation'` |
| **C1** | `make check-compat`; `make test CARGO_ARGS='--lib' TEST_ARGS='rotation::store'` and `TEST_ARGS='wallet_cli::'`; `make test CARGO_ARGS='--test cli_contracts --test rotation --test treasury_sync --test snapshot_boundary --test integration_preparation'` |
| **C2** | `make test CARGO_ARGS='--lib' TEST_ARGS='discovery::'`; `make test CARGO_ARGS='--test cli_contracts --test deployment --test server --test startup'` |
| **C3** | `make test CARGO_ARGS='--lib' TEST_ARGS='rotation::'`; `make test CARGO_ARGS='--test rotation --test funding --test managed --test treasury_sync'`; `make check-lifecycle` |
| **D1** | `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'` and `TEST_ARGS='server::host'`; `make test CARGO_ARGS='--test integration_preparation --test deployment --test startup'` |
| **D2** | `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'` and `TEST_ARGS='rotation::store::qualification'`; `make test CARGO_ARGS='--test integration_preparation'` |
| **D3** | `make test CARGO_ARGS='--test integration_preparation'`; complexity check on `tests/live/runner/execution_rotation.rs` |
| **D4** | `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'` and `TEST_ARGS='catalog::'`; `make test CARGO_ARGS='--test integration_preparation --test base_failover_tor'` |
- **Integration boundaries (IA, IB, IC, ID):** Run pre-squash boundary review
  (covering all commits, `--fixup` sets, and any standalone fixes in the
  boundary), complexity comparison against `5b6b6438` and `c074f313`
  (`make check-static COMPLEXITY_BASE_REF=c074f313`), local boundary squash
  with tree-parity verification, and fresh post-squash review.
- **Final branch qualification (Checkpoint F):** Run the ordered `make check`
  stages (`check-static` with `COMPLEXITY_BASE_REF=c074f313`, `check-clippy`,
  `check-compat`, `check-default-remaining`, `check-proving`, `check-lifecycle`,
  and `check-codec`) followed by whole-changeset independent review.
- **Cleanup (Phase C):** Ensure all enduring contracts are updated in their
  owning guides (with writing-style compliance and zero retired phase codes),
  update `AGENTS.md` guide links if any new module or audit test needs an
  entry, delete `docs/plans/structural_consolidation.md`, verify links and
  `git diff --check`, and run the final plan-free independent review.
