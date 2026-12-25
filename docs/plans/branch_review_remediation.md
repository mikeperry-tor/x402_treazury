# Branch review remediation and consolidation plan

Address the findings from the independent branch review of
`main..HEAD` (`c074f3133ea985b45494596a82353536c8a7e301..bba9f848d208295ec3f1d50587806b0f6d6b9c8e`,
saved unmodified in untracked `branch_review.md`), including targeted security
and correctness fixes, structural consolidations, simplifications, and a full
documentation legibility and ownership overhaul.

- **Working branch:** `structural_consolidation_reviewable_final`
- **Starting baseline SHA:** `bba9f848d208295ec3f1d50587806b0f6d6b9c8e`
  (`main`: `c074f3133ea985b45494596a82353536c8a7e301`)
- **Status:** Planned; awaiting pre-implementation design review before any
  code edits.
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
| Plan creation and design review | `docs/plans/branch_review_remediation.md` | Pending | Link and `git diff --check` | Pending | In progress |
| Phase 1: Core financial, cache, JSON, and audit fixes | `src/rotation/`, `src/private_fs/`, `src/wallet_cli/`, `src/http_cache.rs`, `src/strict_json.rs`, `src/payment/challenge.rs`, `tests/network_audit.rs` | Pending | Focused `make test` + `network_audit` | Pending | Pending |
| Phase 2: Acquisition error consolidation, relay bounds, and provider tools | `src/payment/`, `src/discovery_relay/`, `src/catalog/`, `src/deployment/startup.rs`, `src/discovery/import.rs`, `tools/providers/` | Pending | Focused `make test` + `provider_updates` + complexity check | Pending | Pending |
| Intermediate integration boundary (Phases 1-2) | Net diff `bba9f848..HEAD`, fixups, and complexity | Pending | `make fmt-check`, `make clippy`, complexity vs `main` | Pending | Pending |
| Phase 3: Qualification and live runner consolidation | `src/qualification/`, `tests/live/runner/`, `scripts/diagnose-treasury-sync.py` | Pending | `qualification::`, `integration_preparation`, `network_audit`, script tests | Pending | Pending |
| Phase 4: Documentation ownership, structure, legibility, and provenance | Maintained guides, `AGENTS.md`, `docs/usage/*`, `tests/live/INTEGRATION*.md`, `docs/plans/` | Pending | Link/anchor check, `git diff --check`, `test_agents_md.py` | Pending | Pending |
| Final integration, `branch_review.md` cross-check, and `make check` | Net branch `main..HEAD`, `docs/testing.md` SHA update | Pending | Full `make check` + complexity vs `main` | Pending | Pending |
| Plan retirement and plan-free cleanup review | Delete this plan, remove `docs/README.md` link | Pending | Link check, `git diff --check` | Pending | Pending |

#### Open findings and next action

- Commit this plan, then run an independent pre-implementation design review
  challenging scope, trust boundaries, simplicity guardrails, and download
  limits before implementing Phase 1.

## Guardrails and preserved invariants

### Simplicity and anti-bloat guardrails

- **Consolidate instead of point-fixing:** Collapse split trust boundaries into
  one typed owner rather than patching callers one by one.
- **No artificial complexity or failure modes:** For every minor or pre-existing
  item in `branch_review.md`, verify that the fix removes fragility without
  adding unnecessary state, wrappers, or artificial refusal paths. If a minor
  item would add complexity out of proportion to its value, record an explicit
  decline or narrower fix here instead of forcing it in.
- **No artificial download or size tightening:** Do not introduce new or lower
  response limits. In particular, remove the artificial 16 MiB
  `client.response_limit()` clamp on `PreparedDocument::acquire` so dynamic
  OpenAPI fetches obey `max_spec_bytes` (and relay provider configuration),
  consistent with static catalog relays.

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
  (Store schema 23, discovery registry schema, qualification archive
  compatibility), `X402_*` environment contracts, and `#[serde(deny_unknown_fields)]`
  on active security, financial, network, and policy parsers.
- **Authority limits:** Local commits and local-branch `--fixup` squashes only;
  no pushing, merging, rewriting pre-baseline history (`c074f313..bba9f848`),
  dependency vendoring, or live-funded runs.

