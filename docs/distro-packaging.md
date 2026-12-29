# Distribution packaging guide

Package the daemon as a user service. It fetches runtime images with `skopeo`, unpacks them in the user's data directory and starts them with `crun`. The management UI and demo are optional.

## Components

Package these binaries from the Rust workspace:

| Binary | Purpose |
|---|---|
| `aileron-daemon` | User service, Varlink API, model/runtime manager, OCI bundle launcher |
| `aileron` | GTK/libadwaita management UI |
| `aileronctl` | Command-line diagnostics for the daemon and portal |
| `aileron-assist` | Terminal diagnostics and recovery guidance |
| `aileron-assist-journal` | Restricted journal reader launched through pkexec |
| `aileron-demo` | Optional demo app |

On headless or minimal systems, you can ship the daemon and portal without
the management UI. `aileronctl` needs neither GTK nor a display.

## Build dependencies

Required for all packages:

- Rust toolchain supporting edition 2024
- `pkg-config`
- D-Bus development headers

Building `aileronctl` also requires the GLib/GIO development package providing
`gio-2.0.pc`. The manager links the diagnostics code directly; it does not
launch the CLI or require its executable to be installed.

Required for GTK packages:

- GTK 4 development headers
- libadwaita development headers

Rust dependencies are managed by Cargo. Distro packagers should vendor or package crates according to their normal Rust packaging policy.

## Runtime dependencies

Declare these as runtime dependencies for `aileron-daemon`:

- `skopeo`
- `crun`

The daemon invokes `skopeo copy` to fetch OCI runtime images and `crun run` to start generated OCI bundles. Podman is not required.

Recommended runtime dependencies:

- `xdg-desktop-portal` with the public `org.freedesktop.portal.experimental.Language1`, `org.freedesktop.portal.experimental.SpokenLanguage1`, and `org.freedesktop.portal.experimental.Vision1` interfaces for sandboxed apps
- `systemd --user` support for service activation

Until `xdg-desktop-portal` releases those interfaces, package the patched frontend from this repository's `xdg-desktop-portal` submodule or carry its patches. The frontend connects to the daemon's Varlink socket.

To enable the model interfaces on a systemd desktop, configure `xdg-desktop-portal.service` with a user-unit drop-in:

```ini
[Service]
Environment=XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL=Language1,SpokenLanguage1,Vision1
```

If the frontend already enables other experimental portals, include their names in the same comma-separated value. Run `systemctl --user daemon-reload` and restart `xdg-desktop-portal.service` for the setting to take effect. Setting it on `aileron-daemon` or in the app sandbox does not enable the interfaces.

For interactive model permission prompts, select a backend in `portals.conf` that implements `org.freedesktop.impl.portal.Access` and returns boolean `AccessDialog` choices. The checkbox records allow or deny only when the user saves; dismissing the dialog leaves consent unchanged.

On Plasma, require `xdg-desktop-portal-kde` **6.4.0 or newer** if using the KDE Access backend. KDE 6.3.5 ignores choices. On older installations, install `xdg-desktop-portal-gtk` and set `org.freedesktop.impl.portal.Access=gtk` in the `[preferred]` section of the desktop's `portals.conf`. Leave the other backend selections in place and restart the portal frontend.

On upgrade, retire the old `aileron-portal` binary, its user unit and D-Bus activation file, and its model portal descriptor and preference entries. Preserve preferences for unrelated desktop portals.

Hardware-specific dependencies are supplied by the host GPU stack and by runtime images. Aileron does not require packagers to depend on CUDA, ROCm, or Vulkan globally.

## Installed files

Suggested install locations:

