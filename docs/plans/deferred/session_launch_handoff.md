# Deferred qualification session launch handoff

**Status:** Deferred (baseline inspected at `8ba999d1`). Follow the
[planning workflow](../../workflows/planning.md) and
[review workflow](../../workflows/review.md) if activated.

Keep the [current audit rule](../../../tests/live/INTEGRATION_REFERENCE.md#offline-tor-re-audit)
unless refusals between registration and launch repeatedly block live audits
or cause a significant loss of qualification evidence. If that happens, first
reproduce the refusal with an unfunded restart fixture and confirm the
supervisor can verify it never called `spawn`.

## Alternatives

- Registering after launch lets the [child](../../../src/qualification.rs)
  check its binding before the registration exists.
- Deleting a registration on launch error can hide an active child, because the
  [launcher](../../../tests/live/runner/process.rs) can fail while collecting
  pipes after spawning the process.
- A startup handshake confirms that a child reached a known point, but a crash
  before acknowledgment still leaves uncertainty and a full launch state
  machine adds coordination and recovery paths for that uncertainty.

## Proposed design

Keep registration as authorization, and let the
[supervisor](../../../tests/live/runner/execution_session.rs) distinguish a
refusal proven to precede `spawn` from every other launch error with a typed
result. For that refusal alone, record the outcome and revoke the binding in
one transaction keyed by run and session, and require child binding checks to
reject revoked sessions.

Retain both the registration and the refusal in the sealed interval so only a
verified refusal with matching revocation excuses missing shutdown evidence.
Reject duplicate outcomes, conflicting child activity, incomplete transactions,
uncertain launches, and older archives that lack refusal records.

If startup confirmation is needed, have the child acknowledge the validated
binding before serving or funding (a PID can name only the macOS sandbox
wrapper, and a child can exit before emitting a claim or HTTP scope, so a
missing acknowledgment leaves launch uncertain rather than proving a refusal).

## Offline acceptance checks

- Cancel a registered restart before `spawn`. Verify the child cannot use
  the revoked binding and the first session still needs clean shutdown.
- Simulate a supervisor crash on either side of `spawn`, a pipe error after
  launch, and a child exit before acknowledgment. Require refusal of the
  audit whenever the launch outcome is uncertain.
- Reject partial revocation, duplicate or conflicting outcomes, evidence
  of child activity after refusal, and incomplete older archives.
- Verify that a failed launch cannot qualify the run, restore the single
  start, release reservations, reverse charges, or authorize new funding.
