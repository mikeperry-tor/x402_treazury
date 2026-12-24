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
- **Fresh, non-author isolation:** Every independent review or audit must run
  in a newly spawned subagent with a fresh conversation and no prior turns or
  inherited history, so prior context and authorship do not anchor the reviewer
  to the author's assumptions or hide blind spots. Give the subagent the
  parent's full inherited capability set (shell commands, Git history,
  scripting, MCP tools, and network access -- not a limited read-only subagent
  type that blocks Git history or MCP tools), and instruct it in its brief to
  perform a read-only review without modifying files or repository state. Never
  reuse the implementation agent or a prior review conversation, and never have
  a reviewer review changes they suggested.
- **Broad review scope and additive coordinator guidance:** Every independent
  review verifies compliance with `AGENTS.md` rules and inspects freely for
  other bugs, concurrency or lock races, financial or network regressions,
  failure-mode gaps, edge cases, or simpler alternate designs -- never limiting
  the review to a fixed checklist. Pre-existing bugs, simplification
  opportunities, and documentation or writing-style issues encountered in
  touched or surrounding code are valid findings (existing code is not
  precedent). Significant pre-existing bugs or rule violations noticed
  elsewhere in the repository are also valid findings; do not expand reviews to
  search unrelated code for minor edge cases or minor style issues.
  Coordinators may add targeted review questions, risk areas, or audit angles
  to the brief as suggestive, additive focus areas without restricting what the
  reviewer may examine or report. When running parallel or multi-angle audits,
  assign distinct audit questions as additive focus areas (never exclusively)
  so each auditor still inspects freely for other defects and prior issues, and
  have each auditor flag scope or method gaps.
- **Coordinator responsibilities and factual briefs:** The coordinating agent
  integrates findings, parallelizes independent analysis where useful, assigns
  clear file ownership for delegated edits, avoids fixed reviewer counts or
  duplicate checks without a concrete reason, and owns completion. Keep
  reviewer briefs factual rather than persuasive: supply user intent,
  constraints, scope, starting baseline SHA, exact reviewed commit SHA or
  uncommitted snapshot (including new files), preserved financial and network
  invariants, active plan (when reviewing planned work), owning guides,
  validation evidence, and known gaps, with access to the checkout and Git
  history. Include prior findings when the review needs them (such as fixup
  reviews and integration-boundary sweeps for recurring causes), and omit them
  when requesting an independent pass without prior findings.
- **Uncommitted snapshots:** When reviewing an uncommitted snapshot, identify
  the base SHA, exact diff, and contents of new files. Correct findings in the
  uncommitted patch, then independently review the resulting commit SHA once
  committed; reviewing an uncommitted snapshot never replaces reviewing the
  committed SHA because staging errors, omitted new files, or last-minute edits
  can change what lands in Git.

### Per-commit and fixup tracking