| Source | Destination |
|---|---|
| `target/release/aileron-daemon` | `/usr/bin/aileron-daemon` |
| `target/release/aileron-assist` | `/usr/bin/aileron-assist` |
| `target/release/aileron-assist-journal` | `/usr/libexec/aileron-assist-journal` as root:root, mode 0755 |
| `crates/aileron-assist/io.github.razzeee.aileron.Assist.desktop` | `/usr/share/applications/io.github.razzeee.aileron.Assist.desktop` |
| `target/release/aileron` | `/usr/bin/aileron` |
| `target/release/aileronctl` | `/usr/bin/aileronctl` |
| `target/release/aileron-demo` | `/usr/bin/aileron-demo` |
| `systemd/aileron-daemon.service` | `/usr/lib/systemd/user/aileron-daemon.service` |
| `manifests/` | `/usr/share/aileron/manifests/` |
| packaged runtime rootfs trees | `/usr/lib/aileron/oci/rootfs/<store-key>/` |
| packaged runtime metadata | `/usr/lib/aileron/oci/metadata/<store-key>.json` |
| packaged model artifacts | `/usr/lib/aileron/models/<model-id>/` |

Stage the optional management UI package from the repository root:

```sh
cargo build --locked --release -p aileron
pkgdir=$(mktemp -d)
DESTDIR="$pkgdir" PREFIX=/usr sh crates/aileron/install.sh target/release/aileron
```

Set `pkgdir` to your distribution's staging directory when packaging.
The script installs the binary in `bin/`, the desktop entry in
`share/applications/`, the full-color and symbolic icons in
`share/icons/hicolor/scalable/apps/` and `share/icons/hicolor/symbolic/apps/`,
and the AppStream component in
`share/metainfo/`. The launcher, icon and metainfo use the application ID
`io.github.razzeee.aileron`. Include them with the UI binary and use the distribution's
usual icon and desktop database triggers.

Stage the optional demo in its own package with the same layout:

```sh
cargo build --locked --release -p aileron-demo
DESTDIR="$pkgdir" PREFIX=/usr sh crates/aileron-demo/install.sh target/release/aileron-demo
```

Its desktop files use `io.github.razzeee.aileron.Demo`, the ID the demo
registers with the host portal.

## Package manifests, runtimes and models

The default catalog needs only the runtime manifests. Distributions may also ship model manifests to pin individual profiles, and read-only runtime rootfs trees and model weights for offline systems.

Recommended package split:

| Package | Contents | Notes |
|---|---|---|
| `aileron-daemon` | daemon binary, aileronctl, user service, Varlink support files | Depends on `skopeo` and `crun` |
| `aileron-assist` | terminal app, desktop identity and journal helper | Requires systemd and pkexec. The daemon is optional. |
| `aileron` | management UI, launcher, icon and AppStream metainfo | Uses `aileron-daemon`; optional on minimal/headless systems |
| `aileron-demo` | demo, launcher, icons and AppStream metainfo | Uses the model portals; optional |
| `aileron-manifests` | runtime manifests under `/usr/share/aileron/manifests/runtimes/` | Recommended default catalog package |
| `aileron-runtimes-*` | optional runtime manifests or pre-rendered rootfs trees | Use this when the distro wants offline runtime availability or curated image refs |
| `aileron-models-*` | optional model manifests and model weights when license/size policy allows | Keep large or restricted models opt-in |

Each runtime manifest maps a runtime ID to OCI image references in JSON. Ship the upstream references or point them at your distribution's registry. You can package CPU manifests by default and offer CUDA, ROCm and Vulkan manifests in separate packages.

Upstream release refs use `repository:variant@sha256:digest`. The tag identifies
the hardware variant; the digest selects the published manifest or multi-platform
index. To refresh the catalog after a successful **Runtime Images** workflow,
run `python3 runtimes/update-catalog.py <full-build-commit-sha>` from the source
tree with `skopeo` installed. It resolves the workflow's `commit-variant` tags
and reads each manifest back by digest before writing any files. Review the
changes under `manifests/runtimes/` and ship them together.

Each model manifest lists the files to download, their checksums and sizes, the supported tasks, and the runtime and llmfit metadata IDs. Installing the JSON file adds the profile to the manager and makes it available to `InstallManifest`. The user chooses whether to download the weights.

Aileron uses llmfit metadata to choose tasks for models it discovers.
Chat models also offer `language.translate` when llmfit lists at least two
distinct language codes. Aileron accepts both two-letter and three-letter
codes. Translation quality can vary by language pair.

