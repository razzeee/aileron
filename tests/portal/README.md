# Portal integration tests

Run from the repository root with system Python (dbus, dbusmock, PyGObject,
pytest and UMockdev installed). The default stack run also needs `/bin/bash`
for its runtime fixtures. The CI dependency list is in
`.github/workflows/ci.yml`. No display or downloaded model is required.

```sh
python3 tests/portal/build_frontend.py /tmp/aileron-test-build
cargo build --locked -p aileron-daemon -p aileron-runtime
python3 tests/portal/run_frontend.py /tmp/aileron-test-build/build
python3 tests/portal/stack.py /tmp/aileron-test-build/build --check-cancellation
```

Use a new build destination. The builder copies the checked-out frontend source
without editing the submodule or any existing build. It builds libdex 1.2.0
with GDBus support into a local prefix, matching upstream CI.
GLib 2.88 or newer is also required. Nothing is installed into system directories.

For a local CPU classification check, add `--systemone MODEL_DIR ROOTFS` to the stack command.
`MODEL_DIR` must contain the pinned Elephant `model.gguf`; `ROOTFS` must be the unpacked
System One CPU image. This exercises manifest installation, automatic assignment and all
three decision types through the public portal. The harness allows six minutes
for a portal response in this mode. Override that client-side wait with
`XDP_DBUS_TIMEOUT` (milliseconds); the daemon's startup limit is separate.

To check the small OCR or embedding profile, pass `--check-profile tesseract-fast-eng CPU_ROOTFS`
or `--check-profile e5-small-v2-q8-0 CPU_ROOTFS` to `stack.py`. Use the unpacked
`tesseract` or `llama-cpp` CPU image respectively. Build the OCR image from the repository
root with `podman build -f runtimes/tesseract/Dockerfile -t aileron/tesseract:cpu .`.
The check downloads the pinned artifact into the private stack, verifies automatic
assignment, times a process-cold `Prewarm`, then reads the public stream. OCR needs
Pillow and DejaVu Sans on the test host. It checks printed text in PNG and JPEG and a
blank page. The embedding check compares a related and an unrelated passage with one
English query. Each reports the isolated runtime's cgroup `memory.peak` when available;
this measures memory charged to the cgroup, which can exclude shared cached pages.
Add `--packaged-model-dir MODEL_DIR` to check the same public request using a
distribution-packaged model and rootfs without downloading either.
Use `--profile-variant vulkan`, `cuda` or `rocm` with the corresponding
llama.cpp rootfs to check accelerated E5 on supported hardware.

## Coverage

`run_frontend.py` executes the existing `test_model_portals.py` suite,
with private session/system buses and temporary data directories supplied by its
fixtures. It checks that the experimental interfaces are absent by default, that
the frontend can enable them individually, and that version-1 sandbox grants
gate access. It covers Language1, SpokenLanguage1 and Vision1 using a private Varlink test daemon,
including FD validation, signal routing/privacy, request cancellation, session
ownership, caller disconnect, and late session creation.
It also checks that allowing or denying the permission dialog persists the
choice, while dismissing it or failing to launch it does not.
Other upstream portal suites are not run by this command.

`stack.py` enables all three model portals in its private frontend environment
and uses the real frontend, daemon, and compiled Rust stub
inside the daemon's real crun container wrapper. Its CI checks cover:

- Persisted permission denial returned through public D-Bus, with no daemon session.
- A silent runtime returns a probe timeout through public D-Bus. A runtime
  that replies without advertising `aileron.Runtime` returns an update error.
- Permission grant through the management API followed by public session creation.
- Language `StreamResponse` tokens, request/session correlation and terminal success.
- Guided snapshots, terminal tool calls, and `StreamSubmitToolResultsGuided`
  continuation through the real stub runtime.
- Speech transcription and vision description using sealed input FDs.
- Public `Request.Close` after work reaches the stub, terminating the stopped payload
  process, without a response or tokens for the cancelled request; the session remains.
- Explicit public session close removing the daemon session.
- Disconnect of an idle public client removing its daemon session.
- Frontend shutdown releasing its remaining daemon session.
- Permission revocation persisted through the management API, removing two existing
  matching daemon sessions and denying new public sessions.
- Regrant allowing a new session without reviving revoked public session handles;
  streaming through either old handle is rejected without tokens.

The host app identity comes from the frontend's existing test override. This does
not test real Flatpak identity discovery or a graphical permission prompt. The
rootfs contains the compiled stub and its ELF libraries, not the shipped Docker
image. With `--check-cancellation`, the stack check also covers in-flight disconnect,
revocation with active and queued inference, and post-cancellation streaming
recovery. GPU runtimes, failed permission persistence and model installation
are not covered.

The harness uses a private bus with no service activation directories, temporary
HOME/XDG/Aileron paths, a memory GSettings backend, and no inherited Aileron
permission bypasses. It starts and stops its own services only. Run as an ordinary
user with working rootless crun, or inside a disposable privileged CI container.
The CI container needs nested namespaces for crun; no host services are installed
or restarted. Stack process logs are printed on failure.

CI uses `--privileged --cgroupns=private` and wraps the real-stack command with
`ci_cgroups.py`. Docker initially puts PID 1 and exec processes at the cgroup
namespace root. cgroup v2 cannot enable the memory controller for children while
that root is populated, so privilege alone does not make nested limits work.
The wrapper moves the job processes into a leaf, enables memory and PID
controllers at the now-empty root, and runs `probe_crun.py` to verify the actual
512 MiB memory and 256 PID limits inside crun. It then runs the stack with all
assertions enabled. In `finally`, it restores the original layout so subsequent
Actions Docker execs can join the job cgroup again.

These cgroup tools are for a fresh, disposable Docker container only, never the
host, a host cgroup namespace, or a bind mount of host cgroups. No host cgroup
configuration or services need changing. To check delegation without building
the frontend, run `python3 tests/portal/ci_cgroups.py true` inside that container
with Python, crun, `/bin/sh`, `/usr/bin/cat` and `/usr/bin/ldd` installed. The
wrapper always runs the limit probe first. The probe copies these two trusted
system binaries and their ELF libraries into a temporary, read-only rootfs, with
fresh proc and cgroup mounts. It uses crun's default `pivot_root`, not the outer
Docker root or a pivot bypass.

Process-walk and probe regression tests use Python's standard library. Probe
tests also need the system binaries above; the isolated shell/`cat` execution
test needs root for `chroot` and skips otherwise. Run that test in the disposable
container, not by elevating the host test command:

```sh
python3 -B -m unittest discover -s tests/portal -p 'test_*.py'
```

## Deterministic cancellation

```sh
python3 tests/portal/stack.py /tmp/aileron-test-build/build --check-cancellation
```

CI always passes `--check-cancellation`. The check pauses only the stub found under
the harness daemon, checks its executable inode, and uses a pidfd to signal it
safely. It waits for queued bytes in the stub's input pipe before closing the public
request, then requires the payload pidfd to report process exit. This avoids racing
the stub's immediate token output and verifies that cancellation terminates the
payload, not just the crun supervisor. Cleanup resumes the stub even on failure.
Omitting the flag runs the other lifecycle checks and reports cancellation as not run.
