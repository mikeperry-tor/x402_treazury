# Branch review remediation and consolidation

Remediate the material defects, security advisory exposure, complexity bloat,
and documentation issues found during the independent review of branch
`simplify_consolidate` (`c074f3133ea985b45494596a82353536c8a7e301` through
`b8c23f451e374b3ce4dad0159628c52ea2acb5ec`). Address series-introduced defects
and consolidations with `--fixup=<introducing-SHA>` commits where a clean
introducing commit exists, and use standalone commits for pre-existing defects
and cross-branch cleanups.

**Status:** Active on local branch `simplify_consolidate`.
- **Branch base (merge-base with `main`):** `c074f3133ea985b45494596a82353536c8a7e301`
- **Plan baseline HEAD:** `b8c23f451e374b3ce4dad0159628c52ea2acb5ec`
- **Plan path:** `docs/plans/branch_review_remediation.md`
- **Pinned baseline facts:** `Cargo.lock` currently pins `serde_json` to
  `1.0.154` while `Cargo.toml` enables `features = ["raw_value",
  "float_roundtrip"]` (added in `3f76db07`), exposing `RUSTSEC-2026-0650` and
  `RUSTSEC-2026-0649` (both fixed in `1.0.157`). `AGENTS.md` is currently
  23,628 bytes against its 24,000-byte limit.

## Agent handoff protocol

From the repository root, reconcile the checkout before resuming:

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline c074f3133ea985b45494596a82353536c8a7e301..HEAD
```

Skip `Done` rows whose recorded commits and validation evidence still match the
checkout. Reopen invalidated rows if intervening edits touch their modules.
Never include plan checkpoint updates in `--fixup` commits; refresh rewritten
SHAs in place only after the final local boundary squash. Preserve all
untracked workspace files (`TODO`, `branch_review_report.md`, `kilo.json`,
`state`, `tmp`).

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| P0 | Commit plan and complete pre-implementation design review | Pending | Links and `git diff --check` | Pre-implementation design review | In progress |
| P1 | `serde_json >= 1.0.157`, unified strict named-record boundary, `stdio` and `host` fixes | `--fixup=3f76db07`, `--fixup=281b46fe` | `scripts/dependency_audit.py`, `make check-clippy`, `strict_json`, `config_io`, `server`, `shutdown`, `cli_contracts` | Per-phase independent review | Pending |
| P2 | Cancellable `Retry-After` in `Work`, `ExchangeError` finish, `discovery` isolation, retire `persisted.rs`, `update_compare` redaction | Standalone `fix(runtime)` + `--fixup=123bae58` | `make check-clippy`, `payments`, `network`, `catalog`, `provider_catalogs`, `startup`, `provider_updates` | Per-phase independent review | Pending |
| P3 | Store `funding_progress` masking fix, post-commit `evidence_cache`, `Status` strict fields, store and CLI simplifications | `--fixup=e67aca13` | `make check-clippy`, `funding`, `rotation`, `managed`, `treasury_sync`, `cli_contracts`, `check-proving` | Per-phase independent review | Pending |
| I1 | Intermediate review checkpoint over P1 through P3 (no squash yet) | Unsquashed P1..P3 | `make check-clippy`, `make check-compat`, `python3 scripts/complexity.py` | Pre-squash intermediate review | Pending |
| P4 | Slim `src/qualification` to child boundary; unify live runner typed events, fix report and Tor sealing bugs, remove manual tagged-enum boilerplate | `--fixup=eddf5120`, `--fixup=fdc661b0` | `make check-clippy`, qualification lib tests, `integration_preparation`, live runner unit tests | Per-phase independent review | Pending |
| P5 | Close AST audit bypasses, flip `from_value` to default-deny, remove `InputManifest` and `terminal_error` carveouts, table-drive `network_audit.rs` | `--fixup=1be63deb` | `make test CARGO_ARGS='--test network_audit'`, complexity analyzer tests | Per-phase independent review | Pending |
| P6 | Fix `README_ADVANCED.md` and `README.md` drift; restructure and tighten reference guides, workflows, `AGENTS.md`, and plans | Standalone `docs` + `--fixup=27714610` | Local links and anchors, `git diff --check`, `scripts/tests/test_agents_md.py` | Independent documentation review | Pending |
| I2 | Final pre-squash review, complexity audit, local squash with tree-parity check, full `make check`, update `docs/testing.md`, post-squash and combined review | Squashed local branch | Full `make check` and `python3 scripts/complexity.py` | Pre-squash, post-squash, and combined review | Pending |
| P7 | Remove this completed plan and its `docs/README.md` index entry; final plan-free review | Cleanup commit | Links, anchors, `git diff --check` | Final cleanup review | Pending |

#### Open findings and next action

- Commit this plan and `docs/README.md` index update, then run a fresh
  independent pre-implementation design review before modifying any Rust or
  guide files.

## Scope, invariants, and authority limits

### Preserved invariants

- **Ironwood-only Zcash policy:** Keep Sapling, legacy Orchard, transparent
  receiving, and shielding rejected; preserve the sole NEAR transparent deposit
  output from Ironwood under a saved quote.
- **Financial ownership and journal-before-disclosure:** Never weaken payment
  caps, payer ownership, `max_unresolved_stalled_swaps`, advisory-balance
  boundaries, funding-claim consumption, or pre-disclosure journaling.
- **Centralized network and storage boundaries:** Keep outbound HTTP and gRPC
  construction centralized in `src/network.rs`, private SQLite access in
  `src/private_fs/sqlite.rs`, parse-boundary secret redaction in
  `src/config_io.rs`, and strict JSON decoding in `src/strict_json.rs`.
- **State and format compatibility:** Preserve SQLite schema 23, discovery
  format 1 JSON wire compatibility, `auto_v1_` pool names, Tor token domains,
  `X402_*` environment contracts, and existing qualification archive
  compatibility where documented.
- **Strict parsing:** Keep `#[serde(deny_unknown_fields)]`, duplicate-key
  rejection, and exact numeric preservation on active security, financial,
  network, and policy parsers while preserving documented best-effort handling
  of unsupported OpenAPI operations and historical archives.

