# Build Aileron from source

Run the commands from the repository root. The build needs Rust, `pkg-config`
and the development headers for D-Bus, GTK 4 and libadwaita. The daemon uses
`skopeo` to fetch images and `crun` to run containers.

Use a disposable graphical login for the demo. The demo needs the patched
desktop portal, which replaces that login's portal during the test.
To test permission prompts, choose a portal backend that supports
[AccessDialog choices](distro-packaging.md). For KDE, use version 6.4.0 or newer.

## Start the daemon

```sh
cargo build --workspace --release
./target/release/aileron-daemon
```

Leave the daemon running. It reads the repository's `manifests/` directory
and listens on `$XDG_RUNTIME_DIR/aileron.socket`. If you only need the
daemon, build it with `cargo build -p aileron-daemon --release`.
For a persistent installation, see the [user service and install paths](distro-packaging.md#installed-files).

## Review an llmfit-core upgrade

With the upgrade in your working tree, use Python 3.11 or newer and pass
the Git revision just before the dependency change:

```sh
python3 tests/compare_discovery.py origin/main
```

Use `HEAD` for an uncommitted upgrade. Cache both versions' dependencies
first. The script runs Cargo with `--frozen` twice, using each side's root
`Cargo.toml` and `Cargo.lock` with the same current daemon code and shipped
runtime manifests. It reads embedded metadata without installed profiles,
local overrides, release pins, hardware probes or downloads.

If the current daemon uses an API missing from the older llmfit release,
pass `--base-code` to build the first run with the base revision's crates.
Both runs still use the current runtime manifests. The report then includes
changes to Aileron's discovery logic as well as changes to llmfit.

The report counts additions and exits with status 1 for removals, changed
IDs, lost tasks or source repositories, or disk estimates changing by at
least 20% in either direction. It matches unique runtime and model pairs,
then profile IDs. A unique matching set of repositories on the same runtime
suggests a rename when both IDs change. Check those matches manually.

## Enable the experimental portal

In a second terminal in the same login, build the patched portal with Meson
and the [portal's build dependencies](../xdg-desktop-portal/README.md).
The command that starts the patched portal enables its model interfaces.

```sh
git submodule update --init xdg-desktop-portal
meson setup xdg-desktop-portal/build-aileron xdg-desktop-portal
meson compile -C xdg-desktop-portal/build-aileron
systemctl --user stop xdg-desktop-portal.service
XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL="${XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL:+$XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL,}Language1,SpokenLanguage1,Vision1" \
  xdg-desktop-portal/build-aileron/desktop-portal/xdg-desktop-portal --replace -v
```

Keep the patched portal running while testing. If the system portal reclaims
`org.freedesktop.portal.Desktop`, restart the patched portal. After testing,
stop the patched portal and run `systemctl --user start xdg-desktop-portal.service`.

## Check the setup

In another terminal in the same login, run `./target/release/aileronctl doctor`
from the repository root. In the manager, open **Overview** and select
**Copy Diagnostics** for the same report.
The report identifies the active portal, its selected Access backend and the
local OCI tools. It includes the daemon's installed image count and the tasks
with a profile and runtime available to the manager. The checks do not open a
permission dialog or test whether it offers choices. They do not download a
model, start a session or send the report anywhere. The report omits paths,
model and app IDs, and raw service errors.

`aileronctl doctor` exits with status 1 if a check fails. An optional task
without a profile does not count as a failure. Missing OCI tools on the
client's `PATH` do not by themselves fail the check. The daemon uses its own `PATH`.

## Open the manager

To add the manager to your application menu for the current user, run:

```sh
PREFIX="$HOME/.local" sh crates/aileron/install.sh target/release/aileron
```

With `~/.local/bin` on your desktop session's `PATH`, you can then launch
**Aileron** from the menu.

You can also run `./target/release/aileron` directly.

To test the setup, [run the demo](development.md#run-the-demo).

## Interface references

The [portal interface definitions](../xdg-desktop-portal/data) specify the
D-Bus methods and signals for apps. The manager calls the
daemon through its [Varlink interfaces](../crates/aileron-varlink/varlink).
The daemon starts one container per active profile and uses the
[runtime protocol](runtime-protocol.md) to communicate with it. Closing a session releases
its resources. Other sessions can reuse the container until its idle timeout,
which defaults to five minutes.

The [portal integration tests](../tests/portal/README.md) run a private
frontend and daemon with the [stub runtime](../runtimes/stub/README.md).
They do not require a model download or a change to your desktop portal.