- Independently review each implementation or phase commit SHA, each review
  round's `--fixup` commit or commits (multiple `--fixup` commits produced from
  one review round may be reviewed together in one pass), and each standalone
  fix commit as work progresses. Each `--fixup` or standalone fix review
  verifies the fix (and its regression coverage for code or behavioral defects)
  and checks the touched module or guide and immediate siblings or callers for
  the same defect class. When a `--fixup` or standalone fix corrects a defect
  at a split or duplicated boundary (see
  [Simplification and complexity challenge](#review-method-and-findings)),
  flag the split boundary itself as a finding so recurring failure classes
  trigger consolidation rather than another local patch. Treat a **third**
  `--fixup` or standalone fix for the same failure class or split boundary on
  the same branch as an immediate stop-and-consolidate trigger: collapse the
  shared boundary directly (or schedule a focused consolidation slice) instead
  of landing a fourth local patch.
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
  replace the fragile code (updating the plan or scheduling a focused
  consolidation slice if needed) instead of adding more incremental fixups or
  point fixes. In each boundary fix round, commit fixes or refactors for
  series-introduced work as `--fixup` commits targeting the introducing phase
  commit (or `git commit --fixup=amend:<superseded-SHA>` when replacing an
  entire phase), and land boundary consolidation for clustered pre-existing
  standalone fixes as a dedicated consolidation commit or slice. Run one fresh
  boundary re-review covering both the new commits and the updated boundary
  diff until zero unresolved material findings remain. If the coordinator
  declines a proposed alternate design, record why the current design is
  necessary.

### Local-branch squashing and post-squash review

- **Local-branch squashing boundary:** Only squash `--fixup` or `--fixup=amend`
  commits within the local unpublished working branch. Never rewrite commits
  prior to the working branch's starting baseline or any shared, pushed, or
  open-PR history without explicit user authorization (which breaks
  collaborator checkouts and invalidates open PR review context). On a pushed
  or open-PR branch without rewrite authorization, put fixes in normal
  follow-up commits rather than `--fixup` commits.
- **Boundary squash and post-squash pass:** Once the integration-boundary
  review converges, if any `--fixup` or `--fixup=amend` commits exist in the
  boundary, squash them into their introducing or superseded commits (replacing
  the superseded commit's message when amending a full phase) on the local
  unpublished working branch, keeping plan commits, logical implementation
  commits, and standalone fix commits clean and intact (do not squash away plan
  commits). Then verify tree parity (`git diff <pre-squash-HEAD> HEAD` is
  empty), rerun invalidated checks per
  [validation order and continuation](../testing.md#validation-order-and-continuation),
  and run a fresh independent **post-squash review** on the resulting clean
  squashed commits. Run both the pre-squash boundary review (over unsquashed
  `--fixup` commits for pattern matching) and the post-squash review (over
  clean squashed commits) because each form surfaces different bugs.
- **Zero-fixup boundary:** If zero `--fixup` or `--fixup=amend` commits were
  produced in the boundary, no squash or post-squash review is needed.
- **Post-convergence defects (post-squash, whole-changeset, or cleanup):** If a
  post-squash review, whole-changeset review, or plan-free cleanup review finds
  a material defect after the pre-squash boundary pass has already converged,
  resolve it with `--fixup` and squash into the introducing or cleanup commit
  on the local unpublished branch (or use a normal follow-up commit on a pushed
  or open-PR branch without rewrite authorization), verify tree parity
  (`git diff <pre-squash-HEAD> HEAD` is empty) when squashing, rerun
  invalidated checks, and re-review the resulting clean diff in one pass under
  the 3-review-round limit below. An optional late-stage simplification may be
  accepted once (still following the same commit or squash, tree-parity
  verification when squashing, invalidated check reruns, and combined
  re-review); defer further optional simplifications on subsequent rounds
  rather than re-triggering the loop.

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
    exact SHA and the combined state when its brief and inspection explicitly
    examine both. If Round 1 finds defects, commit the `--fixup` commits and
    review them in Round 2; if Round 2 is clean, squash into the introducing
    commit on the local unpublished branch, verify tree parity
    (`git diff <pre-squash-HEAD> HEAD` is empty), rerun invalidated checks, and
    run one fresh post-squash review on the clean squashed commit (without a
    separate pre-squash boundary pass). If Round 2 still finds unresolved
    material defects, address them with `--fixup` or refactor and run the full
    integration-boundary simplification review as Round 3; if Round 3 converges
    cleanly, finish with the boundary squash, tree-parity check, invalidated
    check reruns, and post-squash review, and if material findings still remain
    after Round 3 (or if reviewers oscillate), stop and escalate to the user.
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
- **Simplification and complexity challenge:** Look for simpler alternate
  designs, especially ones that rely on existing components, sub-components, or
  dependency guarantees rather than new state, checks, or wrappers, and
  especially when `--fixup` commits or standalone fixes cluster in one area.
  Flag over-engineering, double enforcement (re-checking the same property
  instead of defense in depth; see
  [writing style](../writing-style.md#approved-terms)), duplicated validation
  across stages or entry points, untyped `serde_json::Value` internal
  interfaces, parallel `anyhow` downcast ladders, path re-opens after
  validation, parallel state, fragile ownership, speculative machinery, or
  other overly complex behaviors that can be simplified or removed. When
  callers of a shared trust boundary have legitimate differences (such as
  access mode, parent-directory policy, method retry rules, or payer
  capabilities), model them as a small explicit enum or policy struct passed
  into the single owner rather than splitting into per-caller wrappers,
  parallel validators, or stage-specific copies. Whenever consolidating a
  recurring trust boundary (network egress, private SQLite opening, strict
  untrusted JSON, or parse-boundary secret redaction), pair the single owner
  with a compile-time witness type or lightweight source-audit test (following
  `tests/network_audit.rs`) so future bypasses fail CI rather than relying on
  reviewers to catch drift. Evaluate concrete simplifications against the
  contracts they must preserve without expanding into speculative redesign.
- **Concrete failure scenarios, strict parsing, concurrency, secrets, and test
  boundaries:** Exercise failure scenarios tied to the changed contracts (such
  as concurrent agent calls, competing wallet state resolution, reserve
  generation release and replacement, cancellation, crash and restart,
  blockchain reorgs, Tor outages, and offline and online transitions), tracing
  progress, ownership, recovery, forbidden side effects, and regression
  coverage without demanding unrelated scenarios. Follow
  [testing efficiency](../testing.md#testing-efficiency): request small
  parameterized bounds and lightweight offline synthetic fixtures rather than
  literal multi-hundred-MiB disk fixtures, unnecessary daemon subprocesses, or
  duplicate regression suites when existing regressions already cover the
  invariant.
  - Verify that active security, financial, network, and policy configuration
    parsers reject malformed, ambiguous, or unrecognized fields (for example,
    `#[serde(deny_unknown_fields)]`) rather than silently ignoring them, and
    that untrusted network and storage JSON parsers at financial, security, and
    routing boundaries reject duplicate keys and preserve exact numeric
    representations rather than silently accepting last-key-wins `Value` or map
    decoding, so typos or malformed inputs cannot silently weaken security,
    financial, or network policy, while preserving documented best-effort
    handling of unsupported external OpenAPI operations and malformed optional
    history.
  - For changes touching shared, file-locked, or async state read under a lock,
    review by enumeration: list every read site, trace where the value is used
    after releasing the lock, and verify what protects the value between read
    and use (holding the lock through mutation, atomic write-and-replace, or
    generation-tagged recheck on commit).
  - For secret generation, comparison, persistence, and logging, verify CSPRNG
    generation for keys and tokens, constant-time comparisons for secrets and
    authentication material, zeroing of secret and ephemeral key material on
    drop (`zeroize`), atomic restrictive file creation without world-readable
    windows, macOS inherited-ACL rejection, permission preservation across
    backup and restore, parse-boundary redaction of rejected configuration and
    environment values (not only exit-time error downcasting), redaction of
    credentials and upstream prose from logs, redaction of secrets from wire
    outputs, and keeping credentials, upstream error prose, and upstream prose
    that may carry credentials out of caches, previews, and unencrypted state,
    to prevent predictable keys, timing leaks, lingering key material in
    memory, world-readable or ACL-inherited secret windows, and credential
    leaks.
  - Treat production code bypasses and test helpers as part of the security and
    correctness boundary so test shortcuts cannot mask regressions or leak into
    production: production code must not add test-only bypass switches that
    weaken listener authentication, network isolation, Ironwood-only rules, or
    payment caps; positive-path cryptographic and signing tests must exercise
    production verification pathways rather than plaintext or canned success
    results; and test helpers must not weaken policy checks or mutate shared
    process-global state without isolation.
- **Pattern-sweep prior findings and independent bugfixes across the branch:**
  While individual `--fixup` and standalone fix reviews check the touched
  module or guide and immediate siblings or callers for the same defect class,
  integration-boundary reviews and whole-branch combined reviews must inspect
  both accumulated prior findings (and any remaining unsquashed fixups) and
  the full log of independent standalone `fix` commits from the starting
  baseline (`git log <base>..HEAD`). A flattened `git diff <base>..HEAD` hides
  commit-by-commit fix clusters; grouping all independent `fix` commits by
  root structural cause surfaces recurring split boundaries, shared invalid
  assumptions, overly complex or fragile design patterns that can be
  simplified or removed, regression-coverage gaps elsewhere in the branch, and
  whether recurring patterns require a consolidation slice or wider audit
  before completion.
- **Documentation review (technical first, style last):** Substantive
  documentation and plan changes state operational, security, and financial
  facts, so verify technical accuracy before reviewing prose style. Check each
  claim about behavior, commands, defaults, error conditions, financial and
  network boundaries, and qualification limits against the implementation,
  pinned dependencies, and `reference_repos/` checkouts; check that edits
  preserve current operational procedures, recovery steps, error conditions,
  security and financial boundaries, and qualification limits; and perform an
  adversarial check (attacker, gain, and control) on security and financial
  claims. Findings name the source line that contradicts the text. Then check
  structure, complexity, scope, single ownership, valid local links and
  anchors, audience fit (see
  [human-facing vs. reference guides](../writing-style.md#maintain-current-documentation)),
  and [writing style](../writing-style.md) compliance.
- **Verification discipline:** Reviewers verify from the snapshot, source
  inspection, and recorded validation evidence; they must not re-run
  already-run Cargo builds or test suites unless explicitly asked or to confirm
  a suspected finding with the smallest focused check needed (stating what was
  not re-run). Avoiding duplicate runs prevents contention on shared
  `target/debug/x402_treazury` executables, keeps frozen validation artifacts
  intact, and keeps focus on design and logic flaws that passing tests missed.
- **Resolving findings and accurate reporting:** Treat reviewer suggestions as
  proposals rather than automatic scope expansion. Fix material defects before
  dependent work and before declaring completion, apply simplifications that
  remove state, checks, or branches while preserving financial and network
  invariants, explain rejected or deferred items, and re-review when fixes
  invalidate earlier evidence. Report concrete findings, examined areas with no
  issues, and explicit review limits (focused checks do not establish
  repository-wide assurance). Report implementation, validation, and
  independent review status separately; if subagent tooling or fresh
  conversations are unavailable, state which requirement could not be met,
  perform the available checks with their scope and limits, and never claim
  independent review occurred.
