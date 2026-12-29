# Agent instructions for x402_treazury

`x402_treazury` is a Rust executable whose internal library serves the binary,
repository tools, and tests (there is no supported external Rust API). It
exposes x402-paid HTTP APIs as MCP tools, composes TOML providers into sources
and authenticated listeners, owns payment credentials, and handles challenges,
signing, and retries. An embedded Zcash treasury funds rotating Base USDC
wallets through NEAR Intents, and optional Tor routes traffic through the same
network layer.

Treat [financial, network, and state-compatibility boundaries](#financial-and-network-boundaries)
and [authority limits](#authority-limits) as hard non-negotiables; simplicity,
provider, logging, review, workflow, and writing-style rules serve those
invariants.

## Guides and references

Read the maintained guide for the area you are changing before editing; detailed
contracts and defaults live there rather than in copies here. The
[documentation index](docs/README.md) lists all maintained guides.

| Change area | Read first | Main implementation and tests |
| --- | --- | --- |
| Resource limits, cache lifetimes, readiness gates, or polling | [Local resource limits](docs/local-resource-limits.md), [timer inventory](docs/network-egress.md#remaining-timers-and-budgets), [wallet rotation](docs/wallet-rotation.md#best-effort-wallet-rules) | `src/limits.rs`, owning module |
| Payments, selection, funding, or recovery | [Wallet rotation](docs/wallet-rotation.md) (rules, observation, reconciliation), [wallet selection and isolation](docs/architecture.md#wallet-selection-and-network-isolation) | `src/payment.rs`, `src/payment/`, `src/rotation/`, `src/treasury/`; `tests/LIFECYCLE.md` |
| Direct swap control | [Direct swaps](docs/configuration.md#direct-swap-control), [wallet rotation](docs/wallet-rotation.md#direct-receive-ownership), [Zingo integration](docs/zingo-integration.md#ironwood-only-policy) | `src/direct_swap/`, `src/rotation/store/direct_swap.rs`, `src/treasury/`, `src/server.rs`, `src/server/` |
| Wallet CLI, initialization, keys, or state conversion | [Wallet administration](docs/wallet-cli.md), [configuration](docs/configuration.md) | `src/wallet_cli.rs`, `src/wallet_cli/`, `src/cli.rs` |
| Network clients, HTTP and gRPC timeouts, or Tor | [Network policy](docs/network-egress.md), [resource limits](docs/local-resource-limits.md) | `src/network.rs`, `src/network/`, `tests/network_audit.rs`, `tests/TOR.md` |
| Deployment startup, catalog publication, framework integration, or shutdown | [Runtime architecture](docs/architecture.md), [configuration](docs/configuration.md), [framework integration](docs/framework-integration.md), [startup tests](tests/STARTUP.md) | `src/deployment.rs`, `src/deployment/`, `src/server.rs`, `src/server/`, `src/catalog_state.rs` |
| Dynamic sources, bundled providers, directory tools, endpoint instructions, or raw calls | [Agent source management](docs/agent-sources.md), [bundled provider metadata](providers/README.md#bundled-provider-metadata) | `src/discovery/`, `src/providers.rs`, `src/catalog_state.rs` |
| Deployment source distribution and effective bindings | [Source tool distribution](docs/configuration.md#source-tool-distribution), [catalog and runtime handoff](docs/architecture.md#catalog-configuration-and-execution), [endpoint-local authority](docs/agent-sources.md#configuration-and-authority) | `src/deployment/routing.rs`, `src/deployment/`, `src/rotation/assignment.rs` |
| Provider TOML, OpenAPI schemas, pricing, caching, or relay | [Provider maintenance](docs/provider-updates.md), [configuration](docs/configuration.md), [provider policy](providers/README.md#provider-policy), [provider caveats](providers/CAVEATS.md) | `src/catalog.rs`, `src/config.rs`, `src/pricing.rs`, `src/pricing/`, `src/http_cache.rs`, `src/discovery_relay.rs` |
| MCP output, images, truncation, or MCP-facing text | [Output boundaries](docs/architecture.md#mcp-and-output-boundaries), [download and display limits](docs/configuration.md#download-and-display-limits), [tool documentation](docs/agent-sources.md#tool-documentation) | `src/output.rs`, `src/server.rs`, `src/server/`, `tests/media.rs` |
| Optional cover traffic | [Cover policy](docs/cover-traffic.md) | `src/cover/` |
| Private SQLite access, untrusted JSON, or configuration parsing | [Portability](docs/development.md#portability), [logging and diagnostics](docs/development.md#logging-and-diagnostics), [strict JSON decoding](docs/architecture.md#strict-json-decoding) | `src/private_fs/sqlite.rs`, `src/strict_json.rs`, `src/config_io.rs`, `tests/network_audit.rs` |
| Live integration, financial evidence, or qualification reports | [Runbook](tests/live/INTEGRATION.md), [technical reference](tests/live/INTEGRATION_REFERENCE.md), [qualification status](docs/testing.md#qualification-status) | `src/qualification/`, `tests/live/runner/`, `tests/integration_preparation.rs` |
| Builds, dependencies, test infrastructure, or release tooling | [Development](docs/development.md), [testing](docs/testing.md), [scripts](scripts/README.md), [vendor provenance](vendor/README.md) | `scripts/`, `tools/`, `vendor/` |
| Independent subagent review, fixups, and integration boundaries | [Review workflow](docs/workflows/review.md), [complexity review](tests/COMPLEXITY.md#review-discipline) | `docs/workflows/` |
| Creating, executing, revising, or completing a staged plan | [Planning workflow](docs/workflows/planning.md) | `docs/plans/` |
| Documentation maintenance, prose rules, and defined terms | [Writing style](docs/writing-style.md), [tool documentation](docs/agent-sources.md#tool-documentation), [documentation index](docs/README.md) | `docs/`, `README.md`, `providers/CAVEATS.md` |

- When changing policy, update its owning guide and links, bring code, tests,
  and docs into compliance rather than leaving aspirational drift, and never
  mask known defects behind workarounds. Resource policy changes must keep both
  inventories current. Never infer a runtime deadline, external settlement
  contract, or live qualification from a fixture timeout.
- Read active or deferred plans under `docs/plans/` touching the area before
  editing a shared interface; plans describe intended work and neither
  implement nor authorize it.
- Treat `reference_repos/` as read-only (no build or runtime state), verify
  revisions against `Cargo.lock` and `vendor/`, and treat sibling-project docs
  as reference material, not governing rules.
- For dependency patches, follow
  [checkout retirement tracking](vendor/README.md#checkout-retirement-tracking):
  prioritize full checkout removal, assess remaining blockers, and preserve
  behavior, tests, and provenance.

## Engineering, financial, and runtime contracts

### Financial and network boundaries

Read the
[best-effort wallet rules](docs/wallet-rotation.md#best-effort-wallet-rules),
[wallet observation policy](docs/wallet-rotation.md#wallet-observation-policy),
and [reconciliation policy](docs/wallet-rotation.md#recovery-and-reconciliation-policy)
before changing estimation, polling, payment, funding, or recovery behavior.

- **ZEC is Ironwood only:** To preserve shielded privacy and avoid legacy
  downgrades or proving parameters, reject Sapling and legacy Orchard
  transfers, historical-pool fallback, transparent wallet receiving or
  shielding, and transparent-address RPC queries, and never initialize or
  download legacy proving parameters in application code. The sole
  external-output exception is a NEAR-issued transparent deposit address paid
  from Ironwood under its saved quote. Keep only SDK-unavoidable types,
  decoding and build activity, and accepted-work ownership; see the
  [Ironwood-only policy](docs/zingo-integration.md#ironwood-only-policy).
- **Reconcile from blockchain and SDK facts:** Derive monetary truth from
  established chain and SDK state instead of parallel local accounting. Repair
  derived state and finish proven work; stale phases, reporting differences, and
  missing optional evidence must not halt authorized progress. Before adding a
  financial check, identify the authority or liability it protects, check
  existing enforcement, and explain why reconciliation cannot resolve it.
- **No double enforcement:** Treasury funding expresses the operator's capital
  limit: spendable funds govern enabled auto-funding, and the funded ZEC wallet
  balance is the ZEC capital limit. Never reintroduce daily or cumulative
  allocation caps, per-transfer ZEC spending budgets, or ZEC caps mirrored from
  USDC reserve targets.
  - Reserve ranges size nominal USDC allocations only. Per-payment caps, SDK
    transaction validity, ownership of accepted work, and separately authorized
    qualification API budgets protect distinct boundaries.
  - Qualification funding has no separate ZEC spending budget (reviewed job
    counts, reserve sizing, and supported treasury funds govern allocations).
    Listener `swap_control.max_send_zec` bounds only per-call debit for direct
    swap tools, never managed funding or other ZEC usage.
- **Advisory balances and insufficient-funds retries:** USDC payment selection
  treats cached balances and price hints as estimates, while payer ownership
  and the payment cap govern signing. On a structured insufficient-funds
  response, try each eligible wallet once with its own challenge while balance
  reconciliation runs independently, applying
  [unsigned x402 retry semantics](docs/architecture.md#unsigned-x402-requests-and-post-retries),
  dropping the unused error body, and treating each signed authorization as
  potentially chargeable (never replay on other uncertainty, create wallets, or
  wait for funding). Before journal admission, a wallet-local signer failure
  may try the next eligible payer under the same method and isolation rules.
- **Journal before disclosure:** Persist exact accepted inputs, signed bytes,
  original identities, and liabilities across cancellation and restart; missing
  results do not prove nothing happened.
- **Spendability, claims, and refunds:** Chain and SDK state own Ironwood
  spendability (unsupported pool holdings cannot be spent, shielded, or used as
  fallback). A wallet's first positive USDC observation permanently consumes
  its initial funding claim; under an unused claim, automatic retry requires
  verified non-inclusion and signed source expiry (or, for a confirmed source,
  a bound refund, source closure, and confirmed receipt at the saved receiver).
  Reserve releases preserve the displaced wallet, accepted source work, and
  settlement liabilities, never fund replacements directly, and block new
  calculations or first broadcasts on the released job. See
  [refund recovery](docs/wallet-rotation.md#refunds-state-and-recovery) and
  [recovery commands](docs/wallet-cli.md#recovery-commands).
- **Centralized outbound network policy:** All production outbound HTTP and
  gRPC constructors belong in `src/network.rs` to prevent private-network SSRF,
  cross-wallet correlation, and clearnet leaks. Preserve identity-bound
  transports, public-destination enforcement, and Tor remote DNS with no direct
  fallback or vendor-specific bypass.
- **Listener authority and startup:** Listener identity is the authenticated
  source-management principal; agent or session fields cannot choose owners, and
  registration never allocates or funds a wallet. Serving binds listener sockets
  before funding, and ready endpoints stay available while managed funding is
  pending or degraded; strict inspection and separately authorized qualification
  keep their completeness and approval requirements. See
  [catalog startup](docs/configuration.md#catalog-loading-and-listener-startup)
  and [framework integration](docs/framework-integration.md).
- **State, strict parsing, and compatibility:** Preserve stable state formats,
  `auto_v1_` pool names, Tor token domains, and `X402_*` environment contracts
  across renames. Keep local inspection, backup, recovery, and shutdown
  independent of unrelated serving config errors; never invalidate valid
  persistent state without a demonstrated incompatibility; and keep
  initialization retry-safe with atomic writes saving authoritative inputs
  first. Fail closed on security, financial, network, and config errors
  (keeping documented best-effort boundaries). Active security, financial,
  network, and policy parsers must reject unknown or malformed fields
  (`#[serde(deny_unknown_fields)]`), and untrusted JSON at financial, security,
  and routing boundaries must follow
  [strict JSON decoding](docs/architecture.md#strict-json-decoding).
- **Crypto and zeroization:** Use CSPRNG keys, tokens, and nonces,
  constant-time secret comparisons, and `zeroize` on drop for secret key
  material across all exit paths
  ([secret handling](docs/development.md#threat-model-sensitive-classes-and-secret-handling)).

### Simplicity, portability, and timeouts

- **Simplicity and best-effort execution:** Remove responsibilities before
  adding counters, certificates, recovery ledgers, or workflow frameworks. Check
  component and upstream dependency guarantees before adding wrapper enforcement
  or patches. Prefer struct injection over mutable process globals, tag shared
  updates with generation checks, and route each shared trust boundary through
  one owner returning a typed value or handle rather than duplicating checks,
  passing untyped JSON internally, or downcasting `anyhow::Error` markers
  across layers; consolidate split boundaries when defects repeat (see
  [docs/workflows/review.md](docs/workflows/review.md)).
- **Platform portability:** Avoid platform-specific code where possible. When
  OS-specific behavior is necessary, isolate it behind a small shared
  abstraction for both Linux and macOS with equivalent correctness and security
  contracts (never silent no-ops that weaken locking or permissions on one OS).
  Follow [portability guidance](docs/development.md#portability).
- **No arbitrary limits or timeouts:** Arbitrary local resource limits and
  network timeouts are reliability hazards. Before adding or tightening a cap,
  queue, readiness gate, timer, or failure switch, identify the concrete
  resource, external contract, or correctness invariant and check existing
  guards. Generic caution and existing limits are neither precedent nor
  justification.
- **Distinct timeout contracts:** Let valid work finish while it makes progress.
  Do not stack whole-work deadlines or replace removed timers with huge
  durations. Connection establishment, response inactivity, signed expiry, and
  polling cadence protect separate boundaries; sibling traffic and keepalives
  cannot renew another response or financial authority.
- **Low latency and scoped failures:** Avoid preventable agent-call delays and
  prepare ahead of demand under existing authority without speculative
  machinery (focused correctness, race, and side-effect tests suffice for
  straightforward improvements). Scope failures to the failing operation:
  unsigned outages never consume transaction recovery attempts, and disconnect,
  cancellation, or cache eviction must never orphan accepted financial work,
  duplicate active I/O, or report abandonment as success.

### Provider and tool contracts

Expose supported provider functionality, default same-path `GET` and `POST`
twins to `POST` before naming, keep advisory recommendations opt-in, and store
provider-specific regression fixtures only for named quirks, failures, or
custom transformations. Keep MCP-facing text sent to calling agents (endpoint
instructions, tool and parameter descriptions, tool-call notes and hints, and
MCP errors) concise and action-focused without discouraging tool use, epistemic
or negative-proof disclaimers, generic lectures, or internal testing jargon;
update endpoint summaries and topical BM25 search keywords (without provider
names, pruning retired capabilities) whenever routed sources or capabilities
change; and record current support boundaries in
[providers/CAVEATS.md](providers/CAVEATS.md) without probe journals. Follow
[provider policy](providers/README.md#provider-policy),
[provider maintenance](docs/provider-updates.md),
[tool documentation](docs/agent-sources.md#tool-documentation),
[endpoint instruction placement](docs/agent-sources.md#endpoint-instruction-placement),
and [provider regressions](docs/testing.md#provider-regressions).

### Logging, diagnostics, and output limits

All logs go to stderr (stdout is reserved for the MCP wire or CLI JSON); never
expose or persist credentials or unredacted upstream prose across logs,
formatted external errors, metrics, HTTP headers, URLs, caches, previews, or
unencrypted state. Redact rejected config and environment values at the parse
boundary; follow
[logging and diagnostics](docs/development.md#logging-and-diagnostics).

Choose severity by the owning capability's outcome after recovery (never emit
`WARN` or `ERROR` for intermediate failures with retry or fallback remaining,
so alerts reflect unrecovered degradation), keep `INFO` and higher messages
readable without source code, and fix logging-policy violations in touched
code. Justified read bounds must fail closed and stay visible (never silently
truncating via bare `take(max)`) so consumers do not mistake partial output for
complete results; opt-in truncation must stay visible, and visibility never
justifies adding arbitrary limits; see
[resource-limit behavior](docs/local-resource-limits.md#rejection-and-truncation).

## Independent review and planning

Use independent subagents for design challenge, audits, and implementation
review without waiting to be asked; scale review to the change.

- **Independent subagent review:** Before substantive implementation or
  architectural changes and for every non-trivial code, financial, network,
  provider, behavioral, or substantive documentation change (including
  standalone fixes), spawn a fresh full-capability subagent with a read-only
  brief per [docs/workflows/review.md](docs/workflows/review.md). For
  substantive Rust refactors and architecture boundaries, also run the CogC and
  CycC review in [complexity review](tests/COMPLEXITY.md#review-discipline).
- **Multi-phase plans:** Use a committed plan under `docs/plans/` when the user
  requests one, when continuing an open plan, or when staged work spans
  multiple dependent phases with distinct design decisions, commit boundaries,
  and review checkpoints. Follow
  [docs/workflows/planning.md](docs/workflows/planning.md).

## Validation and authority

### Checks and test environment

Run Rust builds and checks from the repo root via
[Makefile entrypoints](scripts/README.md#common-entrypoints) (`make build`,
`make build-dev`, `make test`, `make fmt-check`, `make clippy`,
`make check-clippy`, `make check`, and `make toolchain`) for locked
dependencies and Cargo-managed `protoc`. Local runs use the host toolchain; CI
and release qualification verify `scripts/rust-toolchain-pin.toml`. Zcash is
always compiled in (static-wallet deployments omit treasury config). Python is
dev tooling only, keeping the runtime binary self-contained.

- **Selection, order, and sandbox permissions:** For documentation-only edits,
  verify local links, heading anchors, and `git diff --check` without running
  Cargo suites. Otherwise follow `docs/testing.md` on
  [security rules](docs/testing.md#security-boundary-test-rules),
  [selection](docs/testing.md#selecting-validation-by-change),
  [efficiency](docs/testing.md#testing-efficiency),
  [order](docs/testing.md#validation-order-and-continuation),
  [diagnostics](docs/testing.md#compiler-diagnostics-and-review),
  [sandbox](docs/testing.md#sandbox-permissions), and
  [boundaries](docs/testing.md#test-boundaries) (keep tests independent of
  prose wording in logs, docs, comments, and provider descriptions).
- **Sequential features and fixture limits:** Only `zcash-testutils` and
  `zcash-regtest` are opt-in test features; run feature configurations and
  external Cargo checks sequentially because CLI tests share
  `target/debug/x402_treazury`, and keep sources and executables frozen during
  validation. Tests use temporary state, unfunded deterministic keys, and
  localhost fixtures (consensus tests require Docker and explicit `--ignored`
  runs); offline fixtures never qualify live settlement or Tor.
- **Test rigor and contract integrity:** Verify changed financial tests execute
  nonzero cases, assert forbidden side effects stay absent, cover slow progress
  vs. true stalls, cancellation, restart, unrelated concurrent progress, and
  concurrent interleavings when changing failure policy, and add no unreviewed
  security-lint or `tests/network_audit.rs` exemptions. Tests verify contracts,
  not vice versa: never loosen contracts, change toolchain or profile pins,
  weaken the reproducible-build sandbox, or trim docs to make tests pass. Patch
  dependencies only in reviewed `vendor/` sources so edits keep provenance and
  survive rebuilds (never Cargo caches or reference checkouts).

### Authority limits

- **Vendoring and forking:** Obtain informed user approval before adding a
  maintained dependency checkout or fork. General permission to upgrade
  dependencies or resolve audits is not approval to vendor; present concrete
  exposure, mitigations, alternatives, and maintenance costs, then wait before
  implementation. Follow the
  [dependency policy](docs/development.md#dependency-vendoring).
- **Live funds and secrets:** Never load live wallet secrets in tests or inspect
  or print secret values unnecessarily. Live-funded qualification requires
  separate operator authorization.
- **Git remote and destructive actions:** Local development commits and
  local-branch `--fixup` squashing do not authorize pushing, merging,
  publishing, rewriting pre-baseline, shared, pushed, or open-PR history, or
  destructive changes to private state without user instructions. Plan or
  review recommendations alone do not authorize any of these actions.

## Git and workspace care

- **Private and local files:** Keep `.env`, `state/`, `secrets/`, local example
  overrides, and reference checkouts untracked. Preserve unrelated tracked,
  untracked, and ignored user files; leave unexpected edits in unrelated files
  untouched and ask the user if they collide with your task. Do not routinely
  delete `target/`: it can hold private qualification evidence and pinned
  executables as well as build caches.
- **Staging and commit format:** Commit coherent work locally (standing
  authorization for local commits), staging only named intended files (never
  `git add .` or `git add -A`), keeping history bisectable, and isolating
  standalone bug fixes from unrelated refactors or features. Follow
  [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/) wrapped
  to 80 columns (except long URLs, paths, or hashes), explaining the problem
  (past tense), rationale, fix (present tense), user-visible effect, and
  verification; see [review.md](docs/workflows/review.md) for `--fixup`
  tracking and squashing, [writing-style.md](docs/writing-style.md) for prose
  rules, and [planning.md](docs/workflows/planning.md#report-state-at-handoff)
  for handoffs.

## Documentation and writing style

Follow [docs/writing-style.md](docs/writing-style.md) for maintained docs,
plans, commit messages, PR and issue drafts, code comments, user-visible
diagnostics, and handoff notes. Update each owning guide in place with inline
intent rather than duplicating rules across docs, keep operator guides
human-facing, verify technical and financial claims against code and pinned
dependencies before checking style, preserve private financial ledgers during
cleanup, and use plain, exact ASCII English with defined terms.
