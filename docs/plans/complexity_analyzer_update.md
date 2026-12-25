# Complexity analyzer update

Decide whether a newer Mozilla `rust-code-analysis` can parse the project's
Rust directly and retire the C-string and `unsafe extern` workarounds.
Keep the current pin if the change loses report fidelity or costs more to
maintain than the two workarounds.

**Status:** Planned from ancestor baseline
`5485e8ee5167f3a7d6d3f5255c1c01eac4a84924`. No candidate has been selected
or tested under this plan. The
[complexity guide](../../tests/COMPLEXITY.md#interpretation-and-parser-qualification)
describes how the pinned analyzer handles both syntax gaps.

## Agent handoff protocol

From the repository root, reconcile the checkout before resuming.

```sh
git status --short --branch
git rev-parse HEAD
git log --oneline 5485e8ee5167f3a7d6d3f5255c1c01eac4a84924..HEAD
git diff 5485e8ee5167f3a7d6d3f5255c1c01eac4a84924 HEAD -- Cargo.lock tools/complexity scripts/complexity.py scripts/dependency_audit.py
```

Skip Done rows whose refs and evidence still match. Reopen invalidated rows
after intervening changes. Record the execution revision, candidate identity,
results, and ignored artifact paths in the table. Follow the
[planning workflow](../workflows/planning.md#updating-progress-in-place).
Use the [verification commands](#verification) below. Treat unavailable
checks as missing evidence. Mark B Done without a trial only after review
confirms there is no viable candidate and records why in its row.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| A | Assess upstream and select a candidate or retain the pin | Pending | Source and dependency comparison | Design | Pending |
| B | Test the candidate in isolation if viable | Pending | Rebuild, audit, and paired reports | Experiment and decision | Pending |
| C | Adopt or retain | Pending | Verify the selected outcome | Exact commit | Pending |
| I | Integrate and review the complete change | Pending | Required checks and guides | Boundary and combined diff | Pending |
| D | Remove this plan and its index entry | Pending | Links and diff | Cleanup and final diff | Pending |

#### Open findings and next action

- Start A by checking whether a published release covers both syntax gaps.
  Verify the available sources before repeating the Git trial.

## Baseline and scope

[The helper](../../tools/complexity/Cargo.toml) pins the registry release
`0.0.25`. [Cargo.lock](../../Cargo.lock) resolves Tree-sitter `0.20.9` and
`tree-sitter-rust` `0.20.3`. The helper shares the workspace lockfile and
sits outside the default package selection. The earlier trial of
`50f61cd7b675beda39d006f40ef8d1cd5f53153b` fetched unrelated submodules
and stopped before lockfile generation finished. It identified five extra
Git sources to check. Native syntax support and score parity remain open.

Limit changes to development tooling, its tests, dependency resolution, and
owning guides. Preserve the application dependency graph, financial and
network behavior, persisted formats, toolchain and profile pins, and
release sandbox. Leave [vendor retirement](vendor_retirement.md) and
[Linux CI acceptance](deferred/release_followups.md) with their owners.
Follow the [dependency policy](../development.md#dependency-vendoring).
Exclude vendoring, forks, maintained dependency checkouts, manual edits to
Cargo caches or reference repositories, live funds, private state, pushes,
and merges.

## A. Assess upstream

Compare eligible registry releases and, if needed, an exact upstream Git
revision. Prefer a published version when it meets the same requirements.
Inspect the manifests, grammar versions, submodules, compiler requirements,
and upstream changes to metric trees. Before retrying the
[earlier Git revision](#baseline-and-scope), identify what changed since
the trial. Estimate the fetch, audit, and CI cache impact from
the dependency diff and [workflow inputs](../../.github/workflows/ci.yml).

Record a candidate and rationale or a concrete reason to retain the pin.
If no candidate is viable, take the retention path in C. A fetch failure
leaves parser behavior unknown. Record missing prerequisites separately
from defects.

## B. Test compatibility

Keep the experiment in an isolated copy of the project with Git history
at the execution revision. Use no local dependency patches. Save both
reports before deciding. A and B produce evidence for C. Keep experimental
changes out of branch history.

1. Capture a baseline report. Change only the helper dependency and required
   integration code in the trial. Resolve the candidate once, review every
   lockfile change, and separate network preparation from a fresh locked
   offline build. Compare application package versions, sources, and enabled
   features across the default and test configurations. Verify frozen
   workspace metadata still resolves after
   [release input preparation](../reproducible-builds.md#prepare-inputs).
2. Follow the [local dependency audit](../../scripts/README.md#local-dependency-advisory-assessment)
   for both lockfiles using the same pinned advisory database before and
   after. Map every path and Git package, including nested crates, to its
   manifest. Verify clean Git revisions, assess findings, and record the
   recurring cost of new mappings. Keep existing provenance checks intact.
3. Feed unmodified Rust to both `syn` and Tree-sitter. Adapt tests that
   inspect rewritten bytes to check native parsing, locations, and scores.
   Cover C strings (including raw and multiline literals), `unsafe extern`,
   unrelated unsafe code, comments, macros, and malformed inputs. Preserve
   the remaining [syntax and classification checks](../../tests/COMPLEXITY.md)
   and failure handling for incomplete reports.
4. Capture the candidate report with matching identities in the Rust JSON
   and Python `VERSION`, including the full revision for Git. Use separate
   `target/complexity-runs/` directories. Save the analyzer binary and
   lockfile hashes from each report. The usual `--base` comparison applies
   one analyzer to both trees and cannot establish parity across versions.
5. Require complete reports, zero exclusions, and identical input paths and
   hashes. Compare every callable, retaining duplicates, by qualified name,
   file, span, category, and closure status. Inspect root unit handling in
   [`flatten()`](../../scripts/complexity.py), macro and test attributes,
   inclusive and own cognitive and cyclomatic scores, and threshold crossings.
   Investigate every difference against the raw trees. Require matching
   inventories, classifications, and representative scores. Reject unexplained
   drift, lost warnings, or changes that break historical comparisons.

## C. Decide and commit

**Adopt** only with verified native syntax, report compatibility, repeatable
builds, and manageable dependency costs. Commit the exact pin, minimal lock
diff, Rust and Python changes, regression tests, and documentation together.
Remove `c_string_compatibility`, `ForeignUnsafety`, the associated rewriting
in `metrics_source`, and obsolete line fields after checking all consumers.
Keep the analyzer outside the application build. Update
[complexity guidance](../../tests/COMPLEXITY.md) and any changed commands in
[the scripts guide](../../scripts/README.md).

**Retain** `0.0.25` with both workarounds if adoption is unjustified.
Commit the decision and evidence in the checkpoint, with the decisive
blocker or cost and what would change the decision. Leave the tool and
lockfiles intact. No partial migration or new dependency is required.

## Verification

Use the same isolated project root for both runs so path dependencies
have stable names. Record the execution revision before editing. For each
analyzer, resolve its inputs and run the following sequentially on frozen
sources. Record the initial fetch separately. Check each command's exit
status before using its output.

```sh
make toolchain
cargo fetch --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
cargo fetch --locked --target aarch64-apple-darwin
cargo fetch --locked --manifest-path tools/protoc/Cargo.toml
mkdir -p target
evidence=$(mktemp -d target/complexity-inputs.XXXXXXXX) || exit 1
echo "$evidence"
cargo metadata --frozen --format-version 1 --manifest-path Cargo.toml \
  --filter-platform aarch64-apple-darwin > "$evidence/metadata.json"
cargo tree --frozen -p x402_treazury --format '{p} {f}' > "$evidence/default"
for feature in zcash-testutils zcash-regtest; do
  cargo tree --frozen -p x402_treazury --features "$feature" \
    --format '{p} {f}' > "$evidence/$feature" || exit 1
done
make test CARGO_ARGS='-p treazury-complexity'
make clippy CARGO_ARGS='-p treazury-complexity --all-targets'
python3 -m unittest scripts.tests.test_complexity scripts.tests.test_dependency_audit
CARGO_NET_OFFLINE=true python3 scripts/complexity.py --no-compare
```

Compare the two evidence directories with `diff -u` for each of `default`,
`zcash-testutils`, and `zcash-regtest`. Check exact package sources against
the metadata and lockfile diff. For the trial, also rebuild the helper
tests with an empty output directory. The reporter always uses the root
`target/` directory.

```sh
trial_target=$(mktemp -d target/complexity-offline.XXXXXXXX) || exit 1
CARGO_NET_OFFLINE=true make test CARGO_ARGS="-p treazury-complexity --target-dir $trial_target"
```

For adoption, verify the final edits against the paired reports. Set
`BASE` to the recorded execution revision and run the selected stages in
[validation order](../testing.md#validation-order-and-continuation).

```sh
make check-static check-clippy check-compat COMPLEXITY_BASE_REF="$BASE"
```

Verify nonzero test counts, vendor checks, and normal same-pin baseline
comparison. Apply the [complexity review](../../tests/COMPLEXITY.md#review-discipline)
to analyzed sources and inspect the excluded helper itself directly.
For prose-only changes check links, anchors, and `git diff --check`.

## Review and completion

Obtain independent design review before the trial. Review the A and B
evidence before committing C. Follow the [review workflow](../workflows/review.md)
for exact commit and fixup reviews, local boundary squashing, and fresh
post-squash review. At I verify the selected outcome against all evidence,
resolve material findings, and review the combined diff from the starting
baseline, distinguishing unrelated intervening work.

Keep this plan through user review. At D verify enduring guidance through
[AGENTS.md](../../AGENTS.md), check [writing style](../writing-style.md),
then [clean up](../workflows/planning.md#complete-the-plan-and-clean-up)
this plan and its [index entry](../README.md). Check inbound links and
review the cleanup commit and final combined diff independently.
