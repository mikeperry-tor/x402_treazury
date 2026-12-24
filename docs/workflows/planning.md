# Planning workflow

This guide owns the lifecycle of implementation plans under `docs/plans/`. Use
it alongside [AGENTS.md](../../AGENTS.md),
[the independent review workflow](review.md),
[writing style](../writing-style.md),
[validation order and continuation](../testing.md#validation-order-and-continuation),
and [the documentation index](../README.md). Review isolation, reviewer briefs,
`--fixup` tracking, integration-boundary review, squashing mechanics, and
convergence limits live in [review.md](review.md); durable operating contracts
live in their owning guides under `docs/`.

Write a committed plan under `docs/plans/` when the user asks for one, when
continuing an open plan, or when staged work genuinely spans multiple dependent
phases with distinct design decisions, commit boundaries, and review
checkpoints. Standalone non-trivial changes and trivial edits follow
[review.md](review.md#scope-isolation-and-briefs) without a plan file.

## Create and commit the active plan

Before starting substantial planned work, report the working branch, starting
baseline SHA, and plan path, then create or update the plan and commit it
locally before implementing it (preserving unrelated workspace changes) so
design review and final combined review share a fixed baseline of intended
scope and invariants. If an up-to-date plan is already committed, do not
duplicate it.

A complete plan must:

- State user intent, scope, current status, starting baseline SHA, preserved
  financial, network, and state-compatibility invariants, owning guides, and
  named deferrals, keeping observed facts separate from proposals and open
  assumptions. Cite pinned `Cargo.lock` or `vendor/` revisions rather than
  assuming a `reference_repos/` checkout matches.
- Justify any new state transition, persistent record, configuration option,
  limit, or abstraction against a concrete requirement to avoid carrying unused
  complexity and state-compatibility burden; do not build a framework for
  hypothetical future integrations.
- List missing coverage, unresolved decisions, and any action outside current
  task authorization (such as live-funded qualification, dependency vendoring,
  pushing or merging, or destructive state changes).
- Check active and deferred plans under `docs/plans/` for shared-interface
  conflicts and reconcile them before editing shared modules so superseded
  names, schemas, or contracts are not reintroduced.
- Define ordered phase commit boundaries with stable identifiers, coherent
  behavior, consumers to update, and acceptance evidence. Pair each
  implementation commit with its tests and permanent documentation updates, and
  pair behavior removals with their replacement or recovery path. Keep each
  phase a self-contained, testable, reviewable unit rather than splitting
  phases merely to inflate commit or review counts.
- Name the review checkpoints: pre-implementation design review, intermediate
  integration boundaries at major ownership or architecture shifts (for large
  multi-phase plans), and the final integration and combined review. State each
  boundary's phase scope, required evidence, and exit criteria.
- Specify exact-SHA, fixup, complexity, and integration review evidence
  following the validation order in [docs/testing.md](../testing.md) rather
  than inventing a second test matrix.
- Identify permanent documentation destinations and `AGENTS.md` guide links for
  enduring rules, including writing-style review and completed-plan cleanup in
  acceptance criteria. For cross-component or cross-provider work, place each
  shared contract once in its owning guide and link from elsewhere rather than
  duplicating it.
- Include an `## Agent handoff protocol` section with a
  `### Execution checkpoints` subsection near the top of the plan so a fresh
  independent agent can resume work without prior conversation history (see
  [Agent handoff and progress updates](#agent-handoff-and-progress-updates)).

Run an independent design review before substantive implementation per
[review.md](review.md#scope-isolation-and-briefs). Resolve material findings
before building on those decisions; re-run pre-implementation design review
only when revisions change slice architecture, trust-boundary ownership, or
financial, network, or security invariants (subject to the
[3-review-round escalation limit](review.md#convergence-limits-and-combined-diff-exceptions)).
Localized factual or compatibility corrections to an already-reviewed plan
(such as pinned SDK fields, existing index or tombstone preservation, concrete
test filters, or tighter test bounds) do not require another pre-implementation
design-review cycle; verify them during phase implementation review.

## Agent handoff and progress updates

Assume any execution turn can stop mid-plan (for example, due to usage limits
or switching agents). Structure every active plan so an incoming agent can
determine the exact state from Git and the plan file alone, without reading
prior transcripts or redoing finished work.

### Required handoff structure

Place `## Agent handoff protocol` directly after the opening objective and
status block, using two standard parts:

1. **Resume steps (under `## Agent handoff protocol`):**
   - List the exact read-only commands an incoming agent runs first to reconcile
     the checkout with the plan (for example, `git status`, `git log`, or
     branch ref listings when tracking multiple refs).
   - State the rule for skipping items already marked `Done` whose recorded
     commits and evidence match the checkout.
   - Reference or inline the self-contained build, test, and verification
     commands (such as `make` targets, `CARGO_ARGS`, `TEST_ARGS`, feature
     flags, or fixture commands) so the incoming agent does not rediscover
     flags, feature sets, or paths.
2. **Checkpoint table (under `### Execution checkpoints`):**
   - Maintain one canonical Markdown table covering every phase, commit
     boundary, integration boundary, planned pause, or cleanup step in
     execution order. Include columns for `Phase or item`, `Target`,
     `Commit or ref`, `Validation`, `Review`, and `Status` (plans that track
     extra per-item artifacts, such as crate pins or provider targets, may add
     concise columns while keeping these core fields).
   - Restrict `Status` to four values: `Pending`, `In progress`, `Blocked`, or
     `Done`. Never mark an item `Done` until its required validation and review
     checkpoints have passed, so an incoming agent resuming from the table does
     not skip unverified work. When an item is `Blocked`, keep `Status` set to
     `Blocked` and record the one-line blocker under
     `#### Open findings and next action`.
   - Include a short `#### Open findings and next action` bullet list directly
     below the table whenever a mid-phase next step, active blocker, or
     unresolved review finding exists.

### Updating progress in place

Keep plan updates uniform across agents so plans do not accumulate ad-hoc
diaries, create noisy commit churn, or conflict during boundary squashes:

- **Edit checkpoints in place:** Update the matching row in
  `### Execution checkpoints` with the new commit SHA, validation outcome,
  review status, and `Status` value instead of appending dated status
  paragraphs, chronological prose logs, or per-command narratives to the plan.
- **Prune resolved items:** Remove fixed blockers, resolved review findings,
  and superseded next actions from `#### Open findings and next action` once
  verified, rather than crossing them out or keeping a running diary. Keep
  concise review dispositions, root causes, and post-squash commit references
  (or provisional reviewed SHAs and fixup SHAs during a mid-boundary pause or
  handoff, refreshed in place after the boundary squash) in the matching
  checkpoint row or a short review summary subsection; pre-squash boundary
  reviewers receive the current boundary's provisional commits, unsquashed
  fixups, and prior findings via the reviewer brief and Git history.
- **Keep raw evidence and private ledgers out of Git:** Store verbose test
  logs, generated reports, diagnostic outputs, and private financial ledgers in
  ignored local directories (such as `target/`) or private external storage,
  and record only a brief outcome summary and local path in the checkpoint row.
  Plan commits may include small redacted supporting fixtures and documentation
  corrections (stripping credentials, private keys, and unredacted upstream
  error prose per
  [AGENTS.md](../../AGENTS.md#logging-diagnostics-and-output-limits)).
  If a plan cites a live external provider, Base RPC, or NEAR Intents
  observation without a committed fixture yet, date the observation and state
  when its fixture will be added (reviewers treat it as unverified until
  captured). Unavailable checks count as missing coverage, never passes.
- **Keep plan history accurate until cleanup:**
  - Later edits to reviewed work invalidate prior review evidence; reopen
    matching checkpoint rows and revalidate invalidated checks.
  - Retain implemented steps, identifiers, intended behavior, and acceptance
    criteria instead of deleting completed steps during execution, and mark
    superseded decisions with their rationale rather than silently rewriting
    original intent, so incoming agents and final combined reviewers can audit
    completed work against original scope.
  - Update maintained guides alongside the implementation they describe; plan
    notes never replace maintained documentation.
- **Batch checkpoint commits around integration boundaries:** Never include
  checkpoint updates in `--fixup` commits, and avoid recording provisional
  phase SHAs in later phase commits before a boundary squash (autosquash
  rewrites those SHAs and can conflict on `docs/plans/*.md`). Record the final
  squashed phase SHAs and boundary review outcome **after** the boundary squash
  completes -- either in the first phase commit of the next group or in a
  standalone checkpoint commit after the final boundary. When pausing
  mid-boundary or handing off before a squash, record the provisional reviewed
  SHAs, fixup SHAs, validation evidence, and prior dispositions in a standalone
  checkpoint commit so the next agent inherits committed progress, then refresh
  rewritten SHAs in place after the boundary squash. Keep distinct
  plan-creation, pause or handoff checkpoint, and cleanup commits intact on the
  branch (never squash away plan commits) so Git history preserves the plan and
  review record.

### Planned pauses and multi-stage transitions

When a plan pauses for separate intervening work (such as a release, dependency
upgrade, or separate plan before a later phase), keep the handoff bounded in
three steps:

- **Before pausing:** Update the opening status block, completed checkpoint
  rows, and `#### Open findings and next action` in place. Keep verification
  commands, test lists, conflict rules, and later-phase instructions intact so
  the resuming agent does not have to rediscover them.
- **During intervening work:** Restrict edits in the paused plan to updating
  the opening status block, marking any pause row `Done`, recording follow-up
  fixes and the next action for resuming under
  `#### Open findings and next action`, and updating owned provenance or
  baseline references.
- **On resume:** Update the opening status block and mark the resumed phase
  `In progress`. Reset `Validation`, `Review`, and `Status` to `Pending` for
  any rows invalidated by the new baseline or intervening changes (updating
  each row's `Target` where changed and keeping prior refs until replaced),
  while leaving valid earlier phase, boundary, and pause rows `Done`.

## Implement phases and pass integration boundaries

Execute phases in order using [review.md](review.md). Stage only named intended
files, keep incomplete checkpoints marked `Pending`, `In progress`, or
`Blocked`, and never report them as completed phases.

Include consumer updates, focused checks, and maintained guide edits alongside
code changes rather than deferring them. Follow
[validation order and continuation](../testing.md#validation-order-and-continuation),
reusing still-valid evidence after localized edits and running feature
configurations sequentially.

1. **Validate and commit each phase:** Run the selected checks for the phase,
   verify that filtered test runs execute nonzero tests, commit the phase with
   its unit tests and owning guide updates, and run an independent per-commit
   review on the exact phase SHA.
2. **Track fixes cleanly:** Use
   [per-commit and fixup tracking](review.md#per-commit-and-fixup-tracking) to
   separate series-introduced defects (`--fixup`) from standalone bug fixes,
   pre-existing bugs, and significant unrelated rule violations, keeping
   `--fixup` commits unsquashed until the next integration boundary.
3. **Pass each integration boundary:** At each named intermediate or final
   integration boundary, run the pre-squash boundary review, complexity review
   (for substantive Rust refactors and architecture boundaries), and local
   boundary squash plus post-squash review per
   [integration boundaries and simplification](review.md#integration-boundaries-and-simplification)
   and
   [local-branch squashing and post-squash review](review.md#local-branch-squashing-and-post-squash-review).
4. **Update checkpoints after squash:** Once the boundary converges and any
   boundary squash finishes, record the final phase SHAs and boundary outcome
   in `### Execution checkpoints`. Do not start dependent phases on unresolved
   material findings, and apply the
   [3-review-round escalation limit](review.md#convergence-limits-and-combined-diff-exceptions).

Keep plan-review boundaries clear: new checks or hardening must address a
concrete threat or invariant within the agreed trust model, reviewer
suggestions are proposals rather than automatic scope expansion, and delegating
work to subagents never grants extra access, spending, vendoring, or
publication authority.

## Whole-changeset review before plan removal

Keep the committed plan intact through the final integration boundary and any
user review rounds. After the final integration boundary converges and required
plan-completion validation succeeds, run a whole-changeset review loop before
deleting the plan unless the
[unchanged single-boundary diff exception](review.md#convergence-limits-and-combined-diff-exceptions)
applies:

1. Have a fresh independent reviewer inspect the **net combined diff from the
   starting baseline (`git diff <base>..HEAD`) as one unit**, along with the
   summary of prior findings across phases and an **independent bugfix
   consolidation pass** over all standalone `fix` commits in
   `git log <base>..HEAD` (per
   [review.md](review.md#integration-boundaries-and-simplification) and
   [review.md](review.md#review-method-and-findings)), verifying the plan's
   acceptance criteria, unchanged boundaries, recurring structural causes
   across both fixups and independent bugfixes, complexity discipline for
   substantive Rust changes, and maintained guides for factual accuracy,
   consistency with dependent plans, and
   [writing style](../writing-style.md) compliance.
2. Evaluate findings and documentation issues against authorized scope and
   preserved financial, network, and state-compatibility invariants.
3. Resolve material defects (and at most one optional late-stage
   simplification) per the
   [post-convergence defect rule](review.md#local-branch-squashing-and-post-squash-review),
   refresh any rewritten `Commit or ref` SHAs in `### Execution checkpoints`,
   and repeat step 1 with a fresh reviewer over the updated net diff until a
   clean pass finds zero remaining material defects (subject to the
   [3-review-round escalation limit](review.md#convergence-limits-and-combined-diff-exceptions)).

Do not remove a plan while required validation, review, or user review rounds
remain pending, because reviewers and users still need the committed plan to
audit the implementation against original acceptance criteria and documented
deviations.

## Complete the plan and clean up

Once the whole-changeset review loop and user review rounds pass cleanly, remove
the completed plan on the same working branch (unless the user asks to retain
it as a reference, in which case keep it marked as a reference):

1. **Ensure owning documentation is complete:** Verify that maintained guides
   hold all enduring rules, contracts, qualification status, and limitations
   (compliant with [writing style](../writing-style.md) and linked from
   `AGENTS.md`) without execution chronology or retired phase or checkpoint
   codes.
2. **Separate unfinished work:** Move any genuinely deferred work into a
   focused active or deferred plan with a concrete next action and acceptance
   criteria. Deferring a finding never waives a financial, security, or
   acceptance requirement. Do not create extra plans or guides for incidental
   ideas.
3. **Delete the completed plan:** Remove the completed plan file from
   `docs/plans/` (Git history preserves it; do not create a completed-plan
   archive), update inbound links and dependent plans to point to the owning
   guides, verify local links and `git diff --check`, and commit the cleanup on
   the same working branch. Do not squash away plan commits or build a separate
   plan-free branch unless explicitly requested.
4. **Review the final plan-free branch:** Run a fresh independent review over
   the cleanup commit and the final plan-free combined diff
   (`git diff <base>..HEAD`). If material defects emerge, resolve them per the
   [post-convergence defect rule](review.md#local-branch-squashing-and-post-squash-review)
   until clean (subject to the
   [3-review-round escalation limit](review.md#convergence-limits-and-combined-diff-exceptions)).

Respect [authority limits](../../AGENTS.md#authority-limits) for history
rewrites, pushing, merging, vendoring dependencies, live-funded qualification,
and private state. Existing task authorization remains valid; do not repeatedly
ask for approval on already-authorized work. Documentation and Git cleanup
never alter or delete private financial ledgers.

## Report state at handoff

When executing a plan, verify before handing off to the user that the opening
status block, `### Execution checkpoints`, and
`#### Open findings and next action` (for in-progress plans) match the checkout
per [Updating progress in place](#updating-progress-in-place). Keep the summary
proportional to the task and report:

- What changed.
- Working branch, starting baseline SHA, and reviewed HEAD SHA (or uncommitted
  state).
- Plan status and whether completed-plan cleanup is finished (for planned
  work).
- Validation commands run, their results, and any omitted checks or limits.
- Independent reviews performed (including any targeted focus areas provided)
  and any unavailable reviews.
- Outstanding findings, blockers, material limitations, or next steps.

Distinguish implementation completion, validation completion, independent
review completion, and permission to push, merge, vendor, or run live-funded
operations.