### Pinned dependencies and active-plan reconciliation

- **Observed `Cargo.lock` pins:** `syn 3.0.9` (`Cargo.toml` dev-dependency
  enables `["full", "parsing"]`; adding `"visit"` requires no new crate or
  lockfile change), `serde_json 1.0.154`, `rusqlite 0.41.1`, `reqwest 0.13.5`
  (patched in `vendor/reqwest`), `tonic 0.14.9`, `toml 1.2.0+spec-1.1.0`,
  `rust-code-analysis 0.0.25`.
- **Plan conflicts checked across `docs/plans/` and `docs/plans/deferred/`:**
  - `docs/plans/complexity_analyzer_update.md`: Phase 4 updates its non-ancestor
    baseline SHA (`9a43a9a2`) and removes the retired `deadcode_pruning` branch
    reference.
  - `docs/plans/openapi_authentication.md`: Phase 4 replaces the 4 Unicode em
    dashes on touched lines with ASCII.
  - `docs/plans/deferred/session_launch_handoff.md`: Touches
    `src/qualification.rs`, `tests/live/runner/process.rs`, and
    `execution_session.rs`. Phase 3 preserves registration-as-authorization and
    does not implement its deferred pre-spawn refusal state machine.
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
- **Direct swap & storage hygiene:**
  - Extend `Store::accept_direct_send` freshness invariants (no closure, error,
    veto, bound success, status, or source journal) to both `DirectRoute::Native`
    and `DirectRoute::Near` (`src/rotation/store/direct_swap/send.rs`).
  - Add a shared `DirectQuote` accessor on `DirectOperation` to remove
    repeated `Option<Value>` re-decoding across `direct_swap/send.rs` and
    `direct_swap/refresh.rs`.
  - Set a `busy_timeout` on `private_fs::sqlite::open_readonly`
    (`src/private_fs/sqlite.rs`) to avoid spurious `SQLITE_BUSY` during WAL
    checkpoints without adding retry complexity.
  - Share the `[sources]` wrapper and composition key slices between
    `src/wallet_cli/settings.rs` and their owning modules (`deployment.rs`,
    `config.rs`, `config/patch.rs`), or enforce parity with a compile-time/unit
    test if simpler.
  - *Simplicity check for `TreasuryConfig::runtime_id` (`src/rotation/config.rs`):*
    Thread `network` only if it is a small, clean parameter pass with zero
    production behavior change; otherwise record why it stays mainnet-only.
- **HTTP cache (`src/http_cache.rs`):**
  - Update `Metadata::matches_validation` to iterate `headers.get_all(name)`
    for `etag` and `last-modified`, rejecting non-UTF-8 values, conflicting
    duplicates, and mismatched validators on HTTP `304`.
  - Use a read/deferred transaction in `Slot::read_primary` for non-catalog
    reads (`help`, `pricing`), keeping `BEGIN IMMEDIATE` only when registering
    catalog revisions or deleting oversized entries.
- **Strict JSON & x402 challenges (`src/strict_json.rs`, `src/payment/challenge.rs`):**
  - When `strict_json::challenge` produces a projection, verify every top-level
    field outside `accepts` and `extensions` decodes with exact numbers via
    `from_str::<Value>`, rejecting lossy numbers outside opaque v2 fields.
  - Unify `"extensions": null` handling in `ParsedChallenge::prepare` across
    Static `exact`, Static `upto`, and Managed payers (check x402 v2 wire
    contract and existing challenge tests during design review so valid
    challenges are never artificially rejected).
- **AST source-audit consolidation (`tests/network_audit.rs`, `Cargo.toml`):**
  - Enable dev-only `syn` feature `"visit"` (no `Cargo.lock` change) and move
    both `runtime_egress_constructors_are_centralized` and
    `private_storage_and_untrusted_decoders_are_centralized` onto one
    `syn::visit::Visit` pass over production AST items (skipping `#[cfg(test)]`
    and `#[test]`).
  - Cover `reqwest::Client::default()`, `reqwest::ClientBuilder::new()`,
    `TcpStream::connect_timeout`, `ToSocketAddrs` / `to_socket_addrs`, Tonic
    `Endpoint` / `Channel` constructors, `std::env::vars_os`, `toml::de`,
    aliased/braced/glob imports, and (after Phase 3 cleans up remaining runner
    call sites) `serde_json::from_value`.
