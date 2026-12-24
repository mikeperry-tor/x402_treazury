# Dead code and compatibility pruning before release

**Status** - Implementation, I3b and the fixes from whole-branch review
are complete on `deadcode_pruning`. Offline validation and independent
review cover the branch through `c24fd705`. Checkpoint F awaits user
review. Cleanup C remains pending.
The audit and implementation baseline is
`46a550b5520437b80c9b6f2a02d9409ac59d32cb`.

The project has had no release or non-developer users. Use that opportunity to
choose a smaller first public interface. Start with unreachable branches and
duplicated tests, adopt an internal-only `src/lib.rs`, normalize configuration,
and verify tool-name bindings before simplifying them. Preserve developer
wallets and financial evidence. An unreleased binary can still have signed
transactions outstanding.

## Agent handoff protocol

Run these read-only commands from the repository root before resuming.

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline 46a550b5520437b80c9b6f2a02d9409ac59d32cb..HEAD
git diff --stat 46a550b5520437b80c9b6f2a02d9409ac59d32cb..HEAD
git ls-files docs/plans
```

Reconcile the table with Git, [planning](../workflows/planning.md), and
[review](../workflows/review.md). Skip a Done item only if its commits and
evidence still match. On a new branch record the implementation base and
intervening changes separately. Refresh invalidated rows and resolve conflicts
before editing. Use [verification](#verification-and-review) for commands.
Update the table in place after each boundary or at handoff.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| [D](#d-execution-rules-and-invariants) | Lock scope decisions, execution rules, and invariants | `c074f313` | Links, anchors, ASCII, diff | Design clean | Done |
| [T0](#t0-standalone-fix-for-coverage-selection) | Align coverage list and run filters | `69b4a51d` | Coverage failure fixtures and static checks | Clean | Done |
| [T1](#t1-make-test-selection-verifiable-and-share-setup) | Test selection and shared fixtures | `13403f35` | Static, Clippy, focused passes, proving, and store death | Clean | Done |
| [T2](#t2-consolidate-test-scenarios) | Consolidate equivalent scenarios | `02c597fb` | Static, Clippy, library, affected integrations, birthday, and metadata | Clean | Done |
| [R1](#r1-remove-impossible-dispatch-and-obsolete-diagnostics) | CLI dispatch, scripts, and unused deps | `d6d3f434` | Static, Clippy, compatibility, and CLI | Clean | Done |
| [R2](#r2-simplify-unsigned-transport-choices) | Unsigned transport and fallback | `748f72ec` | Clippy, compatibility, library, network, and complexity | Clean | Done |
| [A1](#a1-adopt-internal-only-librs-and-prune-server-and-payment-paths) | Internal-only lib.rs and dead server or payment paths | `fc9cb20e` | Static, Clippy, compatibility, focused suites, proving, and complexity | Clean | Done |
| I1a | Pause: pre-squash cross-LLM fixup review (T0 through A1) | `67a714a9` | I1 checks below | Local and manual reviews complete | Done |
| I1b | Pause: post-squash cross-LLM clean-branch review (T0 through A1) | `46a550b5..fc9cb20e`, checkpoint `173f7966` | I1 checks below | Local and manual reviews complete | Done |
| I1b follow-up | Retain status on interrupted bodies | `506dd637` | 1,829 passed, 32 ignored | Clean | Done |
| I1b follow-up | Distinguish oversized challenges | `35f9f0d3` | 202 passed, 7 ignored | Clean | Done |
| [P0](#p0-standalone-fix-for-source-refresh-scope) | Validate saved scope before refresh I/O | `efc52b27` | Paid refresh regression and I2 checks | Clean | Done |
| [P1](#p1-normalize-pricing-once) | Pricing declarations, clean break, and DTO | `28513770` | Pricing comparison, cache, and v1 tests | Clean | Done |
| [P2](#p2-simplify-names-only-where-bindings-survive) | Selectors, overrides, and saved sources | `2ba30c24` | Routing comparison and I2 checks | Clean | Done |
| P2 follow-up | Correct saved inventory guidance | `b1ac9ec0` | Links, anchors, and diff | Clean | Done |
| I2a | Pause: pre-squash cross-LLM fixup review (P0 through P2) | `1def74e8` | I2 checks below | Local and manual reviews complete | Done |
| I2b | Pause: post-squash cross-LLM clean-branch review (P0 through P2) | `80ef9649..7852de8d` | I2 checks below | Manual findings addressed, clean review passed | Done |
| [W0](#w0-standalone-fix-for-store-evidence-verification) | Remove test-only evidence bypass | `35ad53d4` | Unsigned rejection and recovery | Clean | Done |
| [W1](#w1-remove-refusal-only-shielding-interfaces) | Unsupported shielding entry points | `e33eabc5` | Wallet CLI, refunds, coverage selection | Clean | Done |
| [W2](#w2-narrow-financial-interfaces) | Wallet and submission interfaces | `cb1d70db` | Submission, funding, scoped evidence | Clean | Done |
| [W3](#w3-keep-one-store-initialization-path-and-isolate-older-records) | Store initialization and record readers | `16779e45` | Journals, interrupted setup, backup, codec | Clean | Done |
| W2 health | Ignore archived callbacks on completed successors | `dd7893f1` | Zero stale writes, owner cleanup | Clean | Done |
| W3 identity | Reject ambiguous Store and receive address ownership | `dd358c3b`, `4aa4f630` | Store integrity and wallet workflow | Clean | Done |
| [Q0](#q0-standalone-fix-for-lifecycle-timeout-projection) | Serialize LifecycleJob timed_out and require false | `243dbd10` | Timeout projection and both observation endpoints | Clean | Done |
| [Q1](#q1-standalone-fix-for-live-runner-lifecycle-readers) | Fix live-runner refill_ready and restart readers | `c261e5aa` | Serialized refill and restart evidence | Clean | Done |
| [Q](#q-separate-qualification-history-from-execution) | Qualification and archive readers | `92b2c5e7` | Registry, lifecycle, Tor archive and replay | Clean | Done |
| I3a | Pause: pre-squash cross-LLM fixup review (W0 through Q) | `f2aa121e` | I3 checks below | Local and manual reviews complete | Done |
| I3 Store | Preserve confirmation over stale expiry | `a8478dbe` | Reorg, observation, retirement and scan demand | Clean | Done |
| I3b | Pause: post-squash cross-LLM clean-branch review (W0 through Q) | `73f438fa..a8478dbe` | I3 checks below, W3 amended during F | Manual findings addressed, clean review passed | Done |
| F | Whole branch and user review | `46a550b5..c24fd705` | Ordered checks and focused regressions below | Independent review complete, user confirmation pending | In progress |
| F first review | Preserve payment, registry and wallet identity checks | `0dad424f..2e19ce9a` | Payment, journal, balance and status tests | Clean | Done |
| F follow-up | Handle concurrent qualification journal removal | `8b69feda` | Static, Clippy, compatibility, qualification, and integration preparation | Clean | Done |
| F private-fs | Share private storage validation across qualification and runner | `52a386fa` | Registry, cache, inspection, and evidence tests | Independent review complete | Done |
| F payment and cache | Check retry evidence and retain SQLite locks | `95174b15`, `f11497a2` | Retry and concurrent open tests | Clean | Done |
| F follow-up | Review signing and frozen qualification inputs | `f11497a2..8d626adb`, `353644cd..26d44705` | Full `make check` at `9f1bfbc4` | Clean | Done |
| F preflight | Reject incompatible qualification settings before registration | `2d8a27b5` | Clippy, compatibility and integration preparation | Clean | Done |
| F templates and tooling | Review Zcash defaults, CI, test grouping and analyzer scope | `75a06d15..b5c12481` | Test inventory and checks below | Clean | Done |
| F sources | Stop paid fallback on structural rejection and reject duplicate registry IDs | `1123738b`, `4a0b4463` | Origin, relay, journal and WAL tests | Clean | Done |
| F qualification | Preserve refill capacity, reopen funded pools and audit the routed destination | `be2aefb1`, `58a3e7d9`, `db72defa` | Presets, permit ownership and Tor evidence | Clean | Done |
| F evidence | Track delayed allocation, require a generation advance and order each round | `32d11866`, `86a77f6e`, `9b8f220b`, `c4a00701` | Lifecycle, rotation and restart tests | Clean | Done |
| F wallets | Pause redundant reads, test damaged refund evidence and preserve v2 offers | `34076a46`, `07f01ec5`, `9c2f40c3` | Reserve release, synthetic rebroadcast and both payer paths | Clean | Done |
| F final review | Reject conflicting v1 copies and refresh settlement before the next round | `83760150`, `e067adf5` | Both payers, settlement scope and restart | Clean | Done |
| F dependencies | Require verified debit for paid prerequisites at readiness and reservation | `50faa7ce` | Unused, partial, verified and unsigned cases | Clean | Done |
| F local access | Redact TOML errors and keep local wallet access independent of serving | `a66d194a`, `6962e4f7` | CLI errors, state identity and backup | Clean | Done |
| F registry paths | Reject shared registries and normalize sidecar paths before refresh | `1d8b2ea9`, `bafce9f6` | Paid refresh and SQLite aliases | Clean | Done |
| F signing | Check static USDC domains, classify managed relay failures and remove dead test branches | `6c9d3ffd`, `83e31757`, `7ce3e00f` | Signature recovery, relay traversal and journal entries | Clean | Done |
| F readiness | Check paid caps, prerequisite scenarios, help mode and execution limits | `bcdb2f6a`, `43eb7ca3`, `dcf54570`, `4bbdbfdf` | Planning, reservation and evidence boundaries | Clean | Done |
| F fee evidence | Distinguish challenges, signed admissions and verified spending | `7afa75bd` | Fee and report composition tests | Clean | Done |
| F path and error handling | Reject nested registry paths and omit TOML values in runner diagnostics | `153c44c1`, `52ccad35` | Paid refresh and malformed manifests | Clean | Done |
| F execution checks | Require a positive budget for paid runs and verify numeric Host compatibility | `817bea3a`, `3eaafff5` | Paid and unsigned plans, IPv4, IPv6 and ports | Clean | Done |
| F independent phases | Correct balance guidance and skip only phases with unmet prerequisites | `ebbab48a`, `e32db4f4` | Plan, lifecycle, restart and reservation tests | Clean | Done |
| F CLI and run authority | Redact invalid environment entries and check remaining API budget before starting | `42d4d543`, `6b6b3379` | CLI errors and consecutive runs | Clean | Done |
| F guide scope | Explain filesystem identity limits and qualification metadata | `c24fd705` | Guide and link checks | Clean | Done |
| C | Move remaining work and remove plan | - | Pending | Cleanup and combined | Pending |

#### Open findings and next action

- **Next action** - Wait for user review of F before cleanup C. No
  material findings remain open. During C, update the references to
  R1 and checkpoint F in the [analyzer plan](complexity_analyzer_update.md).
- **Registry paths** - [Endpoint isolation](../agent-sources.md#configuration-and-authority)
  covers normalized paths and existing file identities. For missing files,
  case variants on case-insensitive volumes can still alias. Use distinct
  directories. Unconditional case folding would reject distinct paths on
  case-sensitive volumes.
- **Live evidence** - [Two-round acceptance](deferred/live_integration_acceptance.md#1-confirmed-refill-and-two-round-lifecycle)
  still requires a separately authorized run. Offline fixtures cannot
  establish live settlement, Tor routing or service during a real refill.
  The reports check each slot advance and session order. Confirming
  continuity between the first ready slot and the next depletion
  baseline remains part of that live acceptance work.
- **Precision** - Version 1 compares decoded offers. Large finite numbers
  in informational fields can round to the same value. They do not
  determine the amount, payee or timeout. Version 2 retains the original
  accepted offer.

#### F review summary

- **Whole branch through `c24fd705`** - Independent reviews covered the
  net diff from `46a550b5`, the earlier findings, dependent plans and
  the standalone fixes since `9c670833`. Focused reviews traced CLI and
  registry access, payment and relay attempts, wallet recovery, catalog
  and provider behavior, qualification, tests and CI. One simplification
  removed unreachable payment test branches. The default tests caught
  missing diagnostic categories and stale network requirements in
  wallet tests. The local squash folded nine fixups into four commits.
  The trees at `f2400d60` and `c24fd705` match.
- **Dependency deadlines** - The third review found that a paid success
  without a seller receipt could consume a phase deadline and
  abort unrelated work. The user authorized one more fix and review.
  When run time remains, an expired dependency wait skips its phase.
  Final observation and round settlement retain their deadlines. The
  regression reproduced the abort in `target/f-audit-timeout-red.log`.
  The eight tests in `target/f-audit-timegreen.log` passed, including
  the pending charge, skipped lifecycle and later independent call.
- **Offline validation** - On macOS with Rust and Cargo 1.100.1,
  `make check-static COMPLEXITY_BASE_REF=46a550b5`,
  `make check-clippy check-compat` and `make check-default-remaining`
  ran at `73938afd` (`target/f-audit-finalstatic.log` and
  `target/f-audit-complete.log`). An old treasury sync test expected
  unrelated settings to block local addresses. The updated tests compare
  saved addresses with sync and check online recovery separately.
  At `5e279ca3`, static checks and Clippy passed, followed by
  `make test CARGO_ARGS='--test treasury_sync --examples' TEST_ARGS='--test-threads=8'`
  and `make check-proving check-lifecycle check-codec`
  (`target/f-audit-remaining.log`). After the test and runner changes,
  static checks, Clippy and compatibility tests passed at `a4c6f1cc`.
  `make test` with eight threads covered the library, `treasury_sync`,
  `cli_contracts` and `integration_preparation` again
  (`target/f-audit-authorized.log`). At `f2400d60`, the wallet test
  disables timestamped tracing when comparing CLI failures. Static
  checks, Clippy and the 49 CLI tests passed again
  (`target/f-audit-cli-precision.log`). The continuation totals were
  117 Python tests, 10 analyzer tests, 2,534 default tests including 32
  compatibility tests (46 ignored) and 112 optimized `zcash-testutils`
  tests (one ignored). Checks omitted coverage measurement, Linux CI, Docker
  consensus, live Tor, release builds and funded operations.
- **Complexity** - Both source sets match the hashes in
  `target/complexity-runs/20261224T020904Z-be878252`. The branch has
  527 Rust files and 13,637 callable spaces with no exclusions.
  The four warnings for `unsigned_stage`, `read`, `run_inner` and
  `Controller::start` retain the dispositions below.

- **Results through `50faa7ce`** - Independent design, commit and fixup
  reviews covered source recovery, payment admission, wallet observation
  and qualification. The integration review covered the unsquashed series.
  Five local fixups folded into their introducing commits. The trees at
  `bca83903` and `c4a00701` match. Whole-branch review caught two
  pre-existing issues at `c4a00701`. Both have standalone fixes and
  regression tests. Fresh review covered `46a550b5..e067adf5`.
- **Offline validation** - On macOS with Rust and Cargo 1.100.1, the
  ordered `make check` stages with `COMPLEXITY_BASE_REF=46a550b5` passed
  at `965245fe` (same tree as `86a77f6e`). The log at
  `target/f-followup-full.log` records Clippy,
  117 Python tests, 10 analyzer tests, 2,516 default tests (46 ignored)
  and 112 optimized `zcash-testutils` tests (one ignored). The 64 focused
  tests also passed. After the runner-only ordering changes, static checks,
  Clippy and all 272 active `integration_preparation` tests passed
  at `bca83903` (`target/f-followup-single.log`, eight ignored).
- **Final review fixes** - Both payers signed a conflicting v1 offer when
  the other copy contained an out-of-range number. The runner could
  check a stale payment status after restart. The failures reproduced
  in `target/f-followup-v1-red.log` and `target/f-followup-settlement-red.log`.
  At `e067adf5`, `make check-static COMPLEXITY_BASE_REF=46a550b5`,
  `make check-clippy check-compat` and `make test` with
  `CARGO_ARGS='--lib --test integration_preparation'` passed
  (`target/f-followup-late.log`, 32 compatibility, 1,740 library and
  272 runner tests). The optimized treasury stages were not repeated.
  These checks did not include Linux CI, coverage, Docker, live Tor or
  funded operations.
- **Paid dependencies** - The third review also found that an unused
  authorization or a partial debit proof could let a dependent phase
  reserve more calls. The user authorized a separate fix and one more
  review. Both failures reproduced in `target/f-followup-dependency-red.log`.
  At `50faa7ce`, static checks, Clippy and 272 runner tests passed
  (eight ignored, `target/f-followup-dependency.log`). The additional
  review covered the fix and the net diff from `46a550b5`.
- **Complexity** - `target/complexity-runs/20261224T011917Z-bcff6181` covers
  527 Rust files and 13,592 callable spaces with no exclusions. The
  three dispositions below still apply. `Controller::start` rose from
  40 to 42 cyclomatic at that revision. At `c24fd705` it measures 41.
  The phase loop checks dependencies. The controller checks dispatch
  eligibility, refreshes the previous round and then reads the report
  before requesting a new baseline. Moving the wait to the phase loop would
  repeat eligibility checks or wait on completed and partial rounds.
  `wait_evidence` owns observation, cancellation and the existing
  deadline. The orchestration tests cover ordering and no dispatch
  after failure. The payment wait test checks unrelated cases.
- **Scope** - A complete over-budget catalog stops further paid reads,
  including when decoding reaches its own depth limit. The structural
  limits are unchanged. Both payers preserve the original v2 offer.
  A released wallet's positive balance can pause redundant reads while
  its delivery liability remains open. The treasury-only preset keeps
  four jobs and limits payments to `test_pool` (26 calls, $5.20).
  The funded extended preset still exercises both pools.

- **Combined review through `b5c12481`** - One independent review covered
  the net diff. Focused reviews covered payment and network behavior,
  sources and pricing, wallet recovery, qualification, and tooling.
  The range includes the Zcash
  template defaults, treasury CI cache, grouped integration tests and
  independent analyzer plan after `2d8a27b5`. The analyzer pin is unchanged.
  The macOS logs `target/consolidate-check.log` and
  `target/treasury-incremental-0d19c683.log` record separate checks.
  Static checks, Clippy, 117 Python tests, 10 analyzer tests and 2,503
  default application tests passed (46 ignored). The optimized
  `zcash-testutils` stages passed 111 tests (one ignored) before grouping.
  The before and after test lists match after mapping module names,
  including all 46 ignored cases. This review did not rerun Cargo,
  Linux CI, Docker, live Tor, funded operations or coverage.
- **Complexity** - All 527 Rust files match
  `target/complexity-runs/20261223T231638Z-7977702d` (13,522 callable
  spaces, no exclusions). Comparing those rows with the verified
  `46a550b5` baseline from `20261223T222308Z-051902ed` reproduces the
  three dispositions below for `unsigned_stage`, `read` and `run_inner`.

- **Local squash** - Autosquash folded 42 fixups into 17 commits. The
  resulting 67 commits above `46a550b5` keep their order and messages.
  The trees at `9f1bfbc4` and `cb0d56fb` match exactly.
  The table uses the new revisions. Earlier evidence below names the
  revisions tested at the time.
- **Post-squash checks** - On macOS with Rust and Cargo 1.100.1, full
  `make check COMPLEXITY_BASE_REF=46a550b5` passed at `9f1bfbc4`
  (`target/pruning-f-post-squash-9f1bfbc4.log`). It covered 116 Python
  tests, 10 analyzer tests, 2,501 default tests (46 ignored) and 111
  optimized `zcash-testutils` tests (one ignored helper). Three independent
  reviews covered the combined branch, including the relay assertions,
  SQLite recovery and locking, test selection and frozen inputs.
- **Qualification preflight** - Review found that serving rejected explicit
  swap controls and managed metadata GET relays only after the registry
  marked the run started. Both new tests reproduced the preparation gap
  at `9f1bfbc4` (`target/pruning-f-preflight-red.log`).
  `2d8a27b5` rejects those settings during preparation and verification.
  A fresh review of the fix and combined branch found no material issues.
  Static checks, Clippy, 32 compatibility tests and 263 offline qualification
  tests passed (eight ignored, `target/pruning-f-preflight-green.log`).
  `target/complexity-runs/20261223T222308Z-051902ed` matches all 526 source
  files at `2d8a27b5` and covers 13,522 callable spaces with no exclusions.
  The three review dispositions below still apply.
  Validation of the runner fix omitted unrelated default and optimized tests.
  Linux, Docker consensus, live Tor, funded operations, startup benchmarks
  and full coverage remain untested in this pass.
- **Runtime environment** - A missing transport variable or a name shared
  with listener credentials can still end a managed run before dispatch.
  Keep the registry authority check before the child environment is built.
  Moving the start marker alone would leave the owned Tor evidence directory
  in place and would not make the run reusable.

- **Payments** - An interrupted unsigned 402 cannot authorize a relay fee.
  A final unsigned 405 still triggers catalog refresh when no relay
  supports the method, headers, or body. Destination policy rejections
  and relay service errors do not trigger a refresh.
- **Saved sources** - Validate registry compatibility on a stopped snapshot
  before recovering the original for live inspection. Misplaced bundled
  selectors block publication and refresh without blocking removal.
- **Wallets** - Check the observation against its wallet before caching
  evidence. Both status formats retain the expected treasury ID through
  the read. Startup and inspection recover hot rollback journals privately.
  Store setup errors keep the owner lock until SQLite closes.
- **Review and validation** - The first two independent rounds covered
  the combined branch and the fixes. At `031e6e2e`, `make check` passed
  (`target/pruning-f-full.log`). Four additional regressions reproduced
  the lock, rollback, registry inspection and 405 failures. After the fixes,
  `make check-clippy` and 570 focused library tests passed, with five
  ignored subprocess helpers (`target/pruning-f-round2-green.log`).
  The squash folded three fixups into `329c5200`, `1c7783fa` and `ab9ccdef`.
  The tree at `784df9b3` matches `c9c9692a` exactly. The checkpoint table
  reflects the rewritten W3 and later commits. Earlier validation summaries
  retain the revisions tested at the time.
- **Final local review** - Two fresh reviewers checked the combined diff
  through `8169de55`, amended commits, prior findings, caller behavior,
  dependent plans and guides. The destination policy clarification
  followed. The standalone qualification change below has its own review.
- **Cross-LLM whole-branch review and consolidation (`2446d18e..011a962d`)** -
  Seven parallel read-only reviewers audited `46a550b5..2446d18e` across
  runtime, catalog/discovery, rotation store, treasury/CLI, qualification/tests,
  docs/complexity, and cross-cutting SQLite/security invariants. All material,
  minor, doc, and simplification items were resolved as `--fixup` commits
  against their introducing parents plus standalone `f696e74f` (`private_fs`
  consolidation):
  - Stopped `sources inspect` now recovers hot rollback journals privately and
    inspects stopped WAL registries without creating `-shm`, while `0o400`
    `.owner.lock` files remain inspectable and `Store::open_and_load` re-checks
    sidecars under `.owner.lock` and preserves `O_NOFOLLOW` leaf checks
    (`5868f20e`, `c4118b84`, `081287e6`, `a928a728` -> `ab9ccdef`).
  - `discovery::import::selected_tools` now rejects misplaced generic selectors
    on bundled sources so `sources inspect` surfaces `saved_catalog_invalid`
    (`eab81382` -> `648d5d06`).
  - `rotation::store::database_paths` tolerates concurrently unlinked sidecars
    via `check_sqlite_sidecar`, `inspect_live` opens `state.sqlite` read-only
    with `SQLITE_OPEN_NOFOLLOW`, `inspect_state` opens `owner.lock` read-only,
    and `qualification_state` routes through `inspect_state` (`643592dc`,
    `ab9cac05`, `793c43c8` -> `1c7783fa`).
  - `validate_balance_bindings` pre-validates balance cross-map bindings before
    `evidence_cache` mutations with deterministic multi-wallet ordering
    (`59033815`, `41031423`, `a8e7c32a` -> `117e3d28`).
  - `reserve_expiry_refresh_needed` (`current_stale`) and regtest
    `operation_cost` preserve `CONFIRMED` over stale `expired_operations`
    (`ee80b34a` -> `be0132dc`), and `rotation/transaction.rs` drops the stale
    shielding panic text (`671e6d5a` -> `31bd6649`).
  - `RelayFailure::from_error` retains `ResponseFacts.provider` HTTP status
    across typed/fallback arms (`7b91140e`, `4269ed70` -> `5808b3ce`);
    oversized unsigned 402 responses label `"payment challenge body"` and log
    `failure_kind="download_limit"` (`041fae99`, `09e3c174`, `0d4f21a6` ->
    `9f75ead0`); `PaidClient::handle_challenge` extracts 402 handling out of
    `execute_response_owned` (`1b6beb9d`, `e35fb3ee` -> `d1c82912`).
  - Tor archive/resume checks reject dangling symlinks on `session-scope.json`
    and `http-scopes.json`, and `tests/live/INTEGRATION_REFERENCE.md` removes
    internal branch-squash and commit-chronology prose (`ec172fe4` ->
    `8933cc9c`).
  - **Private storage & ACL consolidation (`f696e74f`, fixups `ac3da333`,
    `011a962d`)** - `src/private_fs.rs` now enforces `uid == geteuid()`
    alongside mode, single-link, `O_NOFOLLOW`, and macOS ACL checks with zero
    new platform-specific ACL code outside `private_fs.rs`. `src/qualification.rs`
    and `tests/live/runner/files.rs` delegate file, directory, sidecar, and
    lock checks directly to `private_fs`. `Registry::open` acquires `owner.lock`
    before checking sidecars and uses single-pass `open_readonly_registry` with
    error-safe drop order for stopped hot-rollback registries. Owner-held
    runner paths (`Registry::authorize`, baseline, accounting, settlement,
    receipt recovery, and Tor archive audits) use `status_owned` and
    `qualification_state_owned` without self-contending on `state/owner.lock`.
    Dead `preflight_registry`, `managed_map_frozen`, and duplicate
    `verify_intervals*` wrappers were removed.
- **Complexity** - At `011a962d`, verified 526 current files (13,475 callable
  spaces) against `46a550b5` with zero exclusions
  (`target/complexity-runs/20261223T185249Z-2d7e05e7`). Extracting
  `PaidClient::handle_challenge` cleared the `execute_response_owned` warning,
  leaving only the two previously dispositioned I1 and I3 warnings
  (`PaidClient::unsigned_stage::<anonymous>` at 23 and `qualification::read`
  at 42).
- **Whole-branch validation** - At `011a962d`, full `make check
  COMPLEXITY_BASE_REF=46a550b5` passed `cargo fmt --check`, coverage guards,
  116 Python tests, 10 complexity analyzer tests, vendor and Pepper
  verification, production and all-target `zcash-regtest` Clippy with warning
  gate, 2,493 default tests (including 32 compatibility tests, 45 ignored),
  and 111 optimized `zcash-testutils` tests at level 2 (19 proving/balance/fee/
  SDK-note/native-output, 91 lifecycle with 1 ignored subprocess helper, and 1
  codec) (`target/pruning-f-crossllm-full.log`). Three rounds of independent
  review on `2446d18e..011a962d` converged cleanly at `011a962d` (Round 3
  zero material or minor findings). No Docker consensus, live-funded, live Tor,
  startup benchmark, or full coverage run was performed during F.

- **Review of changes since `2446d18e`** - Independent reviewers checked
  the committed fixes and the combined diff, including payment authority,
  concurrent SQLite access, and qualification evidence. Round 3 found
  no unresolved material issues at `8cb797db`.
  - Payments reject ambiguous signing and retry evidence (`2c0ba372`,
    `10e4b5f0`, `f20f316e`). Signed retries respect method and isolation
    rules (`a75d67b3`, `3acd9869`). Relay errors retain the challenge
    limit and provider status (`aa0483c3`, `24c2e5fe`).
  - Stopped source inspectors share a lock (`4217533b`). Live validation
    preserves SQLite writer locks. Private cache creation closes its
    descriptor before another local worker opens SQLite (`3ad22ca8`,
    `a26b014f`). The private storage fixes listed above exclude draining
    children from stopped snapshots and read evidence from validated files.
  - Tor completion binds the exact observed log to its marker. Audits
    check each attempt against a same-session claim and exact wallet ID
    across all intervals (`5438a066`, `963d9d9d`, `8cb797db`).
  - On macOS, `target/pruning-f-followup-check.log` established
    `check-static` before the `aa0483c3` Clippy fix. At `963d9d9d`, 2,151
    selected default tests passed and 42 were ignored
    (`target/pruning-f-followup-r2-continuation.log`). At `8cb797db`,
    `make fmt-check` and `make check-clippy check-compat` passed, and
    2,101 tests (including compatibility) passed with 37 ignored
    (`target/pruning-f-followup-r3-validation.log`), with complexity run
    `target/complexity-runs/20261223T203451Z-7c87deae`.
  - Round 4 review of `2f4b43f8..59a45465` added four targeted fixups:
    unpinned non-v1 `PAYMENT-REQUIRED` headers now clear `body` instead of
    falling back to an unrecorded v1 body (`aecf96b6` -> `10e4b5f0`);
    `private_fs::check_sqlite_path` rejects unsupported OSes early,
    writable `Registry::open` holds `_inspection` through PRAGMAs, schema
    DDL, and `PRAGMA quick_check`, and `files::hash_private` hashes
    validated descriptors directly (`109d8fa8` -> `f696e74f`);
    `for_interval_status` rejects non-empty `payments` when
    `start.pools` is empty (`75c5a526` -> `963d9d9d`); and stopped
    `inspect_state` hot-journal recovery uses `ExclusiveLock::try_reader`
    consistently with `discovery::store` (`cc24d671` -> `1c7783fa`).
    Independent confirmation review found zero material issues. At
    `cc24d671`, full `make check COMPLEXITY_BASE_REF=46a550b5` passed on
    macOS (`target/pruning-f-followup-r4-full.log`): `cargo fmt --check`,
    coverage guards, 116 Python tests, 10 complexity analyzer tests,
    complexity run `target/complexity-runs/20261223T213338Z-a88d63bd`
    (526 files, 13,497 callable spaces, zero exclusions, retaining the
    two I1 and I3 warnings above), vendor and Pepper verification,
    production and all-target `zcash-regtest` Clippy with zero warnings,
    2,498 default tests (32 compatibility and 2,466 remaining, 46
    ignored), and 111 optimized `zcash-testutils` tests (19 proving, 91
    lifecycle with 1 ignored subprocess helper, and 1 codec). Linux,
    Docker consensus, live-funded, live Tor, startup benchmark, and full
    coverage checks remain omitted.

- **Review of `59a45465..9d496545`** - Three independent review rounds
  covered the new fixups and their combined effect. The last pass found
  no remaining material issue. The only later source edit corrected the
  comment on separate Tor process lifetimes (`afa26243`).
  - `dead5cc6` targets `10e4b5f0`. A reserved JSON key could turn an
    object into a string amount during signing. The shared decoder rejects
    it before disclosure. `4f3f76e7` targets `963d9d9d` and tests the same
    unsigned Tor interval with and without payment evidence.
  - The runner and registered application check the deployment and source
    bytes they consume (`427d3b65`, `43676949`). A final unsigned removal
    response cannot refresh a frozen tool or trigger pricing (`78caa86d`).
    Inspections use the planned provider settings (`e2e4897b`). The runner
    freezes relay settings and local schemas too (`9d496545`). The wallet
    destination audit still applies to relay traffic.
  - Confined probes and launches share the generated sandbox profile
    (`dc393e47`, `9b112f64`). `run_inner` keeps the digest check before
    application launch. Copying the profile from the owned runtime lets
    the launcher reuse it across restarts while the outage phase mutates
    the runtime. This replaces two wrappers and a separate profile argument.
    Inclusive CycC rose from 57 to 58 for that closure. Own CycC stayed at
    49 and CogC at 11. The sandbox launch, outage and restart tests cover
    these boundaries. The earlier I1 and I3 dispositions still apply.
  - On macOS at `e2e4897b`, `make check-static` against `46a550b5`,
    `make check-clippy check-compat` and `make check-default-remaining`
    passed with 2,501 default tests and 46 ignored
    (`target/pruning-f-followup-r5-validation.log`). At `9d496545`, static
    checks, Clippy, compatibility and the focused library and consumer
    suites passed with 2,185 distinct application tests and 39 ignored
    (`target/pruning-f-followup-r5-final.log`). The complexity report
    `target/complexity-runs/20261223T220536Z-7a519aec` covers 526 files
    and 13,519 callable spaces with zero exclusions. This pass omitted
    optimized test features, Linux, Docker, live funds, live Tor, startup
    benchmarks and full coverage.

#### I3 review summary

- **W0 and W1** - Unit builds reject unsigned balance views. The shielding
  refusal command and unsupported balance fields are gone. Refund ownership
  and native sends retain separate coverage.
- **W2** - Scope checks bind each published balance to a certified wallet.
  Missing submission preflight yields an unknown outcome without sending.
  Keep separate first-broadcast and verified replacement guards. Capacity
  wrappers support integration fixtures with an active treasury owner.
  One query binds the quote to its operation. Archived callbacks leave
  successor health unchanged.
- **W3** - The wrong-key regression changed the original WAL before the
  fix. Both journal formats now remain byte-identical. Inspection leaves
  interrupted setup untouched until writable reopen. Identity checks cover
  writable opens, status, qualification and address inspection. Only full
  status decodes the birthday, so a damaged reporting field cannot block
  identity checks or recovery. Schema 23, wallet format 45 and v1 bindings
  remain intact.
- **Q0 through Q** - Regressions reproduced missing timeout evidence,
  missed submission checkpoints and unrecognized confirmed refills.
  Schema-1 registry rejection preserves hot rollback journals. The runner
  requires current fields and explicit dispute evidence. It rejects unknown
  statuses and distinguishes malformed snapshots from missed checkpoints.
  Session audits require the original discovery identities and permit
  later optional EVM identities. No private ledgers were moved.
- **Complexity** - Against `46a550b5`, all 526 current files and the
  baseline hashes were verified without exclusions.
  `PaidClient::unsigned_stage` retains the I1 disposition. Store
  `qualification::read` rose from 3/41 to 3/42 CogC/CycC. Keep the
  identity check before history scans in the same transaction.
  `snapshot_row_bound_rejects_with_warning_and_consumer_error` verifies
  schema rejection before row-limit diagnostics.
  `publish_chain_balances` fell from 26/40 to 17/32 CogC/CycC and
  `Store::open_with_network` from 1/28 to 1/16. `validate_source` at
  6/24 now compares accepted preparations and operation digests without
  the budget branch. `FundingWorker::source_step` (50/78) and
  `Treasury::recover_funding_job_inner` (37/54) retain the owner across
  observation, preparation and recovery. Scheduler interruption and
  treasury lifecycle tests cover these transitions.
- **Validation** - Independent design, phase, fixup, standalone and
  integration reviews found no remaining material issues. Rust 1.100.1
  passed `make check-static` against `46a550b5` (116 Python and 10 analyzer
  tests), `make check-clippy check-compat` (including all-target
  `zcash-regtest` Clippy), then
  `make check-default-remaining check-proving check-lifecycle check-codec`
  at `01b77932` (`target/pruning-crossfinal.log`). The default profile passed
  2,479 tests including 32 compatibility tests, with 45 ignored. Optimized
  `zcash-testutils` at level 2 passed 4 proving, 4 balance, 5 fee preview,
  4 SDK note, 2 native output, 91 lifecycle and 1 codec test, with one
  ignored lifecycle subprocess helper. Links, anchors and diff checks passed.
  Docker consensus was omitted because the pinned images were unavailable.
  No live-funded run, live Tor qualification, or startup benchmark was run.
- **I3b** - The squash folded eleven fixups into their introducing commits.
  The tree at `963362ba` matches `c0cf8f2b` exactly. The qualification
  conflict resolutions preserve the network check and the shared payment
  evidence validation. Independent clean review found no material issues.
  At `963362ba`, `make check-static` against `46a550b5` and
  `make check-clippy check-compat` passed, including 32 compatibility tests.
  `make test` passed 29 focused qualification and lifecycle tests and
  255 integration preparation tests (`target/pruning-i3bclean.log`).
  The identical source tree preserves the other I3a results.

- **I3b follow-up** - The second squash folded five fixups into `df901081`
  and `afc158d6`. The tree matches `7380fe43` exactly. A mismatched
  submission consumes preflight without sending. A confirmed source takes
  precedence over stale expiry for reporting, observation and retirement.
  Reorg recovery archives stale evidence before reopening the original or
  recording fresh expiry. Independent clean review found no material issues.
  Only the commit message changed after review of `b558e23a`.
  `make check` against `46a550b5` passed 2,481 default
  tests, 111 optimized `zcash-testutils` tests, 116 Python tests and 10
  analyzer tests (`target/pruning-i3bfinal.log`). 46 Rust tests were
  ignored. The complexity review found no new warnings since I3a.

#### I2 review summary

- **P0** - A disabled record with a foreign target reached the origin before
  the fix. CLI refresh now checks scope before network setup or payer loading.
  Refresh and restore validate names against effective listener bindings.
  The routed-name regression reached the origin before the fix. It now
  verifies zero requests and signatures, unchanged bytes, inspection, and
  removal. Pending `send_tools` targets reserve names. An exclusion-only
  rule still allows refresh.
- **P1** - All 23 declarations now use pricing tables. The offline comparison
  of 20 local schemas and 24 frozen remote snapshots matched byte for byte
  across 3,081 tools, including prices, hints, descriptions, recommendations,
  and inspection fields. See `target/pruning-inventory-before.json` and
  `target/pruning-inventory-after.json`. Of 122 candidates, two local
  prices matched in full. ApexFaucet and Straits now keep only their
  distinct conditions in the affected notes. RelayShield's
  scan URL price matches the fresh snapshot, but the authored price remains
  visible after remote pricing expires. Keep other notes where units,
  conditions, or evidence differ or a matching snapshot is unavailable.
  The listing and offer matchers still handle upstream suffixes, metered
  labels, and external offers.
  Direct and relay cache tests exercise reacquisition. The mixed registry
  vector and bundled round trips exercise v1 defaults and selectors.
  Exhaustive field mappings require a persistence decision for new fields.
- **P2** - Removing original names moved LoneStar `GET /rates/rates` and
  RegimeShift `GET /v1/asset/{asset}/vrp` from listener `two`, wallet
  `other`, to listener `one`, wallet `payer`, under the synthetic routing
  rules (`target/pruning-binding-inventory.json`). Sorting shorter paths
  first and reserving help handle local collisions only. Migrating
  `api_a_a_b` to `api_a_b` cannot distinguish catalogs containing just
  `/a/a/b` or just `/a/b`. Keep original reservations and exclusions,
  including filtered names. StableTravel still needs `ident_body` to
  distinguish the body field from the path parameter. The registry
  previously accepted missing lifetimes. Registration and
  refresh now share the save filter. Inspection isolates malformed records.
- **Complexity** - Verified baseline and implementation hashes for
  `target/complexity-runs/20261223T024923Z-d90ac1ef`. The I1
  `PaidClient::unsigned_stage` warning and its disposition are unchanged.
  `maintain_cli_owned` fell from 18/51 to 12/38 CogC/CycC. It retains
  scope validation and payer cleanup. `acquire_cli_refresh_document`
  (6/16) handles document reads and fallback only after validation.
  The paid import regression covers rejection and successful fallback.
  `NormalizedPrice::payment_info` returned to 25/35. The initial boundary
  review found that replacing a zero price with a free heading prevented
  deduplication. `cd1a1c1b` restores the original amount and unit for
  matching. The new test failed before the fix and keeps the vendor terms.
  Description tests cover different units, currencies, and metered labels.
  `listener_tool_inventory` stayed at 21/30. Keep original and current
  assignments together to reject cross-source conflicts before publication.
  Routing tests cover both source orders and filtered reservations.
- **Review and validation** - Independent design, commit, and combined
  reviews passed. The P2 review identified a pre-existing discrepancy in
  the guide. Inspection shows saved tools before listener filtering.
  The second I2 squash folded six fixups into P0, P1, P2, and the I2b
  checkpoint (`d4591804`). The standalone registry size fix (`b2dba20d`)
  checks the 256 MiB limit before JSON decoding. Its tree matches
  `2db11c51` exactly. Independent reviews covered each clean I2 commit
  and the combined branch from `46a550b5`. The recovery guide now
  distinguishes generic and bundled tool selectors (`60f2f6c0`).
  Refresh now uses the validated deployment configuration, rejects
  invalid selectors before acquisition, and clears stale bundled URLs.
  A tool named `pricing` exposed a cache migration fixture error. The
  regression failed before the fixture restored the retired field after
  `exclude_tags`. The paid refresh fixture passed at `510bad2b`. All seven
  focused tests passed at `cd1a1c1b` (`target/pruning-i2brephases.log`).
  At `b2dba20d`, Rust 1.100.1 passed `make check-static` against `46a550b5`,
  `make check-clippy check-compat`, and the I2 `make test` commands plus
  provider preflight (`target/pruning-i2breclean.log`). The static checks
  passed 116 Python and 10 analyzer tests. Production checking and
  all-target `zcash-regtest` Clippy passed. The default test profile passed
  32 compatibility, 1,712 library, one standalone override, 126 catalog
  and deployment, 37 provider update, 253 integration preparation,
  35 cache, CLI, and snapshot, and two provider preflight cases
  (2,198 passed and 33 ignored). Local links, anchors, and diff checks passed.
  No full I3 qualification, live funds, live Tor, Docker consensus, or
  startup benchmark runs were included.

#### I1 review summary

- The design review covered `406a823e`. The committed plan at `c074f313`
  records that review. Independent reviewers checked the designs, individual
  changes, accumulated fixups, and clean commits. The squash preserved the
  complete tree. The clean I1a checkpoint is `d744ef87`.
- **T0** - Coverage checks the passing count in each selection's own log.
  The fixtures reject ignored selections, a late empty financial selection,
  and two passing tests in exact mode. They accept multi-digit counts in
  default mode and verify that failed runs preserve the previous report.
- **T1** - Isolated child checks require a passing summary or a dedicated
  exit code for the atomic payment crash fixture. Log capture checks the
  same anchored summary inline. Keep the TCP and Unix SOCKS loops separate
  for their binding, cancellation, and cleanup rules.
- **T2** - Restored the missing metadata key case through Make. The mixed
  offer test covers cap, asset, and network rejection. Advisory preparation
  checks the saved payer and balance after reopen. Provider tests cover
  catalog arrivals inside and outside naming anchors. Bundled offline help
  and synthetic routing cover the former combined help case. Three optimized
  birthday cases passed (see `target/pruning-t2c.log`).
- **R1** - Keep the analyzer and grammar adapters. The isolated Git trial at
  `50f61cd7` fetched unrelated submodules and stopped before lockfile
  generation completed. Five additional Git sources would require separate
  provenance checks. Native parser parity remains unverified.
- **R2 and A1** - The `acquisition::run` closure in
  `PaidClient::unsigned_stage` was the only unmatched complexity warning.
  Its CogC/CycC fell from 27/22 to 23/21 and the parent fell from 36/39
  to 32/37. Release the response, cover lease, and capacity before waiting
  and rechecking retry authority. The relay capacity and Tor wait cases in
  `src/payment/relay_retry_tests.rs` and `src/payment/tor_wait_tests.rs`
  exercise this ordering. `src/network/tls_retry_tests.rs` checks the
  unsigned TLS retry boundary.
  `PaidClient::execute_response_owned` fell from 34/48 to 34/47 and
  `ManagedPool::pay_with_cover_observed` stayed at 17/39. Keep signer
  selection and journal ownership together through cancellation. See
  `src/payment/best_effort_tests.rs` and
  `src/rotation/manager/ownership_tests.rs`. The HTTP loop moved from
  `serve_http_inner` (5/10) to `serve_http_with_signals` (1/5).
  `tests/shutdown.rs` checks disconnect, graceful drain, and forced exit.
  Static clients keep their own signers. The concurrent payment test fails
  if clients exchange identities. External pricing tests observe enrichment
  without storing a duplicate source URL.
- **Validation** - Rust 1.100.1, `make check-static COMPLEXITY_BASE_REF=46a550b`,
  `make check-clippy` with `zcash-regtest`, and `make check-compat` passed.
  The default `make test` selections and compatibility suite passed 2,284
  distinct cases with 43 ignored. This counts payments and server once
  each and includes library, network, CLI, shutdown, integration preparation,
  funding, rotation, pricing, provider, and filter tests.
  At test optimization level 2, `make check-proving` ran 4 proving,
  4 balances, 5 fee preview, 4 SDK notes, and 2 native output cases with
  `zcash-testutils`. The optimized store death regression also passed.
  See `target/pruning-i1b.log` and `target/pruning-i1b-final.log` for
  pre-squash checks. After squashing, Clippy, 32 compatibility cases,
  89 qualification cases, and 253 integration preparation cases passed
  again (`target/pruning-i1b-clean.log`). The totals count each case once.
  The T0 fixture also ran separately against `69b4a51d`.
- **I1b follow-up** - An interrupted unsigned challenge lost its HTTP status
  before the fix. The regression now checks the origin and relay statuses,
  attempt counts, and absence of signatures. Clippy, compatibility, the
  library, and focused integrations passed (`target/pruning-diag-check.log`).
  At `5808b3ce`, `make check-static` repeated the coverage fixtures and the
  complexity comparison against `46a550b5` with clean tracked inputs.
  See `target/pruning-diag-static.log` and
  `target/complexity-runs/20261223T002538Z-fbea8650/report.md`.
  A separate regression caught a misleading rejection message for an
  oversized unsigned challenge. After the fix, Clippy, compatibility,
  payment, managed wallet, and download limit checks passed
  (`target/pruning-limit-check.log`).
  Validation used local fixtures. Full coverage collection, live-funded
  qualification, live Tor, and Docker consensus remain outside this run.

## D. Execution rules and invariants

Scope decisions are folded directly into each phase below. Follow these rules
throughout execution:

- **Verify at the implementation SHA:** This inventory came from static code
  inspection. Before removing any item, recheck direct and indirect callers,
  macros, trait methods, feature branches, fixtures, and Git history for the
  failure it originally prevented. Compare side effects, cancellation, logs,
  and restart behavior as well as return values.
- **Explore alternatives before keeping a conditional cut:** When a planned
  replacement fails its acceptance criteria or hits an unexpected caller or
  edge case, first investigate whether a targeted fix, consumer adjustment, or
  simpler alternative satisfies the preserved invariants and acceptance
  criteria (updating the plan rationale when the approach changes, and running
  an independent design review per [review](../workflows/review.md) for any
  non-trivial alternate design). Keep the existing code only after confirming
  that no sound alternative meets the acceptance criteria without weakening
  financial, network, or state-compatibility invariants or adding net
  complexity; record that disposition and reason in its checkpoint row. Split
  independent changes into separate commits and add subrows before executing
  them.
- **Keep small protocol and recovery seams:** Preserve the
  [protocol and storage boundaries](#abstractions-worth-preserving) even when
  an application-level alias is removed. Prefer one current writer and a narrow
  old reader over a general migration framework, version registry, second
  ledger, compatibility switch, new timeout, or resource limit.

### Invariants and related work

Follow [AGENTS.md](../../AGENTS.md#financial-and-network-boundaries) and its
[guide map](../../AGENTS.md#guides-and-references). These rules apply even
when an old behavior has no known callers.

- Keep authorization caps, payer ownership, signed bytes, original identities,
  and liabilities across cancellation, crash, reorg, and restart. Journal
  before disclosure. Balances are advisory. Preserve one initial funding
  claim, release rules, and chain and SDK reconciliation. Never infer closure
  from missing history or restore a second ZEC budget.
- Preserve Ironwood-only spending, including the narrow saved NEAR deposit
  exception. Keep read-only inspection, offline recovery, backup, strict version
  rejection, atomic private writes, and Linux and macOS locking. Preserve
  `auto_v1_` names, `X402_*` settings, Tor token domains, and valid saved wallet
  and financial state (outside the explicit one-time pre-release `P1` and `P2`
  clean break for `source_registry_file`).
- Keep strict active parsers, listener-owned registrations, bind before funding,
  and independent endpoint readiness. Keep central network construction,
  identity isolation, public destinations, Tor remote DNS, and no direct
  fallback. Preserve limits, visible truncation, and secret redaction.
- Use only synthetic offline evidence. No private-state reset or destructive
  conversion, funded qualification, secret access, new fork, publication,
  push, merge, or shared history rewrite is authorized here.

Coordinate with the [plan index](../README.md#plans-and-documentation-policy).
Recheck shared names and schemas before implementation.

| Area | Existing work and boundary |
| --- | --- |
| Runtime | [Artifacts](artifact_storage.md) and [subscriptions](deferred/stateless-mcp-subscriptions.md) need output and shutdown ownership. [Cover](deferred/http2_cover_traffic.md) and [Tor reads](deferred/zcash_tor_read_recovery.md) own future transport changes. Update [authentication](openapi_authentication.md) in `A1` as `PaidClient::replace_payer` retires so A02 replaces the client or listener instead of mutating a static signer in place. |
| Catalogs | Land `P1` before [pricing](custom-pricing-adapters.md) (`CP1`-`CP3`) on shared provider TOMLs (`degenscan.toml`, `daedalus/provider.toml`, `nansen.toml`, `horizonpulse.toml`, and `relayshield.toml`) so `custom-pricing-adapters.md` builds on `[pricing]` instead of legacy `pricing_key` and `pricing_description` shapes; coordinate `P1` with [discovery](discovery_improvements.md) on retaining canonical `recommended_tools` in persisted curated settings; coordinate `P2` with [discovery](discovery_improvements.md) on generated-name selectors and `discovery/curated.rs`, and [authentication](openapi_authentication.md) for catalog assumptions. Leave [polling](deferred/polling_tool_support.md) and [bundles](deferred/coinbase_bundles.md) deferred. |
| Wallets | Update [seed recovery](seed_based_wallet_recovery.md) in `R1` when removing direct `bip0039` from `Cargo.toml` (noting `bip0039` remains transitive via `zingolib`), and reconcile [sweeping](wallet_merge_sweeping.md), [managed wallets](deferred/managed_wallet_followups.md), and [swap timing](deferred/near_swap_timing_tightening.md) before narrowing APIs or readers. |
| Tooling | Leave [portability](portability_fixes.md), [release follow-ups](deferred/release_followups.md), [vendor retirement](vendor_retirement.md), [mutation testing](deferred/mutation_testing.md) (pins `--lib discovery::tests::permissions`, `--lib rotation::base::tests`, and `--test payments`), and [live acceptance](deferred/live_integration_acceptance.md) with their owners. Integration test grouping is separate from this plan. See [test selection](../testing.md#selecting-integration-tests). |

## T0. Standalone fix for coverage selection

`scripts/coverage.sh` lists tests before adding `--exact` for proving and
`--ignored --exact` for consensus. A substring match or an un-ignored consensus
test can pass the listing check and then execute zero tests with exit 0, and
aligning listing and execution flags alone still allows an ignored proving test
to appear in `--list` and run zero tests with exit 0. Fix this pre-existing bug
in its own standalone `fix(...)` commit before `T1`, aligned with
[review](../workflows/review.md#per-commit-and-fixup-tracking). Require
verifying at least one passing test in each exact selection's execution output,
and add failing-without-fix regressions in `scripts/tests/coverage.sh` for a
near-miss substring name, an un-ignored consensus name, and an ignored proving
name. Preserve one named consensus test at a time and all previous reports,
including `previous-report`.

## T1. Make test selection verifiable and share setup

First map each test to the contract it can falsify. Record the surviving test
name for every removed case, including any exact-name parent, coverage selector,
or documented command. Compare executed cases before and after. Keep separate
tests when they fail at different boundaries. Avoid a shared test framework.

- Sweep all status-only `--exact` `current_exe()` child launchers across `src/`
  and `tests/` (roughly 41 sites, including `src/payment/best_effort_tests.rs`,
  `tor_wait_tests.rs`, `relay_retry_tests.rs`, `src/network/tls_retry_tests.rs`,
  `tests/support/dynamic_scope.rs` which targets `src/discovery/tests.rs`,
  `tests/support/concurrency.rs`, `src/qualification.rs`,
  `src/qualification/payment.rs`, `src/treasury/lifecycle_tests/calculation_owner.rs`,
  `src/rotation/near.rs`, `tests/managed.rs`, `tests/startup.rs`, and
  `src/discovery/*_tests.rs`). Where exit success alone is checked, require one
  executed child (reusing `tests/support/log_capture.rs` where suitable) so
  later renames cannot silently execute zero tests. Keep ignored children,
  environment markers, cleared environments, coverage forwarding, and explicit
  crash exits distinct. Test a misspelled selector.
- `src/rotation/test_capacity.rs` and `tests/support/capacity.rs` differ only
  in crate paths, and `src/rotation/store/test_support.rs` duplicates
  `small_reserve` (`reserves`) and `declare_and_allocate!`
  (`declare_two_reserves`). Include one test-only source with local imports and
  remove the parallel reserve helpers in `store/test_support.rs`. Check
  `declare_and_allocate!` expansion in both crates, both reserve sizes,
  `treasury_pair`, and feature builds. Narrow broad `allow(dead_code)` in
  shared helpers only where every including target uses the same subset.
- Share the identical Store `fixture` setup in the scheduling and treasury
  observation tests and separately in the two direct swap modules. Reuse the
  preparation and submission setup in `rotation/funding/bootstrap_opportunity_tests.rs`
  and `scheduler_tests.rs`. Preserve distinct quote inputs, deadlines, and the
  case where credit arrives after preparation and before broadcast.
- Share `serve_provider` in `tests/{server,media,foreground_capacity,download_limits}.rs`
  through `tests/support/tls.rs`, and share the identical plaintext
  `serve(app: Router)` helper duplicated in those same four files through a
  separate non-TLS loopback helper if it simplifies all four files. Share the
  capture writer in media and download limit tests. Keep plaintext loopback MCP
  separate from trusted TLS providers. Share `fixture_network_config` in startup
  and shutdown tests and the two-block gRPC fixture in `tests/network.rs`. Keep
  TCP and Unix socket cleanup, identity reuse, remote DNS, and connection counts
  distinct. Share the accept loop in `tests/support/socks.rs` only if it
  simplifies both paths.
- `tests/live/runner/registry_cases.rs` still suppresses dead-code warnings for
  `Outcome`, `reserve_batch`, `dispatching`, and `finish` pending supervisor
  integration. `execution.rs` dispatches batches and completion helpers call
  `finish`. Remove stale allowances and comments. Keep the durable transitions.
  Use `identity_fixture_child` from `tests/integration_preparation.rs` for the
  duplicate launcher in `cover_fixture.rs`. Preserve `crash_child` and opt-in
  Tor fixtures. The shared runner tests execute in `integration_preparation`.
- Include the 15 omitted `zcash-testutils` tests listed under
  [verification](#verification-and-review) in routine selection in both
  `Makefile` and `scripts/coverage.sh` (`--condition-financial`), which mirror
  the same three feature filters. Verify the four module counts independently
  (`4`, `5`, `4`, and `2`) so a combined filter cannot succeed when only one
  module matches, and check `scripts/diagnose-treasury-sync.py` (separate
  selector at line 149) and `.github/workflows/ci.yml` explicit stage
  selection. Keep [development](../development.md#build-storage-options) and
  `Makefile` `CARGO_PROFILE_TEST_OPT_LEVEL=2` flags aligned.

## T2. Consolidate test scenarios

Make each consolidation only after checking the distinct assertions below.
Update [coverage](../../tests/COVERAGE.md), [startup](../../tests/STARTUP.md),
[lifecycle](../../tests/LIFECYCLE.md), and [testing](../testing.md) when their
mappings change. Move behavior-specific test removals with R2, P1, P2, W1,
W2, or Q so a supported contract never loses its regression first.

- **Payments.** Merge overlapping cap-plus-one and wrong-asset cases in
  `tests/payments.rs` (`cap_asset_and_network_reject_before_paid_retry` and
  `mixed_offers_caps_and_invalid_requirements_never_bypass_policy`). Assert
  one unsigned request and zero signatures for each rejection. Retain wrong
  network, invalid amounts, cap equality, uncapped spellings, mixed ordering,
  and positive signing. Keep managed journal effects, manual header secrecy,
  and signed POST non-replay independent.
- **Discovery.** Remove ignored `_persistent` from `listeners` and ignored
  `_lifetime` and `_visibility` from `add` in `src/discovery/tests.rs`. Remove
  the corresponding placeholders and unnecessary local. Test persistence
  through the configured registry. Keep `candidate` inputs that serialize
  those fields, restart, and cross-owner denial. Reuse `seed_netintel` (in
  `src/discovery/provider_registration_tests.rs`, included from
  `src/discovery/tests.rs`) across provider registration and capability tests.
  Keep racing registration and remote-only cases. Share curated record setup
  and deferred deployment relay setup while retaining failure, recovery, and
  warning deduplication.
- **Providers.** Combine the future-operation loops in `tests/provider_catalogs/provider_defaults.rs`
  and `tests/provider_catalogs.rs` using provider-specific expectations for
  public GET, POST body routing, and opt-in recommendations. Separate one
  synthetic help behavior from the bundled help availability checks in
  `added_help_tools_build_offline_without_changing_api_routes`. Keep fixtures
  for named quirks. Check dynamic paths and provenance before deleting
  `tests/fixtures/near/confidential-unauthorized.json`. No literal consumer
  surfaced and `src/rotation/near.rs` synthesizes a 401 with redaction checks.
  Formatted paths still load the Blockrun and Claw402 snapshots.
- **Wallets.** Parameterize `tests/funding.rs` setup shared by
  `ambiguous_submission_never_repeats_and_api_success_cannot_fund_wallet`
  and `fixture`. Preserve the zero and one scanned-block inputs, process
  isolation, and submission counts. Reuse the bootstrap and recovery TOML in
  `tests/cli_contracts.rs` and fork setup in `treasury/lifecycle_tests/birthday.rs`.
  Keep damaged disclosure, distinct fork heights, scan failure, and reopen.
- **Unused admission input.** In `src/rotation/store.rs`, test-only
  `admit_for` forwards to `prepare_payment`, which discards its `ChainView`.
  Both callers are in `tests/support/store_integrity.rs`. Pass a selected
  candidate directly to `prepare_advisory_payment` and remove both wrappers
  and unused views. The test beginning `expired_admission_evidence` cannot
  exercise expiry through that input. Name it for what it checks after reopen.
  Keep payer identity, saved balance and height, job count, zero attempts,
  and the separate atomic journal tests that use `prepared_payment`.
  (Production Store evidence-verification bypass removal is separated into
  [W0](#w0-standalone-fix-for-store-evidence-verification) so `T2` stays
  test-only and Store edits are validated at `I3`.)
- **Qualification.** In `tests/live/runner` reuse `tests::manifest` in
  `cover_report.rs` and share the dependency setup in `registry_tests.rs`.
  Preserve separate provider and help-cache failures, tampering, and unattempted
  cases. In `presets.rs` share reviewed request checks for Arkham and AgentFund
  while keeping the independent request fixture, required and optional bodies,
  wire routes, and reserves. Share frozen collection, zero-budget authorization,
  and preparation in `tests/integration_preparation.rs`. Preserve lock release,
  exit codes, binding paths, and refusal to replay.
- **Build tests.** Keep the inventory permutations in
  `scripts/tests/test_default_targets.py`. Reduce overlapping invalid metadata
  rows in `test_makefile.py` only where the unit test covers them. Keep malformed
  JSON and an invalid inventory through Make, exact arguments, stage ordering,
  and proof that execution stops before running tests.

## R1. Remove impossible dispatch and obsolete diagnostics

- `src/cli.rs` flattens subcommands into `src/main.rs::Args`. Only `Serve`
  chooses HTTP. The inspection arm inside the HTTP branch of `run_standalone`
  cannot run through Clap. `run_deployment` returns a qualification snapshot
  before `load_deployment` can check that flag again. Remove both dead checks.
  Compute inspection intent once and carry the validated host policy where
  possible. Keep `standalone_spend_policy(&args, &env)?` before standalone
  inspection returns (`tests/cli_contracts.rs` requires invalid
  `X402_MAX_PRICE_USD` to fail before catalog I/O), and guard `args.transport`
  with an explicit enum or `match` so inspection refactoring cannot fall
  through to `listen.as_deref().unwrap()`. Check whether the redundant qualification-flag
  condition in `validate_meta_arguments` (`src/main.rs`) can be simplified
  without changing `--network-config` enforcement. Preserve early rejection
  before I/O, token validation at serving, inspection without signing, and
  parent EOF cancellation. Keep the hidden qualification flags used by
  `tests/live/runner/execution_session.rs`,
  `tests/live/runner/preparation_catalogs.rs` (`--qualification-snapshot`), and
  `wallet sync` in `src/wallet_cli.rs` (`--qualification-parent-stdin`).
- Retire `scripts/measure_startup_tor.py` (which still invokes top-level
  `--config` and `--catalog-only`, greps absent pricing and
  `request_concurrency` messages, and parses human-text `config check` stdout
  as JSON), its dedicated tests (`scripts/tests/test_startup_measurement.py`),
  and its [script entry](../../scripts/README.md). Preserve separate
  `qualify_tor.py` controls and past measurements.
- Retire orphaned `scripts/check_live_tor.py` and
  `scripts/tests/test_live_tor.py` (superseded by
  `tests/live/runner/tor/audit.rs`, unreferenced in `scripts/README.md`,
  `Makefile`, CI, or docs).
- Remove unused direct `Cargo.toml` dependencies `tokio-stream = "0.1"` and
  `bip0039 = { version = "0.14" }` (zero direct references in `src/`, `tests/`,
  `tools/`, `examples/`, or `build.rs`; both remain transitive in `Cargo.lock`)
  after verifying no macro or feature-unification side effect. Update
  [seed recovery](seed_based_wallet_recovery.md) to note that `bip0039` remains
  transitive via `zingolib` and will be added directly when seed recovery is
  implemented.
- Attempt replacing the pinned crates.io `rust-code-analysis = "=0.0.25"`
  dependency in `tools/complexity/Cargo.toml` with a pinned Git revision of
  `mozilla/rust-code-analysis` (for example,
  `50f61cd7b675beda39d006f40ef8d1cd5f53153b`, which uses `edition = "2024"`,
  `tree-sitter = "=0.27.2"`, and `tree-sitter-rust = "=0.24.2"`), **without
  adding any vendored repository or local checkout**. If the Git-pinned
  dev-only tool builds cleanly (distinguishing the initial dependency fetch
  from subsequent `--locked` and `CARGO_NET_OFFLINE=true` reproducible builds),
  passes all syntax probes in `tools/complexity/src/main.rs` natively
  (including C-string literals, `unsafe extern` blocks, and malformed-syntax
  rejection), matches before-and-after callable inventory, qualified names,
  classifications, and representative metric values on identical source bytes
  (checking `flatten()` at `scripts/complexity.py:45-72`, including the
  unit-space filter at `L69`, against upstream root-unit-space changes such as
  `4137dba70e54`, and updating `VERSION` in `scripts/complexity.py:16` and the
  `"version"` field in `tools/complexity/src/main.rs:239` to record the pinned
  Git revision alongside `0.0.25`), and integrates cleanly with
  [dependency audit](../../scripts/dependency_audit.py) (`L112`, where
  non-registry `git+` packages and path sub-crates require explicit `--source`
  mappings and revision checks), remove `c_string_compatibility`,
  `ForeignUnsafety` (`metrics_source`), and the `c_string_lines` and
  `unsafe_extern_lines` preprocessing plumbing from
  `tools/complexity/src/main.rs` and
  [complexity documentation](../../tests/COMPLEXITY.md). Otherwise (including
  if non-registry audit mappings add disproportionate maintenance cost) keep
  `0.0.25` and its small grammar adaptations without vendoring.
- Update [CLI usage](../usage/cli.md), [framework integration](../framework-integration.md),
  and test commands if they change. Keep documented inspection modes distinct.

## R2. Simplify unsigned transport choices

- All three `pub` `PaidClient` constructors in `src/payment.rs` (plus
  `pub(crate) fn unavailable`) and `for_relay` set `selection` to
  `Participating`. Only test code changes it. Use the existing participating
  HTTP constructor with the same identity, policy, deadline semantics, and
  destination checks. Remove the field, setter, and artificial
  `with_selection(Legacy)` relay case from `payment/best_effort_tests.rs`.
  Prove relay behavior directly through `discovery_relay/sequence.rs` and
  `payment/relay_retry_tests.rs`. Once `PaidClient.selection` retires,
  `NetworkContext::http_transport`, `HttpTransport::selection`, and
  `SelectionPolicy` have zero production callers outside `src/network.rs` and
  `src/network/acquisition.rs`; narrow all three together to `pub(crate)` and
  rename `SelectionPolicy::Legacy` to `SelectionPolicy::Fixed` (clarifying that
  it is the deterministic fixed-scope single-attempt transport used by
  `src/rotation/near.rs` and dev or live tools, not deprecated compatibility
  code). Also remove the zero-production-caller convenience wrappers
  `network::provider_discovery` (retargeting its single test caller in
  `src/http_cache/tests.rs` to `provider_url` and `http_policy`, or to
  `http_participating`) and `NetworkContext::http_public` (retargeting
  `tests/support/network_boundary.rs` to
  `http_policy(..., true, HttpPolicy::COMPATIBLE)` and external integration
  test `tests/network.rs` to `http_policy` with `public_only = true` and
  `HttpPolicy { allow_http1: true, allow_tls12: true }`). Update
  [network egress](../network-egress.md) (`SelectionPolicy::Fixed` vs.
  `Participating`).
- `src/network/acquisition.rs::Failure::status` ignores `_policy`.
  `remote_content` receives only `RemoteFailures` from production callers in
  `catalog.rs` and `discovery/coinbase.rs`. Remove `FallbackPolicy`, the
  relay-specific status argument in `payment.rs`, and the unused
  `FallbackPolicy::BlockingFailures` variable in `src/discovery_relay/document.rs`.
  Give those two consumers an explicit invalid-content failure constructor. Keep
  invalid runtime documents, local limits, and validation errors terminal.
  Remove duplicate policy rows in acquisition tests. Assert which failures retry
  an unsigned origin, allow a paid relay, honor `Retry-After`, or terminate
  without more I/O.
- Retain [network policy](../network-egress.md) and
  [retry semantics](../architecture.md#unsigned-x402-requests-and-post-retries).
  Test direct and Tor paths, fresh scopes, cancellation, slow progress, true
  stalls, and unrelated concurrent work. Never replay a signed request on
  uncertainty. Preserve independent insufficient-funds traversal and per-wallet
  challenge, signer, cap, and liability.

## A1. Adopt internal-only lib.rs and prune server and payment paths

`x402_treazury` is a standalone Rust executable with **no supported external
Rust library API** (`publish = false` in [Cargo.toml](../../Cargo.toml)).
`src/lib.rs` remains an internal crate shared by `src/main.rs`, in-repo
`[[example]]` tools (`live_integration`, `provider_updates`,
`provider_preflight`, `snapshot_spec`, `snapshot_agentutility`, `quote_near`,
and `diagnose_credit`), and `tests/`. Add a top-level `//!` doc comment in
`src/lib.rs` stating this internal-only boundary, and focus `A1` strictly on
removing dead or duplicate logic, locks, and parallel execution paths rather
than relocating working integration tests or maintaining `#[doc(hidden)]`
exports solely to shrink `pub` visibility. Review against
[review decisions](../development.md#review-decisions-and-unfinished-assessments).

- Retain `serve_http_with_signals` as the single HTTP loop and remove
  `server.rs::serve_http`, `force_signal`, optional signal state, the pending
  future, and late registration. Preserve the exact drain sequence
  (`log_http_shutdown`, `work.close`, `stop.cancel`, `cover.stop_ranges`, drain
  raced against second signal, and `cover.emit_summary` only on graceful drain,
  never on force). Exercise graceful drain, second-signal force, and broken
  connections over HTTP and stdio. Keep accepted work owned on disconnect.
- Retire redundant zero-production-caller loaders and wrappers where removal
  eliminates duplicated or divergent behavior without collapsing distinct
  contracts:
  - `catalog::load_json_discovery` unconditionally calls `document.commit().await`,
    unlike `load_json_discovery_bounded`, which returns an uncommitted
    `LoadedCatalog`; migrated callers (such as `src/http_cache/tests.rs`,
    `src/network/tls_retry_tests.rs`, and `tests/download_limits.rs`) must call
    `.commit().await` explicitly. Removing `load_json_discovery` leaves
    `catalog::load_json_discovery_with` (`src/catalog.rs:947`) with only
    `#[cfg(test)]` callers; retire it or mark it `#[cfg(test)]` in the same
    commit to avoid dead-code warnings.
  - `Deployment::load_for_serving` implicitly reads process `std::env::vars()`,
    unlike `load_for_serving_with_relay` and `load_for_serving_with_relay_and_network`,
    which take an explicit `BTreeMap`. Migrate callers off
    `Deployment::load_for_serving` (and remove `Deployment::load`,
    `Deployment::load_for_serving_with_relay`, `load_for_inspection`,
    `catalog::load_json`, and `http_app` only where explicit variants simplify
    production code rather than creating test churn).
  - Retire `discovery::Manager::replace_static` and
    `discovery_relay::Relay::fetch_when_ready` (zero external-crate callers;
    keep `replace_static_retiring` and `fetch_when_ready_bounded` `pub(crate)`).
    Preserve preflight tools and revision-checked publication.
  - Keep `McpResponse::mcp_json` in `src/mcp_wire.rs` (or move to dual-included
    test support only if it simplifies `mcp_wire.rs`), and keep bounded JSON
    and SSE decoding via `response_json` for
    `tests/live/runner/execution_mcp.rs`.
- Remove genuinely unused code and narrow trivial zero-external-crate items
  without relocating integration tests:
  - Remove unused `cover::range::download` (zero callers anywhere) and inline
    trivial `limits::response_default()` and `limits::help_default()` at their
    two callers in `src/discovery/mod.rs`.
  - Narrow trivial zero-external-crate items directly to `pub(crate)` or
    `#[cfg(test)]` only when no retained `pub fn` signature or `pub` struct
    field exposes them (coordinate callers and re-exports in the same commit,
    or keep them `pub` under the internal-only `src/lib.rs` policy):
    `discovery::Manager::find_tool`, `NormalizedPrice::payment_requirements`,
    `AdvertisedPricing::{external_description, source}`, and
    `Server::invoke_output` (called by `Server::invoke` and `src/discovery/`
    unit tests asserting `ToolOutput.payment_may_have_occurred`). Keep
    `cover::runtime::{Call, Session}` `pub` unless their owning public
    interfaces (`OwnerState.session` at `src/cover/registry.rs:48` and
    `Engine::begin` at `src/cover/runtime.rs:119`) narrow together (`Call`
    stays actively used inside `src/payment.rs` and `src/rotation/manager.rs`).
  - **Skip pure visibility-churn relocations:** Keep `Server::invoke`,
    `BoundTool.refresh` and `catalog_refresh` (constructed via struct literal
    in `tests/support/draining.rs` for `tests/managed.rs`),
    `pub mod supervision`, `src/cover/mod.rs` submodules, and
    `network::{local_control, qualification_probe, QualificationProbes, install_http_scope_observer}`
    accessible to `src/main.rs`, `tests/`, and `live_integration` under the
    internal-only `src/lib.rs` policy instead of moving integration tests into
    `src/` or maintaining `#[doc(hidden)]` exports.
- Retire `PaidClient::replace_payer`: switch to immutable shared `Arc<Payer>`
  ownership, remove static payer lock handling and relay copies made to freeze
  selection, port all six test files (`src/catalog_state/help_tests.rs`,
  `src/discovery/import_read_tests.rs`,
  `src/discovery/publication_read_tests.rs`, `src/payment/header_tests.rs`,
  `src/payment/relay_tests.rs`, and `tests/payments.rs`) to distinct clients
  using one shared manager with distinct payer identities and aliases of the
  same payer (so shared caches and admission races stay exercised rather than
  passing vacuously on independent managers) without losing
  `Authority::Static` isolation or mid-flight cancellation coverage, and update
  [openapi_authentication.md](openapi_authentication.md) to replace the client
  or listener rather than mutating a static signer in place.
- Retire `ManagedPool`'s alternate direct-payment entry (`candidate`, `pay`,
  `pay_with_cover`, `drain_direct_payments`, `direct_work`,
  `pub struct ManagedResponse`, and `payment::diagnostics::finish_response`),
  and retire or mark `#[cfg(test)]` `Store::payment_candidate`
  (`src/rotation/store.rs:1890`, which has only test callers once
  `ManagedPool::candidate` is removed) in the same commit, after porting
  `tests/managed.rs`, cancellation tests, and the six additional
  unit-test modules (`rotation/manager/{admission_tests,io_failure_tests,ownership_tests}.rs`,
  `payment/best_effort_tests/signer_tests.rs`, `payment/bootstrap_tests.rs`,
  and `deployment/deferred/managed_refresh_tests.rs`). Because
  `pub(crate) ManagedPool::pay_with_cover_observed` sits below HTTPS
  validation, cancellation ownership, and challenge-body handling, port
  external integration tests (`tests/managed.rs`) and all cleartext and
  cancellation regressions through `PaidClient` (`execute` and
  `execute_response`), using `pay_with_cover_observed` only for internal
  `src/` unit tests targeting manager admission below `PaidClient`, preserving
  `test_admission_hook` cancellation, drain, and journal coverage.

**I1 exit criteria (`I1a` and `I1b`, `T0` through `A1`):** Binary, tools, and tests compile,
executed test counts reconcile (zero silent false passes), `make check-static`
and `make check-clippy check-compat` pass alongside focused `I1` integration
targets, CogC and CycC review completes for `R2` and `A1`, and transport,
shutdown, cancellation, and payer isolation hold. Document the internal-only
`src/lib.rs` policy (no supported external Rust library API) across
`src/lib.rs`, [AGENTS.md](../../AGENTS.md) (opening description),
[architecture](../architecture.md) (including line 189 `"library helpers"`),
[development](../development.md#review-decisions-and-unfinished-assessments)
(and [application configuration](../development.md#application-configuration)),
and [network egress](../network-egress.md) (`SelectionPolicy` and `"embedder"`
wording).

## P0. Standalone fix for source refresh scope

`src/discovery/mod.rs` checks empty `Candidate.targets`, `Visibility::Server`,
and matching record ownership during registry restoration (`L276`), but CLI
refresh (`Maintenance::Refresh`, `L1508`) omits the empty `Candidate.targets`
check before fetching a remote document, loading payment authority, invoking a
paid relay, and clearing `disabled`. Fix this pre-existing defect in its own
standalone `fix(...)` commit before `P1`, aligned with
[review](../workflows/review.md#per-commit-and-fixup-tracking).

- Share the saved-scope validation helper before refresh performs any I/O.
- Add a failing-without-fix regression asserting zero origin requests, zero
  relay requests, zero payment activity, and zero registry mutations for an
  invalid saved scope. Preserve offline inspection and removal.

## P1. Normalize pricing once

1. At the baseline, 23 provider TOMLs use `pricing_key`. Convert bundled
   declarations to `[pricing]` with `source = "catalog"`, `format = "payment-info"`,
   the original `key`, no unit override, and `usd_as_usdc = false`. These are
   the semantics of `PricingConfig::legacy` in `src/pricing/advertised.rs`.
   Update `src/discovery/import.rs` (default remote import `pricing_key`) and
   `tests/live/provider_preflight.rs` (project only the catalog key via
   `cfg.pricing.as_ref().and_then(|pricing| pricing.catalog_key())`, matching
   `tools/providers/update_compare.rs:407`, because `PricingConfig` cannot be
   named through the private `pricing` module from the example crate and
   serializing the full `PricingConfig` would persist external pricing URLs).
   Compare effective prices, hints,
   descriptions, and inspection output offline. Keep nonstandard keys and
   implicit pricing for non-path catalogs (rename or retain the helper
   constructor used by `src/catalog.rs` for digest-catalog `"pricing"`
   fallback).
2. **One-time pre-release clean break and future-proofing for `source_registry_file`:**
   Remove `Config.pricing_key`, dual merging in `src/config.rs`, and
   `Config::effective_pricing` (keeping explicit `pricing.validate()?` calls in
   `src/config.rs`, `src/catalog.rs`, and `src/discovery/mod.rs`
   `Record::prepare_pricing` where `effective_pricing()?` previously triggered
   validation) after converting examples and documenting the pre-release
   migration for developer configurations. Do not add a new JSON normalizer
   for pre-release `pricing_key`:
   - **HTTP cache and qualification pins:** Removing `pricing_key` (even when
     `null`) changes `http_cache::configuration_revision`
     (`src/http_cache.rs:1034`); revision mismatches delete cached entries and
     observed prices (`src/http_cache.rs:541`), and reacquisition can require
     Tor availability or a configured paid relay. Document and test cold-start
     reacquisition using previously warmed direct and relay caches. Wallet
     state in `state.sqlite` does not include `Config`. Qualification
     snapshots (`src/deployment.rs:877`) and
     persisted pins (`tests/live/runner/registry.rs:608`) do embed provider
     settings and enforce exact configuration equality
     (`tests/live/runner/tor/session.rs:138`), so preserve historical pins and
     reports unchanged and require fresh reviewed preparation when config
     equality changes.
   - **Pre-release `source_registry_file` blast radius and rationale:**
     `Store::load` (`src/discovery/store.rs:111`) deserializes all saved
     sources from one JSON snapshot, and `Candidate` writes retired fields even
     for generic registrations. Moving an incompatible pre-release registry
     file (for example `agent-sources.sqlite` or `toolbox-sources.sqlite`)
     aside therefore takes unrelated generic entries in that same file out of
     service until re-registered or repaired from the archived snapshot. This
     one-time pre-release clean break is justified without adding a historical
     decoder or offline converter because zero released or non-developer users
     exist, `source_registry_file` holds no wallet keys or financial
     liabilities, `.old` archiving preserves the full SQLite JSON snapshot, and
     the three future-proofing measures across `P1` and `P2` (the pinned-default
     persisted DTO and mixed-registry vectors below, plus minimal `Candidate`
     and `Selection` serialization with per-record `sources inspect` isolation
     in `P2`) prevent repeating this break after v1.0. Keep the runtime
     fail-closed (never auto-deleting or mutating an incompatible registry); in
     migration guidance, instruct developers while the server is stopped to
     move the registry file together with its SQLite sidecars (`-wal`, `-shm`,
     `-journal`, and `.owner.lock`) either into an `.old/` directory or with
     `.old` placed before each sidecar suffix
     (`<db>.old`, `<db>.old-wal`, `<db>.old-shm`, `<db>.old-journal`,
     `<db>.old.owner.lock`), leaving zero stale sidecars at the original path
     so `sqlite3` still pairs WAL and journal files when an operator or agent
     inspects or repairs `SELECT json FROM snapshot WHERE id=1`. Store backups
     of untracked `.local.toml` files in ignored private storage (such as
     `state/` or `*.backup.local.toml`), not `*.local.toml.old`, because
     `.gitignore` ignores `/examples/*.local.toml` and
     `/examples/**/*.local.toml` without `.old`.
   - No `provider_updates` `capture.json` files are tracked in Git; developers
     archive any existing local capture directories (such as renaming them
     `.old`) rather than deleting them before generating fresh local captures.
     Also remove the obsolete `#[serde(default)]` fallback on `Provider.pricing`
     in `tools/providers/provider_updates.rs` and the inline missing-`pricing`
     block inside `replay_packets_keep_failed_siblings_and_are_deterministic`
     in `tools/providers/update_compare.rs` (preserving its failed-sibling and
     deterministic-packet assertions).
   - **Prevent future `source_registry_file` breakage after release:** Because
     `AcceptedProvider` in `src/discovery/curated.rs` currently embeds raw
     `catalog::Config` (with `deny_unknown_fields`, optional fields lacking
     `skip_serializing_if`, and nested `deny_unknown_fields` structs such as
     `PricingConfig`, `CreditPricing`, `ImageLimits`, and `ResponseMapping`),
     removing any future TOML field breaks saved dynamic registries. Keep
     `AcceptedProvider.settings: Config` in memory (narrowing `AcceptedProvider`
     to `pub(crate)` only if no retained `pub fn` signature exposes it) while
     isolating SQLite JSON persistence behind a private
     `#[serde(default, deny_unknown_fields)]` persisted DTO under the existing
     `discovery::FORMAT == 1` and `PRAGMA user_version = 1` gates. Pin the
     persisted DTO's deserialization defaults and `skip_serializing_if`
     omission predicates to the **same explicit versioned v1 constants** (not
     live runtime defaults such as `ImageLimits::is_default` at
     `src/output.rs:26`), including nested `ImageLimits` and pricing fields, so
     future runtime default changes cannot silently omit and reinterpret saved
     settings. Skip unset `Option`, empty `Vec`, default `bool` values, default
     `CacheLifetime`, empty JSON object `{}` `overrides` (restoring `json!({})`
     on deserialize, never `Value::Null`), and v1-default byte-limit and image
     fields on serialization (preserving `reliability_note` and
     `response_mappings` omission and keeping nested persisted pricing fields
     compatible with future `custom-pricing-adapters.md` changes), and
     coordinate with [discovery](discovery_improvements.md) so canonical
     `recommended_tools` advice is preserved when needed even while
     `use_recommended_tools` stays `false`. Also skip serializing the retiring
     default `Candidate` fields (`base_url: None`, empty `targets`, and default
     `visibility`) in `P1` (and never overwrite an existing `.old` archive
     destination, suffixing or refusing instead) so `P1` and `P2` cause at most
     one pre-release registry migration and `P1`'s v1 compatibility vector
     survives `P2` unchanged. Commit persisted-DTO round-trip tests (including
     a regression proving a value differing from the persisted v1 default
     survives serialization even if it matches a different hypothetical runtime
     default) and mixed-registry v1 compatibility vector tests (covering
     curated, generic, disabled, and removed records, omitted defaults, strict
     unknown-field rejection, identities, revisions, ownership, selectors, and
     `sources inspect` and restore) in `P1`.
   - Translate `X402_MCP_GENERIC_PRICING_KEY` at the standalone boundary in
     `src/main.rs` into validated `PricingConfig` via an accessible validated
     constructor or setter on `Config` or `PricingConfig` (note this changes
     empty or whitespace env values from an unvalidated key matching no
     operation field to an explicit validation error; update
     `src/catalog_refresh.rs` and unit tests if `PricingConfig::legacy` is
     renamed or removed). Keep env precedence, note that `config show` reads
     TOML directly and drops `"pricing_key"` from JSON output, and reject
     ambiguous active input.