For vision models, Aileron first checks GGUF repositories where llmfit
found a projector. It checks repositories with unknown availability next
and those where llmfit found no projector last.

On install or update, Aileron adds `vision.describe` and `vision.ocr`
if llmfit lists the `vision` capability and the selected
revision supplies a matching projector with a checksum. Aileron prefers a
projector named for the selected weights, then a shared `mmproj` file in
the weights directory or a parent directory. Text-only profiles skip the
projector, including when a task override disables vision.

To pin a profile from llmfit discovery, run `aileronctl` against a running
daemon with your distribution's runtime manifests:

```sh
aileronctl export-manifest whisper-medium-q5-0 > whisper-medium-q5-0.json
```

This command asks the daemon to look up Hugging Face metadata online.
It resolves the current catalog selection, even if an older revision is
installed. It downloads no weights and changes no installations. The JSON
on standard output includes commit-specific URLs, SHA-256 checksums, sizes,
installed filenames and roles for all files, including shards and projectors.
It also records the resolved tasks and runtime options.

Review the output, then ship it under `/usr/share/aileron/manifests/models/`.
Edit `use_cases` to override the resolved tasks. To refresh a pin, run the
command against a catalog without the existing pin for that profile ID.

To change tasks without pinning weights, use `discovery.task_overrides`
in the [llama.cpp runtime manifest](../manifests/runtimes/llama-cpp.json).
Each group lists exact llmfit model IDs in `models`. Use `add_use_cases`
and `remove_use_cases` to adjust the inferred tasks. For example,
`"remove_use_cases": ["language.rephrase"]` keeps all other defaults,
including tasks inferred when a projector is available. To replace the
defaults entirely, use `use_cases` instead. A task cannot appear in both
lists, and a model can belong to only one group. Explicit model manifests
take precedence over discovery.

For a single-model group, set `gguf.repository` and `gguf.quantization`
to select a build outside llmfit's defaults. For example, Gemma uses
Unsloth's QAT build. If `use_cases` or `add_use_cases` lists `vision.describe`
or `vision.ocr`, installs and updates require a projector from the same
repository revision as the weights. The same requirement applies when
removing tasks leaves only inferred vision tasks. The catalog lists those
tasks even before installation. Offline size estimates exclude the projector.

For models installed through llmfit discovery, **Installed Profiles** offers
**Check for Updates**. Aileron checks the original Hugging Face repository
and offers an update when the model files change. A manifest with the same
profile ID disables this action. To update a pinned model, ship a revised
manifest with the new file URLs, checksums and sizes.

The [System One runtime manifest](../manifests/runtimes/systemone.json)
pins the classification GGUF to a Hugging Face commit. Run
`python3 runtimes/update-catalog.py --systemone-revision main` to refresh
the commit, checksum and size for the selected file. Review the diff before
shipping it. The daemon installs the file as `model.gguf` and derives the
profile ID from the lowercase filename stem with underscores replaced by
hyphens.

The [vision runtime manifest](../manifests/runtimes/vision-foundation.json)
pins several checkpoints from one Ultralytics release. Each asset installs
as `model.pt`. The profile ID defaults to the asset name without `.pt`.
To replace one checkpoint, ship an ordinary model manifest with the same
profile ID. Omit `discovery` from the runtime to supply all checkpoints
yourself.

The [Whisper runtime manifest](../manifests/runtimes/whisper-cpp.json)
groups the discovery settings for all Whisper profiles. Keep its `discovery`
section when replacing image references. Omit it to offer only explicit
Whisper profiles.

For matching llmfit speech recognition models, Aileron strips `model_prefix`
to get `{variant}` and lowercases `{quantization}` in the download filename.
For example, `openai/whisper-medium` selects `ggml-medium-q5_0.bin` from
`ggerganov/whisper.cpp`. The runtime reads the installed file as `model.bin`.
`quantization` and `bytes_per_weight` set the default encoding and offline
disk estimate. Each optional `quantization_overrides` group replaces both
values for its exact `variants`. Tiny, Base and Small, including their `.en`
variants, use Q5_1 instead of Q5_0. Only variants present in llmfit's speech
recognition catalog appear automatically. Downloads use the size and
checksum reported for the selected revision. Variants matching
`transcription_only_suffixes` do not offer translation.

