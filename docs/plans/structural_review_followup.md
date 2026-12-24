# Structural consolidation review follow-up

Record all 16 actionable findings from the review of `c074f313..5af4eb58`
and the four opportunities to simplify their shared code. Start on
`structural_consolidation_reviewable` at
`5af4eb5858258e40b90aacb4c452b00c708e7248`. R1-R3 concern the branch
changes. R4-R16 also affect main. The descriptions below distinguish
observed code paths from proposed remedies. They imply no live incident.

**Status** All three groups passed integration review. Whole-branch review is next.

## Agent handoff protocol

Run these read-only commands from the repository root.

```sh
git status --short --branch
git rev-parse HEAD
git merge-base --is-ancestor 5af4eb58 HEAD
git log --reverse --oneline 5af4eb58..HEAD
git diff --stat 5af4eb58 HEAD
```

Reconcile the table with the checkout. Skip a Done row only if its commit,
evidence, and reviewed scope still match. Reopen invalidated rows. Follow
[planning](../workflows/planning.md) for checkpoint commits and pauses.
Use the [validation commands](#validation-and-review) below. This plan
stands alone if the original local review report is unavailable.

### Execution checkpoints

The user approved consolidating related fixes on
`structural_consolidation_reviewable_squashed` after the original review.
The table uses the consolidated commits. The review and test evidence
below describes the original series on `structural_consolidation_reviewable`.
A1a and A1b share a commit. B1b includes the inventory limit correction
originally made after group B. C3a includes the later catalog label fixes
and C3b includes the relay path fix. The original plan and review order
remain below for context.

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| D | Challenge scope, dependencies, and proposed designs | 7ec05bcd | Source and pins | Independent design passed | Done |
| A1a | R4 reserve wallet filenames | 4e634e16 | Storage and CLI | Independent review passed | Done |
| A1b | R10 validate external key parent | 4e634e16 | Retry and reopen | Independent review passed | Done |
| A2 | R5 private observer inputs | b20e32ba | Recovery and confinement | Independent review passed | Done |
| A3 | R1 historical skip checks | 651557fd | Both report modes | Independent review passed | Done |
| A4 | R2 registry inspection | 20de2ff8 | Mixed snapshots | Independent review passed | Done |
| A5 | R3 strict validation order | c4ee2d87 | CLI and offline access | Independent review passed | Done |
| S | R6 settlement design decision | 2ccf696a | Crash and lock analysis | Independent design passed | Done |
| A6 | R6 settlement recovery | 2d392116 | Recovery and admission | Independent review passed | Done |
| I | Integrate A1-A6 | 2d392116 | State, compatibility, and evidence | Before and after squash passed | Done |
| B1a | R7 fallible diagnostics | 243bb565 | Cancellation and drain | Independent review passed | Done |
| B1b | R16 redact MCP errors | 6e891761 | Malformed responses | Independent review passed | Done |
| B2 | R8 completion deadlines | 20142329 | Timing and dependencies | Independent review passed | Done |
| B3 | R12 saved direct debit cap | 8ad6ff9c | Legacy and recovery | Independent review passed | Done |
| II | Integrate B1-B3 with A | 8ad6ff9c | Drain and financial continuity | Before and after squash passed | Done |
| C0 | Inventory diagnostic | 6e891761 | Response limits | Independent review passed | Done |
| C1 | R9 relay header capacity | 111bb8e2 | Paid fallback | Independent review passed | Done |
| C2 | R14 cache revisions | 849b853f | Contention and reuse | Independent review passed | Done |
| C3a | R11 selector display | 27a1481c | Logs and CLI | Independent review passed | Done |
| C3b | R13 inherited paths | dff9094e | Error chains | Independent review passed | Done |
| C4 | R15 interrupted responses | 88ea7328 | HTTP facts and reasons | Independent review passed | Done |
| C5 | Catalog log labels | 27a1481c | Warnings and errors | Independent review passed | Done |
| C6 | Shared diagnostic labels | 27a1481c | Consumers and source audit | Independent review passed | Done |
| C7 | Relay provider paths | dff9094e | Startup and preparation | Independent review passed | Done |
| III | Integrate group C with A and B | dff9094e | Full offline checks | Before and after squash passed | Done |
| F | All findings and simplifications | - | Combined diff and guides | Whole changeset | Pending |
| X | Retire plan and index entry | - | Links and clean diff | Plan-free review | Pending |

#### Open findings and next action

- Review the complete diff from 5af4eb58 at F. No unresolved material
  findings remain from integration review. Retire the plan at X after F.

#### Group C and final offline evidence

The cache checks revisions and reuses generations in one transaction.
Sources sharing a download key register together. A rejected relay
header stops fallback. Interrupted reads retain status without treating
a successful status as a complete document. The shared display rules
preserve ordinary identifiers and omit unsafe labels in catalog logs.

Independent review also covered four inherited fixes. C0 corrects
the response limit diagnostic before reservation. C5 filters labels
in override and credit diagnostics. C6 consolidates those filters
with listener, pricing, cover, strict inspection and payment diagnostics.
C7 keeps configured relay paths out of startup and preparation errors
while preserving explicit CLI filenames. The source audit checks direct
bypasses. It cannot prove that all future aliases use the filter.

Logs are under `target/structural-review/`. Earlier checks exposed a
missing explicit filename, mismatched pricing test slots, hidden HTTP
402 and download limit errors, and a missing valid prefix. Focused
reruns passed, including 44 consumer cases in `consumer2.log` and two
prefix cases in `prefixboth.log`. At 8d29a088 the following passed
in `complete3.log`.

```sh
make check COMPLEXITY_BASE_REF=5af4eb58
```

Static checks passed 120 Python and 10 analyzer tests. Clippy used
`zcash-regtest`. Compatibility passed 32 tests. Remaining default
targets passed 2,628 with 47 ignored. Counts exclude the nested child
test in the preparation suite. With `zcash-testutils` and
test optimization level 2, proving passed 19, lifecycle passed 92
with one ignored, and codec passed one.

The later catalog diagnostic changes passed six focused cases in
`diagfix.log` and 36 contract, CLI and audit cases in `diagaudit.log`.
At 55e25c15 the following passed in `integrated.log`.

```sh
make check-static check-clippy check-compat COMPLEXITY_BASE_REF=5af4eb58
make test CARGO_ARGS='--lib --test catalog --test cli_contracts --test deployment --test config --test provider_catalogs --test network_audit' TEST_ARGS='--test-threads=8'
```

Static, Clippy and compatibility results matched the full run. The
default test profile passed 2,035 with 27 ignored. Unaffected suites,
including optimized treasury tests, retain the earlier evidence.
No live, Docker or ignored cases ran. Source comparisons covered 542
files per tree. Relay exchange scored 15 cognitive and 30 cyclomatic.
Cache writing scored 21 and 37. The dispatcher warning described
below remains the only one. The squash preserved tree 7385f6df.

Post-squash review found C7, which also affected the baseline. Four
focused cases passed in `relaypaths.log`. At 33118f4d the static, Clippy
and compatibility command above passed again. The following passed
2,364 default tests with 36 ignored in `last.log`.

```sh
make test CARGO_ARGS='--lib --test catalog --test cli_contracts --test deployment --test config --test provider_catalogs --test network_audit --test integration_preparation' TEST_ARGS='--test-threads=8'
```

#### Group B evidence

The supervisor retains connection retry classification without retaining
response values. Late responses preserve their hashes without qualifying.
Settlement, eligibility inspection and both report formats recognize the
saved state. Signed transactions remain observable when saved direct
authority cannot authorize new work.

The default test profile passed 3 cancellation and Tor cases, 5 MCP cases,
21 timing and reporting cases and 16 direct-send and reorg cases. See
`b1a.log`, `b1bretry.log`, `b2fix.log` and `b3retry.log` under
`target/structural-review/`. Static and Clippy checks passed in `ii.log`.
Two inventory tests exposed changed fixed messages. Restoring the safe
messages passed the full preparation target (327 passed, 9 ignored,
`iiretry.log`). The squash preserved the tree. Completion recording
fell from 13 cognitive and 20 cyclomatic to 2 and 13. Group A's dispatch
warning remains the only complexity warning.

#### Group A evidence

The user approved reserving conflicting filenames everywhere for new
keys after three rounds exposed races in directory classification.
Fresh design and implementation review covered that replacement.
Review also checked private observer input, historical skip evidence,
and settlement after interruption. The final projection rejects
unmatched admissions and tests a healthy peer beside a seller mismatch.

Local logs under `target/structural-review/` cover default features in
the test profile. Focused wallet, observer and history, inspection,
validation, and settlement runs passed 12, 17, 10, 4, and 72 cases
(`a1policy`, `a23final`, `a4`, `a5`, `a6c` logs). The final interrupted
case passed in `a6d.log`. Static, Clippy and compatibility checks passed
before the last settlement fix. See `igroup.log` for compatibility.
The following passed on the final tree (`ia.log` and `icomplex.log`).

```sh
make test CARGO_ARGS='--test integration_preparation --test cli_contracts --test deployment --test catalog --test network_audit'
python3 scripts/complexity.py --base 5af4eb58
```

Catalog, CLI, deployment, preparation and audit passed 49, 52, 28,
323 and 5 cases, with ten ignored across those targets. Settlement
projection scored 9 cognitive and 26 cyclomatic against 31 and 41
for the former observer. Command dispatch rose from 47 to 50 cyclomatic
with unchanged cognitive complexity of 14. Keep the thin command arm
that delegates to the common observer. The squash preserved the tree.
No live qualification ran.

## Scope and design decisions

Keep [AGENTS.md](../../AGENTS.md) and its linked guides authoritative.
Preserve Ironwood-only spending, exact accepted inputs and signed bytes,
journal-before-disclosure, listener ownership, stable state identities,
per-payment limits, and distinct direct-send caps. Keep estimates advisory.
Preserve centralized transport construction, identity isolation, and Tor
remote DNS without direct fallback. Reject ambiguous documents and redact
rejected values. Keep local wallet maintenance independent of serving
configuration. Use the versions pinned in `Cargo.lock` below.

Concentrate the four changes in existing owners.

1. A6 shares one projection of canonical Store resolutions between shutdown
   and offline reconciliation. Keep semantic results and debit proofs separate.
2. B2 checks the existing deadlines when publishing results. Reuse readiness
   checks where the same clock and conditions apply.
3. A3 separates current execution checks from historical display. A4 applies
   the same principle to inspection without relaxing saved-state admission.
4. C2 checks configuration revision and reads catalog data and price hints in
   one transaction. Apply the same comparison before reusing a generation.

No new ledger, persistent schema, configuration switch, timeout, or dependency
is proposed. Justify any change to those assumptions before implementation.
Keep the
[pre-release registry migration](../agent-sources.md#pre-release-registry-migration).
Populated registries from main still require migration, including tombstones.

Keep [session launch](deferred/session_launch_handoff.md) and
[broader qualification](deferred/live_integration_acceptance.md) deferred.
A1 covers ordinary configured paths. Leave hostile ancestor substitution
to the [portability assessment](portability_fixes.md) and seed restoration
to [wallet recovery](seed_based_wallet_recovery.md). C2 preserves existing
pricing semantics and leaves [new adapters](custom-pricing-adapters.md)
and [OpenAPI authentication](openapi_authentication.md) separate. Recheck
[active and deferred plans](../README.md#plans-and-documentation-policy)
before changing shared interfaces.

## A. Branch findings and high-priority inherited issues

### A1. Make wallet creation retryable for invalid paths

**A1a, R4 (high).** In `src/rotation/store.rs`,
`Store::create_with_network` creates the state directory and lock before
opening the key. A custom key named `state.sqlite-journal` inside the state
directory can disappear when SQLite opens the empty database
(`libsqlite3-sys` 0.39.1). The in-memory
wallet can still supply funding instructions in `src/wallet_cli.rs`.

Check key placement before publishing state or creating a key.
Reserve `owner.lock`, `state.sqlite`, and the SQLite sidecars with suffixes
`-journal`, `-wal`, and `-shm`. A1b extends the reservation to
`backup.json` and `backup.json.tmp` and applies all seven names to every
new key location. Preserve existing keys on reopen. Cover aliases
under Linux and macOS filesystem semantics. Test refusal without an address,
key, or stranded state. Verify default and valid custom keys after reopen.

**A1b, R10 (medium).** A missing external key parent leaves a directory
that blocks retry. Extend the same checks to distinguish a key inside the
new state directory from a missing external parent. Test that correcting
the parent permits retry without removing state. Preserve existing
files and locks. Never delete a failed wallet to permit retry. Update
[wallet administration](../wallet-cli.md).

### A2. Keep RPC credentials out of receipt evidence

**R5 (high).** `tests/live/runner/receipt_recovery.rs` writes resolved
Base URLs from `src/rotation/config.rs` to `task.json` before launch.
Paths and queries can contain credentials. At D choose a private child
channel compatible with confinement. Bind the observer to approved endpoints
and identities, preserve task integrity, and retain only safe public evidence.
Avoid credentials in arguments, logs, and files. Test synthetic path and query
markers on success, failed launch, and observer failure. Reject a mismatched
destination before I/O and verify Tor isolation. Document the handoff and
handling of existing evidence in the
[technical reference](../../tests/live/INTEGRATION_REFERENCE.md).
Leave existing evidence untouched.

### A3. Preserve incomplete historical observations

**R1 (medium).** In `tests/live/runner/registry_lifecycle.rs`, a legitimate
skipped depletion suffix triggers full current decoding even for unrelated
attempted cases. Use a strict object with an unambiguous case for archived
skip exclusion in `registry.rs`. Keep full validation for current execution.
Remove repeated validation of the same run where the snapshot is unchanged.

Test a schema 2 payment missing `admitted_micros` with a valid case, amount,
and attempt ID. Single and aggregate reports must retain the charge and
incomplete observation. Reject ambiguous attribution and evidence naming a
skipped case. Incomplete history cannot enable dispatch. Update the
technical reference on retained observations.

### A4. Isolate bad records during source inspection

**R2 (medium).** `src/discovery/store.rs` checks every number before
isolating raw records. Use the redacted raw JSON path for the inspection
envelope, with typed generation and duplicate-key rejection throughout.
Decode each record exactly. Test a revision of `18446744073709551616`
beside a healthy sibling. Only the bad record gets `saved_record_invalid`.
Check unchanged database and journals, writer refusal, and rejection of
nested duplicates. Verify [source management](../agent-sources.md).

### A5. Restore identifier precedence

**R3 (low).** Strict inspection calls `Deployment::registry_config` in
`src/deployment.rs` before identifier checks. Separate strict validation
from registry-only checks. Compare `config show` with strict validation
for an invalid listener name combined with bad version or path. Require
the identifier section first without echoing the value. Exercise offline
wallet and registry commands with unrelated errors and retain registry
version and path checks. Verify [configuration](../configuration.md).

### S and A6. Reconcile interrupted qualification payments

**R6 (high).** A signed attempt can resolve after the final observation.
`src/qualification/funding/registry_state.rs` correctly requires the
original charged case and one matching `payment_observed` for a prior
post-baseline payment. The original run cannot relaunch. Receipt recovery
imports debit proofs only. In `tests/live/runner/registry_cases.rs`, a
crash can leave `DISPATCHING` or `RESPONSE_SAVED`. The settlement loop
skips both. A seller receipt naming another payer can also fail run-wide
application validation and prevent observation of unrelated peers.

**Decision at S.** Add an explicit offline `reconcile-settlement` command.
Keep reports read-only and keep network receipt verification separate.
After opening the registry, reacquire its exclusive directory lock to
exclude an orphan child, then acquire the treasury owner lock. Snapshot the
Store before starting the registry transaction. Reversing that order could
block a payment worker writing its admission. Retain both locks through
commit. Shutdown must try the same projection even when seller evidence
fails. Commit the response hash and semantic result together after durable
file publication. Retain recovery of older intermediate states.

In `registry_settlement.rs` reuse one idempotent projection under exclusive
ownership for shutdown and offline recovery. Preserve live batch observation
without inferring absence of signing while the owner is active. Match
treasury, run, charged case, admission, payer, wallet, generation, amount,
attempt, and exact canonical resolution. Atomically record settlement and
its observation. Keep unresolved work pending and reject contradictions.
Isolate seller claims from canonical facts. Never infer execution success,
release a charge, replay a call, or relax fresh-run eligibility.

Test cancellation, both interrupted states, mixed outcomes across attempts,
delayed `USED` and `EXPIRED_UNUSED`, conflicting evidence, a mismatched
seller payer beside a healthy peer, lock contention, and repeated recovery.
Verify one observation per resolved attempt and unchanged reservations.
Prove that recovery never signs or dispatches and that a fresh run remains
blocked until all requirements hold.
Update the [runbook](../../tests/live/INTEGRATION.md) and technical
reference. Verify the
[reconciliation policy](../wallet-rotation.md#recovery-and-reconciliation-policy).

## B. Completion, diagnostics, and saved payment authority

### B1. Keep supervision running when diagnostics fail

**B1a, R7 (medium).** In `tests/live/runner/execution.rs` stderr failure
can panic before uncertainty is recorded. Use fallible diagnostics while
children are live. Route report output errors through cleanup. Close a
subprocess stderr reader after dispatch and cancel. Check answered peers,
uncertain reservations, EOF drain, child completion, and owned Tor shutdown.
Test failed stdout too. Verify the technical reference.

**B1b, R16 (low likelihood).** In `execution_mcp.rs` a malformed local
`isError` string can enter stderr and the saved `mcp_failure` through a
Serde error. The pinned `rmcp` 3.9.0 child ordinarily supplies a boolean.
Use redacted decoding and safe failure categories. Verify that a synthetic
invalid boolean marker stays out of stderr, the registry, and reports under
the [diagnostic policy](../development.md#logging-and-diagnostics).

### B2. Check completion against the call deadline

**R8 (medium).** Tokio 1.54.1 polls the inner future first. A final decode
crossing the deadline can qualify in `execution.rs`. Capture completion
time at the call boundary before queueing the result. Compare it with the
existing call deadline, preserving bytes and liabilities. Test a
final poll crossing expiry, an on-time peer collected late, the last
unsigned call with no post-batch wait, and a paid prerequisite expiring
before its phase. Late success must neither qualify nor enable dependent
work. Verify cancellation and document timing in the technical reference.

### B3. Decode saved direct-send limits without losing recovery

**R12 (low likelihood).** `src/rotation/store/direct_swap/send.rs` can
interpret a misspelled cap field as unlimited. This requires malformed
authenticated data. No current writer was found. Explicitly handle legacy
`max_fee_zatoshis` and legitimate uncapped records. Reject unknown authority
for new preparation and submission while keeping accepted bytes available
for reconciliation. Test resealed malformed records, valid capped and
uncapped sends, legacy data, and restart with signed work. Demonstrate no
new disclosure on invalid authority. Check
[direct swaps](../configuration.md#direct-swap-control)
and [wallet rotation](../wallet-rotation.md).

## C. Relay, cache, and diagnostic fixes

### C1. Return a terminal relay capacity error

**R9 (medium).** In `src/discovery_relay/adapters.rs`, `http` 1.5.0
`HeaderMap::insert` can panic after payment even inside the byte limit.
Use fallible insertion and classify capacity failure as local and terminal
in `sequence.rs`. Remove the duplicate Curl header parse. Test both sides
of the capacity boundary, shared outcome publication, one possible-charge
warning, and no further purchase. Preserve ordinary malformed-envelope
handling under [relay fallback](../network-egress.md#relay-fallback).

### C2. Bind cache reuse to configuration revision

**R14 (medium).** In `src/http_cache.rs`, failed invalidation or a writer
between revision check and read can expose a previous catalog and prices.
Check the revision inside the read transaction before hydration and inside
the write transaction before retaining a generation for identical bytes.
Bypass unverifiable hits. Preserve intentional sharing for a new source.

Extend `src/http_cache/price_tests.rs` failed deletion coverage to the new
reader. Exercise contention, concurrent replacement, identical bytes,
ordinary and directly warmed entries, and the pricing migration. Keep old
readers' valid observations intact on rollback. Verify no stale hints or
cross-identity validator reuse. Check [configuration](../configuration.md)
and [network policy](../network-egress.md).

### C3. Redact arbitrary selector and inherited path values

**C3a, R11 (medium).** Unmatched selectors reach logs and strict errors
in `src/catalog.rs`, `src/deployment/routing.rs`, and
`src/deployment/selection_diagnostics.rs`. Share safe selector formatting.
Retain tool names and use the setting and index for arbitrary values.
Test synthetic URLs in exclusions and strict inclusions at all three
levels alongside valid selectors. Check structured fields, prose, and
CLI errors against the diagnostic policy.

**C3b, R13 (medium).** In `src/config.rs`, errors can echo an inherited
`extends` path. Use fixed context throughout inherited-file error chains.
Test missing, malformed, and nested inherited files with synthetic path
markers. Verify redaction in `config show --provider` and its error chain.

### C4. Retain response facts on interrupted downloads

**R15 (low).** Body errors lose known HTTP status in
`src/discovery_relay/document.rs` and `src/catalog.rs`. Preserve response
facts and distinguish transport failure from unsuccessful status. Test
interrupted HTTP 200 bodies in both consumers, non-success responses,
redaction, and unchanged fallback decisions. Verify network policy and
diagnostic guidance.

## Validation and review

At D challenge the proposed ownership, compatibility, and tests against
the baseline and pinned implementations. At S resolve the financial design
before coding it. Follow [independent review](../workflows/review.md)
including fresh read-only reviewers, the three-round escalation rule, and
renewed design review for changed boundaries.

Each finding gets its own `fix` commit, including separate commits for
the lettered steps within A1, B1, and C3. Include consumers, tests that
fail without the fix, and necessary edits to the named guides. Use
[validation selection and order](../testing.md#validation-order-and-continuation).
From the root select the applicable commands below. Run features sequentially
with frozen sources and executables. Confirm nonzero relevant cases and
absence of forbidden effects.

```sh
git diff --check 5af4eb58
make check-static COMPLEXITY_BASE_REF=5af4eb58
make check-clippy check-compat
make test CARGO_ARGS='--lib'
make test CARGO_ARGS='--test cli_contracts --test deployment --test catalog'
make test CARGO_ARGS='--example live_integration --test integration_preparation'
make check-default-remaining check-proving check-lifecycle check-codec
```

Use library and CLI checks for A1, A4, A5, B3, and C. Include deployment
and catalog consumers for A4, A5, and C. Use runner and preparation tests
for A2, A3, A6, B1, and B2 plus library tests for shared evidence. Avoid
repeating valid results. Finish all ordered offline stages by III, or run
`make check COMPLEXITY_BASE_REF=5af4eb58` on stable sources. Record exact
SHAs, commands, profiles, features, counts, gaps, and ignored log paths.
Existing review evidence does not cover the proposed regressions.
Use synthetic unfunded fixtures. Live qualification, private state changes,
vendoring, pushing, merging, and rewriting existing history are out of scope.

Require independent review of each exact commit and fix. Use local
`--fixup` for defects introduced in this series on unpublished commits and
standalone fixes for inherited issues. At I, II, and III review the indicated
group and cumulative interactions, prior findings, unsquashed fixes, and all
standalone fixes since the baseline. Include
[complexity review](../../tests/COMPLEXITY.md#review-discipline)
with source-matched cognitive and cyclomatic comparisons. Require passing
selected checks, accounted-for gaps, and no unresolved material findings
before dependent work. Squash eligible local fixups only after convergence,
verify identical trees, and obtain fresh post-squash review when rewritten.
Record final refs after each boundary.

At F review `git diff 5af4eb58..HEAD` and the complete fix history with a
fresh reviewer. Check all 16 outcomes, four simplifications, remaining
coverage gaps, guide ownership, [writing style](../writing-style.md), and
AGENTS.md links. After clean combined and user review rounds, follow
[cleanup](../workflows/planning.md#complete-the-plan-and-clean-up) at X.
Retain enduring guidance, resolve dependent links, and remove this plan
and its index entry. Verify links, anchors, and whitespace. Review
the cleanup commit and final plan-free diff independently.
