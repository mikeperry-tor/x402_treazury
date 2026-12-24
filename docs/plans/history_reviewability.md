# Reviewable structural consolidation history

Rebuild the local series on `structural_consolidation_reviewable` from
`5f223e50352e75281a3613d9c1dad89f2685f18b`. Preserve the pruning prefix,
including its retired plan. The source and final tree reference is
`25de37c073c6d1b432cfd529edd4835811e7ec19` on the preserved
`structural_consolidation_pruned_squashed` branch. Only plan cleanup and its review remain.

## Agent handoff protocol

Run `git status -sb`, `git branch -avv`, `git log --reverse --oneline
5f223e50..HEAD` and `git diff --stat 25de37c0 HEAD`. Skip Done rows whose
commits and evidence match. Use the original commit IDs in the design to
recover the source diffs. The original plans and their validation IDs
describe the preserved history. Keep each plan checkpoint and retirement.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| D | Design | 066cdc8e | Links and source dependencies | Three design reviews passed | Done |
| A | Split mixed commits through a44819c5 | 89cea2d4..35fbd1e2 | All 15 splits compiled. Provider test passed | Exact commits reviewed | Done |
| IA | Review split boundaries | 35fbd1e2 | Parity, Clippy, 285 runner, 3 audit and 46 library tests | Combined review passed | Done |
| B | Structural series through 0c9a25e0 | 5eeac7e9..12bbc557 | Compiler and patch checks | Exact SHAs reviewed | Done |
| C | Follow-ups through 25de37c0 | c81fcabc..50b36c48 | Compiler and tree parity | Exact SHAs reviewed | Done |
| F | Integration | fdb18ede | Full make check passed | Integration review passed | Done |
| W | Whole changeset | fdb18ede | Source parity outside this plan | Combined review passed | Done |
| R | Remove this plan | Pending | Check exact tree | Pending | In progress |

#### Open findings and next action

- Remove this plan, verify the exact source tree and review cleanup.

## Split map

The source 70965a8c became ba57d6ae, 10a09d15, 8627b7e3, 4f040fe4,
40baf3ff, 4b0c5bd3 and 268aeaba. The decoder module overview describes
the group. The source 98f66618 became ac011a33, 43e6d595, 39c78731 and
fb783710. The source 8212f678 became dbe9222c, 25e34e6b, 37013222 and
0227cc7e. The provider test expects an error until 0227cc7e changes the
dependency API to a Boolean. Run `make cargo-check CARGO_ARGS=--all-targets`
at new boundaries. Local logs and the replay map are in
`target/review-history/`.

The proof checks 27b8132a and 00efdf5b became aeed9845. The admission
check f3db7b82 remains separate. The recursive reader combines 1c332828
and ea52566a in e3bf2198. Only this reader differs at the original
structural and follow-up retirement points outside this plan.

| Responsibility | Originals | Rebuilt |
| --- | --- | --- |
| Syntax audit | 96f021f7, e4cd5620 | 91df5c22 |
| Exchange diagnostics | bfbcb2b8, 79880d48 | da303873 |
| Launch evidence guidance | 5c5e420b, 41abbe16 | 7738c034 |
| Preparation and registration | 3554f757, ffc0c213 | 7acfe6a1 |
| Readiness publication | d168e1c2, b82680be | c709ec4d |

The qualification entry in docs/testing.md identifies dcdfb2e1 in the
preserved series. The reconstructed decision commit includes earlier
changes from that series and cannot inherit its test results by name.

## Evidence

The full offline check at fdb18ede passed on macOS. It covered 120 Python
tests, static checks, Clippy, compatibility, default targets, 19 proving
tests, 92 lifecycle tests and the address codec. See
`target/review-history/full.log`. The complexity comparison covered all
527 baseline and 542 current files with no advisory regressions.
The 58 unchanged replay patches match their sources. Three mixed commits
became 15 commits and seven pairs became seven commits. The preserved
prefix ends at 5f223e50. Only this plan differs from 25de37c0.

## Design and acceptance

- A. Replay storage first. Split 70965a8c around strict decoding, challenge
  and retry handling, catalog limits and registration. Split 98f66618 around
  diagnostic redaction, wallet inspection, admission and Tor. Split 8212f678
  around provider evidence, rotation, settlement and phase eligibility.
  Keep coupled consumers together where a finer split would break a build.
  Include regression fixtures and guide changes with their owners.
- IA. Independently review the exact commits and their combined diff before
  continuing. Require parity outside this plan and no material findings.
- B. Replay payment, wallet and qualification work. Combine the proof checks
  27b8132a and 00efdf5b. Keep payment admission separate. Move enum handling
  ea52566a to its reader 1c332828 if compatible with existing consumers.
- C. Combine the audit parser fixes, payment diagnostics, hazard documentation,
  preparation and registration, and readiness publication by responsibility.
  Keep UTC conversion and pin digest identity distinct. Preserve the original
  ordering wherever a dependency requires it. Explain any exceptions.
- F. Check each changed intermediate boundary with Makefile compiler targets.
  Compare unchanged trees and patches against their originals. Review exact
  SHAs, fixups and all standalone fixes under the [review workflow](../workflows/review.md).
  Run `make check COMPLEXITY_BASE_REF=5f223e50` in the order in
  [testing](../testing.md), including complexity review, nonzero financial
  tests, proving, lifecycle and codec. Keep logs under ignored `target/`.
- W and R. Require independent combined review, then retire this plan per
  [planning](../workflows/planning.md). Check [writing style](../writing-style.md),
  local links, `git diff --check`, exact parity with `git diff --exit-code
  25de37c0 HEAD` and fresh review of the cleaned series.

No new interfaces, policies, financial authority, resource limits or state
changes are intended. Preserve payment ownership, signed evidence, Ironwood,
network isolation, storage compatibility and qualification behavior under
[AGENTS.md](../../AGENTS.md). Existing guides and active and deferred plans
keep their scope. Launch handoff remains deferred. No live or Docker
qualification, new vendoring, private state changes, pushes, merges or
changes to existing branches are authorized. Historical checks remain tied
to their original SHAs. This work adds no new qualification claim to a guide.