### Owning guides and plan conflict check

- **Owning guides to update alongside implementation:** `AGENTS.md`,
  `README.md`, `README_ADVANCED.md`, `docs/architecture.md`,
  `docs/agent-sources.md`, `docs/configuration.md`, `docs/development.md`,
  `docs/framework-integration.md`, `docs/network-egress.md`,
  `docs/provider-updates.md`, `docs/testing.md`, `docs/usage/cli.md`,
  `docs/wallet-cli.md`, `docs/wallet-rotation.md`, `docs/workflows/review.md`,
  `tests/live/INTEGRATION_REFERENCE.md`,
  `docs/plans/complexity_analyzer_update.md`, and
  `docs/plans/deferred/session_launch_handoff.md`.
- **Checked sibling plans for conflicts:** Active and deferred plans under
  `docs/plans/` reference only `src/qualification.rs`,
  `src/qualification/payment.rs`, `src/qualification/receipt.rs`, and
  `tests/network_audit.rs`, all of which stay in place.

### Out of scope and authority exclusions

- No dependency vendoring or forks (`serde_json` is a standard crates.io patch
  bump from `1.0.154` to `>= 1.0.157`).
- No pushing, merging, publishing, or rewriting commits before branch base
  `c074f3133ea985b45494596a82353536c8a7e301`.
- No live-funded qualification runs, secret inspection, or private state edits.
- No speculative refactoring of retained high-complexity event loops whose
  ordering must stay unified (`FundingWorker::schedule_owned`,
  `ManagedPool::maintenance`, `RunningDeployment::serve`,
  `Treasury::recover_funding_job_inner`, `publish_owned`,
  `collect_current_demand`, `catalog::input::prepare`, `catalog::media::body`,
  `catalog::expansion::Budget::inspect`).

## Ordered phases

### Phase 1: Boundaries, `serde_json` advisory fix, server, and stdio