3. The baseline has 122 lines matching
   `^pricing_description = "Cost: .*\[spec` under `providers`. These are review
   candidates. Compare complete tariffs before removing any prices, including
   `providers/horizonpulse.toml` (handwritten terms) and
   `providers/readfetch.toml` (10 lines with no `[pricing]` or `pricing_key`).
   Remove copied fragments only where the generated text carries the same
   amount, currency, unit, conditions, and provenance. Then simplify
   `legacy_listing` (owned in `src/pricing/advertised.rs` and consumed in
   `src/catalog/presentation.rs`), `after_legacy_listed_price`, and old offer
   matching where no supported inputs need them. Explicitly scope
   `DescriptionRendering::operation` in `src/catalog/presentation.rs`
   (upstream OpenAPI `"Cost: "` stripping tested in
   `src/catalog/description_tests.rs`). Preserve external `pricingMode`,
   samples, and distinct vendor notes.
4. Replace obsolete alias rows in `tests/config.rs`, catalog presentation and
   pricing tests (`src/catalog/{advertised_tests,description_tests,recommendation_tests}.rs`),
   `tools/providers/update_compare.rs` (`Config { pricing_key: ... }`),
   and remaining test callers (`tests/deployment.rs`,
   `tests/cli_contracts/pricing_inspection.rs`, `tests/catalog/credit_pricing.rs`,
   `tests/provider_catalogs.rs`, `tests/deployment/startup_benchmark.rs`,
   `src/deployment/deferred.rs`, `src/payment/hint_tests.rs`, and
   `src/main_tests.rs`) with typed inheritance, rejected `pricing_key` TOML
   input, and distinct amount, unit, and currency cases.