To pin one of these profiles, use its catalog ID as the manifest filename
stem, for example `whisper-medium-q5-0.json`. Set `runtime_id` to
`whisper-cpp` and include `speech.translate` in `use_cases` only for
models that support translation.

Aileron derives the tier from llmfit's recommended RAM or, if unavailable,
the manifest's `min_ram_gb`. Up to 4 GB is `small`, over 16 GB is `large`,
and the rest is `balanced`. Models without a memory estimate default to
`balanced`. Set `tier` only to override this choice.

Use `artifact` for one file or `artifacts` for an explicit list. Give every
file in a multi-file profile a unique `role`. A llama.cpp vision profile
typically needs both `model` and `mmproj`.

If you specify only one of `profile_id` and `model_id`, its value supplies
both IDs. If you omit both from a catalog file, the daemon uses the normalized
filename stem for both. For example, `Small Model.json` becomes `small_model`.
The profile ID must be a single filename component. Model IDs may contain
publisher directories, such as `Ultralytics/YOLO26`. Supply a separate profile
ID in that case. Use relative model IDs without empty, `.` or `..` components,
backslashes, control characters or components starting with `.aileron-`.
The user model store root and the directories within it must be real
directories. To place the store on another filesystem, its parent data
directory can be a symlink.

A single text GGUF defaults to the `llama-cpp` runtime, the
`model` role and the installed filename `model.gguf`. Set `runtime_id`,
`filename` and `use_cases` explicitly when those defaults do not fit. Use a
`llmfit_model_id` that `llmfit-core` recognizes so the UI can estimate memory
requirements on the user's machine. See the [runtime manifests](../manifests/runtimes)
for the image references that each runtime ID selects.

When upgrading the catalog, update the runtime manifests before removing
retired files from `/usr/share/aileron/manifests/models/`. If you maintain
your own `systemone.json`, copy the `discovery` section from the
[upstream manifest](../manifests/runtimes/systemone.json) and keep your
image references. You can then remove `elephant-1-q4-k-m.json` or keep it
to override the runtime's pin. Without either definition, the daemon cannot
list Elephant even if you package its weights.

Keep deliberate distribution overrides and leave downloaded models in each
user's store.

If a distro chooses to ship model weights directly, install them under `/usr/lib/aileron/models/<model-id>/` only when the model license, redistribution terms, package size, and update policy are acceptable. Each file must match the installed filename and checksum in a runtime release or an explicit model manifest under `/usr/share/aileron/manifests/models/`.

Do not pre-populate `$XDG_DATA_HOME/aileron/oci/` or `$XDG_DATA_HOME/aileron/models/` from a system package. Those directories are per-user daemon state and may contain user-selected profiles, rendered root filesystems, runtime metadata, permissions, and assignments.

## Offline deployment

Aileron resolves artifacts from user-managed paths first, then distro-managed system paths, then falls back to download when a user explicitly installs or updates online content.

Runtime rootfs lookup order:

```text
$XDG_DATA_HOME/aileron/oci/rootfs/<store-key>/
/usr/lib/aileron/oci/rootfs/<store-key>/
```

For model weights, the daemon checks `$XDG_DATA_HOME/aileron/models/`
before `/usr/lib/aileron/models/<model-id>/`. A model ID such as
`publisher/model` can name a nested directory in a package. When the daemon
needs a new directory for those weights, it creates one directly under the
user's model store.

Profiles can share a directory when their required files match. If two
profiles use the same model ID but need different weights, each records its
own directory. When installing a user profile from packaged weights, the
daemon copies the matching files into the user's store and verifies them.
A later package update cannot change that profile's weights.