1. **Commit 1A (`--fixup=3f76db07`):**
   - Bump `serde_json` to `>= 1.0.157` in `Cargo.toml` and `Cargo.lock` so
     enabling `raw_value` does not expose `RUSTSEC-2026-0650` or
     `RUSTSEC-2026-0649` across the unified dependency graph.
   - Add named-record strict decoding (rejecting positional arrays for structs)
     and `framed_decode` (owning the narrow borrowed `&RawValue` envelope decode
     needed by `InputManifest`) directly in `src/strict_json.rs` and
     `src/config_io.rs`. Document clearly that serde `Content` buffering
     (`#[serde(tag = ...)]`, `#[serde(flatten)]`, `#[serde(untagged)]`)
     requires pre-validation or explicit object checks when decoding untrusted
     nested records, and provide one small shared strict tagged-enum helper.
   - Preserve safe `std::io::ErrorKind` diagnostics in
     `config_io::parse_env_file` when opening `--env-file` fails, without
     leaking file contents or sensitive paths.
2. **Commit 1B (`--fixup=281b46fe`):**
   - Update `src/stdio.rs` so non-empty non-newline-terminated EOF fragments log
     a visible warning instead of disappearing silently, ambiguous frames do not
     forgingly turn notifications into unsolicited `id: null` error replies, and
     invalid syntax does not silently stall initialization.
   - Reject port `0` and leading-zero ports in `src/server/host.rs`
     (`HostPolicy::new`) to eliminate validation-versus-runtime drift.
   - Extract `parse_sse_response` from `src/mcp_wire.rs::response_json` to drop
     its cognitive complexity below 20.
   - Remove redundant back-to-back `tls::install_trust()` calls in
     `tests/server.rs` and `tests/media/confidential_errors.rs`.

**Acceptance:** `scripts/dependency_audit.py` reports zero new `serde_json`
advisories; unit and integration tests fail without each fix and pass with it.

### Phase 2: Runtime, payment, relay, cache, discovery, and providers

1. **Commit 2A (standalone `fix(runtime): cancel Retry-After waits during Work shutdown`):**
   - Expose a shutdown `CancellationToken` from `Work::close()` and race
     `sleep_retry_after` inside `Work::run` paths (`src/payment.rs` ->
     `src/network/acquisition.rs`, `PreparedApi::acquire`,
     `src/discovery_relay/sequence.rs`, `src/discovery/coinbase.rs`) against
     shutdown cancellation so an upstream `429` or `503` with
     `Retry-After: 18446744073709551615` cannot deadlock `Work::drain`, while
     preserving `may_have_charged` and never abandoning an in-flight signed
     authorization.
2. **Commit 2B (`--fixup=123bae58`, runtime payment, relay, and cache):**
   - Finish `ExchangeError` consolidation: keep `ExchangeError` as the single
     retained error payload across `payment`, `discovery_relay`, and
     `catalog::diagnostics`; replace `RelayFailure` string round-trips with a
     typed `RelayReason` and single `Cause::explanation()`; remove the 42-line
     English prose reverse-matcher in `src/catalog/diagnostics.rs:84-126` and
     the `"partial_response"` string match in `src/discovery_relay/document.rs`;
     make `ExchangeError::api` idempotent.
   - Unwrap `network::acquisition::Failure` in `ResponseFacts::from_error` and
     `payment::diagnostics::finish_exchange`.
   - Validate `extensions` once before `select_original` in
     `src/payment/challenge.rs` so Static and Managed precedence match.
   - Collapse `PaidClient`'s 7 authority and bootstrap fields into one typed
     payer-mode enum with a shared credit-capture helper; return
     `UnsignedBody::Buffered | Streaming` in `unsigned_response` to stop
     double-buffering bodies up to twice `max_response_bytes`.
   - Guard `src/http_cache.rs` read paths (`read_primary`,
     `check_primary_revision`, `persist_price`) against creating
     `discovery-v1.sqlite` or running DDL when the database file does not exist.
   - Account for relay envelope encoding overhead and report the governing
     setting cleanly in `src/discovery_relay/sequence.rs`; simplify
     `Prepared::acquire` (merge `initial_delay` and `pending_delay`, bundle
     scalar options) and split shared validation from per-format encoders in
     `Format::encode`.
