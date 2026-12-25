# Branch review remediation and consolidation plan

Address the findings from the independent branch review of
`main..HEAD` (`c074f3133ea985b45494596a82353536c8a7e301..bba9f848d208295ec3f1d50587806b0f6d6b9c8e`,
saved unmodified in untracked `branch_review.md`), including targeted security
and correctness fixes, structural consolidations, simplifications, and a full
documentation legibility and ownership overhaul.

- **Working branch:** `structural_consolidation_reviewable_final`
- **Starting baseline SHA:** `bba9f848d208295ec3f1d50587806b0f6d6b9c8e`
  (`main`: `c074f3133ea985b45494596a82353536c8a7e301`)
- **Status:** Code, documentation overhaul, and full `make check` complete
  (Phases 3A, 3B, and 4 squashed at `ca47263d`, `d8466fa9`, and `f9ad6fee`;
  ready for `branch_review.md` cross-check, whole-changeset review, and plan
  retirement).
- **External audit reference:** Untracked `branch_review.md` stays unmodified
  for end-of-plan cross-checking.

## Agent handoff protocol

From the repository root, reconcile the checkout before resuming:

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline bba9f848d208295ec3f1d50587806b0f6d6b9c8e..HEAD
```

Skip any row marked `Done` whose recorded commit SHA and validation evidence
match the current checkout. Do not run Cargo feature builds in parallel
(integration tests share `target/debug/x402_treazury`). Follow
[validation order and continuation](../testing.md#validation-order-and-continuation):

- Focused unit and integration tests:
  `make test CARGO_ARGS='--lib' TEST_ARGS='<filter>'`,
  `make test CARGO_ARGS='--test <target>'`,
  `make test CARGO_ARGS='--example provider_updates'`
- Audit and formatting checks:
  `make fmt-check`, `make clippy`, `make test CARGO_ARGS='--test network_audit'`
- Complexity comparison against `main`:
  `python3 scripts/complexity.py --base main --no-build`
- Final offline suite before retiring this plan:
  `make check` (runs formatting, clippy, unit and integration tests, proving,
  lifecycle, codec, scripts, and complexity checks sequentially).

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| Plan creation and design review | `docs/plans/branch_review_remediation.md` | `9b17bf72`, `e1c445f3`, `d505c95f` | Link and `git diff --check` | Passed (Round 3 clean) | Done |
| Phase 1: Core financial, cache, JSON, and audit fixes | `src/rotation/`, `src/private_fs/`, `src/wallet_cli/`, `src/http_cache.rs`, `src/payment/challenge.rs`, `tests/network_audit.rs` | `6c4ec187` | `make fmt-check`, `make clippy`, focused `make test`, `network_audit` | Passed (Round 3 fixup + post-squash clean) | Done |
| Phase 2: `ExchangeError` consolidation, relay bounds, and provider tools | `src/payment/`, `src/discovery_relay/`, `src/catalog/diagnostics.rs`, `src/discovery/import.rs`, `tools/providers/` | `ba7bcc63` | `make fmt-check`, `make clippy`, focused `make test`, `provider_updates`, complexity vs `main` | Passed (fixup + post-squash clean) | Done |
| Intermediate integration boundary (Phases 1-2) | Net diff `7fbbb7c0..ba7bcc63`, fixups, and complexity | `6c4ec187`, `ba7bcc63` | `make fmt-check`, `make clippy`, zero-diff tree parity vs `43a0f7c3`, complexity vs `main` (0 warnings) | Passed (pre-squash and post-squash clean) | Done |
| Phase 3A: Qualification named-record decoding, supervision, exit codes, and scripts | `src/qualification/`, `tests/live/runner/`, `src/discovery/raw.rs`, `tests/network_audit.rs`, `scripts/diagnose-treasury-sync.py` | `ca47263d` | `qualification::`, `integration_preparation`, `network_audit`, script tests, full `make check` | Passed (Round 2 fixup + post-squash clean) | Done |
| Phase 3B: Qualification typed event and state flow consolidation | `src/qualification/`, `src/rotation/restriction.rs`, `src/rotation/store.rs`, `tests/live/runner/` | `d8466fa9` | `qualification::`, `integration_preparation`, complexity vs `main` (0 warnings), full `make check` | Passed (Round 2 fixup + boundary consolidation + post-squash clean) | Done |
| Phase 4: Documentation ownership, structure, legibility, and provenance | Maintained guides, `AGENTS.md`, `docs/usage/*`, `tests/live/INTEGRATION*.md`, `docs/plans/` | `f9ad6fee` | Link and anchor check (0 broken), `git diff --check`, `test_agents_md.py` | Passed (fixup + post-squash clean) | Done |
| Final integration, `branch_review.md` cross-check, and `make check` | Net branch `main..HEAD`, `docs/testing.md` verified ancestor SHA (`f9ad6fee`) | `f9ad6fee` | Full `make check` (0 failures) and complexity vs `main` (542 files, 0 warnings) | Pre-squash and post-squash boundary clean; whole-changeset review next | In progress |
| Plan retirement and plan-free cleanup review | Delete this plan, remove `docs/README.md` link | Pending | Link check, `git diff --check` | Pending | Pending |

#### Open findings and next action

- **Intentional Phase 1 deviation (`src/strict_json.rs`):** Declined top-level
  lossy-number rejection outside `accepts`/`extensions` in `strict_json::challenge`
  because `src/payment/lifetime_tests.rs:276` explicitly requires opaque
  `resource.annotation = 1e400` to be accepted while consumed v2 fields
  (`x402Version`, `resource.{url,description,mimeType}`, `error`) already reject
  projected `0.0` placeholders. Verified clean in Phase 1 and Phases 1-2
  boundary reviews.
- **Next action:** Cross-check `branch_review.md` against `HEAD`, run the
  whole-changeset independent review over `main..HEAD`, then retire this plan
  and run the final plan-free cleanup review.

## Guardrails and preserved invariants

### Simplicity and anti-bloat guardrails

- **Consolidate onto existing owners instead of adding wrappers:** Reuse
  `ExchangeError` as the single exchange-fact owner rather than adding a new
  cross-cutting `AcquisitionError` wrapper, and collapse split qualification
  decoders and `Value` round-trips into existing `records::decode`,
  `QualificationEvent`, and `QualificationState` types.
- **No artificial complexity or failure modes:** For every minor or pre-existing
  item in `branch_review.md`, verify that the fix removes fragility without
  adding unnecessary state, wrappers, or artificial refusal paths. In
  particular, accept `"extensions": null` uniformly as absent (`None`) across
  all x402 v2 payer modes rather than rejecting valid x402 v2 challenges.
- **No artificial download or size tightening:** Do not introduce new or lower
  response limits. Remove the artificial 16 MiB clamp on both dynamic
  (`PreparedDocument::acquire`) and static (`Relay::fetch_owned`) OpenAPI relay
  downloads so `max_spec_bytes` (32 MiB) and higher relay `max_response_bytes`
  govern directly, while keeping explicit API and search caller `outer_limit`
  bounds (such as `relay-large-challenge`).

### Preserved repository contracts

- **Financial and Ironwood boundaries:** Keep ZEC strictly Ironwood-only (sole
  external exception: NEAR transparent deposit paid from Ironwood under its
  saved quote), reconcile from chain and SDK facts, preserve journal-before-
  disclosure, preserve `max_unresolved_stalled_swaps`, preserve `swap_control`
  per-call debit bounds, and keep qualification free of any separate ZEC
  spending budget.
- **Network and secret boundaries:** Preserve centralized outbound egress in
  `src/network.rs`, Tor `socks5h` remote DNS without direct fallback, distinct
  timeout contracts, parse-boundary secret redaction, and no credentials or
  unredacted upstream prose in logs, caches, or comparison packets.
- **State compatibility and strict parsing:** Preserve existing SQLite schemas
  (Store schema 23, discovery registry schema, legacy schema-2 qualification
  archive reporting), `X402_*` environment contracts, and
  `#[serde(deny_unknown_fields)]` on active security, financial, network, and
  policy parsers.
- **Authority limits:** Local commits and local-branch `--fixup` squashes only;
  no pushing, merging, rewriting pre-baseline history (`c074f313..bba9f848`),
  dependency vendoring, or live-funded runs.

### Pinned dependencies and active-plan reconciliation

- **Observed `Cargo.lock` pins:** `syn 3.0.9` (`Cargo.lock:5730` depends only on
  `proc-macro2`, `quote`, and `unicode-ident`; enabling dev-only `"visit"` in
  `Cargo.toml` requires zero new crates and zero `Cargo.lock` changes),
  `serde_json 1.0.154`, `rusqlite 0.41.1`, `reqwest 0.13.5` (patched in
  `vendor/reqwest`), `tonic 0.14.9`, `toml 1.2.0+spec-1.1.0`,
  `rust-code-analysis 0.0.25`, `x402-types 2.0.2`.
- **Plan conflicts checked across `docs/plans/` and `docs/plans/deferred/`:**
  - `docs/plans/complexity_analyzer_update.md`: Phase 4 updates its non-ancestor
    baseline SHA (`9a43a9a2`) and removes the retired `deadcode_pruning` branch
    reference.
  - `docs/plans/openapi_authentication.md`: Phase 4 replaces the 4 Unicode em
    dashes on touched lines with ASCII.
  - `docs/plans/deferred/session_launch_handoff.md`: Touches
    `src/qualification.rs`, `tests/live/runner/process.rs`, and
    `execution_session.rs`. Phases 3A and 3B preserve
    registration-as-authorization and do not implement its deferred pre-spawn
    refusal state machine.
  - No other active or deferred plan conflicts with touched interfaces.

## Phases and commit boundaries

### Phase 1: Core financial, cache, strict JSON, and audit boundary fixes

Fix targeted correctness, security, and storage defects and harden the shared
AST source-audit tripwire before larger refactors depend on it.

- **Reserve replacement (`src/rotation/store/reserve_replacement.rs`):**
  Replace `Option<(String, &'static str)>` in `stall_for_reserve` with a
  3-state enum (`Closed`, `Stalled { operation, reason }`,
  `UnreadableWithoutOperation`) so missing or unreadable `funding_progress`
  rows never take the uncounted `retain_and_vacate` path on vanished `READY`
  credit and bypass `max_unresolved_stalled_swaps`.
- **Direct swap, wallet CLI, and storage hygiene:**
  - In `Store::accept_direct_send` (`src/rotation/store/direct_swap/send.rs`),
    enforce the shared freshness invariants (`source_closure.is_none()`,
    `source_error.is_none()`, `first_disclosure_veto.is_none()`,
    `!bound_send_success`, `status.is_none()`, and
    `!DirectSourceJournal::read(&self.db, id)?.has_any()`) for both routes,
    plus route-specific state and address checks (`DirectRoute::Native`:
    `state == "reserved" && address.is_none()`; `DirectRoute::Near`:
    `state == "unknown_create" && address.is_some()`).
  - Add a shared `DirectOperation::direct_quote()` accessor (~5 lines) to
    remove repeated `Option<Value>` re-decoding across
    `src/rotation/store/direct_swap/send.rs` and `src/direct_swap/refresh.rs`.
  - Pass the documented Store busy timeout (5s, `docs/local-resource-limits.md`)
    to `private_fs::sqlite::open_readonly` / `inspect` (`src/private_fs/sqlite.rs`)
    so live read-only inspection does not fail immediately with `SQLITE_BUSY`
    during WAL checkpoints (without adding retry loops or new arbitrary timers).
  - Thread `network: TreasuryNetwork` into `TreasuryConfig::runtime_id_on` /
    `store::treasury_id_on` (`src/rotation/config.rs`, `src/wallet_cli.rs`,
    `src/wallet_cli/sync.rs`) where `network` is already a local parameter,
    keeping production Mainnet behavior unchanged.
  - Guard `[sources]` wrapper and composition key parity in
    `src/wallet_cli/settings.rs` against `SourceConfig`, `config.rs`, and
    `config/patch.rs` via shared `pub(crate) const` slices or a unit parity
    test (zero runtime overhead).
- **HTTP cache (`src/http_cache.rs`):**
  - Update `Metadata::matches_validation` to iterate `headers.get_all(name)`
    for `etag` and `last-modified`, rejecting non-UTF-8 values, conflicting
    duplicates, and mismatched validators on HTTP `304`.
  - In `Slot::read_primary`, use a `Deferred` read transaction for non-catalog
    reads (`slot.resource != "catalog"`). If an oversized entry is detected,
    drop the `Deferred` read transaction first, then open a fresh `Immediate`
    transaction to recheck size and run `DELETE` with `commit_cache`
    (preventing SQLite WAL read-to-write lock-upgrade `SQLITE_BUSY`).
- **Strict JSON and x402 challenges (`src/strict_json.rs`, `src/payment/challenge.rs`, `docs/architecture.md`):**
  - When `strict_json::challenge` produces a projection, verify every top-level
    field outside `accepts` and `extensions` decodes with exact numbers via
    `from_str::<Value>`, rejecting lossy numbers outside opaque v2 fields.
  - Treat `"extensions": null` uniformly as absent (`None`) across Static
    `exact`, Static `upto`, and Managed payers (matching `resource.is_null()`
    at `challenge.rs:295-298` and `x402_types::proto::v2::PaymentRequired`):
    filter out `Value::Null` in `validated_extensions`, remove `"extensions": null`
    in `strip_extensions` via `if let Some(obj) = challenge.as_object_mut()`
    while returning `Ok(false)` so `omitted` stays false and non-object inputs
    cannot panic, and run `validated_extensions(&challenge)?` uniformly across
    all three modes so non-object non-null values (`[]`, `123`, `"bad"`, `true`)
    are rejected. Update `docs/architecture.md#payment-extensions-and-offer-metadata`
    to match.
- **AST source-audit consolidation (`tests/network_audit.rs`, `Cargo.toml`):**
  - Enable dev-only `syn` feature `"visit"` in `Cargo.toml` (zero `Cargo.lock`
    change) and move both `runtime_egress_constructors_are_centralized` and
    `private_storage_and_untrusted_decoders_are_centralized` onto one
    `syn::visit::Visit` pass over production AST items (skipping `#[cfg(test)]`
    and `#[test]`).
  - Cover `reqwest::Client::default()`, `reqwest::ClientBuilder::new()`,
    `TcpStream::connect_timeout`, `ToSocketAddrs` / `to_socket_addrs`, Tonic
    `Endpoint` / `Channel` constructors, `std::env::vars_os`, `toml::de`, and
    aliased, braced, or glob imports. (`serde_json::from_value` enforcement is
    added in Phase 3A once targeted production sites are cleaned up.)
- **Acceptance evidence:** Failing-without-fix unit tests for reserve
  replacement, `DirectRoute::Near` freshness, HTTP `304` duplicate validators,
  non-catalog deferred cache reads and oversized deletion, challenge exact
  numbers and `"extensions": null` / non-object handling, and
  `tests/network_audit.rs` AST bypass fixtures.

### Phase 2: `ExchangeError` consolidation, relay download bounds, and provider tooling

Consolidate exchange-failure classification onto existing `ExchangeError`,
remove the artificial 16 MiB clamp on OpenAPI relay downloads, and fix provider
diagnostic and packet leaks.

- **Consolidate exchange classification onto `ExchangeError` (`src/payment/error.rs`, `src/payment/presentation.rs`, `src/discovery_relay/document.rs`, `src/catalog/diagnostics.rs`):**
  - Keep `ExchangeError` as the single exchange-fact owner (do not add a new
    `AcquisitionError` wrapper, and keep catalog compilation, selection, and
    routing error types owned by `catalog` and `deployment::startup`).
  - Add small typed accessors on `ExchangeError` (`limit()`, `incomplete()`,
    `relay()`, `effective_status()`), remove the unreachable `.chain()` fallback
    in `ExchangeError::find`, and replace duplicate exchange downcast ladders
    in `discovery_relay/document.rs`, `catalog/diagnostics.rs`, and
    `payment/presentation.rs` with matches on `ExchangeError::capture(error)`.
  - Preserve the single-charge-warning invariant on `document::SharedFailure`
    (`src/payment/presentation.rs:340-342`) and extract 1-2 cohesive helpers
    from `payment/presentation.rs::kind` so it stays safely below CogC 20 /
    CycC 40.
- **Remove artificial 16 MiB relay clamp (`src/discovery_relay/document.rs`, `src/discovery_relay/sequence.rs`, `docs/local-resource-limits.md`):**
  - Keep `outer_limit: Option<usize>` for explicit API and search caller HTTP
    bounds (`discovery_relay/api.rs:101`, `sequence.rs:333`), preserving
    `relay-large-challenge` (`src/payment/relay_tests.rs:1286-1320`).
  - Pass `None` from `PreparedDocument::acquire` (`document.rs:396`) to match
    static catalog `Relay::fetch_owned` (`src/discovery_relay.rs:758`), and
    centralize one helper on `Entry`:
    `fn outer_limit(&self, limit: usize, outer_limit: Option<usize>) -> usize { outer_limit.unwrap_or_else(|| self.cfg.max_response_bytes.max(limit)) }`
    used in both `Entry::client` (`sequence.rs:75`) and its debug log
    (`sequence.rs:701`).
  - Both static and dynamic OpenAPI specs then obey `max_spec_bytes` (32 MiB) or
    any higher configured relay `max_response_bytes`, while 4 MiB help docs keep
    16 MiB outer envelope room and enforce 4 MiB on decoded bytes, with zero new
    config knobs.
- **Safe diagnostics and provider comparison (`src/discovery/import.rs`, `tools/providers/`):**
  - Sanitize `provider.id` at `src/discovery/import.rs:381` using
    `catalog::diagnostics::tool_label(&p.id)` (returns `"[redacted]"` when
    unsafe, preserving field presence).
  - Sanitize `cfg` before embedding `"config"` in
    `tools/providers/update_compare.rs::projection()`, extend `hide_config` to
    rejected remote `spec` and `help_url`, update
    `tools/providers/provider_updates.rs:747` to use a compilable OpenAPI spec
    (`{"paths":{"/one":{"get":{}}}}`), and split `compare_provider` (currently
    CycC 64) into cohesive helpers (`compare_inputs`, `compare_projections`,
    `classify_outcome`) so complexity drops below threshold.
- **Acceptance evidence:** Focused `make test` across `payment::`,
  `discovery_relay::`, `catalog::`, `discovery::`, `deployment::`, and
  `--example provider_updates`, plus complexity check confirming zero new or
  worsening warnings vs. `main`.

### Intermediate integration boundary (after Phases 1-2)

Run a pre-squash boundary review over Phases 1-2, check CogC/CycC complexity
against `main`, squash any `--fixup` commits locally into their introducing
Phase 1-2 commits, verify empty `git diff <pre-squash-HEAD> HEAD`, run
`make fmt-check` and `make clippy`, and run a post-squash review before
starting Phase 3A.

### Phase 3A: Qualification named-record decoding, supervision, exit codes, and scripts

Close credential-redaction, positional-array, exit-code, and diagnostic bugs
across `src/qualification/`, `tests/live/runner/`, `src/discovery/raw.rs`, and
`scripts/diagnose-treasury-sync.py`, paired with scoped `serde_json::from_value`
audit enforcement.

- **Single strict named-record and redacted decoder (`src/qualification/records.rs`, `src/qualification/lifecycle.rs`, `src/config_io.rs`, `tests/live/runner/`):**
  - Route current evidence and authority decoding (`ScopeObservation`,
    `Registry::manifest`, `QualificationInputs::from_binding`,
    `QualificationContract::validate_pins`, `BuildIdentity`,
    `rotation_promotion`, `restart_report` bindings, schema-3 `balance_evidence`,
    and Tor, receipt, and cover records) through one named-record and
    parse-boundary-redacted owner.
  - For internally tagged `Scenario` and `semantics::Check`
    (`#[serde(tag = "kind")]`, where Serde's `ContentDeserializer` bypasses
    `Records`), dispatch on `"kind"` from a JSON object and decode each
    variant's payload struct through `records::decode`, with a regression test
    rejecting positional `RotationRound` arrays.
  - In `src/qualification/lifecycle.rs:441,451,470` (`Admission`, `Receipt`,
    and `Debit`), remove `#[serde(flatten)] key: Correlation` (which also
    routes through `ContentDeserializer` and bypasses `Records`), inline
    `case`, `session`, and `attempt_id` with a `.key()` helper, and add a
    regression test rejecting positional arrays for nested `receipt` and
    `proof`.
  - Return `(manifest, pins)` from `qualification::authority` and
    `session_authority` to remove duplicate `pins.payload` queries and parses
    inside child `IMMEDIATE` transactions (`payment.rs:94`,
    `funding/registry.rs:58`, and `funding/registry_state.rs:32`).
  - Replace all production `serde_json::from_value` calls in
    `src/qualification/`, `tests/live/runner/` (including
    `cover_fixture.rs:93,181,201`, which compiles into the non-test runner),
    `src/rotation/store/`, `src/direct_swap/refresh.rs`,
    `src/direct_swap/route.rs`, and `src/discovery/raw.rs` (which can carry
    `Authorization` headers) with `config_io::decode_json` or
    `records::decode`, and add scoped `serde_json::from_value` enforcement in
    `tests/network_audit.rs` covering those modules (leaving a narrow
    documented audit boundary for MCP tool-argument decoders that intentionally
    return structured serde field diagnostics to callers).
- **Supervision, exit codes, redaction, and diagnostics (`tests/live/runner/`):**
  - Route error diagnostics through `crate::terminal_error(&error)` at
    `tor/session.rs:390`, `execution.rs:128`, and `execution.rs:529`.
  - Fix owned-Tor `tor/session.rs::supervise` exit codes: `4` (or `Err`) on
    `outcome.is_err()` or `isolation.is_err()`, `2` on completed semantic
    failures (`outcome == Ok(2)`) with valid isolation, satisfied outage, and
    no cancellation, `3` for incomplete or cancelled runs, and `0` only when
    all checks pass.
  - In `execution.rs::run_inner` / `publish_completion`, classify valid-output
    cover-sample shortages on cancelled or incomplete runs as exit `3` (keeping
    exit `4` for missing, corrupt, or duplicate cover evidence; check existing
    `integration_preparation` assertions for completed unsampled cover runs).
  - Make `phase_deadline` consistent before and inside `run_batch` (check
    application health first, then return `Ok(BatchOutcome::StopRound)` when
    `Instant::now() >= phase_deadline` so independent phases and final
    settlement observation run).
  - In `restart_report::assess`, require `ready_at.is_some_and(|at| at < observed_at)`
    and update `restart_report::tests::fixture()` (lines 256-306) to include
    `rotation_refill_ready` before round 2 alongside updating
    `first_refill_readiness_follows_reopening_and_precedes_round_two`.
  - In `process.rs::wait_with_input`, return `Ok(evidence)` after `shutdown` on
    early `BrokenPipe` so `receipt_recovery::reconcile` writes `observer.*`
    diagnostics before failing.
- **Script check (`scripts/diagnose-treasury-sync.py`):**
  - Drain `reader` while `status == 0 and reader.is_alive() and not interrupted`
    and run `require_passed.check(status, observed)` whenever
    `reason == "completed" and status == 0` in both lifecycle and non-lifecycle
    modes.
- **Acceptance evidence:** `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'`,
  `make test CARGO_ARGS='--test integration_preparation'`,
  `make test CARGO_ARGS='--test network_audit'`, and
  `python3 -m unittest discover -s scripts/tests`.

### Phase 3B: Qualification typed event and state flow consolidation

Eliminate `CurrentEvent -> Value -> re-parse` and `QualificationState -> Value`
round-trips across `src/qualification/` and `tests/live/runner/` while
preserving legacy schema-2 archive reporting.

- **Typed event evaluation with non-fatal reporting and legacy archive separation (`tests/live/runner/registry.rs`, `registry_projection.rs`, `*_report.rs`):**
  - Keep `archive::observation` and `archive::manifest` strictly for
    human-readable report serialization (`report["runtime_events"]`), and
    remove `cover_observed` from `Scope::Scenarios`
    (`tests/live/runner/registry_projection.rs:169`) so `Scope::Scenarios`
    contains only events consumed by scenario evaluators (`application_pricing`
    and `outage_backup_completed` are already absent from `Scope::Scenarios`).
  - Keep `Registry::projection` fail-closed on
    `self.current_events(run, Scope::Scenarios)?`.
  - In `Registry::report`, decode scenario event subsets per section through
    `QualificationEvent::decode` (never passing raw positional-array `Value`s
    so `report` can never mark `"passed"` what `projection` rejects) while
    preserving the tested non-fatal offline reporting contract in
    `tests/live/runner/registry_report_tests.rs`: malformed `application_claim`
    or `application_debit_verified` rows still degrade `application_evidence`,
    `canonical_api_debits`, and rotation sections non-fatally (keeping
    `rotation: []` on smoke-only runs and keeping `help` fatal on missing
    `case` or malformed `application_help`).
- **Typed `QualificationState` flow (`src/qualification/debit.rs`, `src/qualification/funding/registry.rs`, `src/qualification/funding/registry_state.rs`, `src/qualification/events.rs`, `src/rotation/restriction.rs`, `src/rotation/store.rs`, `tests/live/runner/receipt_recovery.rs`):**
  - Update `FundingPermits::validate_state(&self, state: &QualificationState)`
    (alongside its `Store` caller at `src/rotation/store.rs:759`,
    `RegistryPermits`, and its 3 test stubs in `opportunity_tests.rs`,
    `retirement_tests.rs`, and `tests/support/funding_restriction.rs`) and pass
    `&QualificationState` directly into `receipt_expectation` (updating its
    callers and `Task.snapshot` in `tests/live/runner/receipt_recovery.rs`) and
    `funding::registry_state::validate`, removing manual `Value` indexing
    helpers (`current["treasury_status"]["pools"]`), updating
    `registry_state.rs` unit fixtures to typed `QualificationState`, and
    bringing `registry_state.rs::validate_payments` cleanly below CogC 20.
  - Replace remaining untyped `Value` fields in `src/qualification/events.rs`
    where typed structs from `state.rs` or `events.rs` eliminate re-parsing.
- **Acceptance evidence:** `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'`,
  `make test CARGO_ARGS='--test integration_preparation'`, legacy schema-2
  archive regression tests, and complexity check vs. `main` confirming
  `validate_payments` drops below CogC 20 and zero new warnings appear.

### Phase 4: Documentation ownership, structure, legibility, and provenance

Overhaul all heavily edited docs for human readability, single ownership,
audience fit, and `docs/writing-style.md` compliance, preserving every current
operational, financial, security, and qualification contract.

- **Restructure prose walls and fix misplaced topics:**
  - `tests/live/INTEGRATION_REFERENCE.md`: Move `depends_on` and manifest
    metadata out of `#provider-content-assertions`, move registry schema 2 and
    historical archives out of `#pricing-and-retained-observations`, and break
    the 11-to-23 sentence blocks into short titled bullets (1-4 sentences each).
  - Break overgrown bullets and choppy migration walls in
    `docs/wallet-rotation.md`, `docs/development.md` (moving Zcash
    note-exclusion framing out of `#logging-and-diagnostics` and keeping strict
    JSON decoding ownership cleanly placed in `docs/architecture.md`),
    `docs/agent-sources.md` (demoting `Pre-release registry migration` *after*
    `Persistence and operator maintenance`), `docs/wallet-cli.md` (consistently
    labeling hidden recovery commands), `docs/configuration.md`,
    `docs/architecture.md` (tightening the 7-sentence bullet and L145 Oxford
    comma), `docs/network-egress.md`, and `scripts/README.md` (moving
    `scripts/require_passed.py` out of the `make` target table).
- **Operator-guide audience cleanup:**
  - Remove SQLite rollback and owner-lock internals and undefined `Ironwood`
    jargon from `docs/usage/cli.md`; simplify or relocate mid-walkthrough
    developer migration banners in `docs/usage/configuration.md` and
    `examples/README.md`.
- **Deduplicate workflow and testing docs:**
  - Trim repeated rules and split 100+ word sentences in
    `docs/workflows/review.md` and `docs/workflows/planning.md`, linking to
    owning sections in `AGENTS.md` and `#integration-boundaries-and-simplification`;
    keep the canonical `check-proving` filter list once in `docs/testing.md`
    (linking from `scripts/README.md` and `tests/COVERAGE.md`).
- **Writing-style and provenance fixes:**
  - Remove pseudo-legal framing (`grant no authority`, `execution authority`,
    `certifying`, bare `authority`), banned filler qualifiers (`ordinary`,
    `applicable`, `affected`), missing Oxford commas, inconsistent
    `**Label** -` dashes, `Store` jargon in `tests/live/INTEGRATION.md`, and
    the 4 Unicode em dashes in `docs/plans/openapi_authentication.md`; tighten
    the 6-sentence opening paragraph of `AGENTS.md`.
  - Update `docs/plans/complexity_analyzer_update.md` to reference a valid
    ancestor SHA on this branch instead of `9a43a9a2` / `deadcode_pruning`.
- **Acceptance evidence:** Automated link and heading-anchor check across all
  maintained Markdown files, `git diff --check`, `scripts/tests/test_agents_md.py`,
  and an independent documentation-legibility review pass.

### Final integration, cross-check, and plan cleanup

1. Run pre-squash integration boundary review over Phases 3A, 3B, and 4 plus
   the full `main..HEAD` complexity comparison
   (`python3 scripts/complexity.py --base main --no-build`), verify zero
   unresolved material findings, squash local `--fixup` commits into their
   introducing commits, and confirm empty `git diff <pre-squash-HEAD> HEAD`.
2. Run full `make check` sequentially on the code-complete commit, then commit
   the docs-only `docs/testing.md` update recording that verified ancestor SHA
   (so `git merge-base --is-ancestor <SHA> HEAD` holds through plan retirement).
3. Cross-check every finding in unmodified `branch_review.md` (Critical, Major,
   Documentation, Complexity, Minor, and Simplification) against `HEAD`,
   confirming each item is resolved or explicitly dispositioned.
4. Run a fresh whole-changeset independent review over `main..HEAD` (including
   dedicated documentation legibility review).
5. Delete `docs/plans/branch_review_remediation.md`, remove its entry from
   `docs/README.md`, commit the cleanup, and run the final plan-free cleanup
   review per `docs/workflows/planning.md#complete-the-plan-and-clean-up`.

## Missing coverage and out-of-scope actions

- **Offline-only validation:** Live-funded qualification, live Tor circuit
  isolation, Docker Zcash consensus (`zcash-regtest`), and reproducible release
  builds are outside this task's offline validation scope and remain explicitly
  labeled as not re-run.
- **Out of scope:** Pushing, merging, rewriting pre-baseline commits
  (`c074f313..bba9f848`), vendoring dependencies, or editing untracked
  `branch_review.md`.
