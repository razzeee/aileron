# Try Aileron Demo from source

[Build Aileron from source](build-from-source.md) and open the manager.
Leave the daemon and patched portal running. Run the demo commands from
the repository root in the same login.

## Run the demo

In the manager, open **Task Assignments** and find **Summarize text**.
Install a compatible profile and assign it to `language.summarize`.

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
from the application menu. To launch it from a terminal, run
`cargo run -p aileron-demo`. Keep the desktop entry installed so the host
portal can identify the app.

Open **Text**, enter an article, and select **Summarize**. The first time,
the portal asks whether the demo can generate text. You can change your
answer in the manager's **App Permissions**.

<figure>
  <img src="images/demo-experiments.webp" width="890" height="770" loading="lazy" alt="Aileron Demo's start screen. The Text tile says Summarize or rewrite a passage, beside the Audio and Image tiles.">
  <figcaption>Choose Text for the summary example. Conversation and Tool Calls are separate experiments below the input tiles.</figcaption>
</figure>

To try classification, install `elephant-1-q4-k-m`, assign it to `language.classify`,
and select **Classify** on the demo's Text page.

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
want for the new ID.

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