## P2. Simplify names only where bindings survive

**Highest risk.** An excluded old name can become another source's callable
tool. A shorter generated name can also change which listener and payer a rule
selects. Keep today's reservations only if neither the initial simplification
nor a safe adjusted alternative passes the comparison below.

- Trace `selected_operation_base`, `name_selected_operations`,
  `OperationName.legacy`, `ToolSpec.legacy_name`, `ToolSpec::matches_selector`,
  `catalog::matches_name`, `catalog::LegacyBinding`, `original_bindings`, and
  `CatalogBuild.legacy_bindings` from `src/catalog.rs` and
  `catalog/contracts.rs` through `deployment/startup.rs`,
  `deployment/routing.rs`, listener assembly in `deployment.rs`,
  `selection_diagnostics.rs`, `discovery/curated.rs`, and
  `src/discovery/import.rs` (`matches` for `exclude_tools` on restored dynamic
  sources). Today the compiler reserves uncollapsed names, even for some
  filtered tools. Only the published name is callable.
- Compare old and proposed inventories by source, method, path, published name,
  listener, and resolved wallet. Zero checked-in local provider JSONs under
  `providers/` exercise adjacent-segment collapsing (existing collapsed names
  such as LoneStar and OpenWebNinja live in remote specs), so compare against
  frozen remote-provider snapshots in addition to local providers. Include
  help tools, method collisions, numeric collisions, exact and wildcard
  filters, exclusions, `recommended_tools`, `send_tools`, overrides, deferred
  refresh, restored sources, and pinned requests. Exercise missing and newly
  arriving operations, plus synthetic regressions for `/a/a/b` vs. `/a/b`
  renumbering and `/help/help` vs. `{prefix}_help` collision fallback (which
  must not turn into a fatal duplicate-name error). Require no newly callable
  excluded operation, ambiguous binding, or silent reassignment. Migrate
  callers and selectors together. If an initial single-pass replacement fails
  these checks, first explore ordering, help-reservation, or selector-migration
  adjustments that satisfy every criterion without weakening safety; retain the
  dual-name check only if old configurations still cannot be distinguished
  safely. Otherwise use one collision pass and remove the parallel binding
  list. Keep POST preference before naming.