3. **Commit 2C (`--fixup=123bae58`, discovery, `persisted.rs`, and provider tools):**
   - Filter `registries` in `Manager::new_with_search` (`src/discovery/mod.rs`)
     to listeners with `EndpointPolicy::from(listener).management()`, partition
     in-memory registry state per listener, and enforce the 128 MiB
     `registry_document_limit` per listener so raw-only or disabled listeners
     never create, lock, or fail startup on `source_registry_file` or consume a
     sibling listener's budget.
   - Enforce the 128 MiB live-document cap in `maintain_cli_owned` only on
     `Maintenance::Refresh(_)`, never blocking `sources remove`.
   - Eliminate the 576-line shadow-struct mirror in
     `src/discovery/curated/persisted.rs`: reuse `PricingConfig`,
     `CreditPricing`, `ImageField`, `ImageLimits`, and `ResponseMapping`
     directly and share persisted provider settings with `catalog::Config`
     (rejecting the three deployment-only fields `http_cache_enabled`,
     `use_recommended_tools`, and `cover_traffic` while preserving format-1
     SQLite wire compatibility and default pins).
   - Deduplicate the 64 KiB management-argument check in `src/discovery/mod.rs`.
   - Unify `has_rejected_config_url` and `sanitized_config` in
     `tools/providers/update_compare.rs` into one `sanitize_config_urls` helper
     that also redacts rejected `base_url` and `tool.request_url` values.

**Acceptance:** New regressions cover `RetryAfter::BeyondClock` cancellation
during `Work::drain`, disabled-management listener isolation, `sources remove`
above 128 MiB, `base_url` redaction in `update_compare`, read-only `http_cache`
miss without file creation, Static and Managed `extensions` parity, and
format-1 `persisted` round-trip compatibility.

### Phase 3: Treasury, store, direct swap, and wallet CLI

1. **Commit 3A (`--fixup=e67aca13`):**
   - Unify `funding_progress` and `funding_recovery` attempt enumeration in
     `src/rotation/store/funding.rs` using `UNION ALL` with an `is_current`
     column so missing `funding_progress` rows are never masked by archived
     `funding_recovery` rows in `stalled_reserve_attempt`,
     `reserve_source_work_pending`, and
     `destination_obligation_pending_with_evidence`. Add a regression with a
     closed `funding_recovery` row and deleted `funding_progress`.
   - Collapse triple-split evidence validation across `prepare_scoped_evidence`
     (`src/rotation/store/evidence.rs`) and `commit_scoped_view` /
     `apply_chain_view` (`src/rotation/store.rs`) into one `ValidatedView`
     owner that checks `pool_id` up front, writes DB rows in the `Immediate`
     transaction, and mutates `evidence_cache` and calls
     `notify_capacity_changed` only after `tx.commit()?`.
   - Add `#[serde(deny_unknown_fields)]` to `FundingJob`, `OperationStatus`,
     and `SyncObservation`; switch `src/rotation/store/preparation.rs:325` to
     `strict_json::framed_decode`; switch
     `src/rotation/store/direct_swap/send.rs` to the centralized named-record
     decoder.
   - Simplify `read_jobs_matching` with `LEFT JOIN funding_health` and a small
     `strict_col` helper (removing the N+1 query); deduplicate
     `DirectReceiveSuccess` scan completion in `direct_receive_needed`; merge
     the first two Store round-trips in `FundingWorker::source_step`.
   - Fix `check_new_key` (`src/rotation/store.rs`) to return the clear operator
     directory error when two or more nested parent directories do not exist.
   - Validate explicit `wallet` names in `Online::retry_pools` when
     `auto_fund = true` (or surface invalid references clearly) and add direct
     unit tests guarding `FieldNames` / simplify `src/wallet_cli/settings.rs`
     if a simpler shared projection suffices.

**Acceptance:** All funding, rotation, managed, treasury sync, CLI contract,
and proving suites pass, including new regressions for masked missing
`funding_progress` and rejected-pool `commit_scoped_view` cache isolation.