- **Acceptance evidence:** Failing-without-fix unit tests for reserve
  replacement, `DirectRoute::Near`, HTTP `304` duplicate validators,
  non-catalog cache read, challenge exact numbers / `extensions`, and
  `tests/network_audit.rs` AST bypass fixtures. Update `docs/architecture.md`
  or `docs/wallet-rotation.md` only if any contract wording shifts.

### Phase 2: Acquisition error consolidation, relay download bounds, and provider tooling

Collapse the split error-classification boundary across payment, relay,
catalog, and deployment startup; remove the artificial 16 MiB relay clamp on
dynamic OpenAPI downloads; and fix provider diagnostic and packet leaks.

- **Typed `AcquisitionError` (`src/payment/`, `src/discovery_relay/`, `src/catalog/`, `src/deployment/startup.rs`):**
  - Replace parallel `anyhow::Error` downcast ladders across these 5 modules
    with one typed acquisition/relay error carrying stage, HTTP status,
    `payment_may_have_occurred`, retry disposition, and cause, and drop the
    redundant `.chain()` fallback in `ExchangeError::find`.
  - Keep `src/payment/presentation.rs::kind` below review thresholds (CogC <=
    20, CycC <= 40) and preserve all existing logging severities and redaction.
- **Remove artificial 16 MiB relay clamp (`src/discovery_relay/document.rs`, `src/discovery_relay/sequence.rs`):**
  - Stop passing `Some(client.response_limit())` from
    `PreparedDocument::acquire` so dynamic OpenAPI fetches are never clamped by
    the 16 MiB API response limit.
  - Ensure relay outer HTTP envelope limits never sit below the requested
    target `limit` (such as 32 MiB `max_spec_bytes`) while respecting higher
    configured relay `max_response_bytes`, without inventing a new separate
    config knob or shrinking any existing OpenAPI spec limit. Verify adapter
    envelope framing tests (`readfetch_request_envelope_and_base64_budget_fit_vendor_and_outer_limits`)
    and `docs/local-resource-limits.md`.
- **Safe diagnostics and provider comparison (`src/discovery/import.rs`, `tools/providers/`):**
  - Sanitize `provider.id` via `catalog::diagnostics::tool_pattern_label` at
    `src/discovery/import.rs:381`.
  - Sanitize `cfg` before embedding `"config"` in
    `tools/providers/update_compare.rs::projection()`, extend `hide_config` to
    rejected remote `spec` and `help_url`, fix the regression test fixture at
    `tools/providers/provider_updates.rs:747` to use a compilable OpenAPI spec,
    and split `compare_provider` (currently CycC 64) into cohesive helpers
    (`compare_inputs`, `compare_projections`, `classify_outcome`) so complexity
    drops below the review threshold.
- **Acceptance evidence:** Focused `make test` across `payment::`,
  `discovery_relay::`, `catalog::`, `discovery::`, `deployment::`, and
  `--example provider_updates`, plus complexity check confirming zero new or
  worsening warnings vs. `main`.

### Intermediate integration boundary (after Phases 1-2)

Run a pre-squash boundary review over Phases 1-2, check CogC/CycC complexity
against `main`, squash any `--fixup` commits locally into their introducing
Phase 1-2 commits, verify empty `git diff <pre-squash-HEAD> HEAD`, run
`make fmt-check` and `make clippy`, and run a post-squash review before
starting Phase 3.

### Phase 3: Qualification and live runner consolidation

Consolidate the two split boundaries driving 22 post-consolidation fixes in
`src/qualification/` and `tests/live/runner/`, resolving the Major and Minor
qualification findings together rather than adding point fixes.

