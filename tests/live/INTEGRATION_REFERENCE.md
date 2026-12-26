# Live integration reference

Start with the [provider walkthrough](INTEGRATION.md). This reference specifies
case selection, content and cache assertions, fee and lifecycle evidence,
child supervision, owned Tor confinement, and offline re-auditing.

- [Scenario presets](integration/SCENARIO_PRESETS.md): single-wallet smoke,
  shared and separate-wallet concurrency, rotation and refill, two-round
  lifecycle, treasury-only bootstrap, unsigned discovery, and reliability.
- [Provider preset](integration/PROVIDER_PRESETS.md): 63 explicit cases for the
  23-provider baseline (22 paid requests, 40 unsigned help fetch and hit calls
  across 20 help tools, and 1 unsigned directory call).

## Preset arguments and reviewed request bodies

Preset arguments match the exposed MCP tool schemas (for example, Arkham uses
`body = { address = "..." }` for open extra properties, and AgentFund uses
`body = { days = 1 }` so an optional body stays distinct from no body). Offline
tests compare routed methods, URLs, and JSON bodies against
`tests/live/fixtures/provider_requests.json`.

## Case selection

`select-cases` produces a narrower manifest from a reviewed provider-sweep,
unsigned, or reliability manifest offline (no catalogs, wallet keys, registry
access, or network calls). Use a new run ID and an existing owner-only output
directory:

```sh
target/release/examples/live_integration select-cases \
  --manifest private/reviewed.toml --run-id selected_providers \
  --source socialfetch --source brazilayer --exclude-flagged \
  --output private/selected.toml
```

- `--source` and `--case` form an inclusive union (omitting both starts from
  all cases); `--exclude-source`, `--exclude-case`, `--exclude-reliability-tag`,
  and `--exclude-flagged` remove matches. Names are exact, case-sensitive IDs
  and tags (unknown names fail; excluded tags must appear on at least one input
  source).
- Rejects empty output, broken dependencies, and lifecycle or concurrency
  manifests. Writes resolved absolute paths without overwriting files or
  resetting registry reservations, and prints a JSON summary of omitted cases,
  hashes, and selected reservation total.
- Filters **cases only**: unselected sources still load at startup and all
  declared wallet pools keep their configuration. To omit a startup source,
  author a separate deployment removing both the source and its listener
  references, then run `plan`.

## Provider content assertions

Content checks evaluate provider semantics separately from MCP transport and
Base settlement:

```toml
[[cases.checks]]
kind = "json_exists"
pointer = "/results"

[[cases.checks]]
kind = "json_equals"
pointer = "/degraded"
value = false
```

- Also supports `text_contains` with nonempty `text`. JSON checks require one
  unambiguous JSON body (deduplicating identical copies across structured
  content and text blocks); multiple distinct JSON bodies or unsupported
  content yield `manual_review_required`.
- Plain text remains available for text checks. If a complete JSON document
  in a text block has duplicate keys, lossy numbers, or invalid scalar values,
  the case assessment is `invalid`. This blocks dependent phases even without
  declared assertions. MCP delivery and settlement records remain unchanged.
- Any JSON object containing boolean `isError: true` anywhere in the parsed
  tree is a semantic failure even when outer MCP succeeded (`error` fields have
  no automatic failure rule).
- Provider-sweep and reliability cases require declared content checks; failed
  or manual required checks block dependent phases while independent phases
  continue.
- Bounds: at most 32 checks per case (4,096 serialized bytes each), 1,000 MCP
  blocks, 100,000 JSON nodes, and 64 nesting levels. Exceeding a bound marks
  the case unassessed with the limit category. A successful MCP delivery
  requires a complete content scan before dependent work can start, even
  without declared checks, including JSON metadata accompanying extracted
  images.

## Offers and fees

Single-run reports emit `fee_observations` recording challenge offers, admitted
Base USDC amounts, and verified canonical debits, each with a strict `> 10000`
atomic ($0.01) flag:

- The application records each challenge it handles, including later
  wallet attempts. A paid case can normalize a v1 body into a header.
  Unsigned-only cases and failed normalization use the original headers.
- Each observation allows up to 65,536 encoded header bytes and 128 offers.
  Exceeding either limit records a warning and a status with an empty list.
  The event can retain a header hash. The fee report shows offer amounts,
  scheme and asset classifications, and timing without seller prose,
  extensions, or payee addresses.
