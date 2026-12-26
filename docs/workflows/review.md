# Independent subagent review workflow

Use independent subagents for design challenge, audits, and implementation
review as a normal part of engineering work, without waiting for a separate
delegation request. Scale review to the change.

Use this workflow alongside [AGENTS.md](../../AGENTS.md) and, for staged
multi-phase work, [the planning workflow](planning.md). This document owns
review isolation, reviewer briefs, `--fixup` tracking, integration-boundary
review, squashing mechanics, convergence limits, and review methods;
`planning.md` links here rather than duplicating these rules.

## Independent subagent review

### Scope, isolation, and briefs

- **Applies independently of plans:** Run independent review for non-trivial
  code, financial, network, provider, behavioral, or substantive documentation
  changes, including standalone fixes and single-commit work that need no plan
  file. Only trivial edits (small documentation tweaks, typo or comment fixes,
  and isolated minor unit-test adjustments) skip independent review.
- **Pre-implementation design review:** Before substantive implementation or
  architectural changes, have an independent design reviewer challenge scope,
  approach, trust boundaries, and necessity. The reviewer verifies assumptions
  against the implementation and pinned dependencies, checks that proposed
  behavior, tests, validation, and documentation agree, identifies removable
  responsibilities, and tests whether a simpler design suffices. Resolve
  material findings before building on that decision.
- **Fresh, non-author isolation:** Every independent review or audit runs in a
  newly spawned subagent with a fresh conversation and no prior turns, so
  authorship never anchors the reviewer or hides blind spots. Give the subagent
  full inherited capabilities (shell commands, Git history, scripting, MCP
  tools, and network access) and instruct it to stay read-only without changing
  files or repository state. Never reuse the implementation agent or a prior
  review conversation, and never have a reviewer review changes they suggested.
- **Broad review scope:** Every independent review checks `AGENTS.md`
  compliance and inspects freely for bugs, concurrency or lock races, financial
  or network regressions, failure-mode gaps, edge cases, and simpler designs
  rather than following a fixed checklist. Pre-existing bugs, simplification
  opportunities, and doc issues in touched or surrounding code (plus
  significant bugs noticed elsewhere) are valid findings without expanding
  reviews into unrelated minor style sweeps.
- **Additive coordinator focus:** Coordinators may add targeted review
  questions, risk areas, or audit angles as suggestive focus areas without
  restricting what the reviewer reports. In parallel or multi-angle audits,
  assign distinct additive focus areas so each auditor still inspects freely
  and flags scope or method gaps.
- **Coordinator responsibilities and factual briefs:** The coordinator
  integrates findings, parallelizes independent analysis where useful, assigns
  clear file ownership for edits, avoids duplicate checks without reason, and
  owns completion. Keep briefs factual rather than persuasive: include user
  intent, constraints, scope, baseline SHA, exact commit SHA or uncommitted
  snapshot, preserved financial and network invariants, active plan, owning
  guides, validation evidence, and known gaps. Include prior findings when
  needed (fixup reviews and boundary sweeps) and omit them for fresh passes.
- **Uncommitted snapshots:** When reviewing an uncommitted snapshot, identify
  the base SHA, exact diff, and contents of new files. Correct findings in the
  uncommitted patch, then independently review the resulting commit SHA once
  committed; reviewing an uncommitted snapshot never replaces reviewing the
  committed SHA because staging errors, omitted new files, or last-minute edits
  can change what lands in Git.

### Per-commit and fixup tracking