- `src/catalog/overrides.rs` accepts `NAME_body` for notes. StableTravel's
  `ident_body` names a different field from path `ident`. Prefer keeping this
  small resolver unless a supported unambiguous body target replaces it.
  Preserve exact-match precedence, conflict diagnostics, patches, and selected
  schema paths in provider comparison.
- `src/discovery/mod.rs` creates server-local candidates with empty
  `Candidate.targets` (distinct from active `Record.targets`, which owns
  `[owner]` membership and `sources inspect` output), default selection, and no
  base override. `discovery/import.rs` and persisted records still carry these
  fields and multiple `Visibility` variants, and `src/discovery/mod.rs`
  re-exports `Candidate`, `Lifetime`, `Selection`, and `Visibility` under
  `pub mod discovery` (narrow them to `pub(crate)`, as they have zero
  external-crate callers). Retire dead `Candidate` fields cleanly under the
  single pre-release break coordinated with `P1` (keeping `P1`'s v1
  compatibility vector intact because `P1` already omits retiring default
  `Candidate` fields) and omit empty and default fields on `Candidate` and
  `Selection` so generic registrations store only minimal active fields.
  Because missing `Candidate.lifetime` deserializes as `Lifetime::Process`
  (`src/discovery/import.rs:52`), a restored record with missing `lifetime` can
  be dropped from disk during a sibling registration or refresh
  (`src/discovery/mod.rs:1158` and the identical save filter at
  `src/discovery/refresh.rs:154`); derive persistence from the on-disk registry
  or reject non-`Persistent` lifetimes loaded from disk across both save paths,
  and add a save, sibling-registration, and reopen regression. Isolate
  per-record decoding in `sources inspect` (using existing per-record
  `Record.format`) so one incompatible record cannot hide unrelated
  registrations during inspection or repair. Keep filter semantics and reject
  foreign scope. Preserve disabled records, tombstones, revision checks, and
  inspection and removal without fetching. Never drop a selector or widen
  registration authority by defaulting a missing field. If a pre-release
  `source_registry_file` carries retired `Candidate` fields or uncollapsed
  `exclude_tools` selectors, use the same stopped-state non-overwriting `.old`
  move (with SQLite sidecars) from `P1` so an operator or agent can inspect or
  repair it, and keep backups of untracked `.local.toml` files in ignored
  private storage (such as `state/` or `*.backup.local.toml`) rather than
  `*.local.toml.old`.

