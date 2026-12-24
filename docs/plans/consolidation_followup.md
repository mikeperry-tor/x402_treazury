# Consolidation review follow-up

Address the substantiated review findings on `structural_consolidation_pruned`
from `bf780d0e`. Preserve payment authority, journal ordering, recovery of
accepted work, local inspection, stable storage, and Tor isolation. Keep
historical reports readable and distinguish review suggestions from observed
defects. The review file stays private and untracked.

## Agent handoff protocol

Check the working tree and reconcile the checkpoint table before resuming.
Skip completed rows only when the recorded evidence still applies.

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline bf780d0e..HEAD
git diff --stat bf780d0e..HEAD
git ls-files docs/plans
```

### Execution checkpoints

| Phase | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| Inputs | Strict decoding, payment failures, and registry versions | Pending | Focused suites below | Design | In progress |
| Input review | Check acquisition, diagnostics, and strict JSON | Pending | Targeted checks | Pending | Pending |
| Evidence | Application correlation, typed proofs, and rotation | Pending | Focused suites below | Design | Pending |
| Evidence review | Verify unsigned dependencies and admission failures | Pending | Runner checks | Pending | Pending |
| Supervision | Cancellation, launch, and Tor evidence | Pending | Focused suites below | Design | Pending |
| Guides | Resolve contradictions, ownership, and style | Pending | Links, anchors, ASCII | Pending | Pending |
| Integration | Review fixes together and check offline contracts | Pending | Ordered checks | Pending | Pending |
| Cleanup | Remove the plan and review the final diff | Pending | Links and diff | Pending | Pending |

#### Open findings and next action

Start with input boundaries. Keep the existing history unless the user
authorizes further changes. No publication, live funds, live Tor, dependency
changes, or destructive state operations. Linux, consensus regtest, and
release qualification are separate.

## Implementation and acceptance

Review minor findings with their owners. Check CLI JSON and TLS diagnostics,
Permit2 extensions, wallet settings, funding health, Tor metadata, and
prose-dependent assertions. Keep consistent reads and avoid unnecessary
ownership checks. Exercise unsigned dependencies, invalid admissions,
cancellation before dispatch, and launch failures before publication.
Use library filters `discovery:: payment:: deployment:: rotation::store::`
and `qualification::`, plus the runner suite. At each intermediate review,
inspect the accumulated fixes and complexity before continuing.

Use the [review workflow](../workflows/review.md) for independent design,
exact commits, fixups, and integration review. Separate unrelated defects
into standalone fixes with failing-before regression cases. At integration,
review all fixes from the baseline for recurring causes, compare complexity,
and squash only local fixups after convergence. Verify parity and review
the result. Follow the [planning workflow](../workflows/planning.md) for the
final combined review and plan-free cleanup.

- **Inputs.** Use strict decoding before projecting external or stored JSON.
  Preserve raw framing, opaque data, and recovery contracts. Audit operational
  sources by default. Verify shared failure attribution, destination policy,
  and unsupported registry versions before mutation. Use the [architecture
  guide](../architecture.md), [network policy](../network-egress.md),
  [source guide](../agent-sources.md), and [wallet rules](../wallet-rotation.md).
- **Evidence.** Check current records before dependent dispatch and resumption.
  Keep absent evidence distinct from contradictions, and provider outcomes
  separate from admission failures. Verify unchanged budgets on refusal.
  Keep the SQLite read snapshot and avoid adding new evidence limits.
- **Supervision.** Preserve ownership through cancellation, drain each
  dispatched batch, and reap owned processes. Validate executable identity
  before publishing launch evidence and again at spawn where necessary.
  Exercise cancellation, deadline, symlink, and evidence checks.
- **Guides.** Update the [runbook](../../tests/live/INTEGRATION.md),
  [technical reference](../../tests/live/INTEGRATION_REFERENCE.md),
  [configuration](../configuration.md), [development](../development.md),
  [wallet CLI](../wallet-cli.md), and other owning guides in place.
  Follow [writing style](../writing-style.md). Keep the existing guide map
  unless ownership changes.

The lockfile pins serde_json 1.0.154, Tokio 1.54.1, and x402-chain-eip155
2.0.2. Preserve their framing, cancellation, and offer contracts. The active
storage, discovery, pricing, provider, and wallet plans and deferred live
acceptance do not require changing their interfaces for these fixes.

Follow [validation order](../testing.md#validation-order-and-continuation).
Use `make fmt-check`, `make check-clippy`, and targeted `make test` with
`CARGO_ARGS='--lib'` and owning module filters, plus
`CARGO_ARGS='--test network_audit --test integration_preparation'` and
affected CLI and payment tests. Check nonzero relevant counts. Compare
CogC and CycC with `bf780d0e` per [complexity](../../tests/COMPLEXITY.md).
Finish with `make check COMPLEXITY_BASE_REF=bf780d0e`. Check local links,
anchors, and `git diff --check` for documentation-only changes.
