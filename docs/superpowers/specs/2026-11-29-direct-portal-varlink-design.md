# Connect the model portals directly to Aileron

## Scope and approach

Sandboxed clients keep calling `org.freedesktop.portal.Language`,
`SpokenLanguage`, and `Vision` on `org.freedesktop.portal.Desktop`.
The xdg-desktop-portal frontend calls `aileron-daemon` over its existing
Varlink socket. The daemon continues using the current stdin/stdout protocol
with OCI runtimes, including stderr readiness reporting.

Keeping a separate adapter with a Varlink interface would avoid some frontend
changes but retain a process and an IPC hop. The selected approach retires
`aileron-portal` and removes the three private model portal interfaces. Other
desktop portal backends and their configuration remain independent.

## Frontend responsibilities

- Register the public interfaces without consulting an Aileron `.portal`
  descriptor. Connect on demand so an absent or restarting daemon cannot
  prevent unrelated portals from starting. Report daemon failures through
  the existing public API.
- Use a shared C client built on GIO Unix sockets for the daemon's Varlink
  protocol. Follow the daemon socket lookup, including `AILERON_RUNTIME_DIR`.
  Give each active stream its own interruptible connection. Bound concurrent
  work and buffered replies; reserve control capacity so cancellation and
  session close can reach the daemon even when inference reads are blocked.
- Derive the app ID from the D-Bus caller. Bind public request and session
  handles to their owner; keep daemon session IDs internal. Preserve permission
  prompting by moving the existing dialog helper handling into the frontend.
  Record explicit grants and denials per app and use case, and retry session
  creation after a grant. Dismissing a prompt or failing to launch it must
  not persist a permission decision.
- Translate daemon replies into the existing directed D-Bus signals, response
  codes and result dictionaries. Pass media using `/proc/<frontend-pid>/fd/<fd>`
  and retain the frontend-owned descriptor until the daemon has consumed it.
  Preserve validation, streaming order, and cleanup on cancellation, disconnect
  and error.

## Integration and verification

Update the frontend submodule and its pin together with Aileron's workspace,
activation files, installation instructions and test harness. Port relevant
adapter regression coverage before removing the crate. Exercise all three
public interfaces against the stub runtime without installing an Aileron
portal backend. Check permission decisions, owner isolation, stream completion,
cancellation of one stalled stream while another remains usable, media input
after the caller closes its descriptor, and daemon unavailability.
