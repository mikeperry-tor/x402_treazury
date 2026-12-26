# Deferred release and review follow-ups

## Scope and ownership

This plan owns focused follow-up implementation or a defined assessment.
Assessment completion requires an evidence-backed
decision, not necessarily a code change. Current contracts and decisions not to
change behavior remain in their owning guides. No item authorizes spending, secret
access, deployment, a broad refactor or a new resource limit.

Current consensus/cohort and dependency-security contracts belong to
[SDK integration](../../zingo-integration.md) and
[development](../../development.md#locked-graph-advisory-disposition). Optional
service timing questions belong to [swap timing assessment](near_swap_timing_tightening.md).
The achieved refund-address query-suppression contract belongs to the SDK and
wallet guides; complete removal of SDK transparent support is not selected work.
Current Linux/macOS private-storage contracts belong in
[development](../../development.md#portability) and
[wallet administration](../../wallet-cli.md). The separate
[Unix namespace assessment](../portability_fixes.md) retains
its own concrete threat question. Vendor retirement remains in its existing
[assessment plan](../vendor_retirement.md) and [checkout ledger](../../../vendor/README.md).

## Intended future work and acceptance

| ID / concern | Intended work and acceptance |
| --- | --- |
| D1 — Windows support / B8 | Deferred implementation and native acceptance. Inventory runtime, private files/ACLs, SQLite sidecars, locking, supervision, process/network semantics and SDK/native dependencies; implement real contracts and test native positive/negative controls before claiming support. Current unsupported-operation errors are not a Windows implementation. Preserve existing portable improvements. |
| D2 - Linux CI / B1 | Complete main-branch acceptance of the [CI workflow](../../../.github/workflows/ci.yml), including fmt, tooling, and vendor integrity, production warnings and all-target Clippy, compatibility and runtime stages, exact source and toolchain identities, failure propagation, and functional README CI and coverage badges. After badge acceptance, retire the remaining `ci_coverage` bootstrap triggers under the [temporary diagnostics policy](../../testing.md#temporary-ci-diagnostics) (automatic lifecycle GDB setup and capture in `ci.yml` are already retired). Retain normal checks, logs, selected profile and thread settings, and opt-in manual diagnostic tools. Optionally evaluate isolating the monomorphized `create_proposed_transactions` Halo2 proving call in `src/treasury/send.rs` into a small `-O2` workspace crate so `x402_treazury` itself can compile at `opt-level = 0` during `treasury` CI checks instead of using `CARGO_PROFILE_TEST_OPT_LEVEL=2`. Integrate advisory evaluation including source versions hidden by path patches. CI deferral does not waive local dependency-security assessment or release checks. |
| D3 - Provider output (R3) | Review descriptions and pricing in MCP output and clients. Follow the [assessment criteria](#provider-output-assessment). |
| D4 — Snapshot visibility / R6 | Add derived operator visibility for database/WAL sizes, unique snapshot count/bytes, current snapshot size and reference reasons separating unresolved work from resolved history without double counting. Validate actual shared references with small fixtures and explain results in wallet administration. Use existing metadata; add no permanent accounting ledger, quota or implicit deletion. Snapshot pruning is not selected work: retention remains the current recovery contract. |
| D6 — Archive provenance / B10 | Correct unknown-versus-dirty reporting for builds without Git metadata. Define honest provenance using the existing versioned build-identity contract and inspect qualification/reproducibility consumers before choosing a compatible representation. Validate clean, dirty and repository-free inputs with faithful fixtures and update development/release guidance. Preserve hashes and do not fabricate a clean revision. Other B10 observations have documented non-action dispositions, not a deferred catchall refactor. |
| D7 — SDK mempool shutdown | Reproduce the [potential shutdown hang](../../testing.md#potential-sdk-mempool-shutdown-hang) with a controlled full notice channel, consumer shutdown and monitor join. Check the pinned SDK and candidate upstream implementation before selecting a correction. Preserve transaction draining, accepted-work ownership and unrelated progress; do not substitute a timeout or abandonment of accepted transactions. Independently review the correction and vendor provenance, and verify both the blocked-notice control and pending-transaction drain behavior. This unresolved source-audit finding is distinct from the loader/worker activity race and is not a confirmed cause of earlier CI hangs. |
| D8 - Wallet schema v24 and legacy compatibility retirement | Plan an explicit wallet SQLite schema migration from v23 to v24 to drop deprecated columns (`funding_progress.phase` and `funding_recovery.phase`) and remove legacy schema-23 deserialization shims (`RawSyncObservation::max_age_seconds` and `RawPoolBalances::{orchard, sapling}` in `src/rotation/store.rs`), and retire the temporary source-registry v1 upgrade decoder (`CandidateWire::{base_url, visibility, targets}`, matching bundled `spec_url` tolerance, and `persisted::Settings::{http_cache_enabled, use_recommended_tools, cover_traffic, pricing_key}`) once upgraded deployments no longer carry pre-normalized records. Require explicit backup and rollback verification, strict post-migration fixtures, and updated operator migration notes in [wallet rotation](../../wallet-rotation.md) and [agent sources](../../agent-sources.md#pre-release-registry-migration). |

Track identifiers retain gaps when a proposed track is removed rather than
renumbering existing work. Non-action decisions belong in owning guides, not this
future-work queue.

### Provider output assessment

Use small synthetic cases to inspect tool descriptions, control characters,
and unfamiliar pricing metadata in MCP output and clients. Look for harmful
rendering, loss of useful meaning, and avoidable output growth. Assess instruction
injection separately from the [description limit](../../configuration.md#observed-prices-and-description-overrides).

Record the supported output policy in the agent-source guide and add regression
tests for selected changes. If the behavior stays as it is, record the evidence
for that decision. The assessment can proceed without a new report.

## Workflow when a track is scheduled

Capture current intent, exact baseline and relevant sources/consumers. Independently
challenge the design and necessity before implementation; resolve material findings.
Revise the selected track into ordered coherent commit boundaries with stable IDs,
owning guide changes and acceptance evidence. Do not execute a broad cleanup based
only on this deferred inventory.

Follow the [review workflow](../../workflows/review.md) and
[planning workflow](../../workflows/planning.md) for exact-SHA reviews, `--fixup`
tracking, integration-boundary sweeps, local-branch squashing, and post-squash
reviews. Use source-matched CogC/CycC for substantive Rust refactors and
architecture boundaries; review complete chains and unchanged hotspots, not
metric-driven helper extraction. Integration boundaries inspect all prior
commits and fixups, repeated assumptions, side effects, and missing regressions,
and resolve material findings before dependent work. Follow
[testing order](../../testing.md#validation-order-and-continuation),
[development policy](../../development.md), and
[writing style](../../writing-style.md).

Retain only concise current behavior/limitations and links in guides, not duplicated
backlog essays. Record rejected proposals as decisions, not perpetual TODOs. When a
track completes, move enduring rules to its owning guides, verify AGENTS links and
remove that completed planning material; independently review the cleanup SHA and
final assembled work. Keep no completed-plan archive and never delete financial
evidence as documentation cleanup.
