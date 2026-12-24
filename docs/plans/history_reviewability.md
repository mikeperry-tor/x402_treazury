# Reviewable structural consolidation history

Rebuild the local series on `structural_consolidation_reviewable` from
`5f223e50352e75281a3613d9c1dad89f2685f18b`. Preserve the pruning prefix,
including its retired plan. The source and final tree reference is
`25de37c073c6d1b432cfd529edd4835811e7ec19` on the preserved
`structural_consolidation_pruned_squashed` branch. Design review is pending.

## Agent handoff protocol

Run `git status -sb`, `git branch -avv`, `git log --reverse --oneline
5f223e50..HEAD` and `git diff --stat 25de37c0 HEAD`. Skip Done rows whose
commits and evidence match. Use the original commit IDs in the design to
recover the source diffs. The original plans and their validation IDs
describe the preserved history. Keep each plan checkpoint and retirement.

### Execution checkpoints

| Phase or item | Target | Commit or ref | Validation | Review | Status |
| --- | --- | --- | --- | --- | --- |
| D | Design | 5f223e50 | Local links | Pending | In progress |
| A | Split mixed commits through a44819c5 | Pending | Snapshot comparison and compiler | Pending | Pending |
| IA | Review split boundaries | Pending | Compare with a44819c5 | Pending | Pending |
| B | Structural series through 0c9a25e0 | Pending | Patch and compiler checks | Pending | Pending |
| C | Follow-ups through 25de37c0 | Pending | Tree and compiler checks | Pending | Pending |
| F | Integration | Pending | Full offline checks | Pending | Pending |
| W | Whole changeset | Pending | History and parity | Pending | Pending |
| R | Remove this plan | Pending | Exact tree | Pending | Pending |

#### Open findings and next action

- Review the design, then resolve split dependencies against the source.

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