`<store-key>` is derived from the image reference by keeping ASCII letters, digits, `.`, `-`, and `_`, and replacing every other character with `_`. For example, `ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:cpu` becomes `ghcr.io_razzeee_aileron-runtime-llm-vision-whisper_cpu`.

Use the full catalog ref, including the digest, to name a packaged release
rootfs. To fetch it with `skopeo`, pass `docker://repository@sha256:digest`.
Profiles installed before digest pinning can still run their existing
tag-keyed rootfs offline. New installs record the resolved refs for all hardware
variants in the user profile, including tags in distro catalogs. Changing the
catalog or its registry does not change those refs automatically. When the
runtime catalog supplies a different pin for a user-installed runtime and
variant, choose **Update** in **Runtimes** to install it and switch the user profiles
that referenced the old pin. Other variants keep their recorded refs.

Runtime packages for offline use should install pre-rendered rootfs trees and optional metadata:

```text
/usr/lib/aileron/oci/rootfs/<store-key>/
/usr/lib/aileron/oci/metadata/<store-key>.json
```

Model packages should install artifacts under:

```text
/usr/lib/aileron/models/<model-id>/
```

The daemon verifies packaged model artifacts against manifest SHA-256 values before exposing the system-backed profile. Incomplete or corrupted system model directories are ignored.

System artifacts are read-only. Users can shadow a system profile or runtime by installing a user-managed copy with the same profile ID, model ID, or runtime store key. Deleting the user-managed copy reveals the packaged system copy again if it is still installed. The management UI labels artifacts as `System` or `User`; system-backed profiles and runtime images cannot be removed through Aileron.

Deleting a user profile removes its model directory from the user model store
once no other profile or ongoing install uses it. Under **Installed Profiles**,
choose **Remove unused…** under **Unused Models** to clean up earlier deletions.

Offline images can provide `/usr/lib/aileron` without creating home directories or running a setup script for each user.

## User data

By default, the daemon stores mutable data under `$XDG_DATA_HOME/aileron`, usually `~/.local/share/aileron`.

Important subdirectories:

| Path | Owner | Description |
|---|---|---|
| `$XDG_DATA_HOME/aileron/models/` | daemon | Downloaded model artifacts |
| `$XDG_DATA_HOME/aileron/oci/` | daemon | OCI layouts, rendered rootfs trees, metadata, and generated bundles |
| `$XDG_DATA_HOME/aileron/manifests/` | user/admin | Optional user-provided manifests |

System manifests are discovered from `/usr/share/aileron/manifests` and `/etc/aileron/manifests`. Users can add manifests without modifying packaged files.

## Services

Enable `aileron-daemon.service` according to distribution policy.

In a text login with a user bus, check `systemctl --user status aileron-daemon.service xdg-desktop-portal.service`.
If the installed portal supports and enables Language1 as described above, start
the services with `systemctl --user start aileron-daemon.service xdg-desktop-portal.service`.
Run `aileronctl doctor` and `aileron-assist prepare --test-cpu` as the same user.
If the portal requires a graphical session, use `aileron-assist --no-ai`.

The daemon listens on `$XDG_RUNTIME_DIR/aileron.socket`. The portal service connects to that socket and serves the public model interfaces over D-Bus.

The systemd user service starts `/usr/bin/aileron-daemon`; adjust `ExecStart=` for other prefixes.

Do not run `aileron-daemon` as a system service. It manages per-user permissions, per-user model artifacts, per-user runtime images, and per-user application sessions.

## OCI runtime execution

Aileron generates OCI bundles directly and starts them with `crun`.

The generated bundles:

- mount the selected model artifact directory at `/model` read-only
- run the runtime entrypoint with a connected Unix stream on fd 0 implementing the [runtime Varlink protocol](runtime-protocol.md)
- do not expose a network service
- configure PID, IPC, UTS, mount, network, and cgroup namespaces for `crun`
- drop Linux capabilities
- set `noNewPrivileges`
- set memory and PID limits

New installs of catalog models that previously used `llm-vision-whisper` select `llama-cpp` or `whisper-cpp`; installed combined-runtime profiles keep their original runtime. Reinstalling the catalog manifest selects the new runtime after preparation and reuses matching model weights. Keep the combined manifest and packaged rootfs available for offline legacy profiles.