- **Single strict named-record + redacted evidence decoder (`src/qualification/records.rs`, `src/config_io.rs`, `tests/live/runner/`):**
  - Route all current qualification evidence and authority decoding
    (`ScopeObservation`, `Registry::manifest`, `QualificationInputs::from_binding`,
    `QualificationContract::validate_pins`, `BuildIdentity`,
    `rotation_promotion`, `restart_report` bindings, and Tor/receipt/cover
    records) through one named-record + parse-boundary-redacted owner (handling
    internally tagged `Manifest` `Scenario` variants explicitly).
  - Remove all remaining production `serde_json::from_value` calls in
    `tests/live/runner/` and add `serde_json::from_value` to
    `tests/network_audit.rs` so future bypasses fail CI.
  - Return `(manifest, pins)` from `qualification::authority` /
    `session_authority` to eliminate redundant `pins.payload` queries and
    parses inside child `IMMEDIATE` write transactions.
  - Validate schema-3 `balance_evidence` (`estimate_atomic` and unknown fields)
    through the same named-record decoder (`src/qualification/balance.rs`).
- **Typed event/state flow and unified runner supervision (`src/qualification/`, `tests/live/runner/`):**
  - Stop converting `CurrentEvent` and `QualificationState` back into untyped
    `Value` for downstream evaluation (`registry_projection.rs`,
    `registry.rs::report`, `debit.rs`, `funding/registry_state.rs`,
    `rotation_report.rs`, `restart_report.rs`), keeping archive projection
    isolated to legacy compatibility reads so `Registry::report` and
    `Registry::projection` agree.
  - Unify exit-code, cancellation, and deadline supervision across direct and
    owned-Tor runs:
    - Fix owned-Tor `tor/session.rs::supervise` exit codes (`0` pass, `2`
      completed semantic failures, `3` incomplete/cancelled, `4` safety,
      Tor-isolation, or process-evidence errors) and route `isolation` error
      logging through `crate::terminal_error`.
    - Classify cover-sample shortage on cleanly cancelled or incomplete runs as
      exit `3` (retaining exit `4` for missing/corrupt/duplicate cover
      evidence).
    - Make `phase_deadline` consistent before and inside `run_batch` (returning
      `StopRound` so independent phases and final settlement observation run).
    - Fix `restart_report::assess` to require `ready_at.is_some_and(|at| at < observed_at)`
      and preserve `observe-receipts` process diagnostics on early `BrokenPipe`.
- **Script check (`scripts/diagnose-treasury-sync.py`):**
  - Run `require_passed.check(status, observed)` whenever
    `reason == "completed" and status == 0` in both lifecycle and non-lifecycle
    modes.
- **Acceptance evidence:** `make test CARGO_ARGS='--lib' TEST_ARGS='qualification::'`,
  `make test CARGO_ARGS='--test integration_preparation'`,
  `make test CARGO_ARGS='--test network_audit'`, and
  `python3 -m unittest discover -s scripts/tests`.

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
    `docs/wallet-rotation.md`, `docs/development.md` (also moving Zcash
    note-exclusion framing out of `#logging-and-diagnostics`),
    `docs/agent-sources.md` (moving `Pre-release registry migration` *after*
    `Persistence and operator maintenance`), `docs/wallet-cli.md` (also
    consistently labeling hidden recovery commands), `docs/configuration.md`,
    `docs/network-egress.md`, and `scripts/README.md` (moving
    `scripts/require_passed.py` out of the `make` target table).
- **Operator-guide audience cleanup:**
  - Remove SQLite rollback/owner-lock internals and undefined `Ironwood` jargon
    from `docs/usage/cli.md`; simplify or relocate mid-walkthrough developer
    migration banners in `docs/usage/configuration.md` and `examples/README.md`.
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
  - After final `make check` succeeds, update `docs/testing.md` qualification
    status to an actual verified ancestor SHA on this branch.
- **Acceptance evidence:** Automated link and heading-anchor check across all
  maintained Markdown files, `git diff --check`, `scripts/tests/test_agents_md.py`,
  and an independent documentation-legibility review pass.

### Final integration, cross-check, and plan cleanup

1. Run pre-squash integration boundary review over Phases 3-4 plus the full
   `main..HEAD` complexity comparison (`python3 scripts/complexity.py --base main --no-build`),
   verify zero unresolved material findings, squash local `--fixup` commits
   into their introducing commits, and confirm empty `git diff <pre-squash-HEAD> HEAD`.
2. Run full `make check` sequentially, then record the verified ancestor SHA in
   `docs/testing.md`.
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