### Integration Boundary I1

After Phases 1 through 3 commit cleanly, run `make check-clippy`,
`make check-compat`, and `python3 scripts/complexity.py`, then run a fresh
independent review over the accumulated Phase 1 through 3 commits without
squashing yet (so Phase 4 through 6 can still target `eddf5120..27714610` with
exact SHAs). Resolve any material findings before Phase 4.

### Phase 4: Full `src/qualification` slimdown and live runner consolidation

1. **Commit 4A (`--fixup=eddf5120`):**
   - Slim `src/qualification/` down to the production runtime and child-process
     boundary: keep only the child-boundary event structs (~11 structs),
     `CurrentJob` with `parse_job` / `job_status` / `validate_status`,
     `QualificationState`, `QualificationContract`, `budget`, `balance`,
     `debit`, `payment`, `funding`, `receipt`, `observation`, and `help`.
   - Move `QualificationEvent`, the 26 runner-only event structs,
     `archive::{manifest, observation}`, and the runner-only rotation,
     depletion, and restart verifiers (`lifecycle_estimate.rs`,
     `lifecycle_restart.rs`, `lifecycle_capacity_tests.rs`, and the runner-only
     projection structs and verifiers in `lifecycle.rs`) out of `src/` into
     `tests/live/runner/` (deleting dead `archive::prepared` and duplicate
     `lifecycle::required_nullable_string`).
   - Fix strict base-10 `U256::from_str_radix(..., 10)` parsing in
     `src/qualification/balance.rs:128-132`; align timestamp integer width
     (`u64`) between writers and event structs; align
     `Deployment::inspect_catalogs` `deployment.toml` byte cap with
     `Deployment::read_config` (16 MiB).
   - Retire `src/qualification/records.rs` onto the Phase 1 centralized
     named-record decoder in `strict_json` / `config_io`, fixing top-level
     `QualificationState` positional-array acceptance and removing the five
     redundant `current_records` double-parse field attributes.
   - Eliminate internal `Value` round-trips in production `src/qualification/`:
     construct child-boundary event structs directly at write sites (removing
     `payment.rs` stringify-then-reparse and `Store::payment_evidence`'s
     untyped map), store decoded structs in `debit::Candidate`, and replace
     `registry_state.rs::payment_history`'s `Value` filtering with a typed
     `PaymentCorrelation`.
2. **Commit 4B (`--fixup=fdc661b0`):**
   - Host the moved runner-only `QualificationEvent` structs and lifecycle
     verifiers under `tests/live/runner/`, removing the 7 duplicate projection
     structs (`Admission`, `Receipt`, `Response`, `Observation`, `Debit`,
     `Proof`, `lifecycle_estimate::Observation`) and dead `execution_resumed`
     from active scenario kinds.
   - Remove the `QualificationEvent <-> Value` triple-conversion pipeline:
     pass typed `&[CurrentEvent]` directly into `help`, `reliability`,
     `rotation_report`, `restart_report`, and `concurrency`; delete
     `CurrentEvent::observation`, `Registry::validate_section_events`, and
     redundant `registry.pool_observation` re-queries; run one final report and
     projection pass in `execution::run_inner`; move `RestartState` to
     `restart_report.rs`; compute `original_deadline` with a 1-row SQL query.
   - Fix `Registry::evaluate_scenarios` so non-rotation runs never emit bogus
     `rotation` invalid rows when payment verification fails.
   - Fix `Registry::report()` so malformed `application_help`,
     `application_finished`, or `application_claim` rows degrade `help_stages`
     instead of aborting the whole report; trim the 12 unread high-volume event
     kinds from `SCENARIO_EVENT_KINDS`.
   - Fix Tor sealing and supervision defects: refuse to seal empty-session
     intervals in `tor::seal::publish` and `tor::session::Runtime::verify`;
     check `marker.is_symlink()` in `seal::scoped`; cross-check interval
     `client.sb` against registry-pinned `catalogs.files["client.sb"]` in
     `audit-tor`; remove per-line blocking `file.sync_data()?` on the Tokio
     async reader in `tor/control.rs`; distinguish exit code `4` in
     `qualification.json`; clarify the comment in
     `tests/live/runner/registry_settlement.rs:233`.
   - Collapse the 181 lines of manual `Scenario::deserialize` and
     `Check::deserialize` boilerplate (`manifest.rs`, `semantics.rs`) onto the
     shared strict tagged-enum helper; share `tor::scope::sessions` with
     `tor/http_scopes.rs`; share owned-Tor plus confinement launch between
     `receipt_recovery.rs` and `tor/session.rs`; simplify runner complexity
     hotspots (`case_outcomes`, `batch`, `select`, `render_help_stages`,
     `legacy`, `collect_provider_content`).