The user store retains compressed blobs under `oci/cache/blobs/sha256/`. Pulls reuse identical blobs across image references and updates. Each image still has a separate unpacked rootfs. Removing an image releases blobs no other installed image needs. Older rootfs-only installations populate the cache on their next pull.

The daemon renders OCI layouts to rootfs directories with the `ocirender` Rust crate. It does not require Podman, Docker, containerd, or a host container image store.

## Hardware access

Runtime manifests list hardware variants such as `cpu`, `cuda`, `rocm` and `vulkan`. The daemon selects a variant for the host. If CUDA or ROCm fails, it tries Vulkan when available, then CPU. Intel GPUs use `vulkan`. Before trying another image, the llama.cpp and combined compatibility runtimes retry startup with fewer GPU layers. They skip that retry when the profile sets `N_GPU_LAYERS`.

The generated OCI bundle exposes only the hardware needed by the selected variant:

| Variant | Bundle access |
|---|---|
| `cpu` | no accelerator device mounts, no accelerator topology mount |
| `vulkan` | `/dev/dri`, `/sys`, `/dev/shm` |
| `rocm` | `/dev/kfd`, `/dev/dri`, `/sys`, `/dev/shm` |
| `cuda` | `/sys`, existing `/dev/nvidia*`, optional `/proc/driver/nvidia`, discovered NVIDIA driver libraries, `/dev/shm` |

Omit `nodev` from device bind mounts so GPU runtimes can open the device nodes.
Keep restrictive flags on non-device mounts such as `/tmp`, `/dev/shm`, and `/sys`
where possible.

Distro packages should not add broad device permissions themselves. Device access should follow the distro's normal GPU stack policy, udev rules, and user group configuration.

Intel Vulkan acceleration requires render nodes such as `/dev/dri/renderD*` and an Intel Vulkan ICD. Common distro packages include Mesa's Intel Vulkan driver, often named `mesa-vulkan-drivers`, `mesa-vulkan-intel`, or `vulkan-intel`, plus `vulkan-tools` if administrators want to validate with `vulkaninfo`.

CUDA runtimes require a working host NVIDIA kernel driver and driver userspace libraries such as `libcuda.so.1`. Aileron discovers these libraries through `ldconfig -p` and common system library paths, then mounts them read-only into CUDA bundles under `/usr/local/nvidia/lib64`.

## Network and downloads

Aileron downloads two kinds of data at user request:

- model artifacts declared in model manifests
- OCI runtime images declared in runtime manifests

Each downloadable model artifact needs a URL and SHA-256. Include `size_bytes` when known so the UI can show the download total. The daemon verifies the hash after download.

By default, the daemon downloads each file from its original URL. To try
mirrors first, run `systemctl --user edit aileron-daemon.service` and add:

```ini
[Service]
Environment=AILERON_DOWNLOAD_SOURCES=https://models.example.org/objects/{sha256},https://hub.example.org/{hf_path}
```

Restart the user service after changing the setting. The daemon tries the
comma-separated mirrors in order, then the original URL. Each mirror URL
must end with one of these placeholders:

- `{sha256}` is the lowercase SHA-256 digest of any model file. This works
  for files from GitHub, Hugging Face and other hosts.
- `{hf_path}` is the path of a Hugging Face download, such as
  `owner/repo/resolve/revision/model.gguf`. The daemon skips this mirror for
  other hosts.

Use HTTPS or a local HTTP server on `localhost`, `127.0.0.1` or `[::1]`.
Only configure mirrors you trust with the requested file identifiers.
The daemon tries the next source if a transfer fails or the checksum differs.
Discovery and update checks still use Hugging Face metadata. Exported
manifests keep the original URLs and checksums.

Runtime images are fetched with `skopeo` from OCI registries. Distro policies differ on applications downloading executable runtime images at first use. If this is not acceptable for your distribution, package alternative runtime manifests pointing at distro-hosted or locally mirrored OCI images.
