# Distribution packaging guide

Package the daemon as a user service. It fetches runtime images with `skopeo`, unpacks them in the user's data directory and starts them with `crun`. The management UI and demo are optional.

## Components

Package these binaries from the Rust workspace:

| Binary | Purpose |
|---|---|
| `aileron-daemon` | User service, Varlink API, model/runtime manager, OCI bundle launcher |
| `aileron` | GTK/libadwaita management UI |
| `aileronctl` | Local diagnostics CLI (no GTK or display required) |
| `aileron-demo` | Optional demo app |

The daemon and portal are useful without the management UI on headless or minimal installs.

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

For optional read-aloud support in `aileron-demo`, see the
[desktop speech dependencies](development.md#read-summaries-aloud).

Declare these as runtime dependencies for `aileron-daemon`:

- `skopeo`
- `crun`

The daemon invokes `skopeo copy` to fetch OCI runtime images and `crun run` to start generated OCI bundles. Podman is not required.

Recommended runtime dependencies:

- `xdg-desktop-portal` with the public `org.freedesktop.portal.experimental.Language1`, `org.freedesktop.portal.experimental.SpokenLanguage1`, and `org.freedesktop.portal.experimental.Vision1` interfaces for sandboxed apps
- `systemd --user` support for service activation

Until those public model interfaces are available in a released `xdg-desktop-portal`, distributions need to package or carry the patched frontend from the `xdg-desktop-portal` submodule used by this repository. The frontend connects directly to the daemon’s Varlink socket.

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

Distributions should normally ship runtime manifests and the curated model manifest catalog. Distributions may also ship read-only runtime rootfs trees and model weights for offline systems.

Recommended package split:

| Package | Contents | Notes |
|---|---|---|
| `aileron-daemon` | daemon binary, user service, Varlink support files | Depends on `skopeo` and `crun` |
| `aileron` | management UI, launcher, icon and AppStream metainfo | Uses `aileron-daemon`; optional on minimal/headless systems |
| `aileron-demo` | demo, launcher, icons and AppStream metainfo | Uses the model portals; optional |
| `aileron-manifests` | curated model and runtime manifests under `/usr/share/aileron/manifests/` | Recommended default catalog package |
| `aileron-runtimes-*` | optional runtime manifests or pre-rendered rootfs trees | Use this when the distro wants offline runtime availability or curated image refs |
| `aileron-models-*` | optional model manifests and model weights when license/size policy allows | Keep large or restricted models opt-in |

Runtime manifests are small JSON files that map runtime IDs to OCI image refs. A distro can ship upstream runtime manifests as-is, replace image refs with distro-hosted registry refs, or split hardware families into separate packages. For example, a conservative base package can include only CPU runtime manifests, while separate packages add CUDA, ROCm, or Vulkan runtime manifests.

Upstream release refs use `repository:variant@sha256:digest`. The tag identifies
the hardware variant; the digest selects the published manifest or multi-platform
index. To refresh the catalog after a successful **Runtime Images** workflow,
run `python3 runtimes/update-catalog.py <full-build-commit-sha>` from the source
tree with `skopeo` installed. It resolves the workflow's `commit-variant` tags
and reads each manifest back by digest before writing any files. Review the
changes under `manifests/runtimes/` and ship them together.

Model catalog manifests are also small JSON files. They describe downloadable artifacts, checksums, sizes, use-cases, runtime IDs, and llmfit metadata IDs. Shipping a model manifest does not install the model weights. It only makes the profile visible in the management UI and available to `InstallManifest`; the user still chooses to download it.

For a single text GGUF file, follow the [Llama 3.2 catalog entry](../manifests/models/llama3.2-3b-instruct-q4-k-m.json).
Use `artifact` for one file or `artifacts` for an explicit list. Give every
file in a multi-file profile a unique `role`. A llama.cpp vision profile
typically needs both `model` and `mmproj`.

When omitted, `profile_id` and `model_id` default to the manifest filename
without `.json`. A single text GGUF defaults to the `llama-cpp` runtime, the
`model` role and the installed filename `model.gguf`. Set `runtime_id`,
`filename` and `use_cases` explicitly when those defaults do not fit. Use a
`llmfit_model_id` that `llmfit-core` recognizes so the UI can estimate memory
requirements on the user's machine. See the [runtime manifests](../manifests/runtimes)
for the image references that each runtime ID selects.

Catalog package upgrades should replace `/usr/share/aileron/manifests/models/` with the packaged manifest set, including removing stale JSON files that were dropped upstream. Do not remove user-downloaded model artifacts during a manifest package upgrade; those live under per-user model storage and are managed separately.

If a distro chooses to ship model weights directly, install them under `/usr/lib/aileron/models/<model-id>/` only when the model license, redistribution terms, package size, and update policy are acceptable. Each packaged filename must match the corresponding model manifest artifact `filename` field, and the manifest should be installed under `/usr/share/aileron/manifests/models/` or provided by a dependency.

Do not pre-populate `$XDG_DATA_HOME/aileron/oci/` or `$XDG_DATA_HOME/aileron/models/` from a system package. Those directories are per-user daemon state and may contain user-selected profiles, rendered root filesystems, runtime metadata, permissions, and assignments.

## Offline deployment

Aileron resolves artifacts from user-managed paths first, then distro-managed system paths, then falls back to download when a user explicitly installs or updates online content.

Runtime rootfs lookup order:

```text
$XDG_DATA_HOME/aileron/oci/rootfs/<store-key>/
/usr/lib/aileron/oci/rootfs/<store-key>/
```

Model artifact lookup order:

```text
$XDG_DATA_HOME/aileron/models/<model-id>/
/usr/lib/aileron/models/<model-id>/
```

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

Runtime manifests map each runtime ID to image variants such as `cpu`, `cuda`, `rocm`, and `vulkan`. The daemon chooses the best variant detected on the host, falls back from CUDA or ROCm to Vulkan when available, and uses CPU as the final fallback. Intel GPUs use the existing `vulkan` variant rather than a separate `intel` variant. The llama.cpp and combined compatibility runtimes also retry cold start with reduced `N_GPU_LAYERS` values before moving to the next image candidate, unless the profile explicitly sets `N_GPU_LAYERS`.

The generated OCI bundle exposes only the hardware needed by the selected variant:

| Variant | Bundle access |
|---|---|
| `cpu` | no accelerator device mounts, no accelerator topology mount |
| `vulkan` | `/dev/dri`, `/sys`, `/dev/shm` |
| `rocm` | `/dev/kfd`, `/dev/dri`, `/sys`, `/dev/shm` |
| `cuda` | `/sys`, existing `/dev/nvidia*`, optional `/proc/driver/nvidia`, discovered NVIDIA driver libraries, `/dev/shm` |

Actual device bind mounts must not use `nodev`; GPU runtimes need functional device nodes, not only visible paths. Non-device mounts such as `/tmp`, `/dev/shm`, and `/sys` keep restrictive flags where possible.

Distro packages should not add broad device permissions themselves. Device access should follow the distro's normal GPU stack policy, udev rules, and user group configuration.

Intel Vulkan acceleration requires render nodes such as `/dev/dri/renderD*` and an Intel Vulkan ICD. Common distro packages include Mesa's Intel Vulkan driver, often named `mesa-vulkan-drivers`, `mesa-vulkan-intel`, or `vulkan-intel`, plus `vulkan-tools` if administrators want to validate with `vulkaninfo`.

CUDA runtimes require a working host NVIDIA kernel driver and driver userspace libraries such as `libcuda.so.1`. Aileron discovers these libraries through `ldconfig -p` and common system library paths, then mounts them read-only into CUDA bundles under `/usr/local/nvidia/lib64`.

## Network and downloads

Aileron downloads two kinds of data at user request:

- model artifacts declared in model manifests
- OCI runtime images declared in runtime manifests

Each downloadable model artifact needs a URL and SHA-256. Include `size_bytes` when known so the UI can show the download total. The daemon verifies the hash after download.

Runtime images are fetched with `skopeo` from OCI registries. Distro policies differ on applications downloading executable runtime images at first use. If this is not acceptable for your distribution, package alternative runtime manifests pointing at distro-hosted or locally mirrored OCI images.
