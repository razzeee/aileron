# Portal integration tests

Run from the repository root with system Python. Install dbus, dbusmock,
PyGObject, pytest and UMockdev. The default stack run also needs `/bin/bash`
for its runtime fixtures. The CI dependency list is in
`.github/workflows/ci.yml`. No display or downloaded model is required.

```sh
python3 tests/portal/build_frontend.py /tmp/aileron-test-build
cargo build --locked -p aileron-daemon -p aileron-runtime -p aileronctl -p aileron-assist
cargo build --locked -p aileron-runtime --example partial_stream
cargo build --locked -p aileron-portal-client --example terminal_consent
python3 tests/portal/run_frontend.py /tmp/aileron-test-build/build
python3 tests/portal/stack.py /tmp/aileron-test-build/build --assist-only
python3 tests/portal/stack.py /tmp/aileron-test-build/build --check-cancellation
```

Use a new build destination. The builder copies the checked-out frontend source
without editing the submodule or any existing build. It builds libdex 1.2.0
with GDBus support into a local prefix, matching upstream CI.
GLib 2.88 or newer is also required. Nothing is installed into system directories.

For a local CPU classification check, add `--systemone MODEL_DIR ROOTFS` to the stack command.
`MODEL_DIR` must contain the pinned Elephant `model.gguf`; `ROOTFS` must be the unpacked
System One CPU image. Set `TMPDIR` to a filesystem with room for a temporary
copy of the weights (5.3 GiB). This exercises manifest installation, automatic assignment and all
three decision types through the public portal. The test waits up to six minutes
for a portal response in this mode. Set `XDP_DBUS_TIMEOUT` in milliseconds to
change the client timeout. The daemon has a separate startup limit.

## Terminal consent in a disposable login

Use the binaries above with the patched portal enabled, a profile assigned to
`language.analyze` and a fresh user account. Log in on a text console with the
manager closed. Register the example by installing its desktop entry:

```sh
mkdir -p ~/.local/share/applications
cat > ~/.local/share/applications/org.aileron.TerminalTest.desktop <<EOF
[Desktop Entry]
Type=Application
Name=Stack Test
Exec=$PWD/target/debug/examples/terminal_consent
EOF
```

Run `target/debug/examples/terminal_consent` after each step. The example
requests a session through the public portal and closes it without sending
input. It waits up to ten seconds for a session.

1. Run `target/debug/aileronctl permissions show org.aileron.TerminalTest language.generate`.
   Expect `unset`. Without a working prompt, the example should fail and
   print the inspection command. Check that the decision is still unset.
2. Replace `show` with `revoke`. Expect `denied` and an access error.
3. Replace `show` with `grant`. Expect `allowed` and a successful session.
   Log out, log back in and repeat the example without granting again.
4. Open and close the manager in a graphical login. Return to the console
   and confirm the grant still works. Revoke it and confirm denial.

Record any login, registration or service failures separately. A sandbox
without the Language1 entitlement must still fail with `NotAllowed` even
when the user has granted model access. The frontend suite tests this check
separately from host application consent.

## Portal latency

Open the **Portal latency** check on a pull request to compare its proposed
merge with its base. The client times each `StreamResponse` call until it
receives the first nonempty `TokenReceived` signal and the final response.
Both revisions run on the same machine. The first call in each fresh stack
includes CPU stub startup. The next five calls reuse the session.
The summary shows the median and range for cold and warm calls separately.
A positive percentage means the proposed merge was slower. Timing differences
do not fail the check.

To compare two local builds, use the same prerequisites as `stack.py`:

```sh
python3 tests/portal/portal_latency.py \
  --base BASE_FRONTEND_BUILD BASE_BIN_DIR \
  --merge NEW_FRONTEND_BUILD NEW_BIN_DIR \
  --summary report.md
```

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

The stack test uses a private bus with no service activation directories, temporary
HOME/XDG/Aileron paths, a memory GSettings backend, and no inherited Aileron
permission bypasses. It starts and stops its own services only. Run as an ordinary
user with working rootless crun, or inside a disposable privileged CI container.
The CI container needs nested namespaces for crun; no host services are installed
or restarted. The test prints the process logs on failure.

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

CI always passes `--check-cancellation`. The check finds the stub among the test
daemon's descendants, verifies its executable inode, and pauses it through a
pidfd before it can emit tokens. Once the request reaches the stub's input socket,
the check closes the public request. It uses the pidfd to confirm that the stub
itself exited. Cleanup resumes a paused stub even if the check fails.
Omitting the flag runs the other lifecycle checks and reports cancellation as not run.
