# Request-scoped cancellation over Varlink

Closing a public request must stop that inference even if cancellation reaches
the daemon before the inference handler starts. A late or repeated cancellation
must not affect later work on the same public session.

## Approaches

Interrupting partial writes prevents dispatch of incomplete frames but cannot
order two complete messages on separate sockets. Ending the session would also
stop unrelated later work. Extend the private daemon protocol instead; keep the
public D-Bus interfaces and OCI stdin/stdout and stderr protocols unchanged.

## Protocol

- Advertise support with an optional capability in `CreateSession`'s reply.
  Existing clients can omit request numbers and keep using the existing
  session-wide cancellation method. A new frontend must not silently treat an
  old daemon's session-wide cancellation as request-scoped.
- The frontend already dispatches inference serially within each session.
  Give each dispatched cancellable call a positive, strictly increasing
  request number within that session. Send that same number on cancellation.
  Do not recycle numbers; reject exhaustion rather than wrapping.
- Under the same daemon lock, order request admission, cancellation, and
  retirement. Track the highest cancelled number and the active request's
  number. Reject a cancelled request before touching media, conversation
  state, or a runtime. Stop queued or running work only when its number
  matches. An old or duplicate cancel is acknowledged without touching newer
  work. Retire registrations on success, error, disconnect, and session end;
  store bounded state per session rather than one tombstone per request.

## Verification

Force both arrival orders without sleeps: cancel before admission and cancel
after admission. Retry the first cancellation after the next request starts.
Assert that cancelled work does not start (or is stopped), the next request
finishes on the same public session, and a legacy unnumbered client still
works. Run the Rust, frontend, and real OCI stack checks before updating PR #123.