**I2 exit criteria (`I2a` and `I2b`, `P0` through `P2`):** `make check-clippy`, `make check-static`,
and focused `I2` integration targets pass, `P0` source-refresh scope validation
fails closed before I/O, offline pricing and naming comparisons cover both
local providers and frozen remote-provider snapshots plus synthetic collision
regressions, cold-start direct and relay cache reacquisition tests pass, and
the mixed-registry persisted `source_registry_file` DTO compatibility vectors
pass. Update [configuration](../configuration.md),
[configuration usage](../usage/configuration.md),
[agent sources](../agent-sources.md),
[provider policy](../../providers/README.md#provider-policy),
[caveats](../../providers/CAVEATS.md), [maintenance](../provider-updates.md),
and [examples](../../examples/README.md) with the owning changes.

## W0. Standalone fix for Store evidence verification

`src/rotation/store.rs` enables the certificate count check in
`validate_chain_balances` only under `#[cfg(not(test))]` (omitting it in
unit-test builds) and retains a `#[cfg(test)]` unsigned readiness branch in
`publish_chain_balances` using the allocation target. In production,
`prepare_scoped_evidence` (`src/rotation/store/evidence.rs:978`) already checks
resolution-certificate key membership and identity before
`validate_chain_balances`'s count check (`src/rotation/store.rs:2416`),
establishing key equality; the bypass is strictly the unit-build
`#[cfg(not(test))]` and `#[cfg(test)]` divergence. Fix this pre-existing
test-boundary rule violation
([review](../workflows/review.md#review-method-and-findings)) in its own
standalone `fix(...)` commit before `W1` so production Store edits are
validated at `I3`.

- Audit callers across `store/group_health.rs`, `store/qualification.rs`,
  `store/evidence/{preparation_tests,reorg_tests,retirement_tests}.rs`,
  and `manager/admission_tests.rs`. Because `tests/support/rpc_evidence.rs`
  imports `x402_treazury::...`, `src/` unit tests need either crate-path
  parameterization (as in `capacity.rs`) or an inline local Base RPC fixture
  (as in `src/rotation/store/evidence.rs`). Keep role-only setup outside
  publication, and preserve intentional conflict recovery in
  `src/rotation/store/evidence/preparation_tests.rs:241`.
- Enforce identical certificate validation in both builds, tighten
  `apply_chain_resolutions` to require
  `view.resolution_certificates.get(id).context(...)?` directly, remove the
  `#[cfg(test)]` unsigned branch and its `target` column from both
  `apply_chain_view` queries, and add failing-without-fix regressions scoped
  to the unit-build bypass proving unsigned views cannot mutate balances,
  claims, roles, or resolutions.

## W1. Remove refusal-only shielding interfaces

`src/wallet_cli.rs` parses hidden `Action::ShieldRefunds` only to reject it
via `require_supported_action`. `Treasury::shield_refund` in
`src/treasury/refunds.rs` always fails (and its `PreparedTransaction` import
becomes unused once removed). Remove both and let Clap reject the unknown
command. Keep `recover-expired`, `recover-unprepared`, and supervised sync.
These have callers. Preserve the
[Ironwood-only policy](../zingo-integration.md#ironwood-only-policy).

- Replace the parse expectation in `wallet_cli/resolution_tests.rs` and remove
  the obsolete flag row in `tests/cli_contracts.rs`. In `tests/treasury_sync.rs`
  remove the Rust stub loop and replace the custom error message assertion
  with an executable check for rejection by Clap. Assert no RPC, new journal,
  changed snapshot, or pending work after reopen. Keep refund-address checks.
- Retire the stub loop in `treasury/lifecycle_tests/shielding.rs` (note whether
  to rename the file once only Ironwood native-send and cancellation tests
  remain) and the repeated `refunds_run` calls in `treasury/regtest.rs` (which
  also retire the mismatched error-string assertion at `regtest.rs:536`). The
  standalone `transparent_refund_shielding_is_unsupported` exercises an
  offline rejection. Update `scripts/coverage.sh`,
  [regtest selections](../../tests/REGTEST.md),
  [lifecycle](../../tests/LIFECYCLE.md), and
  [coverage](../../tests/COVERAGE.md) atomically. Keep consensus, expiry,
  reorg, Tor, and CLI recovery cases that exercise other paths.
- In `treasury/lifecycle_tests/refund_addresses.rs` move mixed, TEX, and
  malformed receiver cases that only reach the stub to the refund binding and
  preparation code that validates saved receivers via `require_shielded_refund`
  (`Treasury::refund_address`, `Store::require_funding_source_binding`,
  `Store::require_supported_source`, and `Store::saved_funding_refund_address`).
  Assert unchanged saved inputs, no transparent queries, and no unsupported
  spending or proving. Update [wallet administration](../wallet-cli.md),
  [CLI usage](../usage/cli.md), [rotation](../wallet-rotation.md), and
  [Zingo integration](../zingo-integration.md) where `shield-refunds` or
  transparent balance output changes.
- Remove `SnapshotBalances::confirmed_transparent` and `pending_transparent`
  (`src/treasury/balances.rs`, `src/wallet_cli/output.rs`,
  `src/wallet_cli/output/tests.rs`, `tests/treasury_sync.rs`, and the
  `zcash-testutils` assertion in
  `src/treasury/lifecycle_tests/refund_addresses.rs`), which are always `None`
  in production yet print two permanent `"unknown"` lines in `wallet status`,
  while preserving generic shielded balance fields (`confirmed_shielded`,
  `pending_shielded`, `spendable_shielded`).

## W2. Narrow financial interfaces

Audit in-repo consumers under the internal-only `src/lib.rs` policy and
[review decisions](../development.md#review-decisions-and-unfinished-assessments).
Keep lower-level entry points when they exercise a distinct supported contract.
Prefer exposing the checked operation over retaining a second test-only way to
mutate production state.

- Remove `rotation/transaction.rs::SubmissionOutcome::Rejected` (zero in-tree
  producers; `treasury/submission.rs` returns `Accepted` or `Unknown`) so
  ambiguous submission stays strictly uncertain. Fold `TransactionPreparer`
  into its sole implementation on `Treasury`. Keep `TransactionSubmission` for
  preflight, submit, and lookup behavior and fault injection.
- `BroadcastTransaction::request` (`Store::request_broadcast`) enforces
  `superseded_funding_sources(id, "")?.is_empty()` on first attempt, whereas
  `pub(crate) fn request_checked` (`Store::request_broadcast_checked`) omits
  that check only because `Treasury::submit_prepared` runs canonical
  superseded-source verification first. Do not collapse them in a way that lets
  unchecked callers bypass superseded-source checks or breaks verified
  replacements; keep the guard boundary explicit (including caller
  `src/rotation/store/scheduling_tests.rs`). For `GrpcSubmission::submit`,
  `tests/funding/submission.rs` currently relies on the fallback preflight after
  consuming `self.ready`; if fallback preflight is removed, migrate
  `tests/funding/submission.rs` to call `preflight` before each `submit` and fail
  closed (`SubmissionOutcome::Unknown`, zero broadcasts) when `ready` is
  absent. Keep durable single-use intent, original transaction bytes and
  identity, checks after awaits, superseded-source reconciliation, and native
  sends with no provider deadline. Verify cancellation after intent and restart
  before any retry.
- In `rotation/store/funding.rs` compare `select_quote_terms` with
  `select_quote_terms_for_attempt`, `save_funding_quote` and
  `save_funding_quote_with_target` with `save_funding_quote_for_operation`,
  and `mark_funding_timeout` with `mark_funding_operation_timeout`. Migrate
  fixture callers to explicit attempts. Remove optional operation branches
  only after proving stale operations cannot mutate a successor. Note that
  `defer_unstarted_preparation`, `defer_unstarted_preparation_for_operation`,
  `defer_funding`, `defer_funding_result`, `funding_source_ready`, and
  `destination_requirement` all have zero production callers (production uses
  `record_funding_observation_health` and `record_funding_diagnostic`); audit
  them with the same rule. Preserve CLI recovery and scheduler health
  reporting, including `next_poll`.
- Check `reserve_direct`, `save_direct_status`, `save_native_status`, and
  `direct_source_status` in `rotation/store/direct_swap.rs` and its send
  module against their checked callers (keep `reserve_native`, which has a
  production caller in `src/direct_swap/receive.rs`). Trace the three-tier
  `FundingObservations` credit chain (`credit_observation_until`,
  `credit_observation`, and `credit`), `status_observation` to `status`, and
  `FundingBackend::recover_with_policy` to `recover` (plus `#[cfg(test)]`
  `quote` and `status`). Preserve production `Observations::credit_observation_until`
  behavior, which checks balances even when `preparing == true` (unlike the
  trait default that returns early), so late credit arriving before preparation
  is detected. If only fixture backends need adapters, simplify them locally.
  Keep distinct preparation, observation, cancellation, and recovery.
- Retire duplicate `Store` and `Treasury` production paths without relocating
  integration tests solely for visibility:
  - Remove `Store::reconcile_pool` (eliminating the `complete = true` SQL
    branch in `apply_chain_view`) by exposing `Store::publish_scoped_evidence`
    as `pub` for external `tests/` callers under the internal-only `src/lib.rs`
    policy (matching `reconcile_pool`'s `retiring = false` contract, or routing
    pool-backed tests through `ManagedPool::reconcile()`), and reconcile the
    `complete = true` partial-view rejection tests in
    `src/rotation/store/qualification.rs`,
    `src/rotation/store/evidence/preparation_tests.rs` (including
    `scoped_publication_leaves_sibling_untouched_and_complete_requires_it` and
    its `for scoped in [true, false]` loops),
    `src/rotation/store/evidence/retirement_tests.rs`, and `tests/rotation.rs`.
    Narrow zero-external-caller `Store::save_sync_status` to
    `pub(crate)`, and keep or remove the existing `#[cfg(test)] pub(crate)`
    `Store::payment_chain_query` helper.
  - Under the internal-only `src/lib.rs` policy, do not relocate integration
    tests out of `tests/` solely to hide `Store::{chain_query, prepare, disable_pool}`
    or `Treasury::{ensure_capacity_group, allocate_capacity_kind}` (retire
    `Treasury`'s forwarding wrappers only if `tests/support/capacity.rs`
    simplifies cleanly using `Store::open` and `declare_and_allocate!` before
    opening `Treasury`, without moving unrelated integration tests).
- Remove `ChainQuery.anchor` in `rotation/base.rs` (always empty in Store
  queries, yet participates in `base/shared.rs::Key` equality) and remove the
  redundant synthetic pool anchor pass in `tests/funding/base.rs`. Verify coalescing
  only for equivalent wallet captures and endpoints. Preserve `ChainView` and
  resolution anchors, reorg checks, and independent progress for changed
  captures. Update [architecture](../architecture.md),
  [development](../development.md#review-decisions-and-unfinished-assessments),
  and [rotation](../wallet-rotation.md) as duplicate financial interfaces
  retire.

## W3. Keep one Store initialization path and isolate older records

**Initialization consolidation.** `Store::create_with_network` and
`open_with_network` repeat runtime fields and seven initialization calls in
`src/rotation/store.rs`. Six of those initializers overlap `schema.sql`:
`evidence::initialize_runtime` (`payment_resolution_history`,
`resolution_history_attempt`), `source_reconciliation::initialize`,
`preparation::initialize`, `bootstrap_demand::initialize`,
`scheduling::initialize` (`outgoing_pending`), and `direct_swap::initialize`;
`reserve_replacement::initialize` owns `reserve_releases`. Share construction
and ordered setup. Because `scheduling::initialize` creates
`VIEW funding_delivery_candidates` referencing `reserve_releases`, initialize
`reserve_releases` before `scheduling::initialize`. Keep additive
`IF NOT EXISTS` initializers as the single upgrade owner rather than dropping
them in favor of `schema.sql`, authenticate the encryption key against the
read-only `preflight::snapshot` (`src/rotation/store/preflight.rs:13`) before
opening `state.sqlite` with `OPEN_READ_WRITE` (`src/rotation/store.rs:513`, so
wrong-key rejection never triggers SQLite WAL recovery or mutates the database
or its journals), preserve read-only `has_table` inspection guards, and keep
`SCHEMA` tests (`codec_compatibility_tests.rs`) intact. Preserve locks,
temporary evidence generations, transaction and sync ordering, and reopen
reconciliation.

**Keep compatible reads.** The [database contract](../wallet-cli.md#database-schema-and-upgrade-compatibility)
accepts Store schema 23 and wallet format 45. Several layouts exist within
schema 23. No schema bump, reset, dropped column, or automatic conversion is
included. Test fresh creation, missing extensions, interrupted setup (between
`SCHEMA` commit and extension initializers), read-only inspection, wrong-key
rejection with nonempty WAL and rollback journals verifying byte-for-byte
preservation, backup and restore, repeated writable open, and wrong versions
without modifying source files on rejection.

| Location | Evidence and disposition |
| --- | --- |
| `store/scheduling.rs` | `facts_layout_installed` distinguishes the old scheduling layout. Keep one-time `LEGACY_UNCREDITED` handling and index and view replacement. Use current layouts for unrelated tests and keep focused migration fixtures. |
| `store/schema.sql`, `funding.rs`, and `evidence.rs` | The two funding phase columns still require `deprecated` writes. Treat old `payment_anchors`, `funding_progress.turn`, `funding_progress.attempts` (always `0` in production; only incremented by test-only `defer_funding_result`), `wallets.unresolved_exposure` (production computes exposure from `payment_attempts`), and unused readiness hash, height, latest hash, endpoint, and checkpoint fields as physical cleanup candidates only for a separately justified compatible format change. Audit and remove the test-only `#[cfg(test)]` `evidence::add_exposure` Rust helper independently of schema format changes. |
| `store/funding.rs`, `store/evidence/recovery.rs`, and `reporting.rs` | `readiness_capacity` is written only at `store/funding.rs:267` with zero production readers; verify before dropping the write. `readiness_support` still affects dispute handling and `readiness_disputed` is reported. Keep `readiness_requirement`, `readiness_operation`, claim generations, and settlement history. |
| `store/evidence/recovery.rs::recover_derived_evidence` | Keep recovery of old `evidence_repair` flags and damaged checkpoint or debit data from original authorizations. Preserve history and invalidate stale captures without payment replay. |
| `store/funding.rs` | Keep the closure test for archives missing a `funding_quote_refreshes` marker. In `recovery_eligibility_uses_bound_closure_not_mutable_diagnostics`, remove the repeated operation ID assertion after the same failed close. Keep diagnostic variations and reopen checks. |
| `store/direct_swap.rs` and `store.rs` | An absent route defaults to NEAR. `legacy_receive_success` derives earlier success from saved status during mutation and observation; keep lazy normalization behind one shared helper (payloads are AEAD-encrypted and read-only opens cannot rewrite rows). Retain disclosure vetoes, completion evidence, missing-table inspection, and old `SyncObservation` fields that may be absent. Never invent a later scan, repeat a quote, or discard refund work. Drop `PoolBalances::{orchard, sapling}` while keeping the minimal `PoolBalances` container (`#[derive(Default)]`, `#[serde(default)]`, `#[serde(skip_serializing_if = "Option::is_none")]`, `pub ironwood: Option<u64>`, without `deny_unknown_fields`) so saved `SyncObservation` rows remain readable and a future post-quantum Ironwood successor pool can add an optional field without changing `SyncObservation`; add a regression test (updating `tests/treasury_sync.rs`) deserializing legacy `SyncObservation` JSON containing `"orchard": null, "sapling": null`. |
| `store/funding.rs::quote_amounts`, `rotation/near.rs`, and `direct_swap/route.rs` | Preserve accepted mode-less output quotes, optional `quoteWaitingTimeMs` in historical requests, exact-input sizing evidence, deadline normalization, and refund bindings. Separate old decoding from new acceptance only where tests demonstrate equivalence. |
| `rotation/assignment.rs` and `wallet_cli/preview.rs` | `initial_inventory_target_*` carries the nominal lower bound. Keep it with the maximum fields. Pool and payment generation metadata still supports qualification and restart comparisons. |

Use [wallet rules](../wallet-rotation.md#best-effort-wallet-rules),
[observation](../wallet-rotation.md#wallet-observation-policy),
[reconciliation](../wallet-rotation.md#recovery-and-reconciliation-policy),
and [direct swaps](../configuration.md#direct-swap-control) for acceptance.
Keep v1 authenticated record bindings and independent codec vectors. Update
[wallet administration](../wallet-cli.md) and [rotation](../wallet-rotation.md)
if `wallet status --json` fields (`PoolBalances`) or Store behavior change.

## Q0. Standalone fix for lifecycle timeout projection

`LifecycleJob` (`src/rotation/store/qualification.rs:136`) marks `timed_out`
with `#[serde(skip)]`, while `src/qualification/lifecycle.rs:272` (`pending()`,
used for service-overlap evidence at `L363`) checks `job["timed_out"] != true`.
Because `timed_out` is omitted from serialized Store output and `!= true`
accepts missing, null, and malformed values, both new timed-out refills and
previously captured snapshots lacking `timed_out` can falsely contribute to
qualification service-overlap evidence. Fix this pre-existing defect in its own
standalone `fix(...)` commit before `Q1` and `Q`, aligned with
[review](../workflows/review.md#per-commit-and-fixup-tracking): serialize
`timed_out` on `LifecycleJob`, require explicit `job["timed_out"] == false`
in `pending()` (so missing, null, or malformed timeout evidence yields an
incomplete observation without manufacturing success), update the independent
projection fixture (`src/rotation/store/qualification_projection_tests.rs:100`)
and exact field assertions (`L225`), and add failing-without-fix regressions
exercising serialized `Store` output and omitted or malformed `timed_out`.

## Q1. Standalone fix for live-runner lifecycle readers

Two operational live-runner readers still check `job["phase"]`, which current
`LifecycleJob` snapshots never emit:

- `tests/live/runner/rotation_report.rs:35` (`refill_ready`) checks
  `job["phase"] != "COMPLETE"`, causing the execution loop
  (`tests/live/runner/execution_rotation.rs:336`) to wait until its deadline
  despite confirmed replacement credit.
- `tests/live/runner/execution_restart.rs:48` (`missed` check and
  `"observed_phase"` diagnostic field) depends on absent `funding["phase"]` and
  can fail to recognize an already-missed `SubmittedDeposit` checkpoint.

Fix both operational defects in their own standalone `fix(...)` commit before
`Q` (separate from historical compatibility removal), updating both readers to
read current `LifecycleJob` fields (`complete`, `quoted`, `source_status`,
`credit_recorded`, `provider_outcome`, and `timed_out`) and adding
failing-without-fix regressions using serialized `Store` lifecycle output.

## Q. Separate qualification history from execution

- `src/rotation/store/qualification.rs::read` emits `source_preparations` and
  `unprepared_archives`. `Store` supplies that snapshot to `validate_state`.
  In `src/qualification/funding/registry_state.rs`, `validate_source` reaches
  `source_budget_entries` only if **both** snapshots lack preparations.
  `retained_unprepared_job` and `validate_incomplete_jobs` also handle a
  missing list and phase-only jobs (`job["phase"]`). Replace old fixtures with
  current preparation hashes, permit bindings, and archives, remove the
  obsolete budget comparison and phase fallbacks, and reject missing required
  evidence before dispatch. Keep tests for mixed versions (asserting rejection
  whenever either `old` or `current` lacks `source_preparations`), changed and
  missing inputs, orphan attempts, released operations, retained jobs,
  rollback, and zero new authority.
- Retire the remaining legacy fallbacks across qualification execution,
  planning, and lifecycle readers:
  - Remove the `max_price_usd` fallback in `src/qualification/payment.rs`
    (`reviewed_wallet`) and `tests/live/runner/planner.rs` (plus
    `planner_tests.rs`), requiring `max_api_payment_usdc`. Because
    `live_integration prepare` already creates each new run under a fresh
    `run_id`, keep any `registry.sqlite`-recorded evidence directories at their
    original paths; only move unrecorded or abandoned local directories aside
    as `.old` (rather than deleting them), without touching completed private
    financial ledgers.
  - Retire legacy `job["phase"]` fallbacks and phase-only fixtures in
    `src/qualification/lifecycle.rs`, `src/qualification/lifecycle_restart.rs`,
    `lifecycle_capacity_tests.rs`, and
    `tests/live/runner/{restart_report,registry_tests,rotation_report}.rs`
    (explicitly retiring schema-2 phase-only report rendering because no
    retained archived phase-only private ledgers require re-rendering, and an
    earlier Git commit can render any historical archive if needed; the
    operational `rotation_report.rs` and `execution_restart.rs` fixes land
    first in `Q1`).
- `payment_evidence` distinguishes new schema-3 estimates from exact schema-2
  admissions by `valid_until`. Isolate historical arithmetic in the reader
  with `src/qualification/balance.rs`. Keep validation of original support,
  ownership, and exposure. Schema 2 also represents current lifecycle balance
  observations. Never replace missing evidence with zero. The first proposal
  in `qualification/funding.rs::reserve_source` remains reporting data.
- Retire `tests/live/runner/registry.rs` schema-1 read-only reporting
  (`version == 1` acceptance in `Registry::open`, the `version == 1` branch in
  `Registry::report`, `historical_registry` rendering in
  `tests/live/runner/reporting.rs:97`, and the schema-1 reporting fixture in
  `tests/live/runner/registry_tests.rs:1309`), requiring schema 2 exclusively.
  Because `Registry::open` (`tests/live/runner/registry.rs:173`) opens
  `registry.sqlite` with `SQLITE_OPEN_READ_WRITE` before checking
  `PRAGMA user_version` (which can trigger SQLite rollback-journal recovery),
  validate `PRAGMA user_version == 2` against a read-only preflight copy under
  the existing `owner.lock` before opening writable (the same preflight
  principle as `W3`), and replace the schema-1 reporting fixture with a
  non-mutating schema-1 rejection test on both read-only and writable opens
  with a nonempty rollback journal verifying byte-for-byte preservation of
  `registry.sqlite` and its sidecars (same rationale as schema-2 phase-only
  reports: no retained schema-1 private ledgers require re-rendering, and an
  earlier Git commit can read any historical archive if needed). Also retire
  pre-current `tests/live/runner/tor/archive.rs` and
  `tests/live/runner/tor/resume.rs` archive fallbacks:
  - Retire the `{run}-tor` directory fallback in `tor/archive.rs:96-101` (and
    the coupled dead `!directory.ends_with(format!("{run}-tor-run"))` clause at
    `tor/archive.rs:141`) and in `tor/resume.rs:112-114` (`interval_kind`,
    simplifying `fetched` and updating `tor/resume.rs:165` to assert
    `run-tor-run` accepted and `run-tor` rejected).
  - Retire `deployment.remove("discovery_relay")` retired relay stripping at
    `tor/archive.rs:90`. Because `identities_managed.rs:264` parses the full
    `MetaConfig` while unsigned `identities.rs:21` reads only selected nested
    settings, validate `snapshot["deployment"]` as strict `MetaConfig` once at
    the common `tor/archive.rs` boundary (placed after the `TorMode::Owned`
    check at `tor/archive.rs:92-95`, preserving the direct-run rejection tested
    at `tests/live/runner/registry_report_tests.rs:443`, and before the
    `session-scope.json` branch at `L102`) before choosing managed or unsigned,
    session-scoped, or offline audit paths. In
    `tests/live/runner/tor/archive_category_tests.rs`, keep the positive
    `{run}-tor-run` `audit_run` baseline coverage (`L1-L186`, the sole positive
    `audit_run` test in the repository), invert the retired `discovery_relay`
    loop (`L198`) to assert strict rejection without mutating files or registry
    state, and add unsigned and session-scoped archive fixtures proving uniform
    rejection.
  - Replace the `near_token_catalog_discovery_omitted_by_original_export`
    exception in `tor/archive.rs:30-54` (`initial_identities`) with an
    unconditional `ensure!` refusal for any unexpected non-EVM identity in
    `current` absent from `initial`, remove the now-unused
    `identity_export_corrections` field (`tor/archive.rs:175` and its empty
    assertion at `tor/archive_category_tests.rs:243`), and keep a negative
    regression at `tor/archive.rs:192` proving omitted non-EVM identities
    (including NEAR discovery) are rejected.
  - Keep current `{run}-tor-run` session-scoped and offline re-audit
    verification, `observed_manifest` stripping `pricing_checks` only for
    observations, `registry_baseline.rs` locking and `legacy_file_hashes`
    (state-directory baseline hashing during live preparation), pinned bytes,
    and authorized destinations. Never import archived policy into a live
    session.
- Validate with offline reopen, schema-1 rollback-journal rejection, schema-2
  report, managed and unsigned archive, tamper, and no-replay tests. Update the
  [runbook](../../tests/live/INTEGRATION.md) and
  [reference](../../tests/live/INTEGRATION_REFERENCE.md) (recording the last
  compatible Git revision for retired schema-1, phase-only, and pre-current Tor
  archive formats) and
  [qualification status](../testing.md#qualification-status). Do not change
  private ledgers or imply live acceptance.

**I3 exit criteria (`I3a` and `I3b`, `W0` through `Q`):** `make check` (or valid continuation
`make check-default-remaining check-proving check-lifecycle check-codec`,
re-running `make check-static` whenever `W1` edits `scripts/coverage.sh`) and
the 15-test `zcash-testutils` verification (confirming module counts `4`, `5`,
`4`, and `2`) pass, plus `make check-clippy` covering `--features zcash-regtest`
compilation. Verify `W0` unit-build unsigned-view rejection and preserved
conflict recovery, `Q0` serialized `timed_out` and affirmative
`timed_out == false` filtering in `pending()`, `Q1` live-runner `refill_ready`
and restart checkpoint fixes against serialized `Store` output, `Q`
non-mutating schema-1 rollback-journal rejection and common managed and
unsigned Tor archive rejection, `W2` superseded-source guard parity and
fail-closed `GrpcSubmission::submit`, `W3` interrupted-create recovery (both
read-only inspection and exclusive reopen) and preflight authentication before
writable open (byte-for-byte preservation with nonempty WAL and rollback
journals on wrong-key rejection), `W1` `scripts/coverage.sh` selector parity,
and CogC and CycC complexity review across financial boundaries.

## Abstractions worth preserving

- **Payment and x402 protocol boundaries:** Keep x402 v1 and v2 protocol
  handling. `providers/carredge.toml` pins v1. `src/payment/v1.rs` adapts
  candidate metadata for `x402-chain-eip155` 2.0.2; retest after an SDK
  upgrade. Keep receipt header ambiguity checks, v1 body bounds, and v2 strict
  `amount`-only parsing (ignoring opaque `maxAmountRequired`). Keep
  `src/payment/lifetime.rs` (`BoundedClient`, `OriginalOfferSigner`,
  `MAX_AUTHORITY_SECONDS`), `src/payment/challenge.rs` (`bound_challenge`,
  `X402Version`, `sanitize_challenge`), and allowlist error projection
  (`src/payment/diagnostics.rs`, `src/payment/presentation.rs`).
- **Network, Tor, cover, and runtime isolation:** Keep the network factory,
  internal deterministic `pub(crate) SelectionPolicy::Fixed` (renamed from
  `Legacy` in `R2`) used outside participating requests, and the separate
  `SocksAuth::Legacy` username and password credential format (preserving the
  `SocksAuth` seam makes adding non-Tor SOCKS5 proxy providers straightforward).
  Keep per-response gRPC progress, deadline stripping, transparent RPC refusals,
  `UnsupportedSapling`, and `DiscoveryCapacity`. `VolumeMode::ExtraBody`
  constrains the [cover configuration](../cover-traffic.md). Keep stateless
  MCP settings, HTTP compatibility options, binary output limits, `Gate` and
  `HostPolicy`, accepted-work ownership and shutdown seams (`src/server/work.rs`,
  `src/payment/ownership.rs`, `src/payment/submission.rs`, `src/stdio.rs`,
  `src/supervision.rs`), and cross-platform private storage and locking
  (`src/private_fs.rs`, `ExclusiveLock`).
- **Catalog, config, discovery, and cache boundaries:** Keep catalog
  projection, typed pricing, strict overrides, provider-specific repairs,
  operations digests, and handling of unfollowed redirect bodies. Keep strict
  single-version gates (`MetaConfig.version == 1`, `discovery::FORMAT == 1`,
  `discovery::store` `PRAGMA user_version = 1`, and
  `provider_updates::Run.format == 1`), deterministic routing ordering
  (`EffectiveBindings::listeners`), and the narrow persisted `AcceptedProvider`
  DTO plus compatibility vector introduced in `P1` and `P2` so future config
  edits cannot silently break saved `source_registry_file` registries. Preserve
  cache key versions, conditional responses, generation checks, and
  stale-publication protection. Test direct and Tor cache separation.
- **Wallet, storage, and recovery boundaries:** Keep versioned AEAD record
  bindings (`v1:{treasury_id}:{network}:{family}:{id}`, which is the single
  active encryption format rather than an old-wallet fallback) and independent
  codec vectors (`src/rotation/store/codec_compatibility_tests.rs`, guarding
  active framing against cipher or serialization regressions while reserving
  `v2:` for future cipher changes), non-mutating stopped-state preflight
  snapshots (`src/rotation/store/preflight.rs`), additive idempotent schema-23
  initializers with read-only `has_table` inspection guards, atomic private
  backup manifest v1 (`src/rotation/store/backup.rs` and `Boundary`), minimal
  per-pool `PoolBalances` (`#[derive(Default)]`, `#[serde(default)]`,
  `#[serde(skip_serializing_if = "Option::is_none")]`,
  `pub ironwood: Option<u64>`, leaving a clean seam for a future post-quantum
  Ironwood successor pool), type-level single-use `PreparedTransaction` and
  `BroadcastTransaction`, `TransactionSubmission`, and the `FundingBackend` and
  `FundingObservations` trait boundaries.
- **Build, complexity, and dependency boundaries:** Keep versioned build
  identity and qualification pins. Keep the complexity helper's grammar
  adaptations only if the non-vendored `mozilla/rust-code-analysis`
  Git-revision upgrade attempted in `R1` cannot pass syntax probes and
  `scripts/complexity.py` verification without them (never vendor
  `rust-code-analysis` or Tree-sitter checkouts).
  [Cargo.lock](../../Cargo.lock) pins Zingolib 8.0.0 at
  `81d799775f11e882896e8710e8af12d6d4d29a41`. Follow the
  [checkout ledger](../../vendor/README.md#checkout-retirement-tracking)
  for Hyper, h2, Reqwest, and Pepper. Preserve attribution, verification,
  `make check-compat`, and the macOS runner. Leave `ci_coverage` trigger
  retirement to the release plan's main-branch acceptance check.

## Verification and review

Use [selection](../testing.md#selecting-validation-by-change) and
[validation order](../testing.md#validation-order-and-continuation) with
[Make entrypoints](../../scripts/README.md). For plan-only edits check facts,
local links, heading anchors, ASCII, and `git diff --check` only.

During implementation run the selected stages sequentially on frozen sources.
Start with `make check-static` for tooling or broad changes and
`make check-clippy check-compat` for runtime boundaries. Choose focused
commands below for changed consumers (note `tests/shutdown.rs` is
`#![cfg(unix)]` and exercises `serve_http_with_signals` only indirectly via the
compiled binary, and `deployment` includes an opt-in ignored startup benchmark).
Check each filter executes nonzero cases and inspect warnings and negative side
effects.

```sh
make test CARGO_ARGS='--lib'
make test CARGO_ARGS='--test cli_contracts --test startup --test supervision --test shutdown --test snapshot_boundary --test managed_config'
make test CARGO_ARGS='--test network --test network_audit --test payments --test server --test managed --test download_limits --test media'
make test CARGO_ARGS='--test config --test provider_catalogs --test catalog --test deployment'
make test CARGO_ARGS='--example provider_updates'
make test CARGO_ARGS='--test base_failover_tor --test rotation --test funding --test treasury_sync'
make test CARGO_ARGS='--test integration_preparation'
```

At I3 run `make check` or continue from still-valid static, Clippy, and
compatibility results with
`make check-default-remaining check-proving check-lifecycle check-codec`.
Record commands, revision, profile, features, counts, and omissions.
One gap at the baseline merits separate attention. Both the three feature
filters in the [Makefile](../../Makefile) and `scripts/coverage.sh`
(`--condition-financial`) omit 15 `zcash-testutils` tests in balances (4), fee
preview (5), SDK notes (4), and native outputs (2). Clippy compiles these
cases. Preserve them and verify execution per module when touching financial
tests, setting `CARGO_PROFILE_TEST_OPT_LEVEL=2` to match `Makefile`
([build storage options](../development.md#build-storage-options)) and avoid an
unoptimized rebuild. Include them in routine selection in both `Makefile` and
`scripts/coverage.sh` in `T1`.

```sh
CARGO_PROFILE_TEST_OPT_LEVEL=2 make test CARGO_ARGS='--features zcash-testutils --lib' TEST_ARGS='treasury::balances::tests --test-threads=1'
CARGO_PROFILE_TEST_OPT_LEVEL=2 make test CARGO_ARGS='--features zcash-testutils --lib' TEST_ARGS='treasury::fee_preview::tests --test-threads=1'
CARGO_PROFILE_TEST_OPT_LEVEL=2 make test CARGO_ARGS='--features zcash-testutils --lib' TEST_ARGS='treasury::notes::tests::sdk --test-threads=1'
CARGO_PROFILE_TEST_OPT_LEVEL=2 make test CARGO_ARGS='--features zcash-testutils --lib' TEST_ARGS='treasury::send::native_output_tests --test-threads=1'
```

Keep Docker consensus runs separate and opt-in. For W1, if available, follow
[regtest setup](../../tests/REGTEST.md) and run each retained parent alone.

```sh
make test CARGO_ARGS='--features zcash-regtest --lib treasury::regtest::recovery_cli_lifecycle' TEST_ARGS='--ignored --exact --nocapture --test-threads=1'
make test CARGO_ARGS='--features zcash-regtest --lib treasury::regtest::tor_consensus_lifecycle' TEST_ARGS='--ignored --exact --nocapture --test-threads=1'
```

- **D and phase commits.** Commit any revised plan and obtain fresh independent
  design review before implementation. Each implementation commit includes
  consumers, regressions, and permanent guide changes; when removing a config
  option, CLI command, or public API, search across all maintained docs
  (`AGENTS.md`, `README.md`, `README_ADVANCED.md`, `docs/`, `examples/`,
  `providers/`, `scripts/`, `tools/README.md`, and `tests/`) so no stale
  reference survives outside the primary owning guide. Review its exact SHA.
  Review series defects as `--fixup` commits and separate pre-existing fixes.
- **I1, I2, and I3 (two manual cross-LLM review pauses per boundary).**
  Review the group and accumulated findings before squashing. I3 requires
  recovery, state, and evidence parity in addition to the checks above. For
  substantive Rust and architecture changes compare CogC and CycC with
  `python3 scripts/complexity.py --base REF` using the agreed base and
  [complexity discipline](../../tests/COMPLEXITY.md#review-discipline).
  Review each warning, high-risk unchanged caller, and removed responsibility,
  and follow the review workflow for the three-round limit, unpublished local
  fixups, tree parity, post-squash review, and checkpoint updates. At each
  integration boundary (`I1`, `I2`, and `I3`), observe two explicit pauses:
  1. **Pre-squash pause (`I1a`, `I2a`, and `I3a`):** After local independent
     boundary review (including complexity review) passes with zero remaining
     material findings, **stop before squashing** with all `--fixup` and
     `--fixup=amend` commits still unsquashed. Commit a standalone handoff
     checkpoint commit (per
     [planning](../workflows/planning.md#updating-progress-in-place)) recording
     the provisional reviewed SHAs, fixup SHAs, validation evidence, and prior
     dispositions, keeping `I1a`, `I2a`, or `I3a` marked `In progress` (with
     the pending pre-squash cross-LLM review noted in
     `#### Open findings and next action`). Pause so the user can manually
     invoke a second cross-LLM review of all accumulated commits and fixups to
     check for sibling issues and further simplification opportunities. Resolve
     any resulting material findings as `--fixup` or `--fixup=amend` commits
     (or standalone `fix(...)` commits for pre-existing bugs), rerun
     invalidated checks, and pass local review before proceeding.
  2. **Squash and post-squash pause (`I1b`, `I2b`, and `I3b`):** If zero
     `--fixup` or `--fixup=amend` commits exist **after** the pre-squash
     cross-LLM pass clears, skip the squash, local post-squash review, and
     second pause (recording `I1a` and `I1b`, `I2a` and `I2b`, or `I3a` and
     `I3b` `Done` as unchanged from the pre-squash pass per
     [review](../workflows/review.md#local-branch-squashing-and-post-squash-review)).
     Whenever any `--fixup` or `--fixup=amend` commits exist (from earlier
     phases, local review, or pre-squash cross-LLM findings), squash those
     local unpublished fixups into their introducing commits (keeping plan,
     handoff checkpoint, and standalone fix commits intact), verify empty tree
     parity (`git diff <pre-squash-HEAD> HEAD`), rerun invalidated checks, and
     pass local independent post-squash review. Then commit a standalone
     handoff checkpoint commit that marks `I1a`, `I2a`, or `I3a` `Done`,
     refreshes the squashed SHAs in `### Execution checkpoints`, and keeps
     `I1b`, `I2b`, or `I3b` `In progress` (with the pending post-squash
     cross-LLM review noted in `#### Open findings and next action`), and
     **pause again** so the user can manually invoke a comprehensive cross-LLM
     review of the clean squashed branch before starting the next phase group
     (or `F` after `I3b`). Resolve any material defects from the post-squash
     cross-LLM review per the post-convergence defect rule in
     [review](../workflows/review.md#local-branch-squashing-and-post-squash-review):
     commit `--fixup` (or standalone `fix(...)` for pre-existing bugs), squash
     local `--fixup` commits into their introducing commits while keeping plan,
     handoff checkpoint, and standalone fix commits intact, verify empty tree
     parity before refreshing rewritten SHAs in `### Execution checkpoints`,
     rerun invalidated checks, pass local independent re-review over the clean
     diff (within the three-round limit and at-most-one late-stage
     simplification rule), and re-confirm with the user before advancing. Mark
     `I1b`, `I2b`, or `I3b` `Done` in the next phase group's first commit (or a
     standalone checkpoint commit after `I3b`).
- **F and C.** Review the net diff from the recorded base, prior findings,
  dependent plans, and [writing style](../writing-style.md). Apply the
  unchanged-diff exception only if its requirements hold. Finish user review
  before cleanup. Move outstanding work to its owner, verify durable guide
  links in `AGENTS.md`, remove this plan and its index link unless retained
  by request, check links and diffs, and independently review the cleanup
  commit and final combined branch. Keep evidence and financial ledgers intact.