- The application records `signed_admission_pending` after local signing
  and validation, before the wallet transaction commits. The reservation
  survives a failed or uncertain commit. Only a verified debit establishes
  spending. A case with multiple attempts needs a debit for every consumed
  authorization and proof of non-use for the rest before it can report
  a verified total.

## Help cache assertions

Declare every help case as unsigned, even without a cache assertion.
Managed qualification disables paid metadata relays, so a help read cannot
supply the debit required for paid success.

Unsigned help cases may declare `help_cache = "fetch"`, `"hit"`, or `"shared"`,
observing the production `OnceCell` initializer directly (`fetch` ran the
initializer, `hit` found a ready cache, `shared` waited on another caller).
Failed downloads remain uncached; restarting the application starts a fresh
cache. Reports record retrieval status, HTTP code, cache path, and byte count
without URLs or document text.

```toml
[[cases]]
id = "docs_first"
server = "b"
source = "socialfetch"
tool = "socialfetch_help"
arguments = {}
reserve_usdc = "0"
reviewed_read_only = true
unsigned = true
help_cache = "fetch"

[[cases]]
id = "docs_cached"
server = "b"
source = "socialfetch"
tool = "socialfetch_help"
arguments = {}
reserve_usdc = "0"
reviewed_read_only = true
unsigned = true
help_cache = "hit"

[[phases]]
id = "documentation"
window = "main"
cases = ["docs_first", "docs_cached"]
pools = []
required = true
[phases.scenario]
kind = "unsigned"
```

## Pricing and retained observations

Catalog preparation, startup, and warming make no endpoint pricing probes.
Current manifests reject the retired `pricing_checks` field (the observation
reader still tolerates it in archived manifests alongside historical
`application_pricing` events without rewriting saved evidence).

