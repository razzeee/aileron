# Aileron

Aileron lets Linux apps use local models through the desktop portal. The user
chooses which model profile handles each task and which apps can use it. The
daemon fetches model files and runtime images. Inference runs in OCI containers
without network access. Aileron is an early prototype that uses the patched
`xdg-desktop-portal` in this repository.

## What to preserve

- **Permissions.** Preserve app identity, permission checks, and revocation in
  the portal and daemon. Enforce permissions outside the UI.
- **Local inference.** Keep runtime images usable without network access and
  model artifacts read-only inside the container.
- **Inference latency.** Check startup time, time to first visible output, and
  delays during streaming or cancellation. Use the existing file descriptor
  transport to avoid buffering or copying large media unnecessarily.
- **Component responsibilities.** Keep policy in the daemon and app identity
  and D-Bus request handling in the portal frontend. Keep engine-specific
  behavior in runtime adapters. Keep the daemon and portal usable without the
  management UI.

## Protect the live desktop

- Use the [private portal test stack](tests/portal/README.md) for automated
  portal tests. It uses private D-Bus buses, a separate daemon socket, temporary
  data directories, and a stub runtime. Leave the user's models, assignments,
  permissions, and container store alone.
- Use a disposable graphical login for tests that replace the session portal
  or stop the installed daemon. The [development setup](docs/development.md)
  has instructions for replacing the portal by hand.
- Stop only processes you started and identified when launching them. Keep
  privileged cgroup tests inside the disposable CI container described in the
  portal test guide.

## Check every affected path

- **Interfaces.** Check public D-Bus calls for apps, including the sandboxed
  demo. Check daemon Varlink calls for management and private runtime Varlink
  calls for inference. When an interface changes, check its definition and
  both the caller and the implementation. Include any affected Python adapters.
- **Tasks and backends.** Check which language, speech, and vision tasks share
  the changed path. For runtime selection or packaging, account for the
  affected CPU and GPU variants and user-installed and distro-provided assets.
- **Reversal and recovery.** Where applicable, exercise grant and revoke, cancel and
  retry, close and reopen, or install and remove. For lifecycle changes, check
  active and queued requests and whether a fresh request still works.
- **UI entry points.** Try the action everywhere the UI offers it. Check what
  the UI shows after the action and after reversing it.

## Where to start

Read the matching reference before changing that area. Interface definitions,
Cargo manifests, and CI workflows are the sources of truth for schemas,
features, and check commands.

| Area | Start here |
| --- | --- |
| App-facing tasks, permissions, and sessions | [App developer guide](docs/app-developer-guide.md), interface definitions under `data/` in [the portal submodule](xdg-desktop-portal), [portal tests](tests/portal/README.md) |
| Daemon API and request lifetime | [`aileron-varlink`](crates/aileron-varlink/varlink), [`aileron-ipc`](crates/aileron-ipc), [`aileron-daemon`](crates/aileron-daemon), [request lifecycle](docs/request-lifecycle.md) |
| Container protocol and adapters | [Runtime protocol](docs/runtime-protocol.md), [`aileron-runtime-wire`](crates/aileron-runtime-wire), [`aileron-runtime`](crates/aileron-runtime), [`runtimes/`](runtimes) |
| Tool conversations | [Tool calling](docs/tool-calling.md) |
| Management UI and sandboxed demo | [`aileron`](crates/aileron), [`aileron-demo`](crates/aileron-demo), [desktop acceptance test](tests/portal/user-acceptance.md) |
| Model catalog, runtime images, and user services | [`manifests/`](manifests), [distribution packaging](docs/distro-packaging.md), [runtime image workflow](.github/workflows/runtime-images.yml) |

`xdg-desktop-portal` is a pinned fork submodule. Check its own guidance and
repository status before editing it. If the change spans both repositories,
verify the portal revision and the parent checkout together.

## Verifying

- Run `cargo test --locked -p <crate>` for the affected Rust crate. Enable the
  Cargo features needed by the adapter under test. For Rust edits, run
  `cargo fmt --all -- --check` and the relevant Clippy check. Follow
  [CI](.github/workflows/ci.yml) for Python adapters, image checks, and native
  dependencies. The GTK crates have a separate CI job.
- Add a regression test for bug fixes where practical. Show what failed
  before the fix. In asynchronous lifecycle tests, wait for an observable
  event instead of sleeping for a fixed time.
- Use the stub stack for portal, permission, and lifecycle changes. Use a real
  model or image when the behavior depends on it. For visible GTK changes,
  exercise the flow in a GNOME Wayland session and check the affected window
  sizes and color schemes. Report which paths and checks ran and any blockers.

## Documentation and pull requests

- Update existing guidance when behavior changes. Put app-facing contract
  guidance in the app developer guide, deployment steps in the packaging
  guide, and cross-component constraints in the relevant design doc. Link to
  code and tests instead of restating them.
- Keep plans, scratch files, and PR-only captures outside the checkout.
  Leave short code comments for constraints the code cannot show.
- Open a pull request only when asked. Keep it to one problem. Use a title
  consistent with the repository's history and explain how you fixed and
  tested the change. Attach comparable screenshots before and after visible
  changes. Use short recordings for motion or timing changes.

Adapted from [T3 Code's agent guide](https://github.com/pingdotgg/t3code/blob/main/AGENTS.md).
