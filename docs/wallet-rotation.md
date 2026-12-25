# Zcash treasury and managed wallet rotation

See
[wallet selection and network isolation](architecture.md#wallet-selection-and-network-isolation)
for pooling, cover-state, and Tor isolation tradeoffs, and
[wallet CLI](wallet-cli.md#treasury-and-managed-pools) for commands, backups,
Base RPC setup, and JSON schemas.

One embedded Zcash treasury funds named Base USDC wallet groups (pools). Each
group owns separate EVM keys, payment caps, active and retained wallets, and
small (plus optional large) reserve claims. Group names control payer sharing
across sources and listeners.

## Binding and ownership

- **Assignment:** `rotation/assignment.rs` resolves explicit source wallets,
  then listener defaults, then optional `[wallet_templates]` and
  `[wallet_assignment]` scopes (`deployment`, `server`, `source`, `binding`).
  Generated names stay stable within a treasury across template edits; changing
  names or scope creates new groups and disables absent ones while retaining
  their keys, balances, and pending work.
- **Stable group UUIDs:** EVM keys and financial records bind to internal
  group UUIDs, not lookup names. [`wallet rename`](wallet-cli.md#rename-a-managed-wallet-group)
  updates only the name under exclusive ownership; [`wallet preview`](wallet-cli.md#preview-configuration-against-saved-groups)
  compares config against public metadata without unlocking keys. Dynamic
  provider registration shares its listener's explicit wallet and never creates
  pools.
- **Exclusive process ownership:** One process owns `state_dir` exclusively. A
  serialized treasury actor (`src/treasury/actor.rs`) owns Zingolib sync,
  preparation, and submission; a dedicated Store worker owns SQLite operations.
  Database transactions never span remote calls. Accepted actor and Store work
  survives caller cancellation. Encrypted wallet snapshots and outgoing
  operations commit atomically with snapshot-revision compare-and-swap (never
  bypassing this owner with plaintext SDK saves or quick-send helpers).

### Wallet grouping, rotation, and linkability

Group endpoints by what upstream providers can learn about the caller rather
than by topic (for example, separating personal, health, and financial queries
from anonymous general research).

- Independent wallet groups use separate payer addresses. With
  [bootstrap enabled](#first-use-bootstrap-participants), deferred groups
  share the bootstrap group until each receives its first USDC credit. Smaller
  reserve targets create more rotation opportunities. Tor mode isolates
  connections and circuits by payer identity and destination.
- Providers can link calls across rotations by request payloads (such as
  images or OCR inputs) and timing. Each funding swap uses a unique shielded
  refund receiver. In Tor mode, quote and status requests use the recipient's
  isolation identity. Public swap timing and size can correlate wallets,
  especially when several groups receive initial funding together and overall
  ZEC-to-Base-USDC volume is low.
- Dynamic provider registrations and `raw_call` use their listener's wallet
  rather than matching a curated endpoint's wallet.

## Direct receive ownership

Opt-in [direct swap control](configuration.md#direct-swap-control) stores
native shielded ZEC requests and foreign-asset swap invoices independently of
managed Base pools and funding claims.

- **Ownership and persistence:** Each encrypted record binds the authenticated
  listener, caller `request_id` and terms, freshly derived shielded receiver,
  exact provider quote, deposit address and memo, and deadlines. Address
  derivation and snapshot persistence commit before quoting or disclosing
  instructions. Removing `swap_control` or its listener preserves background
  observation; only the original authenticated listener can inspect status.
- **Native ZEC receives:** Derive a fresh Orchard-receiver-only Unified Address
  (no NEAR calls, no deadline, no transparent-address RPCs). Addresses are
  reusable (`address_reusable = true`), partial confirmed receipts accumulate
  toward the requested amount, and scan demand ends when confirmed Ironwood
  receipts reach the target. Public status refreshes from newer SDK snapshots
  without forcing a scan; a reorg can reopen observation demand without
  creating spending authority.
- **Foreign receives (`EXACT_INPUT`):** Require the payer to send the exact
  source atomic amount in one deposit plus network fees and any mandatory memo;
  never reuse a foreign deposit address. Each new payment requires a new
  `request_id` and fresh quote (`refund_after_seconds` defaults to 7,200
  seconds as a refund-start preference). Retrying an identical `request_id`
  returns the saved operation; conflicting terms fail.
- **Status and observation:** Status returns `current_time_utc`, UTC-Z
  timestamps, and nonnegative `seconds_until_*` countdowns (zero never creates
  a local terminal state or authorizes replacement). Disclosed unsettled
  receives request 60-second ZEC scans. The first bound provider `SUCCESS`
  requests one completed scan starting after the saved snapshot revision. Later
  provider corrections and restarts preserve this scan requirement and its
  completion. Corrupt direct-operation payloads isolate during inventory scans
  while siblings continue (direct lookup fails explicitly). Receive operations
  never spend ZEC, allocate Base wallets, or trigger transparent discovery.

### Direct send ownership

Native shielded sends and foreign `EXACT_OUTPUT` swaps share the treasury's
serialized actor, accepted-input ownership, encrypted snapshots, and
signed-byte journal with managed funding.

- **Spending cap (`max_send_zec`):** Optional per-send total debit (principal
  plus SDK-calculated ZIP-317 network fee) saved at acceptance, verified
  against the proposal and final transaction, and preserved across restarts
  (omitted or `"none"` is unlimited; applies only to direct sends, never
  managed funding). Before reserving a new request, the service verifies that
  the cap covers a positive principal (requested for native sends, quoted for
  foreign sends) plus the minimum SDK fee. A quote exceeding that bound saves
  a rejected operation without a deposit quote or spending permission, and
  status or identical retries report the rejection.
- **Saved debit cap and retries:** A native retry can attach a debit cap only
  for a fresh reservation with no prior source work; it never replaces a
  missing accepted cap with the current listener policy. A missing or
  malformed debit field in the saved debit cap blocks preparation and
  submission, an explicit `null` records an uncapped send, and the retired fee
  field adds no limit. Signed transactions stay available for chain
  reconciliation even when the saved debit cap metadata is unreadable.
- **Request ID lookup index:** Direct-send request IDs depend on the saved
  lookup index. A conflicting lookup fails, while a missing index entry can
  appear as a new request; if you suspect database damage, stop retries and
  inspect the saved operation by operation ID before initiating another send.
- **Non-executable previews (`swap_preview`):** Request advisory Ironwood
  spendability and ZIP-317 fee via the treasury actor using an unsigned
  proposal (for foreign sends, an internal transparent-output shape and an
  existing shielded refund receiver), then discard the proposal without saving
  snapshots or reserving inputs. `fits` compares total debit with the lesser of
  known spendable balance and `max_send_zec`.
- **Execution and recovery:** Native send status reports `canonical_confirmation`
  from a completed Zcash scan. A null height means the transaction lacks the
  required confirmations in a scan that reached its observed tip. A
  null observation means status shows the saved source journal. Foreign sends
  track source confirmation and NEAR delivery independently. Disconnects,
  disablement, and restarts preserve accepted work and transport identity.
  Status reports a `never_disclosed` reason when reconstruction finds an
  accepted input intent with no signed journal or transaction record, or when
  a foreign quote expires before preparation. Both outcomes preserve the
  request ID and any saved quote. Valid unstarted sends can resume after
  restart. The first bound terminal provider outcome blocks input acceptance
  and first disclosure even if the provider later reports a pending status.
  A bound `SUCCESS` also closes signed source submission. When an accepted
  calculation finishes after that outcome, the treasury saves the exact bytes
  as resolved, including after a later provider correction.
  If a later scan removes a direct send's confirmation, the source journal
  retains its confirmation history and the original inputs stay reserved
  until the transaction is confirmed again or verified past signed expiry.
  Signed transactions stay in their journal for confirmation or expiry checks.
  Submission uses the saved quote deadline. Status marks invalid saved source
  bindings with `binding_invalid`, and discovery continues for other operations.

## Funding limits and fees

Managed funding and direct swaps ask 1Click to wait 3,000 ms for market
maker quotes. The wait gives solvers time to bid on small swaps and matches
the example in the [1Click quote API](https://docs.near-intents.org/api-reference/oneclick/request-a-swap-quote#body-quote-waiting-time-ms).
New quotes must echo the requested wait. Saved requests from earlier
versions can omit the field. Status polling treats the wait as metadata.
If you customize the network read timeout, allow time for the quote wait and
the service's response.

Each financial control protects a distinct boundary; there is no daily or
cumulative ZEC or USDC allocation cap, per-transfer ZEC spending budget, or
local USD conversion-overhead gate:

| Control | Scope and purpose |
| --- | --- |
| `swap_control.max_send_zec` | Optional direct-send principal and fee cap (default unlimited); bound at acceptance. |
| Reserve slot bounds | Nominal USDC sizing and bridge-minimum headroom. See [quote sizing](#quote-sizing-and-initial-funding-claims). |
| `max_api_payment_usdc` | Per-x402-payment USDC cap (required on managed groups; static default `$1.00`; `none` or `off` for unlimited). |
| `max_retirement_remainder_usdc` | Automatic retirement remainder ceiling (default `$0.001`); never transfers funds. |
| Spendable treasury ZEC | Operator's ZEC capital limit for enabled `auto_fund` (after confirmations, reservations, liabilities, and ZIP-317 fees). |
| `funding.slippage_bps` | Executable `EXACT_INPUT` quote tolerance (default `500` bps = 5%, range `0-10000`). |
| Quote and signed expiry | External financial windows: 1,800s default quote request (7,200s foreign receive); 40-block pre-NU7 and 120-block post-NU7 Zcash consensus expiry; `min(seller_timeout, 300s)` x402 signing validity. |
| Confirmations | Zcash SDK trusted default (3 blocks, uniform override); Base `finalized` tag with no separate depth setting. |
| Precision | ZEC 8 decimals (21M domain); USDC 6 decimals (signed 64-bit micro-USDC). |
| Qualification budgets | Separately authorized test API caps (`total_test_budget_usdc`) and job counts; no separate ZEC funding budget. |

### Capital, calculation ownership, and Store supervision

- **Supported capital:** Only confirmed owned Ironwood notes count as spendable
  capital. Sapling, legacy Orchard, and transparent outputs never authorize
  spending, shielding, or fallback. Sync observations report only the
  Ironwood pool balance when known. An absent balance remains unknown.
- **Offline calculation:** The SDK selects inputs and calculates ZIP-317 fees;
  the application validates exact outputs and fees, journals accepted inputs,
  and runs `create_proposed_transactions` with NU7-aware consensus expiry in
  one dedicated blocking owner that survives caller drop and runtime teardown.
  Completed signed bytes and snapshots commit atomically.
- **Publication retries and Store supervision:** If Store publication fails
  after calculation finishes, the blocking owner retains the identical bytes
  and retries local publication every 60 seconds. Publication must commit an
  outgoing journal before disclosure. Storage contention logs at `DEBUG`. A
  persistent write failure reports the exact operation and the impact on
  treasury preparation. Restore writable storage while the owner retains the
  signed bytes. Graceful shutdown waits for that publication. Forced shutdown
  can lose bytes held only in memory, while the saved input record remains.
  If the Store worker stops, the publication owner retains the exclusive file
  lock and the original bytes until termination. After an unhealthy SDK
  mutation, the actor reconstructs from the latest committed snapshot. Offline
  reconstruction closes an unpublished calculation when the outgoing and
  factual transaction records are absent.

## Treasury sync coverage

- **Sync logging:** Treasury scan start, progress, completion, group-outage,
  and `funding_assessment` severity levels and fields live in
  [diagnostic context](development.md#diagnostic-context).
- **Structured sync errors:** Interruption reports include `category`, fixed
  `reason`, numeric `grpc_code`, and `grpc_status` (for example, code `4`
  `DeadlineExceeded` vs. code `14` `Unavailable`), and on shard-tree errors the
  exact variant (`shard_root_conflict`, `shard_checkpoint_pruned`,
  `shard_checkpoint_out_of_order`, `shard_tree_incomplete`), `pool` (`sapling`,
  `orchard`, `ironwood`), and `operation` (`scan_merge`, `reorg_rollback`,
  `pool_recovery_rollback`) without logging addresses, note positions, or
  upstream prose.
- **Sync reuse and coverage:** Synchronization runs the public Pepper engine on
  an isolated Tokio runtime, captures migration witnesses on completion, and
  joins workers on cancellation. Unchanged completed scans reuse within their
  owner after checking the canonical tip hash and height; restart or chain
  changes rescan before preparation or submission. There is no host-clock age
  ceiling or three-block lag gate (`max_sync_age_seconds` and
  `base_max_block_age_seconds` are rejected by config parsing).

## Capacity and admission

Each managed group has one default `ACTIVE` wallet, `RETAINED` wallets with
spendable remainders, and one `READY` wallet per fulfilled enabled reserve slot
(small funds before optional large; each commits independently).

### Quote sizing and initial funding claims

- **Automatic small reserves:** For a fresh operation, the floor is the
  payment-cap-based seed, clamped to the reserve ceiling. An automatic redraw
  uses the higher minimum reported for that operation as its floor. Both
  selections draw uniformly from `[floor, min(2 * floor, ceiling)]` in atomic
  USDC. Smaller initial targets let a group cycle through payer addresses with
  less API spending. See the
  [small reserve settings](configuration.md#managed-reserves-and-funding).
- **Quote preview:** Funding requests a dry `EXACT_OUTPUT` quote at the
  selected target with zero slippage. A higher bridge floor within the slot's
  ceiling raises the target before retry (up to a bounded number of redraws per
  quote attempt so persistent increases yield to normal backoff). The job
  persists the new target before making the next request. A bridge floor above
  the ceiling returns an amount-limit error and the job retries on normal
  backoff.
- **Explicit reserve sizes:** A fixed size starts at its configured target
  and rises directly to a higher bridge minimum within its headroom. A
  configured range draws uniformly across its remaining bounds after a higher
  bridge minimum.
- **Solver refusal:** A bridge minimum describes the bridge's floor. Solver
  liquidity can still prevent a quote at that amount. If a dry preview for an
  automatically sized small reserve returns a generic HTTP 400 below the
  ceiling, funding retries at the ceiling, persists the ceiling target only
  when that preview succeeds, and records the preview result at `DEBUG`.
  Explicit reserve settings keep their chosen sizing policy.
- **Executable quote:** The preview's ZEC principal becomes the fixed input of
  an executable `EXACT_INPUT` quote with `funding.slippage_bps` applied once to
  expected output. Accepted quote terms and signed bytes stay immutable;
  unprepared quotes that no longer fit updated config refresh before
  preparation.
- **One-time initial claim:** A wallet's first positive observed Base USDC
  balance permanently consumes its initial funding claim (even below the
  nominal minimum). Later low or zero balances never reopen the claim or
  authorize top-ups. Disabling a group detaches fulfilled reserves into
  `RETAINED` without cancelling observation of accepted work.

### Payment selection and journal admission

- **Selection:** `rotation/manager.rs` admits Base USDC v1 and v2 exact
  EIP-3009 challenges within the group cap (dropping unknown extensions with
  `DEBUG` logs). Initial selection uses the saved advisory balance estimate
  with no balance RPC: with a fresh observed or valid advertised per-call
  price hint, it prefers estimated-affordable `RETAINED` wallets (oldest
  first), then `ACTIVE`, then `READY`; without a hint, it prefers healthy
  positive `ACTIVE`, then `RETAINED`, then `READY`, with low, zero, and unknown
  estimates as fallbacks. After fetching a challenge, an eligible bound payer
  stays bound rather than fetching another challenge just to spend a retained
  wallet.
- **Unsigned Tor retries and handoff:** Within each payer stage in Tor mode,
  unsigned challenge acquisition may try `1 + network.tor_isolation_retries`
  scopes on eligible statuses (`400`, `403`, `408`, `429`, `500`, `502`, `503`,
  `504`, honoring `Retry-After` on `429` and `503`), promoting the winning
  scope after challenge validation. An unsigned challenge may hand off to
  another eligible payer suggested by the challenged price (visiting each
  wallet at most once with its own isolated transport).
- **Atomic promotion and journaling:** Before disclosure, the Store journal
  rechecks pool ownership, role, reserve claim, cap, payer address, and signed
  validity, records the authorization, and decrements the advisory estimate
  once (saturating at zero). Signing with a `READY` wallet atomically moves the
  prior `ACTIVE` wallet to `RETAINED`, promotes the payer to `ACTIVE`, and
  advances the reserve claim generation so background funding can refill the
  vacancy at its next opportunity.

### First-use bootstrap participants

When `[wallet_bootstrap]` is configured, a deferred group can start funding
once the Store saves first-use demand from a validated API call.
Existing initial credit also makes a group eligible. This applies to queued
unsigned funding after a configuration change. The treasury continues to
reconcile any source transactions that were already disclosed.

- Each API call captures one effective group before unsigned dispatch and stays
  within that group through signing, cover, and cancellation.
- First-use demand admits the group to the serving refill schedule. An
  uncredited deferred group starts on the `bootstrap` tier (30 seconds to 2
  hours) while `bootstrap_group` serves its calls. Paid catalog and directory
  relays use the bootstrap group and cannot record first-use demand or hand off
  a deferred group.
- If SQLite is busy, the Store keeps one pending first-use request per group
  and retries locally. The API call proceeds with its captured payer, and
  funding becomes eligible when demand commits. A process restart before
  commit leaves the next validated API call to request funding again.
- Any historical positive initial USDC credit permanently hands the group over
  to its own wallet and cap across restarts; depletion or refunds never revert
  it to bootstrap. Disabling `auto_fund` pauses allocations without deleting
  demand or recovery state.

### Early rotation and refill opportunities

Serving arms one refill timer per eligible wallet group with a vacancy. The
timer can cover multiple reserve slots.
It draws a lazy delay of 30 seconds to 48 hours when the group has a funded
`READY` wallet with a usable signer and a positive balance estimate, or a
healthy `ACTIVE` wallet. It draws a bootstrap delay of 30 seconds to 2 hours
when an uncredited deferred `[wallet_bootstrap]` group has no funded wallet of
its own yet. Otherwise it draws an urgent delay of 30-120 seconds when the
group has no such `READY` wallet and its `ACTIVE` wallet is unavailable, has
crossed its private threshold, or was flagged after a structured
insufficient-funds response.
The signal clears when the payer changes or a usable reserve becomes `READY`.
Allocation, swap failure or refund, and higher Base balance estimates leave
the signal in place.

An urgent transition can shorten an armed deadline. The scheduler disarms the
timer when it observes that all vacancies are filled. A promotion that the
scheduler makes after observing a full group starts a fresh delay. If a payment
opens a new vacancy before the scheduler observes that the group was full, the
group can keep its existing deadline. Serving logs an `INFO` message whenever
it draws or shortens a refill delay, including the tier (`lazy`, `bootstrap`,
or `urgent`), target wallet group, and cached `ACTIVE`, `READY`, and `RETAINED`
USDC balances. A restart draws a fresh delay for each group with a vacancy and
promptly resumes already allocated work. The lazy delay reduces the timing
correlation between spending Base USDC and funding the next wallet with a ZEC
swap.

- **Proactive rotation:** After a payment or balance change, a used `ACTIVE` wallet (with
  at least one payment journal entry) may rotate to `RETAINED` while promoting
  a funded `READY` reserve (small slot first) if its saved estimate is at or
  below a private threshold. A promotion failure leaves allocation for other
  eligible slots available.
- **Private threshold:** For immutable first positive credit `F`, integer
  micro-USDC bounds are `L = floor(F / 4)` and `U = floor(F / 2)` (25% to 50%
  of initial credit). The threshold is an unbiased integer in `[L, U]` derived
  via HMAC-SHA256 with the Store key over a versioned, length-framed treasury,
  pool, and wallet domain (never persisted or logged; preserved across renames
  and restarts).
- **Stalled reserve release:** When an enabled group needs capacity and has no
  funded `READY` reserve, serving can retain the wallet behind an uncredited
  reserve after `swap_timeout_seconds`. The first broadcast sets the clock in
  `funding_health.started_at`. For older records without that time, the first
  stall check persists the earliest saved provider observation or the current
  time in `funding_health.started_at` so stall age survives restarts. Only
  the current operation can clear a completed job's timeout when publishing
  observation health. A callback for an archived operation leaves the
  successor unchanged. The group
  can have up to `max_unresolved_stalled_swaps` automatic releases awaiting
  settlement. A late Base credit on an uncredited wallet, conclusive expiry or
  refund of all outstanding attempts, or manual acknowledgment frees room for
  another automatic release. An automatic release of a previously credited
  `READY` wallet stays counted against the limit until its unsettled swap or
  source closes conclusively or the operator acknowledges it manually. The
  original wallet keeps its source records and refund receivers, the released
  slot advances to a new reserve generation, and serving fills the vacancy on
  the normal refill cadence. An automatic release whose
  job binding is unreadable counts toward the limit until stored ownership can
  be recovered or the release settled.
  - **Corrupt funding rows (liveness policy):** If a local funding
    record on an occupied reserve slot cannot be decoded, serving still routes
    that slot through the bounded automatic stall release rather than failing
    closed on a single bad row and bricking the group. Each such release emits
    a `WARN` (`reserve_corrupt_funding_released`) noting possible wallet
    database corruption, while `max_unresolved_stalled_swaps` bounds automatic
    spending and escalates to `ERROR` if corruption fills the allowance. Do not
    re-add a fail-closed gate that skips corrupt funding rows here.
- **Vanished reserve credit:** [Base balance maintenance](#wallet-observation-policy)
  can release an untouched `READY` slot when a verified zero balance in both
  finalized and latest views confirms the credit disappeared and the original
  swap can no longer deliver. An unsettled swap uses the stalled-swap allowance.
  The original claim stays consumed.
- **Damaged reserve signer:** If the key for a `READY` reserve cannot be used
  and the swap has no unsettled delivery, serving retains the wallet and
  opens a refill without using the stalled-swap allowance. A damaged reserve
  with an unsettled swap uses the bounded stalled-swap rule.
- **Refill and bootstrap distinction:** The new `ACTIVE` wallet must be used at
  least once before another proactive rotation. Immediate `READY` promotion on
  first payment still works whenever calls outpace funding. Explicit
  `wallet bootstrap` allocates promptly without proactive rotation;
  `auto_fund = false` disables both new allocations and proactive rotation
  while keeping observation running.

## Automatic retirement

Serving and `wallet sync` consider only low-estimate `RETAINED` wallets in
enabled groups for automatic retirement (never `ACTIVE`, `READY`, or disabled
groups).

- **Dual balance requirement:** Both the canonical `finalized` balance and the
  `latest` balance must be at or below `max_retirement_remainder_usdc` (default
  `"0.001"`, or `"0"` for exact zero); the recorded remainder is their maximum.
- **Obligation guards:** Retirement is blocked by unresolved payment
  authorizations, an active reserve claim, an unfulfilled accepted source
  calculation, pending signed source work, or conflicting canonical retirement
  evidence. For a never-credited wallet whose funding job completed, every
  possibly disclosed current or archived swap must have a bound terminal NEAR
  outcome (proven nondisclosure needs no bridge outcome) and closed local
  source work. An accepted `SUCCESS` also keeps the recipient under observation
  until the first positive Base credit.
- **Execution and effect:** Candidate work pages outstanding authorizations (64
  per page, no total-history cap) to verify used nonces or confirmed-chain-time
  expiry. Each attempt reads fresh canonical balances before committing exact
  amounts, anchors, endpoint, and evidence atomically with the role change. The
  Store can use compatible evidence that advances the anchors without moving
  either backwards. Retired wallets leave keys and any dust in
  place, stop routine polling and selection, never transfer funds, and stay
  retired (marked disputed if later contradicted). The balance observer can
  record the first Base credit from an accepted successful delivery to a
  historical retired wallet. Positive tolerance applies
  independently of `auto_fund` and has no cumulative stranded-funds cap.

## Payment reconciliation

- **Insufficient-funds traversal:** For unrestricted `GET`, `HEAD`, and
  eligible x402 `POST` calls, a managed client may try each remaining
  eligible wallet once only after a signed attempt receives a pinned
  structured insufficient-funds `402` response (`PAYMENT-REQUIRED` with exact
  `error: insufficient_funds` or failed `PAYMENT-RESPONSE` with that exact
  `errorReason`). Each attempt uses that wallet's own transport and fresh
  challenge; all prior signed authorizations remain potentially chargeable.
  Settlement receipts (`PAYMENT-RESPONSE` and `X-PAYMENT-RESPONSE`) take
  precedence over simultaneous challenges. The client does not retry if a
  protocol header repeats or the record used for the decision contains
  duplicate JSON keys. For methods outside the retry policy, a recognized
  rejection still requests balance reconciliation. No wallet retry follows
  a different HTTP error, a transport error, a malformed reply, or a
  successful response.
- **Upstream JSON:** Base RPC and NEAR Intents responses with duplicate
  object keys or numbers that lose precision on decoding cannot supply
  balance evidence, quote terms, or bridge minimums.
- **Canonical Base proofs (`rotation/base.rs`):** Verify chain ID, the
  provider's `finalized` anchor (no separate depth setting), block-pinned USDC
  balances, and EIP-3009 nonce usage. Used nonces or confirmed-chain-time
  expired unused nonces release reservations atomically; unused valid
  signatures stay liabilities.
- **Canonical history changes:** If confirmed chain history diverges or a
  derived resolution is malformed, reconciliation archives old resolutions,
  reopens original attempts as potentially submitted, rebuilds exposure, and
  re-proves original nonces against the current chain. Archived proofs stay
  readable as audit history without vetoing fresh canonical proof. A newer
  `latest` height supersedes an older dual observation even when `finalized`
  height is unchanged. Reorg repair never authorizes payment replay,
  replacement deposits, reopened claims, or signer reactivation.

## Funding and source safety

Allocations and operation journals commit atomically. The Store uses exact
current and archived attempts, canonical confirmations, provider outcomes, and
recorded Base credit to decide what work can continue and to report funding
status directly (the legacy schema-23 `funding_progress.phase` and
`funding_recovery.phase` columns are deprecated and never read). When opening
an older schema-23 store for writing, the Store records completed, uncredited
jobs so they remain ineligible for a new deposit. The original operations
remain available for observation.

### Source ownership, settlement, and closure

- **Journal before disclosure:** Exact selected inputs commit before
  calculation; completed snapshots and signed bytes commit before broadcast
  authority is granted. Each open calculation or signed original reserves its
  selected inputs until source closure, including after a full SDK rescan;
  other preparations can use disjoint Ironwood notes. The note-exclusion
  reader frames borrowed entries separately so a damaged entry cannot hide a
  valid note, while signing still requires a valid preparation. Each
  authenticated readable input in a damaged record still reserves its note,
  and unknown inputs stop new preparation while observation and publication of
  accepted work continue. An operator can
  [quarantine the exact outgoing source](wallet-cli.md#recovery-commands) to waive
  its unknown-input fence, while readable reservations, unknown inputs from
  other operations, and pending SDK reconciliation still constrain preparation.
- **Submission preflight:** The sender checks the chain tip before the Store
  records broadcast intent. Each submission consumes its operation's preflight.
  Missing or mismatched preflight leaves the outcome unknown without a send.
- **Unpublished calculation recovery:** After exclusive offline SDK
  reconstruction with no live calculation owned, a calculation without an
  outgoing journal, factual transaction, or prior source disposition closes
  automatically and archives a
  nondisclosure marker so a new attempt can use a fresh operation ID. A factual
  record without outgoing bytes is treated as scoped corruption, not
  nondisclosure.
- **Quote refresh:** Requires proof of no accepted calculation and no outgoing
  bytes, archiving the old binding and allocating a fresh operation ID and
  refund receiver. Expired returned quote deadlines block new preparation and
  first submission (with no extra 5-minute margin). Scheduling, submission,
  and explicit rebroadcast use the deadline in the authenticated quote for
  the original operation, even if the plaintext deadline is missing or stale.
- **Bound NEAR `SUCCESS`:** Validated `SUCCESS` for the exact saved quote and
  deposit binding closes local source work immediately (even if Zcash
  confirmation is pending or later reorgs), without fabricating a Zcash
  `CONFIRMED` label. First positive Base USDC credit independently consumes the
  initial claim and publishes the ready wallet; `SUCCESS` plus initial credit
  completes the job.
- **Source confirmation and expiry:** Confirmation uses the completed SDK scan
  and ZIP-244 transaction identity and effects at configured depth (allowing
  valid v5 authorization-data variants while keeping journaled bytes
  unchanged). Expiry closure requires the authenticated original signed bytes,
  finite inclusive consensus expiry (40 blocks pre-NU7, 120 post-NU7), and one
  completed canonical tip scan beyond expiry plus configured depth; the SDK
  releases expired pending spend links automatically.
  A saved confirmation takes precedence over an older expiry record. If a
  reorg removes confirmation for an unresolved source, the Store archives
  the old expiry evidence and reopens the original transaction unless the new
  scan proves expiry.
- **Archived swap observation:** After a replacement attempt opens a fresh
  operation ID, archived accepted NEAR requests retain independent exact-ID
  status polling (`DEBUG` while unresolved). A late `SUCCESS` on an archived
  attempt fulfills the initial claim and prevents undisclosed replacement
  broadcasts without closing an already-disclosed replacement's source
  liability.
  If Zcash confirms a superseded source after the swap reported `FAILED`,
  status and credit checks resume even before the Store archives the old
  expiry record. Pending delivery prevents wallet retirement.
- **No per-job recovery cutoff:** Replacement requires safe original source
  closure, an unconsumed claim, and enabled funding authority. Malformed
  advisory counters, unknown status labels, or unreadable polling timestamps
  route to observe-only recovery without blocking canonical confirmation,
  expiry, or settlement (automatic first submission still requires exact
  `PREPARED` and zero prior attempts).
- **Snapshot retention:** Outgoing operations keep their referenced encrypted
  snapshots as immutable audit evidence.
- **Transient read isolation and degraded serving:** Inventory scans isolate
  per-row payload conversion errors when exact job, wallet, pool, and source
  correspondence stays intact, keeping original obligations while siblings
  continue. Transient SQLite busy and locked inventory reads retry on normal
  cadence without replaying financial commits. If treasury state authenticates
  but the Zcash SDK snapshot or funding-only config (sync, fee, indexer, or
  NEAR settings) is unusable, serving falls back to a Store-only Base runtime
  so existing Base wallets keep serving while funding pauses until fixed and
  restarted.

### Funding diagnostics

Funding job, provider polling, completion, and group-outage log severities,
fields, and deduplication rules live in
[diagnostic context](development.md#diagnostic-context). A swap can still
settle while its group has no advancing refill, and
`wallet status --config FILE` shows the current treasury receive address for an
Ironwood shortfall.

## Recovery and reconciliation policy

- **Chain and SDK are truth:** Derive monetary state from chain and SDK facts
  rather than parallel local accounting. Repair derived estimates and outcomes
  without altering immutable accepted inputs, signed bytes, or liabilities.
- **Reorg protection:** A shorter indexer height alone never overwrites
  retained SDK observations without a proven divergent retained block. A full
  clear after deep divergence or missing checkpoints resets the effective scan
  floor to Sapling activation while preserving keys, declared birthday, signed
  bytes, and pending source liabilities.
- **Derive identity from signed bytes:** For signed Zcash operations,
  transaction ID and expiry come from the authenticated original bytes; stale
  or malformed plaintext projections cannot delay confirmation or expiry
  recovery or extend broadcast eligibility. Canonical reconciliation can close
  an intact signed direct transaction even when its separate swap record is
  unreadable. The unreadable record gives no submission permission.
  Ambiguous saved transaction facts cannot authorize broadcast. Advisory
  reads can still use the authenticated quote deadline. Confirmation and signed
  expiry recovery remain available from the original transaction.
- **No unnecessary gates:** Stale projections, provider amount differences, fee
  deductions, and missing optional corroboration never block authorized work or
  reopen completed outcomes. Never add a financial check without naming the
  authority or liability it protects and confirming reconciliation cannot
  resolve it.
- **Unresolved `PENDING_DEPOSIT`:** Because NEAR 1Click's status contract has
  no terminal `EXPIRED` status, an expired source with an unresolved
  `PENDING_DEPOSIT` swap defers that signer's retirement automatically while
  other funding continues (not a manual-repair warning). See
  [deferred swap timing](plans/deferred/near_swap_timing_tightening.md).

## Refunds, state, and recovery

- **Shielded-only refund receivers:** Every new swap derives and persists a
  unique Orchard-receiver-only Unified Address (Ironwood) atomically with the
  SDK snapshot before quoting. The SDK integration guide owns the
  [address and discovery rules](zingo-integration.md#ironwood-only-policy).
- **Managed swap replacement:** A fresh attempt requires enabled funding and
  the same unused initial funding claim. When a current Zcash scan proves
  that the exact signed deposit transaction was absent and its signed expiry
  height is past the required confirmation margin, managed funding can start
  a fresh attempt even if 1Click reports `REFUNDED`. The treasury keeps the
  original signed transaction, quote, and refund receiver. It checks the
  eligible saved receiver after a reported failure or refund when another
  task scans Zcash. The expired attempt alone creates no refund scan demand.
  If storage is busy after a scan, the treasury retries receipt observation
  from the saved wallet snapshot.
  Before preparing or first broadcasting a replacement, the treasury checks
  earlier signed attempts on the same claim against the current Zcash scan.
  A source that the scan finds confirmed requires the refund evidence below.
- **Confirmed source refunds:** When the source transaction confirmed,
  automatic retry of its claim requires a bound `REFUNDED` outcome, source
  closure, and a confirmed positive Ironwood receipt at the saved receiver. A
  partial or already spent receipt counts. If a reorg removes the receipt and
  the deposit remains confirmed, an undisclosed replacement waits for the
  receipt to reconfirm. The SDK separately determines whether the treasury has
  enough spendable Ironwood. Direct sends have their own recovery rules.
- **Offline operator release:** After stopping serving, an operator can
  [release the exact enabled reserve generation](wallet-cli.md#recovery-commands)
  held by a current or archived managed operation, advancing the slot to a new
  reserve generation. The release retains the wallet,
  source journal, and refund binding and closes the job to new input
  preparation and first broadcast. Serving can fund the vacancy through its
  normal scheduler. Both swaps can settle and consume treasury funds. Late
  USDC credit belongs to the original wallet, and scans requested by other
  work still check its saved refund receivers.
- **No transparent shielding:** Returned Ironwood receipts become spendable
  under normal SDK confirmation rules. The wallet cannot shield transparent inputs.
- **Encrypted storage and backups:** `rotation/store.rs` stores snapshots, EVM
  keys, funding and outgoing journals, roles, calculations, and authorizations
  in one owner-only SQLite database (schema 23), encrypting sensitive records
  with a separate 32-byte ChaCha20-Poly1305 key bound to record identities.
  Wrong keys, corruption, or mismatches never create an empty replacement
  wallet. Back up with `wallet backup` while `serve` is stopped; a Zcash seed
  alone does not recover EVM keys, pending swaps, or payment liabilities.

## Wallet observation policy

Observation scope, cadence, and stop rules belong to the work requesting them.
The Store checks that each certified balance belongs to the wallet being
updated before caching the observation or recording credit.
If the managed funding worker is absent or exits on its own, the treasury
continues direct operations and uses completed Zcash scans to close accepted
managed source transactions on confirmation or verified signed expiry.
Intervals apply per wallet, operation, or serialized treasury scan (not a
global RPC rate limit); failed recurring observations back off up to 300
seconds (90, 180, and 300 seconds for treasury scans) without a sibling event
shortening the cooldown.

| Work or trigger | Observation and cadence | Stop rule |
| --- | --- | --- |
| Serving startup (Tor waits on 5s SOCKS check first) | One finite Base pass over eligible managed wallets and active funding recipients; one background ZEC scan when SDK is available | Captured pass finishes; creates no idle recurring watcher |
| New initial-funding preparation | One scalar Base check in the credit lane before SDK input selection, reusing a recent check for that wallet | The quoted operation reuses its check while it waits for Ironwood. Positive credit consumes the claim, and an advisory RPC error lets preparation proceed. |
| Unfilled enabled reserve claim waiting for ZEC | Shared ZEC scans (60s after completion; 90s, 180s, and 300s backoff) | Stops when no enabled claim can advance. Rejected quote authentication pauses the unsigned claim's scans while quote retries continue |
| Accepted initial funding awaiting Base credit | Shared scalar Base recipient check (60s completion floor). The group balance observer checks accepted recipients when the funding worker stops. It also checks archived deliveries and swaps with bound `SUCCESS` while the worker runs. | First positive credit permanently finishes the credit check |
| Released reserve with credit recorded before release | The group balance observer checks the retained wallet for current and archived deliveries on the same 60s floor. | A bound `SUCCESS` stops requesting checks while the advisory balance is positive. Other unresolved attempts and queued refreshes keep their own checks. The balance cannot prove a second delivery, permit retirement, or free an automatic release. |
| Queued refresh after a recognized signed insufficient-funds `402` | Coalesced asynchronous scalar Base refresh per wallet (60s floor) | Success (including zero) finishes the request; errors retain follow-up |
| `READY` reserves in a group with no healthy payer or refill vacancy | Wallet-scoped finalized and latest Base balance checks (60s completion floor with error backoff); keeps the saved advisory estimate at `latest` while awaiting finality | A healthy `ACTIVE` payer, a `READY` payer with a usable signer, a positive estimate, and compatible positive finalized evidence, or a refill vacancy ends demand |
| Eligible `RETAINED` retirement | Candidate-scoped canonical authorization pages and dual balance proof (60s floor with error backoff) | Retirement or verified `latest` above tolerance finishes demand; unresolved obligations defer checks |
| Validated pending source transaction or stale expiry proof on an eligible funding attempt | Shared 60s ZEC scans; source checks on `poll_seconds` with jitter | Bound NEAR `SUCCESS`, canonical confirmation, or verified finite expiry closes source work |
| Unresolved managed source with a saved confirmation | Completed ZEC scans recheck the original. The treasury requests one shared scan at `swap_timeout_seconds` from first broadcast request if it would otherwise be idle. | A scan whose starting tip is acquired at or after the threshold completes the aged check for that operation. If a reorg removes confirmation, the treasury restores pending input ownership or records buried signed expiry. |
| Submitted swap awaiting NEAR outcome (including archived) | Independent per-operation NEAR status (`poll_seconds` with jitter; 60-300s error backoff) | `SUCCESS` stops; current `FAILED` keeps polling; current `REFUNDED` stops after confirmed receiver receipt. An archived `FAILED` swap resumes polling if Zcash confirms the source that was superseded on expiry |
| Managed `FAILED` or `REFUNDED` with an eligible refund receiver and a source that can still settle or has confirmed | Shared 60s ZEC scans for current sources and confirmed sources that gate an undisclosed replacement | A confirmed Ironwood receipt, verified expiry, or operator reserve release stops that operation's scan demand |
| Disclosed native ZEC receive request | Shared 60s ZEC scans (no NEAR status calls) | Confirmed Ironwood receipts reaching the requested amount stop scans |
| Disclosed foreign direct receive invoice | Shared 60s ZEC scans while a provider observer is available; provider status on `poll_seconds` with jitter | Terminal provider failure or refund stops; a saved `SUCCESS` requests one subsequent completed ZEC scan even if the provider is unavailable |
| Explicit `wallet sync` | One ZEC scan, one managed Base pass, and one retirement attempt | Reports results and exits; no background watcher |
| Local SDK publication, reconstruction, and post-scan reconciliation retry | 60s local retry without network scans | Succeeds or stops on shutdown |
| Fully funded idle serving | No recurring Base or ZEC polling | Resumes when new work requests observation |

## Best-effort wallet rules

Read the [wallet observation policy](#wallet-observation-policy) and
[reconciliation policy](#recovery-and-reconciliation-policy) alongside these
invariants:

- **Advisory balances:** Managed USDC balances and price hints are selection
  estimates only. Old or unavailable RPC observations never block an
  otherwise authorized signature; pool ownership, role, cap, asset and domain,
  and caller authority govern signing.
- **Journaled signing and expiry:** Every authorization is journaled before
  disclosure with signed expiry capped at `min(provider_timeout, 300s)` from
  signing (`validAfter` may be backdated for clock tolerance; expiry never
  permits replay). The journal subtracts the maximum amount once from the
  advisory estimate (saturating at zero); unresolved exposure is never
  subtracted twice. Unrepresentable payment headers fail before journaling or
  dispatch.
- **Damaged payment signers:** If the client cannot open a wallet's key,
  parse it, or match it to the saved address, no authorization is journaled
  for that wallet. For unrestricted `GET`, `HEAD`, and x402 `POST`, the
  client tries another eligible wallet from the captured inventory with a
  fresh challenge on that wallet's transport. Calls with nonempty manual
  headers keep their original payer. The client preserves the damaged
  wallet and its existing liabilities.
- **Narrow insufficient-funds fallback:** After signed dispatch, only the
  [pinned x402 insufficient-funds encodings](../tests/fixtures/x402/insufficient-funds.json)
  on a signed `402` earn another wallet attempt (`PAYMENT-REQUIRED` with exact
  `error: insufficient_funds` or failed `PAYMENT-RESPONSE` with that exact
  `errorReason`; `PAYMENT-RESPONSE` always governs when present, and duplicate
  headers earn no retry). The client drops the unused error body immediately
  and marks the wallet for an asynchronous `balanceOf(..., latest)` read. A
  competing SQLite writer defers persistence to the existing balance observer
  and preserves refill urgency for the active wallet. Traversal visits each
  remaining eligible wallet once without waiting for reconciliation or
  funding.
- **Manual raw headers:** Nonempty manual `raw_call` headers stay pinned to the
  initial payer. After a recognized insufficient-funds response, the client
  attempts the balance refresh and keeps the signed liability.
- **No top-ups, no replay:** First positive USDC credit consumes the initial
  funding claim forever. Exhausting eligible wallets warns that earlier
  authorizations may still charge; interrupted calls never auto-replay on
  restart. Multiple charges across insufficient-funds fallback and incomplete
  external settlement proof are accepted limitations.

## Qualification boundaries

Offline suites use local fixtures and unfunded keys; synthetic proving and
Docker regtest suites cover Zcash proofs, refunds, expiry, and recovery
separately ([testing](testing.md), [LIFECYCLE.md](../tests/LIFECYCLE.md),
[REGTEST.md](../tests/REGTEST.md)).

Public-swap live runs have exercised funding, promotion, refill, serving during
pending deposits, cross-listener concurrency, and restart; confidential swaps,
managed Permit2 `upto`, and full automated lifecycle and restart qualification
remain outside current qualification scope. See
[qualification status](testing.md#qualification-status) and
[integration technical reference](../tests/live/INTEGRATION_REFERENCE.md#planning-and-concurrency-assertions).
