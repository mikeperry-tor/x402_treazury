# Development and measurement

See [testing and qualification](testing.md) for test boundaries and acceptance
limits. Run commands from the repository root.

## Portability

Target Linux and macOS. Prefer standard Rust or cross-platform dependencies
over native OS calls; isolate necessary platform behavior behind a small shared
abstraction with equivalent correctness and security contracts.

- **Fail closed on missing capabilities:** Never hide an unimplemented platform
  check behind a no-op or a weaker permission, recovery, or network check. An
  unavailable required capability must return an explicit error scoped to that
  operation.
- **Windows deferred:** Windows runtime, storage, supervision, and native
  validation remain deferred in
  [release follow-ups](plans/deferred/release_followups.md).
- **Private storage and ACLs:** Inherited macOS ACLs can defeat a mode-only
  check. The shared private-storage layer creates files and directories
  atomically without inherited grants on macOS and validates reopened
  descriptors.
  - Private files and directories reject granting macOS ACLs, and macOS SQLite
    parents reject file-inheriting grants (non-inheriting parent grants remain
    valid). Linux owner-only modes constrain POSIX ACL masks (default ACLs can
    remain), and SQLite copies the private database mode to its sidecars.
  - `private_fs::sqlite` opens existing databases with `SQLITE_OPEN_NOFOLLOW`
    after checking the parent directory and all three sidecars, and stopped
    snapshots copy each file's full opened length into a private directory
    while SQLite reconstructs shared memory privately. Wallet, cache, and
    qualification directories must be owner-only; discovery registries may
    use existing directories subject to the parent ACL rule above.
  - Live SQLite checks validate file metadata and macOS ACLs without opening
    extra database descriptors that could release process SQLite locks. Every
    database and active sidecar must be a regular file owned by the effective
    user, private, and free of additional links (optional sidecars may be
    absent during concurrent removal). See
    [portability assessments](plans/portability_fixes.md) for remaining Unix
    namespace-authority work.
- **Platform-specific evidence:** [Release reproducibility](reproducible-builds.md)
  and [live-Tor confinement](../tests/TOR.md) currently carry macOS-specific
  evidence. Qualification connectivity probes use Rust `ErrorKind` to
  distinguish permission denial, refusal, and timeout.

## Review decisions and unfinished assessments

Maintained design decisions that are intentionally left as-is unless concrete
evidence warrants a focused change:

- **SQL archives, visibility, and loaders:** Archive `INSERT` variants preserve
  one-time and idempotent transitions. Public Rust items serve the executable,
  tests, and repository tools. They do not define a supported external Rust API
  or expose MCP tools. Loader differences reflect distinct failure contracts.
  Funding fixtures use operation-bound quote acceptance and the same
  scoped evidence publication path as the running application.
