# Deferred qualification session launch handoff

Keep the [current audit rule](../../../tests/live/INTEGRATION_REFERENCE.md#offline-tor-re-audit)
unless refusals between registration and launch repeatedly block live audits
or cause a significant loss of qualification evidence. Their frequency is
unknown. If that happens, first reproduce the refusal with an unfunded
restart fixture and confirm the supervisor can prove it never called `spawn`.

## Alternatives

- Registering after launch lets the [child](../../../src/qualification.rs)
  check its binding before the registration exists.
- Deleting a registration on launch error can hide an active child. The
  [launcher](../../../tests/live/runner/process.rs) can fail while collecting
  pipes after spawning the process.
- A startup handshake can establish that a child reached a known point.
  A crash before acknowledgment still leaves uncertainty. A full launch
  state machine adds coordination and recovery paths for that uncertainty.

## Proposed design

Keep registration as authorization. Let the
[supervisor](../../../tests/live/runner/execution_session.rs) distinguish a
refusal known to precede the call to `spawn` from every other launch error
with a typed result. For that refusal alone, record the outcome and revoke
the binding in one transaction keyed by run and session. Require child
binding checks to reject revoked sessions.

Retain the registration and refusal in the sealed interval. Allow only a
verified refusal with matching revocation to excuse missing shutdown
evidence. Reject duplicate outcomes, conflicting child activity, incomplete
transactions, and uncertain launches. Missing records in older archives
provide no exemption.

If evidence of startup is needed, have the child acknowledge the validated
binding before serving or funding. A PID can identify the macOS sandbox
wrapper. A claim or HTTP scope proves activity, but a child can exit before
producing either. Absence of acknowledgment cannot prove a refusal.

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
