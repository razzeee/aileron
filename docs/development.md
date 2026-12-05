# Run Aileron from source

Use a disposable graphical login if you plan to run the demo. You will
replace that login's desktop portal while testing. Run these commands
from the repository root. You need Rust, `pkg-config`,
D-Bus development headers, GTK 4 and libadwaita development headers. The
daemon needs `skopeo` to fetch images and `crun` to run them. To test
permission prompts, run in a graphical login with a portal backend that
supports [AccessDialog choices](distro-packaging.md). For KDE, use version 6.4.0 or newer.

## Start the daemon

```sh
cargo build --workspace --release
./target/release/aileron-daemon
```

Leave the daemon running. It reads the repository's `manifests/` directory
and listens on `$XDG_RUNTIME_DIR/aileron.socket`. If you only need the
daemon, build it with `cargo build -p aileron-daemon --release`.
For a persistent installation, see the [user service and install paths](distro-packaging.md#installed-files).

To try classification, install `elephant-1-q4-k-m`, assign it to `language.classify`,
and select **Classify** on the demo's Text page.

Run `./target/release/aileronctl doctor` in the same login as the app. In the
manager, open **Overview** and select **Copy Diagnostics** for the same report.
The report identifies the active portal, its selected Access backend and the
local OCI tools. It includes the daemon's installed image count and the tasks
with a profile and runtime available to the manager. Neither command opens a
dialog, so a successful check cannot confirm support for choices. Neither
downloads a model, starts a session or sends the report anywhere. The report omits
paths, model and app IDs, and raw service errors. The CLI exits with status 1
for a failed check. Unassigned optional tasks and OCI tools missing from the
client's `PATH` alone do not cause failure: the daemon uses its own `PATH`.

## Enable the experimental portal

In another terminal in the disposable login, build the patched frontend. Its build requires Meson
and the [portal's build dependencies](../xdg-desktop-portal/README.md).
The frontend disables the model interfaces by default.

```sh
git submodule update --init xdg-desktop-portal
meson setup xdg-desktop-portal/build-aileron xdg-desktop-portal
meson compile -C xdg-desktop-portal/build-aileron
systemctl --user stop xdg-desktop-portal.service
XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL="${XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL:+$XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL,}Language1,SpokenLanguage1,Vision1" \
  xdg-desktop-portal/build-aileron/desktop-portal/xdg-desktop-portal --replace -v
```

Keep the frontend running while testing. If the system portal reclaims
`org.freedesktop.portal.Desktop`, restart the patched frontend. After testing,
stop the patched frontend and run `systemctl --user start xdg-desktop-portal.service`.

## Open the manager

To add the manager to your application menu for the current user, run:

```sh
PREFIX="$HOME/.local" sh crates/aileron/install.sh target/release/aileron
```

With `~/.local/bin` on your desktop session's `PATH`, you can then launch
**Aileron** from the menu.

You can also run `./target/release/aileron` directly.

## Run the demo

In the manager, open **Task Assignments** and find **Summarize text**
(`language.summarize`). Install a compatible profile and assign it to the task.

<figure id="task-to-profile">
  <img src="images/manager-task-assignments.webp" width="950" height="730" loading="lazy" alt="Aileron's Task Assignments page. The Summarize text row shows Missing, a recommended profile and an Install button.">
  <div class="assignment-map">
    <div><small>The app requests</small><strong>Summarize text</strong><code>language.summarize</code></div>
    <span class="assignment-join" aria-hidden="true"></span>
    <div><small>You assign a profile</small><strong>Model files + runtime</strong><span>For example, Llama 3.2 weights with llama.cpp.</span></div>
  </div>
  <figcaption>You can change the assigned profile in the manager. The app keeps asking for the same task.</figcaption>
</figure>

Install the demo for the current user:

```sh
PREFIX="$HOME/.local" sh crates/aileron-demo/install.sh target/release/aileron-demo
```

With `~/.local/bin` on the desktop session's `PATH`, open **Aileron Demo**
from the application menu. You can also use `cargo run -p aileron-demo`
with the desktop entry installed so the host portal can identify the app.
Open **Text**, enter an article, and select **Summarize**. The first time,
the portal asks whether the demo can generate text. You can change your
answer in the manager's **App Permissions**.

<figure>
  <img src="images/demo-experiments.webp" width="890" height="770" loading="lazy" alt="Aileron Demo's start screen. The Text tile says Summarize or rewrite a passage, beside the Audio and Image tiles.">
  <figcaption>Choose Text for the summary example. Conversation and Tool Calls are separate experiments below the input tiles.</figcaption>
</figure>

### Build the sandboxed demo

To try the same demo as a Flatpak, run these commands from the repository
root with the `flathub` remote configured. Regenerate the Cargo sources
whenever `Cargo.lock` changes.

```sh
flatpak install --user flathub org.flatpak.Builder
demo=crates/aileron-demo/flatpak
flatpak run --command=flatpak-cargo-generator org.flatpak.Builder \
    Cargo.lock -o "$demo/cargo-sources.json"
flatpak run org.flatpak.Builder --user --install-deps-from=flathub \
    --state-dir=target/flatpak-builder --force-clean --install \
    target/flatpak-demo "$demo/io.github.razzeee.aileron.Demo.yml"
flatpak run io.github.razzeee.aileron.Demo
```

The native and Flatpak builds use the same app ID. If you used `org.aileron.Demo`,
your grants and denials still apply to that ID. The portal asks again for the
new ID. To keep access blocked, deny the new request. You can keep using your
installed models and task assignments.

Flatpak treats the new ID as a separate app. Installing it leaves the old app
and its data in `~/.var/app/org.aileron.Demo/` alone. Per-app Flatpak overrides
and sandbox preferences do not carry over. Review any old overrides with
`flatpak override --user --show org.aileron.Demo` and reapply the ones you
want for the new ID. To set a speech provider or voice, see below.

### Read summaries aloud

The demo uses the voice selected by libspiel for read-aloud and WAV export.
Host installations need PyGObject, the Spiel 1.0 and GStreamer 1.0 typelibs,
`pw-play` and a Spiel speech provider. Neither operation needs an Aileron
speech model.

The demo Flatpak can use host eSpeak, Piper and Mimic 3 providers. For another
provider, replace `PROVIDER_BUS_NAME` with its exact session bus name:

```sh
flatpak override --user --talk-name=PROVIDER_BUS_NAME io.github.razzeee.aileron.Demo
```

Flatpak keeps separate voice preferences. To copy the host's default voice:

```sh
flatpak run --command=gsettings io.github.razzeee.aileron.Demo set org.monotonous.libspiel default-voice \
    "$(gsettings get org.monotonous.libspiel default-voice)"
```

## Interface references

The [portal interface definitions](../xdg-desktop-portal/data) specify the
D-Bus methods and signals for apps. The management UI talks directly to the
daemon through its [Varlink interfaces](../crates/aileron-varlink/varlink).
The daemon starts one container per active profile and speaks the
[runtime protocol](runtime-protocol.md) inside it. Closing a session releases
its resources. Other sessions can reuse the container until its idle timeout,
which defaults to five minutes.

The [portal integration tests](../tests/portal/README.md) run a private
frontend and daemon with the [stub runtime](../runtimes/stub/README.md).
They do not require a model download or a change to your desktop portal.
