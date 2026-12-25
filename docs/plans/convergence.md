# Convergence review follow-up

Address the 14 findings from review of c074f313..c288fe77 on
`structural_consolidation_reviewable_squashed`. Start at
`c288fe774a4d8d3887fd64ccfd577a92e275a067`. These are failure scenarios,
not reports of lost funds. See the execution checkpoints for current status.

## Agent handoff protocol

```sh
git status --short --branch
git merge-base --is-ancestor c288fe77 HEAD
git log --reverse --oneline c288fe77..HEAD
git diff --stat c288fe77 HEAD
```

Reconcile the table against Git. Skip a Done row only when the listed
implementation, review and checks still apply. Reopen invalidated rows.
Use the [checks](#checks) below. Follow [planning](../workflows/planning.md)
and [review](../workflows/review.md), including escalation after three
unresolved rounds and review of exact commits and any fixups.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| D | Independent design challenge | `103408fe` | Three design reviews | Independent | Done |
| A1 | 1 and 4. Wallet creation and sync | `f0d91d21` | 69 library, 10 CLI | Independent | Done |
| A2 | 2. Native authority | `c36f27d0` | 71 library, 10 CLI | Independent | Done |
| A3 | 3. Direct request identity | `fad675e6` | 71 library, 10 CLI | Independent | Done |
| A4 | Backup and nested parent durability | `17c67a20` | 73 library, 10 CLI | Independent | Done |
| I | Integrate wallet changes | `17c67a20` | 80 library, 10 CLI, parity with 4f11a3ef | Independent | Done |
| B1 | 9. MCP wire validation | `c6bbbcc7` | Stdio, HTTP and strict JSON | Independent | Done |
| B2 | 10. Registration isolation | `6dbe4277` | Restore with peer and identity conflicts | Independent | Done |
| B3 | 11. Relay charge context | `2400801a` | Readiness and payment evidence | Independent | Done |
| B4 | 14. Pricing evidence display | `43190595` | 8 pricing tests | Independent | Done |
| B5 | Stdio initialization signals | `dcd93760` | 6 shutdown tests | Independent | Done |
| II | Integrate runtime and tools | `dcd93760` | Parity with 95a44764 | Independent | Done |
| C6 | 13. Nonempty treasury tests | `9b706e85` | 43 then 17 Python tests, 7 filters | Independent | Done |
| C1 | 5. READY promotion proof | `1f6605a1` | 78 report and registry cases, 10 focused | Independent | Done |
| C2 | 6. Settlement hashes | `7888fcf0` | 10 focused, 330 integration cases | Independent | Done |
| C3 | 7. Retry window | `8223a030` | 114 library tests | Independent | Done |
| C4 | 8. Owned Tor preflight | `ecb66cc2` | 19 integration cases | Independent | Done |
| C5 | 12. Named binding | `546ae725` | 114 library tests | Independent | Done |
| III | Integrate qualification and CI | `546ae725` | Full offline check, parity with f2b7c691 | Independent | Done |
| F | Whole changeset | - | Combined diff | Independent | Pending |
| X | Retire this plan and index link | - | Links | Independent | Pending |

#### Open findings and next action

- Review the combined diff, then retire the plan. Logs under
  `target/structural-review/` include `cv-c2.log`, `cv-c3.log`,
  `cv-cf.log`, `cv-python.log` and `cv-py2.log`. After correcting an
  invalid block hash fixture, `cv-final.log` records a complete
  `make check COMPLEXITY_BASE_REF=c288fe77`. Default profile counts
  include 123 Python tests, 10 analyzer tests, 32 compatibility and
  2,638 remaining Rust cases excluding a nested helper. Optimized
  `zcash-testutils` counts were 4, 4, 5, 4, 2, 92 and 1. No live,
  Docker or manual ignored suites.
- Matched 542 source files. Keep `case_outcomes` (CogC 31 to 35) for
  ordered admission, skip and overlap checks on one transcript. Keep
  `compare_provider` (CycC 61 to 64) for paired pricing disclosure.
  The promotion, overlap and query-bearing pricing cases exercise these.
- Missing index entries and blocked stdout remain documented limitations.

## Decisions and acceptance

Preserve [AGENTS.md](../../AGENTS.md) financial and network boundaries,
listener isolation, accepted work through cancellation and restart,
Ironwood-only spendability, existing state formats, exact signed bytes,
and historical inspection. No new ledger, policy cap or network deadline.
Keep live qualification, private state migration, dependency forks,
remote changes and the separate deferred plans out of scope.

### A. Wallet and direct operations

- A1. An external key can be deleted as a cache journal. Extend existing
  filesystem alias probes to fixed SQLite sidecars including cache and
  qualification files. A write-only parent can pass creation then fail
  sync. Open existing parent directories before creating state and retain
  handles for sync including relative paths. Test refusal, retry, aliases,
  and existing wallet access. Update [wallet CLI](../wallet-cli.md).
- A2. Missing outer authority can let a native retry replace an accepted
  limit. Restrict first acceptance to a real reservation without prior
  work. Test absent and null authority, uncapped inner null, changed policy,
  fresh retry and signed recovery. A3. Indexed request identity can disagree
  with encrypted terms. Share verified lookup between status and reservation.
  Test transposed references with no unrelated instructions or writes.
  Update [wallet rotation](../wallet-rotation.md).

- A4. Review found missing syncs for bare backup destinations and new
  state ancestors. Open containing directories before creation and sync
  each new entry. Test nested paths, refusal and retry.

### B. Inputs and availability

- B1. rmcp 3.9.0 and serde_json 1.0.154 in Cargo.lock can collapse repeated
  arguments before validation. Route both bounded HTTP and framed stdio
  through strict JSON before map conversion. Preserve authentication,
  transport limits, lifecycle and normal request handling. Exercise both
  wires with duplicates, imprecise numbers and valid requests. Assert no
  dispatch for rejected calls. Update [architecture](../architecture.md)
  and [agent sources](../agent-sources.md).
- B2. One restore collision disables unrelated listeners. Isolate ambiguous
  registrations before publication, retaining global identity and capacity
  checks. Test pricing start gates and healthy peers. B3. Subscription
  failure can erase charge uncertainty. Preserve that evidence through
  readiness errors without replay. Check [network policy](../network-egress.md).
- B4. A rejected pricing URL can appear in comparison packets. Filter current
  and prior display while comparing actual sources and preserving exact
  archived inputs. Check serialization with a synthetic query. Update
  [provider maintenance](../provider-updates.md).

- B5. Poll shutdown during stdio initialization. Test an open pipe after
  ping, preserving normal drain and cover reporting.

### C. Qualification and tooling

Use the [runbook](../../tests/live/INTEGRATION.md) and update the
[reference](../../tests/live/INTEGRATION_REFERENCE.md).

- C1. A promotion and a depletion admission can refer to different payers.
  Tie current round proof to the triggering READY wallet, slot, generation
  and ordered evidence. Test earlier attempts and mismatches without
  releasing skipped work or certifying the next round.
- C2. Nonempty malformed hashes can qualify a case total. Share typed
  resolution validation across observation and proof consumers. Test an
  invalid earlier non-use beside a later verified debit.
- C3. A read can outlast the unsigned dispatch window. Recheck the session
  and case windows after the read. Test a clock crossing without dispatch.
- C4. An early run can consume its Tor evidence path. Check eligibility
  before creating evidence while retaining final admission. Test future
  windows without changing existing evidence.
- C5. A positional binding file can pass decoding. Require a named object
  like registered evidence. Test both forms.
- C6. Cargo can pass empty filtered selections. Require a positive count
  per treasury invocation including diagnostics and propagate failures.
  Test zero, ignored, failed and passing cases. Update [testing](../testing.md)
  and [scripts](../../scripts/README.md) as needed.

## Checks

Use [validation order](../testing.md#validation-order-and-continuation)
and [complexity review](../../tests/COMPLEXITY.md#review-discipline).
Run applicable selections sequentially on stable sources.

```sh
git diff --check c288fe77
make check-static COMPLEXITY_BASE_REF=c288fe77
make check-clippy check-compat
make test CARGO_ARGS='--lib --test cli_contracts --test network_audit'
make test CARGO_ARGS='--test server --test deployment --example provider_updates'
make test CARGO_ARGS='--test integration_preparation --example live_integration'
make check-default-remaining check-proving check-lifecycle check-codec
```

Use focused filters during implementation. Complete the ordered offline
stages on the final code or run `make check COMPLEXITY_BASE_REF=c288fe77`.
Record counts, profiles, gaps and local log paths. At I, II and III review
the cumulative changes and recurring causes, then squash only eligible
local fixups and verify parity and independent review. At F review the
combined diff, history, owning guides, [writing style](../writing-style.md)
and links. At X remove the completed plan and index entry after convergence,
check anchors and whitespace, and independently review the plan-free diff.