- **Compiler baseline and arithmetic:** The application declares its minimum
  Rust version in [`Cargo.toml`](../Cargo.toml). For local toolchain selection,
  see the [build commands](../scripts/README.md#common-entrypoints). Release
  builds enable integer overflow checks throughout the dependency graph.
  Financial code must return checked-arithmetic errors rather than relying on
  panic recovery.
- **File locks and storage guards:** `fs2` locks protect exclusive ownership.
  Registry and treasury storage share an explicit-unlock guard released after
  the database closes; wallet store handles retain that guard through accepted
  work and worker failure so another owner stays excluded until the final handle
  releases it. The default adjacent `wallet.key` threat boundary (and separate
  `key_file` option) is documented in [wallet CLI](wallet-cli.md).
- **Deferred follow-ups:** Archive-build dirty provenance, provider-output
  assessment, and snapshot visibility belong to
  [release follow-ups](plans/deferred/release_followups.md).

## Dependency vendoring

Obtain informed user approval for the exact package and patch scope before
adding a maintained dependency checkout or fork (whether under `vendor/` or in
a separate Git repository). General instructions to implement a plan, upgrade
dependencies, or clear audit findings do not grant approval to vendor.

Present a concrete proposal and wait for user approval before implementing:

- **Package and benefit:** Exact package, version, proposed change, and why an
  upstream release or application-level alternative is insufficient.
- **Concrete exposure:** Call path, distinguishing reachable runtime,
  build-time, and development use from unused dependency code, along with
  mitigations and open uncertainty.
- **Alternatives:** Retaining upstream with a documented accepted advisory vs.
  what practical protection a fork adds.
- **Maintenance cost:** Ongoing rebase, provenance, regression tests, and a
  concrete path to retire the checkout.

Read-only inspection and small ignored probes may prepare the proposal; do not
implement and validate a full fork before asking. Routine rebases of an already
approved checkout within its disclosed scope need no new approval. Logging or
diagnostic changes alone rarely justify a new checkout. Track approved patches
and blockers in the [vendor ledger](../vendor/README.md).

## Embedded provider inputs

`src/providers/assets.rs` embeds every shipped provider TOML, every referenced
local schema, and the embedded directory schema into the executable (keeping
settings and descriptions in the TOML files). Build triggers, source
fingerprints, dirty checks, and runtime qualification compatibility checks all
read this manifest; private local overrides outside the manifest are excluded.
See [release inputs](reproducible-builds.md#prepare-inputs).

## Application configuration

Zcash support is always compiled into the binary and internal library. Static-wallet and
unsigned deployments simply omit `[treasury]`. Only `zcash-testutils`
(synthetic proving) and `zcash-regtest` (optional Docker consensus) are Cargo
feature flags (`--no-default-features` does not select a different binary).
Build identity always reports the `zcash` capability marker followed by any
enabled test-feature markers.

## Build storage options

Build an optimized release executable without incremental caches:

```sh
make build
target/release/x402_treazury --help
```

- Bare `make` and `make build` default to release mode with
  `CARGO_INCREMENTAL=0` (including the protoc helper), no debug info, and
  integer overflow checks enabled. Use `PROFILE=NAME` to select another
  non-incremental profile (Cargo profile flags in `CARGO_ARGS` are rejected).
  See [entrypoint reference](../scripts/README.md) and
  [reproducible builds](reproducible-builds.md).
- Development and test builds use `debug = "line-tables-only"` for file and
  line backtraces without full variable debug info, and compile dependencies at
  optimization level 2 (`[profile.dev.package."*"]`) while keeping workspace
  crates at level 0 so proving, note decryption, and key derivation run fast
  without slowing local edits or distorting line coverage. `check-proving`,
  `check-lifecycle`, and `check-codec` also set `CARGO_PROFILE_TEST_OPT_LEVEL=2`
  so monomorphized Halo2 proving and sync generics inside `x402_treazury` are
  optimized while reusing the shared `target/debug` dependencies. Use
  `make build-dev` for an incremental dev build (`CARGO_INCREMENTAL=1`),
  `make build PROFILE=dev` for a non-incremental dev build, or
  `CARGO_INCREMENTAL=0 make test` to disable incremental test caches.
- Set `CARGO_PROFILE_DEV_DEBUG=2` or `CARGO_PROFILE_TEST_DEBUG=2` for full
  debugger symbols.
- With builds stopped, delete only `target/debug/incremental` to reclaim
  incremental cache space. Preserve the rest of `target/`, which can hold
  qualification evidence, pinned executables, and reports; never run blanket
  `cargo clean` as routine cleanup.

### Compilation parallelism

Cargo schedules independent crates concurrently using logical CPU count by
default. Control compiler concurrency with `CARGO_BUILD_JOBS` independently of
libtest's `TEST_THREADS`:

```sh
CARGO_BUILD_JOBS=8 make cargo-check CARGO_ARGS='--all-targets --timings'
make test CARGO_ARGS='--all-targets --no-run --timings'
```

Timings write to `target/cargo-timings/` (see Cargo's
[job control](https://doc.rust-lang.org/cargo/reference/config.html#buildjobs)
and [timing reports](https://doc.rust-lang.org/cargo/reference/timings.html)).
Keep separate Cargo invocations and feature configurations sequential during
validation because CLI fixtures share `target/debug/x402_treazury`.

## Verification

Select checks using [validation by change](testing.md#selecting-validation-by-change),
and use `make check` for full application qualification. Common local checks:

```sh
make test
make clippy
make fmt-check
```

- `make check-clippy` runs production library and binary compilation followed
  by all-target `zcash-regtest` Clippy, rejecting emitted dependency and cached
  warnings as well. `make clippy` checks selected targets with `-D warnings`
  only. See [compiler diagnostics and review](testing.md#compiler-diagnostics-and-review).
- Offline suites use localhost sockets and deterministic unfunded test keys
  (never spending funds or reading `.env`). See
  [fixture maintenance](../tests/fixtures/catalogs/README.md),
  [network verification](network-egress.md), and
  [consensus tests](../tests/REGTEST.md).

### Local complexity metrics

Run `python3 scripts/complexity.py` to generate `target/complexity/report.md`
plus complete JSON and CSV scores using pinned `rust-code-analysis` (separating
production callables, tests, and examples, and joining coverage only for
byte-identical source files).

- `make check` runs the audit by default, warning on new or worsening hotspots
  above CogC 20 or CycC 40 against the merge base with `main` (scores warn
  rather than fail; incomplete analysis fails visibly).
- Pass `--base REF` or `COMPLEXITY_BASE_REF` to compare against another ref.
  See [COMPLEXITY.md](../tests/COMPLEXITY.md) and its
  [review discipline](../tests/COMPLEXITY.md#review-discipline).

### Local coverage

Install `cargo-llvm-cov` (`cargo install cargo-llvm-cov --locked`) and LLVM
tools matching `rustc -vV` (Homebrew LLVM is detected automatically; Rust
1.99.1 from Homebrew uses LLVM 23.1.3; override with `LLVM_COV` and
`LLVM_PROFDATA`, or install `llvm-tools-preview` under rustup).

```sh
make coverage
```

- Reports write to `target/coverage/` (`html/index.html`, `summary.txt`,
  `summary.json`, and `lcov.info`), covering application source and excluding
  integration harnesses, examples, operational tools, and vendored code (inline
  unit-test helpers can still count).
- Stable Rust reports line, region, and function coverage (not branch coverage).
  Optional proving, Docker consensus, and live funded tests are excluded.
- For condition-only baseline and final comparisons, use the isolated
  [condition analysis workflow](../tests/COVERAGE.md#condition-analysis).

## Logging and diagnostics

All logs go to stderr; stdout carries the MCP wire or requested CLI JSON.
`RUST_LOG` overrides the default `warn,x402_treazury=info` filter for every
command. Never expose or persist credentials, unredacted upstream prose, or
upstream prose that may carry credentials across any leak surface: logs,
wrapped errors formatted across logs or external boundaries, metrics, HTTP
headers, URLs, caches, previews, or unencrypted state.

### Threat model, sensitive classes, and secret handling

These rules protect normal API, MCP, and treasury operation and expected error
handling from accidental credential, financial, or payload disclosure. They do
not attempt to defeat an adversarial client that deliberately places secrets
into metadata fields (such as a tool name or selector) or a malicious upstream
that embeds private data inside public schema keys.

Treat three classes of runtime data as sensitive across every leak surface:

- **Credentials and cryptographic keys:** EVM private keys, Zcash seeds and
  keys, encrypted store master keys, listener bearer tokens, manual `raw_call`
  headers (`Authorization`, API keys, and cookies), and rejected configuration
  or `--env-file` values.
- **Financial and Tor privacy data:** Signed x402 authorization bytes and
  nonces, shielded Zcash notes, memos, and refund receivers, and data that
  correlates distinct wallets or isolation scopes.
- **Untrusted request and response payloads:** MCP tool arguments, upstream
  API request and response bodies, upstream non-200 error prose, and raw URLs,
  query strings, and fragments.

Scope and secret-handling invariants:

- **Unauthenticated public metadata paths:** Endpoints and caches carrying
  neither credentials nor private user payloads (for example, unsigned public
  OpenAPI schema keys or public Base tip heights) sit outside credential
  redaction scope so diagnostic logs remain useful; they still require
  sanitized formatting and any justified read bounds.
- **Cryptographic primitives and zeroization:** Generate keys, bearer tokens,
  and nonces with a CSPRNG, compare secrets in constant time, and zero
  cryptographic keys, seeds, master keys, and transiently decrypted wallet,
  store, and transaction secrets (`zeroize` on drop) across every exit path
  (success, failure, cancellation, and retry) so freed memory and error returns
  do not retain key material. Mark sensitive in-memory HTTP headers
  (`set_sensitive(true)`) so debug formatting never emits them.
- **Manual raw headers and SDK verbosity:** Manual raw-call headers use
  sensitive HTTP values that are never logged, serialized into previews,
  cached, or persisted (validation errors are value-free). Application
  sanitization does not redact successful upstream API response bodies returned
  to callers, and unmodified `rmcp` can log raw MCP arguments, malformed
  frames, results, and transport error prose at verbose levels. Do not enable
  verbose SDK logging when handling secrets; see
  [manual raw headers](agent-sources.md#manual-raw-headers). The CLI
  separately sanitizes stdio initialization failures.
- **Configuration diagnostics:** Parse TOML, `--env-file` inputs, and
  configuration JSON through `config_io`, which discards raw parser causes so
  rejected values never leak into errors or logs. Diagnostics report only fixed
  categories and locations (a TOML category and byte offset, or the failing
  entry position for `--env-file`), and may name an explicit `--provider`
  argument while omitting paths loaded through `extends` or `[relay_fallback]`.
- **JSON decoding:** Use `strict_json` or `config_io::{parse_json, decode_json}`
  at untrusted JSON boundaries; see
  [strict JSON decoding](architecture.md#strict-json-decoding) for the
  decoding contract and `tests/network_audit.rs` enforcement.

### Non-200 error handling and redaction order

- **Status-only non-200 discovery, metadata, and RPC errors:** On discovery,
  catalog, metadata, and RPC failure paths, check the HTTP status before
  reading the error body and return only the HTTP status and a fixed safe
  category so raw upstream error bodies are never wrapped into errors that
  callers may log or forward. Narrow structured-protocol exceptions are limited
  to bounded reads that inspect typed protocol payloads without retaining
  prose: NEAR 1Click reads bounded HTTP `400` bodies (within its 2,000,000-byte
  limit) through `strict_json::value` solely to extract a numeric
  `BridgeMinimum` (falling back to `HttpStatus(400)` without prose), paid
  discovery or relay paths parse bounded `402` challenges, and unfollowed `3xx`
  static-catalog responses may read a bounded body (`max_spec_bytes`) without
  retaining prose or populating the cache (see
  [transport failure classification](network-egress.md#transport-failure-classification)).
- **Internal error chains vs. external boundaries:** MCP errors emit fixed
  failure categories without upstream error prose (see
  [tool documentation](agent-sources.md#tool-documentation)), and successful
  upstream API response bodies returned to callers are not redacted. Typed
  internal error chains that retain unlogged upstream bodies or payment receipt
  fields (`errorReason` and `errorMessage`) must never be formatted directly
  (`Display` or `Debug`) into `tracing` logs, persisted caches, or unredacted
  CLI or MCP output.
- **Fail-closed redaction order:** `x402_treazury` defaults to fixed safe
  categories across logs, CLI errors, and MCP errors rather than surfacing
  upstream prose. Whenever an operator or diagnostic path surfaces sanitized
  upstream text or receipt fields, enforce fail-closed order so encoding tricks
  or truncation boundaries cannot leak a secret prefix:
  1. Reject oversize bodies fail-closed when a body bound applies (see
     [local resource limits](local-resource-limits.md#rejection-and-truncation)).
  2. For JSON error responses, extract the decoded string error field first
     (failing closed if the decoded string still contains JSON backslash escape
     sequences when credentials were sent); for plain-text bodies when
     credentials were sent, fail closed on undecoded JSON, embedded JSON
     syntax, or escape sequences that could hide a secret from plain-text
     matching.
  3. Redact configured credentials before control-character stripping, after
     control-character stripping, and across whitespace-normalized spans.
  4. Apply any display length cap last.
- **Bounded untrusted metadata in diagnostics:** Log untrusted HTTP methods,
  media types, `Host` headers, upstream error codes, and header names only
  after validation or allowlist normalization (never logging arbitrary header
  values, raw malformed `Host` headers, or raw unparsed headers, paths, or
  bodies where a parse failure could expose secrets or payloads as field-name
  metadata). When per-request or repeated untrusted-input diagnostics emit
  lists of untrusted identifiers or omitted schema fields, bound both item
  length and item count and disclose truncation and omitted counts rather than
  logging unbounded upstream strings (deduplicated operator configuration
  warnings such as `ambiguous_tool_names` stay untruncated so operators see
  every conflicting tool name).

### Log severity

Choose log level by the outcome and scope of the owning capability after its
retry and fallback paths finish:

| Level | Use for | Examples |
| --- | --- | --- |
| `ERROR` | Required service or endpoint functionality is unavailable with no recovery remaining in the current lifecycle | Program failure, required catalog unavailable, unreachable Tor SOCKS at startup, fatal wallet store worker or funding owner failure |
| `WARN` | A requested operation fails after exhausting recovery, or functionality is unexpectedly lost | Document retrieval fails with no fallback; catalog warming source failure; potentially chargeable payment fails; one-pass CLI command fails; unexpected catalog omissions; oversized resource rejection; `tools/list` above 500 tools |
| `INFO` | Meaningful user-visible lifecycle, progress, delay, or recovery changes | Startup, catalog ready, endpoint ready, warming progress, funding progress, entering relay fallback, Tor SOCKS reachability recovery, dependency recovery, unmatched exclusions, unused recommendations |
| `DEBUG` | Routine outcomes, expected negative results, individual attempts, and troubleshooting detail | Successful calls, speculative probe misses, search misses, routine auth rejections, background polling, cache activity, capacity waits, LRU eviction |
| `TRACE` | Fine-grained protocol or execution detail | Internal transitions and transport sequencing under the same sanitization rules |

Core severity rules:

- **No intermediate `WARN` or `ERROR`:** Failures with retry or fallback
  remaining stay at `INFO` (when signaling a meaningful delay, fallback, or
  first transition to failing) or `DEBUG` (for individual attempts and repeats).
  Only the owner that knows the final outcome emits the terminal warning or
  error.
- **Small reserve sizing:** Funding records the fallback preview at `DEBUG`
  when 1Click rejects an automatically selected size below the ceiling with a
  generic HTTP 400. The event carries the group, job, operation, status code,
  fallback amount, and preview result. Startup warns when a group's payment cap
  exceeds the largest reserve ceiling because a payment near the cap may
  exceed every funded wallet's balance.
- **CLI exit diagnostics:** Failed `serve` emits `ERROR`; other failed CLI
  commands emit `WARN`, alongside the human-readable `error:` cause chain on
  stderr. Forced second-signal shutdown emits `WARN` with unknown-outcome
  guidance.
- **Structural-budget exception:** Catalog structural-budget rejection always
  emits `WARN` with fixed reason and numeric bounds (never catalog text, names,
  or URLs).
- **Expected vs. unexpected catalog omissions:** Explicit `exclude_operations`,
  `exclude`, and `exclude_tags` suppress expected incompatibilities without
  warning. The public catalog builder warns when unsupported operations are
  omitted. During deployment serving, the source emits a `WARN` for missing
  tools or failed acquisition. A listener blocked by an acquisition failure
  emits its own `ERROR`. Catalog warming reports the result for each selected
  source using the [warming diagnostics contract](framework-integration.md#warming-diagnostics).
- **Wallet store and funding supervision:** Fatal wallet store worker death
  emits one immediate `ERROR` (without formatting panic payloads into the
  event), and an unpublished transaction whose wallet store worker stopped
  reports the blocked graceful shutdown. Temporary SQLite contention during
  publication stays at `DEBUG`, while a blocked write reports the operation and
  storage remedy once and successful publication reports recovery. See
  [publication and wallet store supervision](wallet-rotation.md#capital-calculation-ownership-and-wallet-store-supervision)
  for shutdown behavior and [diagnostic context](#diagnostic-context) for group
  warnings and payment outages.
- **Fix encountered violations:** Fix excessive `INFO`, unclear messages, and
  inadequate failure detail in touched code, updating owning docs and tests.
  Existing call sites are not precedent; unrelated repo-wide logging cleanups
  are not required.

### Message clarity and diagnostic detail

- `INFO`, `WARN`, and `ERROR` messages must read clearly in plain English
  without requiring source code or decoding internal enums. Structured fields
  add IDs and counts; they never replace a clear message.
- `WARN` and `ERROR` events must state what failed, its scope and impact, the
  known cause or uncertainty, and an actionable next step when established
  (either directly or by pointing to a correlated event).
- Keep basic explanations visible at `WARN` filtering and preserve sanitization
  across every level: log safe categories, numeric codes, stages, and
  correlation IDs (never credentials, raw URLs, request arguments, signed
  bytes, or upstream prose).

### Diagnostic context

- **Catalog lifecycle and filters:** File reads, origin fetches, cache hits
  and writes, shared loads, and shadowed `send_tools` rules log at `DEBUG`.
  Per-source readiness, startup loading summaries, warming progress, unmatched
  exclusion selectors, and unused recommendations log at `INFO`.
- **Startup and warm heartbeats (Tor concurrency):** When `serve` waits on
  `wait_for_catalogs` or `catalog warm` goes 30 seconds without a catalog
  completing, an `INFO` heartbeat (`catalog_startup_waiting` or
  `catalog_warm_progress`) reports bounded `downloading` and `pending` source
  lists, `pending_stages`, and in Tor mode `active_tor_slots` and
  `tor_slot_limit` (plus waiting `endpoints`, `awaiting_relay_funds`, and
  `relay_wallets` for `serve`).
  - **Ramping and stall warnings:** When a 30-second Tor heartbeat sees all
    slots occupied with queued sources, `catalog_concurrency_ramped` logs at
    `INFO` as the slot limit steps up to `min(2 * catalog_concurrency, 64)`. If
    two consecutive 30-second heartbeats (60 seconds) see `active_tor_slots=0`
    with no active downloads and pending sources outside `retry_delay`,
    `awaiting_relay_funds`, and `waiting_for_socks`, `catalog_startup_stalled`
    or `catalog_warm_stalled` logs at `WARN` every 60 seconds until progress
    resumes.
- **Catalog failures and relay wallet blocks:** Relay wallet funding blocks
  that cannot resolve in-process (`relay_wallet_unavailable` and
  `relay_wallet_insufficient_zec`) log `WARN` and unblock `wait_for_catalogs`
  listeners according to `allow_catalog_failure`. Catalog failures report
  source ID, `failure_stage`, fixed plain-language `reason`, and numeric
  `http_status` without URLs or schemas. See
  [catalog startup](configuration.md#catalog-failures-and-strict-inspection)
  for listener selection warnings.
- **Catalog diagnostic allowlists and cache I/O:** Catalog logs and errors
  show tool names, prefixes, selector patterns, and override or pricing keys
  only when they contain ASCII letters, digits, underscores, hyphens, or the
  wildcard characters `*` and `?`; other selectors report only their setting
  and index. Catalog and payment diagnostics redact unrecognized HTTP methods,
  and strict catalog errors show relative operation paths while omitting URLs,
  query strings, and fragments. Disk cache I/O failures log `WARN` with safe
  OS or SQLite codes while preserving origin responses.
- **Acquisition and relay fallback:** Unsigned document fetches carry an
  ephemeral `document_id` and `request_kind`. Entering configured relay
  fallback logs at `INFO`; individual relay exchanges, unsigned relay failures,
  and speculative URL probes stay at `DEBUG` (including oversized origin probe
  candidates); exhausted document, catalog, API, and directory owners log
  `WARN` with possible-charge facts.
- **Payments:** Spans carry `call_id`, source, and HTTP method (never URLs,
  arguments, challenges, signed bytes, or upstream prose). Managed extension
  omissions and challenge description truncation log at `DEBUG`. Terminal
  payment failures log `WARN` with fixed failure kind, stage, `transport_reason`,
  `last_http_status`, `authorization_may_charge`, allowlisted x402 error codes,
  and exact `payment_settlement_failed` body classification (internal error
  chains retain unlogged upstream bodies and string `errorReason` and
  `errorMessage` from a unique receipt header). A terminal managed signer
  failure includes the saved wallet ID and a fixed reason.
- **Tor SOCKS startup and `tools/list`:** Unreachable Tor SOCKS on startup logs
  `ERROR` immediately and repeats at most once every 60 seconds while waiting
  (with endpoint, safe I/O kind, and cadence), then logs `INFO` once reachable
  after a prior error; see
  [startup SOCKS prerequisite](network-egress.md#serving-startup-socks-prerequisite).
  `tools/list` above 500 definitions logs an advisory `WARN` naming the
  endpoint and count and suggesting `discover_on_demand = true`.
- **Treasury scans, funding, and Base RPC:**
  - First status logs report saved local state; later transitions report
    progress. Completing a funding job logs `status="complete"` at `INFO` once
    when its completion outcome commits, regardless of which reconciliation
    path finishes the job.
  - Scan starts, validated NEAR enums, confirmation polls, pending Base credit
    polls, Base RPC attempts, failover ordinals, retryable observation errors,
    and repeat scan failures log at `DEBUG`. Entering deposit confirmation,
    first scan failure transitions, observation unavailable and recovered
    transitions, terminal NEAR outcomes after persistence (with safe parsed
    refund metadata noting that `REFUNDED` is a provider claim, not SDK
    receipt), and reserve-refill Ironwood shortages log at `INFO`.
  - After an SDK insufficient-funds proposal rejection, `funding_assessment`
    sums confirmed and unconfirmed owned Ironwood notes (excluding spent
    outputs and ignoring transparent coins). An incomplete scan logs an
    unavailable assessment at `INFO`. Owned notes that cover the requested
    amount after confirmation log a spendability wait at `DEBUG`. An assessed
    Ironwood shortfall logs progress at `INFO` and points to
    `wallet status --config FILE` for the current receive address. Repeated
    assessments stay at `DEBUG`.
  - Persisted treasury scan completions and 30-second progress updates log
    saved height at `INFO`, or at `WARN` when any wallet group has insufficient
    ZEC, no funded, non-`low_balance` USDC wallets (accounting for
    `[wallet_bootstrap]` fallback to `bootstrap_group` until a deferred group's
    first initial credit), and no settling sibling swap -- appending the
    primary plain-language reason (with a `(+N other pending tasks)` suffix
    when multiple demand sources are active), a comma-separated `reason` field
    of all active sync codes, and a bounded `wallets` field listing associated
    pool names for pool-scoped work.
  - A blocked refill logs at `WARN` when the group risks losing payment
    capacity, and an exhausted paid call logs at `ERROR` when the effective
    group has neither a viable payer nor advancing refill (identifying group,
    cause, saved operation when available, and operator remedy; deduplicated by
    group, cause, and operation until restored capacity, advancing refill, or
    restart lets a future outage log again).
  - Background scan failures report `automatic_retry=true` and
    `retry_after_seconds` (90, 180, and 300 seconds); one-pass `wallet sync`
    warns with `automatic_retry=false`. Zingolib errors are sanitized to fixed
    categories, numeric gRPC codes, and Pepper shard-tree `pool` and
    `operation` labels, and operator-required stops warn once per episode
    without repeating.

## Dependency compatibility

Pinned cohorts in the root lockfile:

- **MCP, hashing, and storage:** `rmcp` 3.9.0, direct `sha2` 0.11,
  `chacha20poly1305` 0.11 (stable 32-byte key, 12-byte nonce, 16-byte tag, and
  v1 AAD bindings), `rand` 0.10 (application), `toml` 1.2 (strict parsing via
  `toml::from_str`), and `rusqlite` 0.41.1 (bundling SQLite 3.54.1 via
  `libsqlite3-sys` 0.39.1).
- **Complexity analyzer:** Pins Tree-sitter 0.20.9 and its grammar cohort
  (incompatible with 0.27).
- **Protoc helper:** Resolves its own lockfile in `tools/protoc/Cargo.lock`.

### Security update boundaries

- **Tokio, `ctutils`, and `serde_json`:** Require `tokio` >= 1.54.1
  ([RUSTSEC-2026-0386](https://rustsec.org/advisories/RUSTSEC-2026-0386.html);
  1.54.0 is yanked for
  [RUSTSEC-2026-0384](https://rustsec.org/advisories/RUSTSEC-2026-0384.html)),
  `ctutils` >= 0.4.8
  ([RUSTSEC-2026-0385](https://rustsec.org/advisories/RUSTSEC-2026-0385.html)),
  and `serde_json` >= 1.0.157
  ([RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649.html)
  and
  [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650.html)).
- **EVM signing isolation:** Production EVM key generation, public-key
  derivation, and signing use native `secp256k1` 0.33.1 (`libsecp256k1`) via
  `payment::signer::EvmSigner` and `SignerLike`, erasing 32-byte keys on drop
  (best-effort). Although `x402-chain-eip155` 2.0.2 (`client` and `telemetry`
  features) and Alloy primitives 1.7.3 pull `crypto-bigint` and `k256` into the
  dependency graph, application payment keys never pass through Alloy's local
  signer or `k256`. Any new secret consumer requires a fresh exposure review.

### Reproducible local advisory evaluation

Run [`scripts/dependency_audit.py`](../scripts/README.md#local-dependency-advisory-assessment)
against a pinned RustSec checkout to scan both active lockfiles plus every
path and Git dependency (standard `cargo-audit` skips nonregistry packages).
Keep raw reports and hashes under ignored `target/`, and inspect each match
against the pinned sources and local patches before assigning a disposition.

### Locked-graph advisory disposition

The baseline assessment (`target/nu7-readiness/security-assessment/summary.json`,
RustSec `26fd2d43f7280a1fb925a3743ec463017afe7119`) reports eight vulnerability
matches and five unmaintained notices. Known accepted registry exposure:

| Package and advisory | Exposure and acceptance boundary |
| --- | --- |
| `crypto-bigint` 0.5.5 (`RUSTSEC-2026-0387`) | Pulled in by upstream Alloy features; production EVM secret arithmetic stays in native `libsecp256k1` (`EvmSigner`). |
| `rustls` 0.21.12 (`RUSTSEC-2026-0346`, `RUSTSEC-2026-0349`) | Present only in `Cargo.lock` via `zingolib`'s `[build-dependencies]` (`zcash_proofs` `download-params` / `minreq`). Enabling `zingolib`'s `runtime-sapling-params` feature skips invoking the build-time parameter downloader, so no build or runtime TLS traffic uses `rustls` 0.21. |
| `rustls-webpki` 0.101.7 (`RUSTSEC-2026-0104`, `RUSTSEC-2026-0098`, `RUSTSEC-2026-0099`, `RUSTSEC-2026-0382`); `webpki-roots` 0.25.4 (`RUSTSEC-2026-0381`) | Same uninvoked `zcash_proofs` build-dependency graph; no runtime or build-time parameter download executes under `runtime-sapling-params`, and release qualification runs network-denied. |

Accepted unmaintained notices (do not vendor replacements solely to silence
them): `derivative` (`RUSTSEC-2024-0388`, via `ark-ff`), `fxhash`
(`RUSTSEC-2025-0057`, analyzer only), `json` (`RUSTSEC-2022-0081`, via
Zingolib; note possible soundness warning), `paste` (`RUSTSEC-2024-0436`, via
Alloy and `ark`), and `pin-utils` (`RUSTSEC-2026-0441`, via `wasmtimer`).
Reassess whenever call paths, features, pinned sources, or upstream fixes
change.

#### Dependabot alerts

| Alert | RustSec advisory | Disposition |
| --- | --- | --- |
| [#1 URI name constraints](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/1) | `RUSTSEC-2026-0098` | Accepted in the baseline above |
| [#2 Wildcard name constraints](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/2) | `RUSTSEC-2026-0099` | Accepted in the baseline above |
| [#3 CRL parsing panic](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/3) | `RUSTSEC-2026-0104` | Accepted in the baseline above |
| [#4 Brotli certificate decompression](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/4) | `RUSTSEC-2026-0348` | Locked versions unaffected or patched |
| [#5 TLS secrets in session debug output](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/5) | `RUSTSEC-2026-0346` | Accepted in the baseline above |
| [#6 Key-exchange downgrade](https://github.com/mikeperry-tor/x402_treazury/security/dependabot/6) | `RUSTSEC-2026-0349` | Accepted in the baseline above |

For alert #4, the [GitHub advisory](https://github.com/advisories/GHSA-h2v8-394m-p7vv)
flags `rustls` versions below 0.23.46. [RustSec](https://rustsec.org/advisories/RUSTSEC-2026-0348.html)
lists versions before 0.23.9 as unaffected, including the downloader's
locked 0.21.12. The application locks 0.23.46, which includes the fix.
Zingolib's uninvoked parameter downloader retains `rustls` 0.21 in
`Cargo.lock` through `zcash_proofs` and `minreq` 2.14.1. The application
disables Reqwest's optional HTTP response decompression (`no_gzip`,
`no_brotli`, `no_zstd`, and `no_deflate`) in `src/network.rs` even when
transitive dependencies unify those features.

### TLS security updates

- **Runtime TLS:** Require `rustls-webpki` >= 0.103.16 in the 0.103 series
  and `webpki-roots` and `webpki-root-certs` >= 1.0.10 for the
  [emSign intermediate-key compromise](https://rustsec.org/advisories/RUSTSEC-2026-0382).
  Update host trust stores and rebuild deployed binaries after lockfile changes.
- **Developer Python tools:** Follow
  [Python's emSign guidance](https://discuss.python.org/t/information-for-python-users-regarding-emudhra-emsign-ca-certificate-security-incident/109576):
  use `pip` >= 26.2.2, `uv` >= 0.13.4, and `certifi` >= 2026.10.19, and keep
  system certificates updated.

### Combined workspace verification

The root workspace contains the application (default member) and
`treazury-complexity` (selected explicitly). All application, payment, MCP,
crypto-vector, and SDK compatibility targets share one lockfile, patch table,
profile, and build cache:

```text
Alloy    -> sha3 0.11.0  -> digest 0.11.3
Zingolib -> bip32 0.6.0  -> hmac 0.13.0 -> digest 0.11.3
```

- `zl-netutils` generates its `lightwallet_protocol` bindings at build time from
  its bundled proto definitions (including Ironwood and NU8 fields).
- `x402-chain-eip155` requires both `client` and `telemetry` features enabled
  because its `upto` code references `tracing`.
- Run source verification and the combined compatibility suite:

```sh
python3 vendor/verify.py
make check-compat
```

- Run the three-pool `ScanMerge` regression directly (via Pepper's public
  payload constructor in `tests/support/sdk_merge.rs`):

```sh
make test CARGO_ARGS='--test sdk_compat' TEST_ARGS='sdk_merge::scan_merge_conflict_preserves_pool_context --exact'
```

- `make check-compat` runs `vendor/verify_pepper.py`, obtains Cargo-managed
  `protoc`, and executes `sdk_compat`, `payments`, `server`, and
  `crypto_vectors` using temporary offline wallets and localhost servers (no
  live sync or funds). SDK upgrade tests check format-45 roundtrips and address
  continuity. See [vendor ledger](../vendor/README.md) and
  [Zingo integration](zingo-integration.md).