- Independently review each implementation or phase commit SHA, each review
  round's `--fixup` commit or commits (one round's fixups may share a pass),
  and each standalone fix commit as work progresses. Each fix review verifies
  the change and regression coverage, then checks the touched module or guide
  and immediate siblings or callers for the same defect class.
  - **Split-boundary escalation:** Flag any fix at a split or duplicated
    boundary (see
    [Simplification and complexity challenge](#review-method-and-findings)) so
    recurring failure classes trigger consolidation. Treat a **third**
    `--fixup` or standalone fix for the same failure class or split boundary on
    one branch as an immediate stop-and-consolidate trigger instead of landing
    a fourth local patch.
- Address review findings for defects introduced by commits in the current
  series with `git commit --fixup=<introducing-SHA>`, including a regression
  test that fails without the fix (for code or behavioral defects). Put each
  standalone bug fix, pre-existing bug, or significant unrelated rule violation
  discovered during other work in its own commit named as a fix in the subject
  (when addressed), with a failing-without-fix regression test (for code or
  behavioral defects) and updated docs, so each bug fix stays independently
  reviewable, bisectable, and cherry-pickable without mixing in unrelated
  refactors or features.
- Keep `--fixup` commits unsquashed until the next **integration boundary** (a
  named intermediate integration boundary in a large multi-phase plan, the
  final integration boundary in a smaller plan, or before final handoff for
  multi-commit standalone work) so the boundary reviewer can spot clustered
  fragility and pattern-sweep recurring causes before history is folded.

### Integration boundaries and simplification

- At each integration boundary, run a fresh independent review over the
  accumulated commits since the previous boundary (or starting baseline), the
  full unsquashed `--fixup` set, complete call chains, validation evidence,
  and all prior findings, plus an **independent bugfix consolidation pass**
  over all standalone `fix` commits (pre-existing or unrelated bugs found
  during testing or review) accumulated in the boundary **and across the
  branch since the starting baseline (`git log <base>..HEAD`)**. Grouping
  independent `fix` commits across boundaries catches recurring structural
  causes that trickle in across phases even when fewer than three land inside
  one boundary; check for recurring causes, cross-phase interactions, coverage
  gaps, and complexity, simplification, or alternate-design opportunities.
- For substantive Rust refactors and architecture boundaries, complete the CogC
  and CycC review in
  [complexity review discipline](../../tests/COMPLEXITY.md#review-discipline)
  and use hotspots to drive simplification.
- Treat a large or clustered set of `--fixup` commits or standalone `fix`
  commits touching the same boundary or failure class as a strong signal that
  the approach or implementation is too fragile or too complex. When that
  happens, the reviewer must diagnose the underlying pattern and propose
  concrete, simpler alternate designs that collapse the shared boundary
  (naming what state, checks, or branches can be removed or unified while
  preserving financial, network, and state-compatibility invariants).
- When a simpler design removes the recurring failure class, refactor or
  replace the fragile code (updating the plan or scheduling a consolidation
  slice if needed) instead of adding more point fixes. Commit fixes for
  series-introduced work as `--fixup` (or `--fixup=amend:<superseded-SHA>` when
  replacing a phase), and land boundary consolidation for clustered standalone
  fixes in a dedicated consolidation commit.
- Run one fresh boundary re-review covering the new commits and updated
  boundary diff until zero unresolved material findings remain. If the
  coordinator declines a proposed alternate design, record why the current
  design is necessary.

### Local-branch squashing and post-squash review

- **Local-branch squashing boundary:** Only squash `--fixup` or `--fixup=amend`
  commits within the local unpublished working branch. Never rewrite commits
  prior to the working branch's starting baseline or any shared, pushed, or
  open-PR history without explicit user authorization (which breaks
  collaborator checkouts and invalidates open PR review context). On a pushed
  or open-PR branch without rewrite authorization, put fixes in normal
  follow-up commits rather than `--fixup` commits.
- **Boundary squash and post-squash pass:** Once the integration-boundary
  review converges, squash any `--fixup` or `--fixup=amend` commits in the
  boundary into their introducing or superseded commits on the local
  unpublished branch while keeping plan, logical implementation, and standalone
  fix commits intact. Verify empty tree diff (`git diff <pre-squash-HEAD> HEAD`),
  rerun invalidated checks per
  [validation order and continuation](../testing.md#validation-order-and-continuation),
  and run a fresh independent **post-squash review** on the clean squashed
  commits so both unsquashed patterns and clean diffs are inspected.
- **Zero-fixup boundary:** If zero `--fixup` or `--fixup=amend` commits were
  produced in the boundary, no squash or post-squash review is needed.
- **Post-convergence defects:** If a post-squash, whole-changeset, or plan-free
  cleanup review finds a material defect after boundary convergence, fix it
  with `--fixup` and squash on the local unpublished branch (or use a normal
  follow-up commit on a pushed or open-PR branch without rewrite authorization),
  verify tree parity when squashing, rerun invalidated checks, and re-review
  the clean diff in one pass under the 3-round limit. One late-stage optional
  simplification may follow the same path; defer further optional
  simplifications on later rounds.

### Convergence limits and combined-diff exceptions

- **Convergence and escalation limit:** Base loop limits on **review rounds**
  (not `--fixup` commit count, since one review may produce multiple separate
  `--fixup` commits across different introducing commits). To prevent unbounded
  agent churn and unresolved architectural tradeoffs from looping without human
  judgment, cap automatic convergence loops at **3 review rounds** per design
  review, per phase, per standalone single-commit series, per integration
  boundary, per post-squash loop, per whole-changeset loop, or per cleanup
  loop. If unresolved material findings remain after 3 review rounds, or if
  successive reviewers oscillate between competing design or simplification
  tradeoffs, stop looping and escalate to the user with the concrete tradeoffs
  and remaining findings.
- **Combined-diff review requirement:** Before completion, ensure a fresh
  independent review covers the net combined diff from the starting baseline
  (`git diff <base>..HEAD`). Per-commit approval never replaces combined
  review, because cross-commit interactions, cumulative complexity, and missed
  call-site updates often appear only in the net diff, with two narrow
  exceptions:
  - **Small single-commit standalone work:** One review may cover both the
    exact SHA and the combined state when its brief inspects both. If Round 1
    finds defects, commit `--fixup` fixes for Round 2; if Round 2 is clean,
    squash locally, verify empty tree diff, rerun invalidated checks, and run
    one fresh post-squash review. If Round 2 still finds material defects, fix
    or refactor and run the full integration-boundary simplification review as
    Round 3 (squashing and post-squash reviewing if clean, or escalating to the
    user if findings remain or reviewers oscillate).
  - **Unchanged single-boundary diff:** If a post-squash (or zero-fixup) final
    boundary review already examined the unchanged net diff
    (`git diff <base>..HEAD`) as a single unit with no subsequent non-plan
    edits -- and already covered required plan-completion validation,
    acceptance criteria, dependent plans, and writing-style compliance -- skip
    a duplicate pre-cleanup whole-changeset review of the same unchanged diff
    (this does not skip the mandatory cleanup review of the plan-free branch in
    [planning.md](planning.md#complete-the-plan-and-clean-up)).

## Review method and findings

- **Independent assessment and source verification:** Record an initial
  assessment before consulting the author's rationale or prior findings (when
  supplied), then reconcile it with prior findings and fixups. Treat commit
  messages, plan rationale, documentation statements, and prior approvals as
  claims to verify against the diff and codebase rather than evidence of
  correctness. Trace surrounding consumers, complete call chains, failure
  paths, unchanged high-risk code (financial ownership, concurrency, network
  policy, documentation handoffs), and test coverage directly. Verify upstream
  and dependency assumptions against pinned code and reference checkouts
  (checking exact revisions).
- **Verify read sites:** Before claiming that a consumer lacks a check, or
  requesting per-consumer tests on a TOML option, environment variable, CLI
  flag, or struct field, name the read site. When no code reads a setting or
  field, say so: a parsed field that carries policy or financial state and is
  never checked, or a config option that no code reads, is itself the finding.
- **Cite the governing rule:** When a finding cites a repository policy or
  workflow requirement, name the governing rule (document and section) so the
  author and maintainers can verify whether the rule applies as intended. A
  finding that asks `x402_treazury` to relax a financial, Ironwood, network,
  or listener-authority refusal must name the governing rule that requires the
  change, or be posed as a question.
- **Audit planned work against the plan:** When reviewing planned work, check
  intended scope, acceptance evidence, documented deviations, missing portions,
  unsupported completion claims, and unexplained departures. Agreement with the
  plan does not establish correctness.
- **Simplification and complexity challenge:**
  - **Prefer existing guarantees:** Look for simpler designs that rely on
    existing components or dependency guarantees rather than new state,
    checks, or wrappers, especially when `--fixup` or standalone `fix` commits
    cluster in one area.
  - **Collapse split boundaries:** Flag over-engineering, double enforcement
    (re-checking the same property instead of defense in depth; see
    [writing style](../writing-style.md#approved-terms)), duplicated validation,
    untyped `serde_json::Value` internal plumbing, parallel `anyhow` downcast
    ladders, path re-opens after validation, and speculative machinery. Model
    legitimate caller differences (access mode, directory policy, method retry
    rules, or payer capabilities) as a small enum or policy struct passed into
    one owner rather than parallel wrappers.
  - **Guard consolidated boundaries:** Pair a consolidated trust boundary
    (network egress, private SQLite opening, strict untrusted JSON, or
    parse-boundary secret redaction) with a compile-time witness type or
    lightweight source-audit test (as in `tests/network_audit.rs`) so future
    bypasses fail CI. Evaluate concrete simplifications against the contracts
    they must preserve without expanding into speculative redesign.
- **Failure scenarios and concurrency:** Exercise concrete failure scenarios
  tied to changed contracts (concurrent agent calls, competing state
  resolution, reserve release and replacement, cancellation, crash and restart,
  reorgs, Tor outages, and offline and online transitions), tracing progress,
  ownership, recovery, and forbidden side effects. Follow
  [testing efficiency](../testing.md#testing-efficiency): prefer small
  parameterized bounds and offline synthetic fixtures over oversized disk
  fixtures or duplicate suites.
  - **Strict parsing and untrusted JSON:** Verify compliance with
    [AGENTS.md](../../AGENTS.md#financial-and-network-boundaries) and
    [strict JSON decoding](../architecture.md#strict-json-decoding).
  - **Shared and locked state:** For shared, file-locked, or async state read
    under a lock, list every read site, trace post-lock use, and verify what
    protects the value between read and use (holding the lock, atomic replace,
    or generation-tagged recheck on commit).
  - **Secrets, permissions, and redaction:** Verify CSPRNG keys and tokens,
    constant-time comparison, `zeroize` on drop, atomic owner-only file
    creation, macOS inherited-ACL rejection, permission preservation across
    backups, and the redaction rules in
    [AGENTS.md](../../AGENTS.md#logging-diagnostics-and-output-limits).
  - **Production and test boundaries:** Reject test-only production bypass
    switches, verify crypto and signing tests exercise production checks, and
    keep test helpers isolated from process-global state.
- **Pattern-sweep across the branch:** Individual `--fixup` and standalone fix
  reviews check the touched module or guide and its immediate siblings;
  integration-boundary and whole-branch combined reviews also perform the
  cross-branch standalone `fix` sweep defined in
  [Integration boundaries and simplification](#integration-boundaries-and-simplification)
  to catch recurring split boundaries, shared invalid assumptions, and
  coverage gaps hidden by a flattened diff.
- **Documentation review (technical first, style last):** Verify technical
  claims (behavior, commands, defaults, error conditions, financial and network
  boundaries, and qualification limits) against code, pinned dependencies, and
  `reference_repos/` before checking prose style, and perform an adversarial
  check (attacker, gain, control) on security and financial claims (citing the
  contradicting source line). Then check structure, single ownership, local
  links and anchors, audience fit
  ([human-facing vs. reference guides](../writing-style.md#maintain-current-documentation)),
  and [writing style](../writing-style.md).
- **Verification discipline:** Reviewers verify from the snapshot, source
  inspection, and recorded validation evidence; do not re-run already-run Cargo
  builds or tests unless explicitly asked or to confirm a suspected finding
  with the smallest focused check needed (stating what was not re-run).
- **Resolving findings and accurate reporting:** Treat suggestions as proposals
  rather than automatic scope expansion. Fix material defects before dependent
  work or completion, apply simplifications that preserve financial and network
  invariants, explain rejected or deferred items, and re-review invalidated
  evidence. Report concrete findings, checked clean areas, and explicit review
  limits, keeping implementation, validation, and independent review status
  separate (never claim independent review occurred if fresh subagents were
  unavailable).
