# Aileron

Linux apps ask the desktop portal for a task such as `language.summarize`.
The user chooses the model and which apps can use it. Keep model names and
file paths out of app requests. The daemon reuses installed model files and
runtime images. It downloads missing files when the user requests an online
profile install or update. Inference must work without network access.

## Which interface to change

- **Apps and the demo** use the public D-Bus interfaces in the patched
  [`xdg-desktop-portal` submodule](xdg-desktop-portal). Put shared Rust
  request handling, streaming, and cancellation in the
  [portal client](crates/aileron-portal-client). Start with the
  [app developer guide](docs/app-developer-guide.md) for task names, sandbox
  entitlements, and request signals. An entitlement and the user's consent
  are separate checks. Test both when changing access to a task. If a change
  spans both repositories, test Aileron with the portal commit that Aileron pins.
- **The management app** uses the [daemon's Varlink interfaces](crates/aileron-varlink/varlink)
  to install profiles, assign tasks, and change permissions. Keep those
  operations available when the GTK app is closed.
  When changing diagnostics, compare `aileronctl doctor` with the manager's
  **Copy diagnostics** output in the same login. Use the
  [shared report](crates/aileronctl/src/lib.rs) for both.
- **Runtime adapters** use a [private Varlink protocol](docs/runtime-protocol.md).
  Keep engine-specific behavior in the adapter. When changing a wire message,
  check the daemon and the affected Rust and Python adapters against the
  [shared interface](crates/aileron-runtime-wire/aileron.Runtime.varlink).
  Pass media as sealed file descriptors and mount model files read-only.

For catalog or installation changes, check both user-installed and
distribution-packaged models and runtimes. For runtime selection or packaging
changes, check the affected CPU and GPU variants. The [packaging guide](docs/distro-packaging.md)
defines their lookup order and which files belong to the user.

## Test without replacing the desktop portal

For Assist boot comparisons, recovery, terminal permissions or offline
inference, use the [recovery acceptance guide](tests/assist/README.md).
Run destructive recovery checks only in disposable guests.

Run the [portal integration tests](tests/portal/README.md) for changes that
cross the portal and daemon. They start a private bus and daemon, use temporary
stores, and run inference with a stub. No model download or service restart
is necessary. Run the privileged cgroup checks only in the disposable
container described in the test guide.

The stub cannot test a graphical permission prompt or identify a real Flatpak
caller. Use the [desktop acceptance test](tests/portal/user-acceptance.md)
with the sandboxed demo for those changes. If you need to stop a desktop
service, use a disposable login and follow the [source build guide](docs/build-from-source.md).

## Check what happens after the first request

- When changing cancellation, close a request while it is running. Check that
  output stops and the same session can run the next request.
- When changing revocation, revoke access with one request running and another
  queued. Check that the running request stops and the queued request cannot
  start. Grant access again and check that a new session works while the old
  handle stays invalid.
- When changing streaming performance, measure when the caller receives the
  first output. Check a cold start separately from a request that reuses the
  container. The [runtime protocol](docs/runtime-protocol.md#generation-latency)
  explains how to distinguish model startup time from generation time.

## Before opening a pull request

Write `docs/*.md` for readers of the public documentation site.
When adding a guide, link it from the site navigation so readers can find it.

For Rust changes, run `cargo fmt --all -- --check` and
`cargo test --locked -p <crate>` for the affected crate. Use the feature flags
and Clippy command from the matching [CI job](.github/workflows/ci.yml).
For a bug fix, include a test that fails before the fix when practical.

Open a pull request only when asked. Say which checks ran and which you
skipped. For GTK changes, exercise the affected action in a GNOME Wayland
session. For visible changes, attach before and after screenshots to the pull
request. Use a short recording when the change affects motion or timing.