The runner rejects duplicate keys and lossy numbers when decoding JSON
event details and MCP response envelopes, and checks saved response hashes
before decoding. Ambiguous evidence cannot establish a successful case or
release a reservation. See
[registry schema and historical archives](#registry-schema-and-historical-archives)
for registry schema 2 storage and schema-1 archive inspection.

## Report output

The runner evaluates provider checks, help cache observations, concurrent
batches, reliability samples, and rotation rounds before rendering a report.
A provider failure can coexist with a verified replacement generation.
A payment from the wrong wallet, pool, or generation prevents the next
lifecycle round even if another payment proves service during refill.
Dependent phases require passing prerequisite samples, though later samples
in the same reliability group may still be pending. Incomplete evidence
takes precedence over an observed failure in the final exit code.

```sh
target/release/examples/live_integration report --state-dir /private/state \
  --run RUN_ID --format markdown --output /private/new-report.md
```

- Plan JSON, report JSON, and nested `summary` use version 2, reporting the
  running API authorization budget (no obsolete ZEC budget projections).
- JSON (default) contains private evidence; Markdown uses numbered cases and
  assertions in JSON order, leads with a numbered provider-stage table, and
  omits IDs, addresses, transaction hashes, paths, credentials, and provider
  prose.
- Reports distinguish selected-run reservations, registry-wide reservations,
  and verified Base debits; missing amounts stay `null`, invalid proofs
  suppress totals, oversized reports fail without truncation, and existing
  output files are never overwritten.
- The network field classifies runs as direct, external proxy-only, or
  owned-control-audit-required (use `audit-tor` for authenticated Tor control
  evidence).

## Execution and existing-pool adoption

`tests/live/live_integration.rs` plans offline, freezes complete catalogs
(128 MiB capture cap), and supervises the pinned `x402_treazury` executable.
Planning, preparation, and bound startup require `result_bytes` between
one byte and 16 MiB. Preparation also rejects a frozen `deployment.toml`
above the 16 MiB evidence limit before registering the run. Omit
`wallet_bootstrap` so each reviewed payment stays with its named pool.
Keep listener credential names separate from managed transport variables.

- **Listener addresses:** Bind each authenticated listener to a fixed
  numeric loopback address and port. Owned Tor requires distinct port
  numbers for SOCKS and every listener across IPv4 and IPv6. If you set
  `allowed_hosts`, include the listener IP or its matching authority.
  HTTP omits the default port 80.
- **Paid cases:** Each reservation must cover the managed wallet's positive,
  finite `max_api_payment_usdc`. A paid run needs a positive
  `total_test_budget_usdc`, although reservations can sum to more than this
  running budget. An exhausted cumulative API budget prevents the runner
  from marking a paid run started or launching the application.
- **Prerequisites and `depends_on`:** Before reserving a dependent batch
  atomically, the runner rechecks scenario results, validated skips, and
  settlement inside the transaction. A phase listed in `depends_on` must pass
  its scenario checks: concurrency batches need overlapping MCP and
  application intervals, reliability requires prerequisite phase samples to
  pass (allowing later samples to depend on earlier ones), and rotation or
  lifecycle phases require a passing report.
  - Each completed prerequisite requires a matching application claim and
    finish. Paid cases also require `USED` settlement and verified debits
    covering every consumed authorization; unsigned cases need no debit, and
    validated depletion skips stay exempt.
  - A failed prerequisite blocks dependent rotation baselines, restarts, and
    Tor outages, while independent phases continue after provider failures.
- **Manifest metadata:** `phases[].required` and
  `catalog.record_live_discovery` are recorded as metadata only. Setting
  `required = false` keeps the phase in the overall qualification result, and
  preparation still captures complete catalogs when
  `record_live_discovery = false`.
- **Output failures:** The supervisor treats stderr diagnostics as best
  effort. A closed report pipe returns an output error. Child shutdown,
  owned Tor cleanup, and saved results survive either failure.
- **Dependency and readiness waits:** Settlement polls read case and payment
  records without rebuilding the report. Failed assertions, invalid evidence,
  or missing admission for a completed paid case end the dependency wait. A
  phase or window deadline during this wait skips that phase if run time
  remains, and final observation still covers pending payments.
- **Cancellation and deadlines:** Cancellation, application failure, registry
  errors during readiness, and deadlines for the run, rotation rounds, or
  final observation stop execution. The runner preserves fractional seconds
  when converting registered run expiry and UTC window ends to monotonic
  deadlines, and rechecks cancellation, child health, and the active deadline
  after reading readiness evidence. Late observations cannot establish
  readiness, qualify a Tor outage, or complete a post-batch wait.
- **Call deadlines and draining:** The runner checks call completion
  immediately after decoding and before queuing the result. A response
  completed at or after the call deadline keeps its bytes and hash as
  `RESPONSE_SAVED` with no semantic verdict, cannot qualify a case or satisfy
  a dependency, and leaves settlement to proceed independently; an on-time
  response stays valid if collected later. While draining a batch, the runner
  records answered peers and retains uncertain reservations; a call cancelled
  before dispatch has no start time and cannot establish overlap.
- **Settlement observation:** MCP results leave settlement `PENDING`. The
  runner observes canonical Base `USED` or `EXPIRED_UNUSED` outcomes after
  batches and shutdown; `NOT_SIGNED` requires completed application execution
  and drained Store ownership. Managed signed responses also journal bounded
  seller receipt classifications (requiring Base and matching payer) without
  storing signatures or vendor error prose.
- **No run reuse:** A started or reserved run can never launch again (`report
  --run RUN_ID --eligibility` inspects windows without launching). To execute
  untouched cases after a stopped run:
  1. Inspect the report and canonical accounting. Copy only cases marked
     `UNATTEMPTED`.
  2. Author a fresh manifest with new run and case IDs on the same treasury,
     registry, and configured pools (`start.mode = "funded_pools"`, zero new
     funding jobs unless separately reviewed).
  3. Prepare and run normally (prior charges remain on the original run).
- **Startup safety:** Rejects unresolved payments, unknown jobs, lost baseline
  history, and pending source work owned by another run. Known unprepared
  `ALLOCATED` or `QUOTED` refills (and positively closed unpublished intents)
  may remain paused under their original run permit during a zero-funding run
  or outside selected pools in a positive-funding run without transferring
  their permit.

## Reliability windows

The `reliability` scenario pairs identical cases across reviewed absolute UTC
windows (separate case IDs and reservations), verifying dispatch timestamps,
minimum spacing, and later-day boundaries. Overall `run_seconds` allows `1` to
`604800` seconds (7 days); call, phase, and cleanup bounds cap at 1 day. No
daemon schedules future windows automatically; for cross-day sampling, run
separate manifests against the same cumulative registry.

## Funding and pool adoption

- `funded_pools` with zero new-job authority can serve from existing `ACTIVE`
  wallets even without a `READY` standby when an earlier refill paused before
  preparation (still rejecting prepared or pending transactions and unresolved
  payments).
- Positive-funding runs require `funding.auto_fund = true`, registry job
  authority, and `--allow-funding`. At fresh startup, each selected funded
  pool needs an eligible payer and a `READY` wallet in each enabled slot.
  A `READY` wallet can itself be the payer. For two-pool service, provide
  an `ACTIVE` independent payer with enough funds for the service calls
  so its first payment does not consume a replacement slot.
  When the runner restarts the application within the same `funded_pools`
  run, each selected pool still needs an eligible payer. Each enabled
  reserve slot that lacks a ready wallet must hold a pending refill for
  that pool under the run's original permit.
  Zero-job authority installs `--qualification-no-new-funding` regardless of
  `--allow-funding`.

## Canonical payment evidence

`BaseRpc::verify_transfer` in `src/rotation/base/receipt.rs` independently
verifies confirmed receipts against the admitted payer, payee, amount, and
nonce, requiring both USDC `Transfer` and
[AuthorizationUsed](https://eips.ethereum.org/EIPS/eip-3009#event) logs with
canonical block-hash rechecks (checking one queued receipt per pool per
reconciliation pass outside the payer lock). Consumed authorizations without
debit proof and paid cases that never pay cannot qualify a run.

```sh
make build CARGO_ARGS='--example live_integration'
target/release/examples/live_integration plan --manifest /private/path/run.toml
make test CARGO_ARGS='--test integration_preparation'
```

## Planning and concurrency assertions

`plan` uses `Deployment::qualification_inputs` offline (no catalogs, keys,
wallet state, or Tor). Concurrency assertions require overlapping MCP and
application intervals in one session and reviewed wallet bindings, reporting
admission-to-response and signed-request overlap separately.

- **Claim and retry checks:** Before a retry, payment admission, challenge, or
  help observation, the child requires one unambiguous stored claim matching
  the accepted case. Before starting an unsigned retry, it rechecks both
  session expiry and the case window after reading the registry.
- **Admission ownership and balance evidence:** For paid cases, the Store
  records ownership and advisory balance evidence inside the admission
  transaction. Ownership version 1 identifies the payer role and reserve
  claim; balance schema 3 records an optional `estimate_atomic`, while legacy
  schema 2 records still require `remaining == balance - exposure`.
- **Canonical payment proofs:** Reports verify distinct payers or nonces and
  canonical debit proofs after calls complete. Canonical payment observations
  require the matching attempt, nonnegative height and time, a 32-byte block
  hash, and a known outcome; an invalid earlier observation prevents a later
  debit from verifying a case total. Each observed authorization must match
  the case that admitted its attempt ID, each paid attempt contributes at most
  one `verified` proof, and a verified proof cannot reuse a payer and nonce or
  contradict a recorded `EXPIRED_UNUSED` outcome (conflicting proofs block
  dependent reservations).
- **Typed events, bounds, and skipped cases:** The runner validates typed
  application events for dispatch dependencies and execution eligibility,
  including unsigned cases, and enforces the 16 MiB evidence limit on each
  current registry document. Before publishing the session binding, the runner
  verifies executable identity and digest, and the child requires named JSON
  objects in both the binding file and the registry. Historical reports can
  display incomplete observations while execution requires complete current
  records; when a run skips depletion calls, reports require an unambiguous
  case identifier on each claim, payment, and dispatch to rule out activity on
  skipped cases.

## Rotation and lifecycle assertions

Managed admission and receipt events record lifecycle schema 2 (independent of
status JSON 6, bootstrap JSON 3, and DB schema 23): stable group generation,
independent reserve-slot generations, `ACTIVE`, `READY`, `RETAINED`, and
`RETIRED` roles, complete funding-job and source-operation lists in original
order, and SHA-256 digests of exact encrypted prepared records (no keys, signed
bytes, quotes, or upstream prose).

Current lifecycle records require named JSON fields, including each job,
wallet, claim, and source operation in a list. Positional arrays cannot
establish restart continuity or satisfy a dependent phase. Historical
reports retain their recorded evidence.

- Each rotation round requires a fresh pool observation in its registered
  session before the round starts. A promotion must follow that start.
- **Natural `READY` consumption:** Stops depletion when a payment journal
  consumes the captured `READY` reserve slot (recording exact slot and
  generation), marking unused suffix cases `SKIPPED_TARGET_REACHED`. The final
  attempted depletion case must admit the promoted payer between start and
  promotion with the original slot and claim generation, supported by a
  verified debit or canonical non-use. Service admissions must follow
  promotion, and invalid current application evidence prevents rotation from
  passing.
- **Two-round lifecycle and restart:** Round 1 depletes `test_pool` until a
  payment consumes a `READY` reserve, dispatches service calls for the
  selected cases, and then checks for the restart checkpoint. At that
  checkpoint, the runner gracefully restarts `x402_treazury` while keeping
  Tor running.
  - **Prepared record and submission continuity:** If the selected replacement
    has a prepared record, the runner verifies its `prepared_record_sha256`
    across the checkpoint, drain, and reopening. In each snapshot, the
    selected job and its source operation must agree on submission status (the
    job may prepare before the operation exists, and both may advance between
    snapshots).
  - **Round 1 readiness and round 2 handoff:** After verifying independent
    Base credit and Zcash confirmation, the runner refreshes settlement and
    waits for canonical debit evidence for successful round 1 paid calls
    within the same phase deadline. Round 2 starts only after both round 1
    readiness and the ordered restart sequence through reopening pass; round 2
    does not restart.
- Promotion advances the consumed slot's generation by one even if the
  slot remains vacant. Both generations must be nonnegative integers in
  the Store's signed 64-bit range. The report keeps the
  promotion snapshot and uses the first allocation it observes at promotion,
  during service, or at the restart checkpoint. It checks the promoted payer,
  slot, reserve generation, replacement wallet, funding job, recipient, and
  operation through readiness. Evidence first seen at readiness cannot
  establish continuity and leaves the round incomplete.
- Service during refill requires both observations to record
  `timed_out` as false. Missing or malformed timeout evidence leaves the
  observation incomplete. Source status and provider outcome must be
  explicit nulls or recognized Store values. An unknown value cannot
  establish paid service or a restart checkpoint.
- The submitted deposit checkpoint requires one broadcast or confirmed
  submission before provider outcome, credit, completion, or timeout.
  Refill readiness requires completion, recorded credit, an undisputed
  `READY` reserve, and one confirmed source submission.
- **Refill observation window:** Bounded by the manifest's remaining phase,
  run, and window deadlines (never lowering balances, forcing promotion, or
  artificially delaying funding).

## Registry authorization and preparation

```sh
target/release/examples/live_integration authorize-registry \
  --state-dir /private/treasury/state --authorization /private/auth.toml
```

- Stores the authorization ledger in `<state-dir>/live-integration/registry.sqlite`
  (owner-only, schema 2), recording exact baseline jobs, wallets, pools,
  `cumulative_test_budget_usdc`, `cumulative_new_jobs` (paired with each
  manifest's `limits.new_funding_jobs`), and run ceilings offline.
- The runner and supervised process share the application's private-storage
  validation for binding, registry, and evidence files (enforcing regular
  files owned by the effective user, no group or other permission bits,
  macOS ACL rejection, and no symlinks or multiple links). Optional SQLite
  sidecars can be absent or have zero links during concurrent removal.
  The supervised process checks live registry paths without opening extra
  descriptors that could release another transaction's SQLite locks.
  Each child serializes access to one connection. It checks the file identity
  and registry version before use and releases the connection lock before
  asynchronous work. The parent retains a separate connection for reservations.
- Omit `swap_control` on every qualification listener, including status-only
  tables. For managed runs with a nonempty `relays.GET` list, set
  `provider_metadata = false` under `[relay_fallback]`. Managed startup
  cannot pay for catalog discovery. Preparation checks both restrictions
  before it freezes the catalogs.
- `prepare` pins binary build identity and SHA-256, fetches and hashes full
  catalogs (up to 128 MiB), validates tools and arguments, reloads the frozen
  catalogs to verify exact parity, and writes an immutable `prepared` record.
  The registry digest covers the exact stored pin bytes. The supervisor
  reads pins, catalog metadata, and build identity as named JSON objects.
  At execution the supervisor verifies the frozen files once. The application
  launcher and owned Tor supervisor share the resulting configuration and
  catalog snapshot. A restart uses the same pins and original deadline.
- **Executable verification:** The supervisor resolves the application and Tor
  executable paths and checks file identity and SHA-256 before version probes
  and launches. Keep the executables and parent directories under trusted
  control because macOS lacks portable descriptor-based `fexecve`, leaving a
  narrow window between the final check and process creation. A command that
  reaches its deadline cannot supply evidence by exiting cleanly during
  cleanup.
- **Private inspection and relay copies:** The runner writes planned settings
  (including inherited provider fields) to private `inspection.toml`, and
  configured relays use private copies of their resolved settings and
  validated local bootstrap catalogs. Both catalog inspections verify the
  supplied deployment digest before loading sources, and the frozen reload
  must reproduce the source documents and inventory.
- **Digest binding and frozen tools:** Failed preparations never overwrite
  prior records. The runner binds each session to the prepared deployment
  digest, and both the runner and supervised application verify the private
  deployment and catalog bytes they parse against saved digests, including
  after a restart. Registered sessions keep their frozen tools after an
  unsigned HTTP `404`, `405`, or `410` instead of starting a new catalog or
  pricing fetch.

### Registry schema and historical archives

- **Schema 2 requirement:** Reports and execution require registry schema 2,
  and opening an unsupported registry leaves the database and its journals
  unchanged. Current runs require `max_api_payment_usdc`, explicit job
  evidence, and preparation and archive lists in both the registry baseline
  and the Store snapshot. Original proposal amounts are reporting data only
  and never authorize new funding or spending.
- **Event indexing and preparation history:** The registry stores each event's
  kind separately from its JSON object, keeping `case` on claims and the
  attempt ID on payments at the top level so the same unique indexes cover
  older and current rows. New preparation events store a `qualification`
  field, while historical records may contain plain-text `configuration_only`
  or `catalogs_prepared`. Readers preserve original evidence and count charges
  across all runs; a current payment without a valid case ID blocks further
  admission because its charge cannot be attributed to a case reservation.
- **Historical archive inspection:** Use Git revision `46a550b5` for offline
  inspection of schema-1 registries, phase-only lifecycle reports, or older
  Tor exports. Keep the original evidence in place, and never use historical
  reports to authorize new runs.

## Wallet setup and readiness

Use production wallet commands (`wallet init`, `wallet addresses`,
`wallet sync`, `wallet backup`, `wallet status`) before authorization.

- **Starting modes:** `start.mode` supports `funded_pools` under the
  [pool adoption rules](#funding-and-pool-adoption) and `treasury_only`,
  which starts from empty pools and waits for production bootstrap jobs.
  Unsigned runs use `start.mode = "funded_pools"` with `pools = []`,
  `total_test_budget_usdc = "0"`, and `unsigned = true` on every case,
  launching under `--qualification-unsigned` without funded EVM wallets.
- **Preflight checks:** Verifies DB schema 23, treasury UUID, wallet key
  readability (when funded), and clean baseline correspondence in one
  read-only pass.
- **MCP inventory:** The runner checks advertised and on-demand tool schemas
  against the prepared inventory. A prepared built-in tool can appear once in
  each response stream with an identical description and schema.

## Ownership and authority

- **Registry owns qualification authority:** The runner never bypasses
  application caps, creates replacement payments, or modifies treasury state
  directly. Every supervised `x402_treazury` process receives an explicit
  qualification hook enforcing per-case, per-run, and cumulative registry
  budgets atomically before payment admission commits.
- **Preparation cancellation:** Catalog inspectors share one absolute
  deadline. On `SIGINT` or `SIGTERM`, the supervisor drains the inspector
  and records process evidence. With owned Tor, the supervisor stops Tor
  and writes the control completion marker before registration. The registry
  checks for an unexpired execution window after verifying the catalogs.
  If it observes cancellation immediately before commit, it rolls back the
  run and pins.
- **Child supervision and teardown:** First `SIGINT` or `SIGTERM` cancels
  runner waits while letting the supervised `x402_treazury` process drain
  accepted work before closing. Forced exit preserves reservations and
  journals. The child holds a shared lock on the registry directory through
  exit. After supervisor loss, wait for the child to finish before reopening
  the registry for a report or another supervisor.
- The registry checks cancellation inside the start transaction. Cancellation
  observed before admission leaves the single start unused. Once admitted,
  the start remains recorded even if a later executable check or launch fails.
  Owned Tor checks for eligible cases before creating run evidence,
  then checks again before admission. An early invocation with only
  future cases leaves the run directory available.
  Never reuse a Tor evidence directory created before cancellation.
- The supervisor checks cancellation at each process launch. Application
  restarts also respect the current phase deadline. Output and Tor control
  failures signal cancellation before writing diagnostics. Accepted calls
  keep their reservations through shutdown.
- **Accounting boundaries:** Every API authorization charges
  `total_test_budget_usdc` and `cumulative_test_budget_usdc` before disclosure.
  Wallet funding is governed separately by reviewed job counts, reserve sizes,
  spendable Ironwood ZEC, and SDK fees. Under the Ironwood-only policy,
  transparent refund shielding is unsupported (any legacy shielding entries in
  archived snapshots remain read-only historical records).

## Owned-Tor qualification

Configure owned Tor inside the manifest's `[network]` table with
`tor_mode = "owned"`, `confinement = "macos_sandbox"`, and
`require_isolation_evidence = true`:

- **Process ownership:** Preparation and execution each launch a separate
  `tor` process with an owner-only data directory, a cookie-authenticated
  loopback control port, and `IsolateSOCKSAuth`. The runner subscribes to
  stream and circuit events before spawning `x402_treazury`.
- **Confinement:** On macOS, a temporary `sandbox-exec` profile allows
  `x402_treazury` to accept only loopback MCP connections and connect
  only to the dedicated Tor SOCKS port. Before starting Tor, the runner checks
  IPv4/IPv6 TCP and UDP DNS with an unconfined positive probe and a confined
  negative probe. The outage phase repeats these checks after stopping Tor.
  The confined probe and supervised clients use the same generated profile
  text. The runner saves `client.sb` as private evidence and checks the launch
  policy against the prepared digest.
  Run standalone confinement verification with:

  ```sh
  target/release/examples/live_integration qualify-confinement \
    --evidence-dir /private/new-confinement-dir \
    --socks-port SOCKS_PORT --mcp-port MCP_PORT
  ```

- **Destinations:** Live and archived audits use the help URL for help
  tools. For other tools, audits use the operation's `request_url`, then an
  absolute HTTP or HTTPS path, then the source base URL. Payments require a
  successful stream to that destination under the payer's identity.
  Discovery traffic to a catalog gateway cannot satisfy this requirement.
- **Identity checks:** In unsigned and managed runs, repeated observations
  may add destinations to an identity only when its credentials and kind
  agree. Distinct identities cannot share a credential pair.
- **API relays:** The wallet destination audit also covers relays. Freezing
  a relay configuration does not add its host to the allowed tool origins.
  A distinct relay destination can cause the audit to fail after dispatch.
- **Keyless outage phase:** Configure a standalone keyless run
  (`--qualification-unsigned`) with a `tor_outage` phase (`kind = "tor_outage"`
  naming `warm_case`, `cached_case`, and `uncached_case`). The runner stops the
  dedicated Tor process after `warm_case` and verifies `cached_case` serves
  from cache while `uncached_case` fails within timeouts without direct
  fallback and negative probes stay denied. Never hand off a funded process
  into a keyless outage run. Generate a local macOS live-Tor fixture by running
  the ignored `prepare_real_tor_qualification_fixture` test in
  `tests/integration_preparation.rs` with `TREAZURY_M4_FIXTURE_DIR` set to a
  new absolute directory.

## Unsigned cover experiment

Optional keyless cover experiments run in an independent unsigned process
against a verified same-origin range resource, recording `TREAZURY_COVER_REPORT`
statistics (`episodes`, range counts, body bytes, padding bytes, peak streams)
without spending funds or mixing with funded provider qualification:

```sh
target/release/examples/live_integration cover-fixture \
  --directory /private/cover-dir --binary /private/x402_treazury \
  --tor-binary /path/to/tor --resource httpbin --profile ranges \
  --distribution log-normal --concurrency 1 --samples 4 \
  --socks-port SOCKS_PORT --mcp-port MCP_PORT
```

- Supported options include `--resource httpbin` or `rfc`, `--profile none`,
  `ranges`, `padding`, or `combined`, `--distribution uniform`, `exponential`,
  `weibull`, `log-normal` (default), or `weighted-discrete`,
  `--concurrency 1..3`, `--samples 1..16`, and manifest `post_batch_wait_ms`.
- Run offline distribution matrix coverage locally with:

  ```sh
  make test CARGO_ARGS='--lib cover::matrix_tests::cover_distribution_matrix' TEST_ARGS='--ignored --exact'
  ```

See [cover traffic](../../docs/cover-traffic.md) for the cover policy.

## Offline Tor re-audit

Re-audit retained Tor control logs offline without starting Tor or authorizing
paid calls:

```sh
target/release/examples/live_integration audit-tor \
  --state-dir /private/treasury/state --run RUN_ID \
  --output /private/new-audit.json
```

- `audit-tor` re-checks stream and circuit separation, remote hostnames,
  expected SOCKS credentials, confinement probe results, and required target
  coverage from retained control logs, printing sanitized verification output
  without mutating financial evidence.
- Use the original `{run}-tor-run` directory and a deployment accepted by
  the current configuration parser. Managed and unsigned archives must
  preserve the original identity map, including discovery destinations.
  The audit never adds missing discovery identities or strips retired
  relay fields.
- One paid case can require multiple wallet streams. Each signed attempt
  needs its own attempt ID, the same session claim, and the exact wallet
  ID from the treasury.
- Control logs must be private and end on a complete line. The runner
  hashes each event as it writes, syncs the log, and verifies the retained
  bytes on the same file descriptor before publishing completion evidence.
- On initial launch and restart, the supervisor commits `application_session`
  and `funding_execution` together before spawning the child. Cancellation,
  expiry, or executable replacement after that commit can prevent launch.
  Without `child_finished` for every registered session, `audit-tor` rejects
  the entire scoped run. Preserve the registry and all interval files. The
  [single start](#ownership-and-authority) remains consumed. Missing evidence
  never permits replay. See the [deferred launch design](../../docs/plans/deferred/session_launch_handoff.md)
  if this prevents live qualification.
- Keep each execution interval intact. `interval-manifest.json` records the
  run, directory name, sessions, and SHA-256 digests of eight files.
  These are `tor-events.log`, `tor.process.json`, `tor-binary.sha256`,
  `confinement.json`, `client.sb`, `identities.json`,
  `identities-final.json`, and `http-scopes.json`. Both `session-scope.json`
  version 2 and `control-completion.json` must name the same manifest digest.
  Offline verification checks all eight files before use. These local
  hashes detect mixed or damaged evidence. They cannot authenticate an archive
  against a writer able to replace all files.
- Earlier scoped intervals lack these anchors and cannot qualify under this
  format. Preserve the original evidence for historical inspection. For older
  archives without session scopes, a missing completion marker limits the
  audit to `observed_streams_only` with exit code `3`.

### Offline settlement recovery

After the application stops, use the original state directory and run ID.

```sh
target/release/examples/live_integration reconcile-settlement \
  --state-dir /private/treasury/state --run RUN_ID
```

The command requires exclusive access to the registry and treasury. It
checks original charged cases and admissions against locally recorded
Store outcomes without network access, signing, or replay. Missing chain
resolutions require normal wallet reconciliation first; run the command
again after those outcomes arrive. Success means the check finished;
inspect the report for cases still awaiting evidence.

Recovery records canonical outcomes once, including for interrupted
requests. It preserves execution uncertainty, semantic results, and
charges. A conflicting seller claim still fails proof validation but does
not prevent recording an independent Store outcome. A fresh run still
requires the original settlement evidence. The report remains read-only.

### Owned-Tor receipt recovery

To recover missing Base debit proofs for pending authorizations after a run,
invoke `reconcile-receipts` (which launches a dedicated owned Tor process and a
confined keyless read-only RPC observer; 900-second deadline, 16 MiB output
cap, exiting `3` if receipts stay pending, never signing or replaying any
payment):

```sh
target/release/examples/live_integration reconcile-receipts \
  --state-dir /private/treasury/state --run RUN_ID \
  --evidence-dir /private/new-receipt-dir
```

The supervisor sends the ordered RPC URLs and a random nonce through
the observer's private stdin pipe. The observer checks their digest against
the version 2 task before network access. The task stores only the digest
for these inputs. The audit records destination hosts and ports. Keep
older version 1 task files private because they can contain RPC credentials
in URL paths and queries. Rotate credentials if those files were shared.

## Shielded-refund evidence and qualification

Before authorizing any live Zcash scan or controlled refund experiment:

1. Inspect retained private run reports, `wallet status --json`, and offline
   `wallet notes --config FILE` to establish existing Ironwood notes, pending
   source work, and historical swap bindings.
2. Verify any target refund receiver is an Orchard-receiver-only Unified
   Address derived under `TransparentAddressDiscovery::disabled()`.
3. Confirm dry quote format acceptance separately with
   `make run CARGO_ARGS='--offline --example quote_near -- --diagnose --refund-address ADDRESS'`
   (add `--network-config /path/network.toml` to route over Tor) using a public
   test address; dry quotes check format only, never live refund delivery.
4. Any live funded refund test requires separate operator approval, bounded
   funding job count, explicit registry authorization, and post-refund
   verification via confirmed Ironwood SDK receipt at the exact saved refund
   receiver (never relying on NEAR `REFUNDED` status alone and never using
   transparent shielding). See
   [refund policy](../../docs/wallet-rotation.md#refunds-state-and-recovery).