**Acceptance:** `src/qualification/` shrinks substantially with zero
runner-only event or verifier schemas remaining in `src/`; all qualification
unit tests, `integration_preparation`, and live-runner offline tests pass,
including regressions for non-rotation payment failure, empty-session Tor
sealing, and degraded `help_stages` reporting.

### Phase 5: AST audit hardening and simplification

1. **Commit 5A (`--fixup=1be63deb`):**
   - Close direct same-crate bypasses in `tests/network_audit.rs`: block
     `serde_json::Value::from_str`, `serde_json::Number::from_str`,
     `.parse::<serde_json::Value>()`, `toml::from_slice`,
     `toml::Value::from_str`, `.parse::<toml::Table>()`,
     `toml::Value::try_into::<T>()`,
     `rusqlite::Connection::open_with_flags_and_vfs`, and
     `rusqlite::Connection::open_in_memory_with_flags_and_vfs`.
   - Flip `forbids_from_value` from a 5-prefix default-allow list to
     default-deny with an explicit narrow allowlist of the legitimate
     non-test call sites.
   - Filter nested `#[cfg(test)]` items in `production_tokens`.
   - Delete the 35-line `InputManifest` AST carveout (now routed through
     `strict_json::framed_decode`) and retire `src/lib.rs::terminal_error` plus
     its `src/lib.rs` audit carveout once all TOML parsing routes through
     `config_io`.
   - Refactor `tests/network_audit.rs` onto a shared `BoundaryRule` table and
     single `item_attrs` helper, adding negative bypass tests for every closed
     entry point.

**Acceptance:** `make test CARGO_ARGS='--test network_audit'` and
`cargo test --manifest-path tools/complexity/Cargo.toml` pass; cognitive
complexity of `tests/network_audit.rs` drops sharply.

### Phase 6: Documentation accuracy, ownership, structure, and legibility

1. **Commit 6A (standalone `docs: align research_desk wallet table and style in README guides`):**
   - Update `README_ADVANCED.md:107-114` wallet groups and payment caps to match
     `examples/deployments/research_desk.toml`, add `"build-time"` to
     `README_ADVANCED.md:27`, and fix `"hits"` (`L84`) and `"actual"` (`L191`).
   - Fix `README.md:221` (`"using the an"`) and `L225,244` (`"and/or"`).
2. **Commit 6B (`--fixup=27714610`):**
   - Technical accuracy: add `damaged_payment_signer`, `private_payer_handoff`,
     and `relay_header_capacity` to `docs/framework-integration.md`; document
     all retired `deny_unknown_fields` keys in `docs/agent-sources.md`
     pre-release registry repair step 3; update `docs/development.md`
     locked-graph advisory table for `serde_json >= 1.0.157`; reflect Phase 1
     through 5 changes across `docs/architecture.md`, `docs/wallet-cli.md`,
     `docs/agent-sources.md`, and `tests/live/INTEGRATION_REFERENCE.md`.
   - Single ownership and structure: move orphan Base reconciliation checkpoint
     sentences from `docs/architecture.md:257-260` to
     `docs/wallet-rotation.md`; replace `docs/wallet-cli.md:30-50` config tiers
     with a 3-row table and merge duplicate `Interrupted writes` and
     `Stopped-state preflight` bullets (`L291-312`); relocate the bolted-on
     migration note in `docs/provider-updates.md:96-98`; point
     `docs/usage/cli.md:96-97` to `wallet-cli.md#wallet-status`; normalize
     `"the Store"` naming; replace repeated strict-JSON boilerplate across 7+
     guides with links to `docs/architecture.md#strict-json-decoding`;
     deduplicate `AGENTS.md` and `docs/workflows/review.md` to restore
     `AGENTS.md` byte-budget headroom well below 24,000 bytes.
   - Readability and `docs/writing-style.md` pass: trim unit-test-level
     internals from `tests/live/INTEGRATION_REFERENCE.md`, `docs/development.md`,
     `docs/wallet-cli.md`, `docs/agent-sources.md`, and `docs/configuration.md`;
     rewrite choppy staccato sentence piles, walls of text (>4 sentences or
     >110-word bullets), pseudo-legal phrasing (`"gives no submission
     permission"`, `"cannot establish"`), banned metaphors (`"hit"` in
     `docs/testing.md:164`), and filler qualifiers.
   - Plan hygiene: add baseline inspected commit SHA and workflow links to
     `docs/plans/deferred/session_launch_handoff.md` and tighten staccato
     paragraphs in `docs/plans/complexity_analyzer_update.md`.

**Acceptance:** Independent documentation review confirms factual accuracy,
single ownership, audience fit, zero broken local links or anchors, strict
ASCII compliance, and passing `scripts/tests/test_agents_md.py`.

### Integration Boundary I2 and Phase 7: Final review, squash, full validation, and cleanup

1. Run a fresh pre-squash boundary review over the full unsquashed `--fixup`
   and standalone series plus `python3 scripts/complexity.py` comparing against
   `c074f3133ea985b45494596a82353536c8a7e301`. Resolve any remaining findings.
2. Autosquash `--fixup` commits locally into their introducing commits on
   `simplify_consolidate` (also correcting `eddf5120`'s stale
   `#[serde(flatten)]` / `Correlation` commit message wording if amended),
   keeping plan commits and standalone commits intact. Verify exact tree parity
   (`git diff <pre-squash-HEAD> HEAD` is empty).
3. Run full `make check` and `scripts/dependency_audit.py`; update the verified
   ancestor SHA in `docs/testing.md` (fixing up `b8c23f45` or recording the
   new verified ancestor).
4. Refresh `### Execution checkpoints` with final squashed SHAs and run a fresh
   independent post-squash and whole-changeset review over
   `git diff c074f3133ea985b45494596a82353536c8a7e301..HEAD`.
5. **Phase 7 (cleanup):** Once whole-changeset review passes cleanly, delete
   `docs/plans/branch_review_remediation.md`, remove its entry from
   `docs/README.md`, verify links and `git diff --check`, commit the cleanup,
   and run a final plan-free independent review.

## Verification commands

```sh
# Dependency advisory audit (after serde_json update in Phase 1)
python3 scripts/dependency_audit.py

# Focused Rust validation during phases (run sequentially)
make check-clippy
make test CARGO_ARGS='--lib strict_json'
make test CARGO_ARGS='--lib config_io'
make test CARGO_ARGS='--test server'
make test CARGO_ARGS='--test shutdown'
make test CARGO_ARGS='--test cli_contracts'
make test CARGO_ARGS='--test payments'
make test CARGO_ARGS='--test network'
make test CARGO_ARGS='--test catalog'
make test CARGO_ARGS='--test provider_catalogs'
make test CARGO_ARGS='--test startup'
make test CARGO_ARGS='--example provider_updates'
make test CARGO_ARGS='--test funding'
make test CARGO_ARGS='--test rotation'
make test CARGO_ARGS='--test managed'
make test CARGO_ARGS='--test treasury_sync'
make test CARGO_ARGS='--lib qualification'
make test CARGO_ARGS='--test integration_preparation'
make test CARGO_ARGS='--example live_integration'
make test CARGO_ARGS='--test network_audit'
cargo test --manifest-path tools/complexity/Cargo.toml

# Complexity report and documentation checks
python3 scripts/complexity.py
python3 -m unittest scripts/tests/test_agents_md.py
git diff --check

# Final full offline suite after local boundary squash
make check
```
