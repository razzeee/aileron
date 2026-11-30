"""Public D-Bus -> patched frontend -> daemon -> OCI stub.

No installed services, session bus, model downloads or user data are used.
Run after cargo build -p aileron-daemon -p aileron-runtime.
"""

import argparse
import array
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import select
import signal
import socket
import subprocess
import sys
import tempfile
import termios
from threading import Thread
import time


def find_stub(daemon_pid, executable):
    """Return the owned stub's PID and pidfd; caller must close the descriptor."""
    children = [daemon_pid]
    seen = set()
    transient = (FileNotFoundError, PermissionError, ProcessLookupError)
    while children:
        pid = children.pop()
        if pid in seen:
            continue
        seen.add(pid)
        proc = Path(f"/proc/{pid}")
        try:
            pidfd = os.pidfd_open(pid)
        except transient:
            continue
        matched = False
        try:
            try:
                matched = os.path.samefile(proc / "exe", executable)
            except transient:
                pass
            if matched:
                return pid, pidfd
            try:
                for task in (proc / "task").iterdir():
                    try:
                        children.extend(
                            int(child)
                            for child in (task / "children").read_text().split()
                        )
                    except transient:
                        continue
            except transient:
                pass
        finally:
            if not matched:
                os.close(pidfd)
    raise AssertionError("cannot locate the harness-owned OCI stub")


@contextmanager
def stub_weights():
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            weights = {"/first": b"stub", "/other": b"other"}
            if self.path not in weights:
                self.send_error(404)
                return
            self.send_response(200)
            self.end_headers()
            self.wfile.write(weights[self.path])

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def package_voice(env, voice, named=True):
    contents = voice.encode()
    sha256 = hashlib.sha256(contents).hexdigest()
    digest = hashlib.sha256(b"model.bin\0" + sha256.encode()).hexdigest()
    root = Path(env["AILERON_SYSTEM_DATA_DIR"])
    bundle = root / "voice-models" / digest if named else root / "models" / "packaged-speakers"
    bundle.mkdir(parents=True)
    (bundle / "model.bin").write_bytes(contents)
    catalog = Path(env["AILERON_MANIFEST_DIRS"]) / "models"
    catalog.mkdir(exist_ok=True)
    (catalog / "packaged-speakers.json").write_text(json.dumps(dict(
        profile_id="packaged-speakers", runtime_id="stub", use_cases=["speech.synthesize"],
        runtime_images=[dict(variant="cpu", image_ref="aileron/stub:ci")],
        artifacts=[dict(filename="model.bin", url="https://example.invalid/model.bin", sha256=sha256)],
        voices=[dict(id=voice, name=voice.title())] if named else [],
    )))
    return bundle


def check_synthesis_voices(env, bus, app_id, management, create_session, weight_url):
    import tests.xdp_utils as xdp

    task = "speech.synthesize"
    portal = "experimental.SpokenLanguage1"
    model_id = "stub-speaker-family/model"
    profile_id = "stub-speakers"
    data_dir = Path(env["AILERON_DATA_HOME"]) / "aileron"
    manifest = dict(
        profile_id=profile_id,
        model_id=model_id,
        runtime_id="stub",
        runtime_images=[dict(variant="cpu", image_ref="aileron/stub:ci")],
        use_cases=[task],
        artifacts=[dict(filename="model.bin", url=f"{weight_url}/first",
                        sha256=hashlib.sha256(b"stub").hexdigest())],
    )
    catalog = Path(env["AILERON_MANIFEST_DIRS"]) / "models"
    catalog.mkdir(exist_ok=True)
    management("aileron.Permissions.SetAppPermission", app_id=app_id, use_case=task, allowed=True)
    sessions = []
    for speaker in ("first", "replacement"):
        manifest["voices"] = [dict(id=speaker, name=speaker.title())]
        (catalog / f"{profile_id}.json").write_text(json.dumps(manifest))
        management("aileron.Models.InstallManifest", profile_id=profile_id)
        response = create_session(bus, speaker, portal, task)
        assert response.results["voices"] == [(speaker, speaker.title())], response
        sessions.append(xdp.Session.from_response(bus, response))

    speech = xdp.get_portal_iface(bus, portal)

    def synthesize(session, voice, success):
        result = xdp.Request(bus, speech).call(
            "StreamSynthesize", session_handle=session.handle, text="Hello.", options={"voice_id": voice}
        )
        assert (result.response == 0) == success, result
        if not success:
            assert "replaced" in result.results["error"], result

    synthesize(sessions[0], "first", False)
    synthesize(sessions[0], "", True)
    synthesize(sessions[1], "replacement", True)

    manifest["artifacts"][0]["sha256"] = hashlib.sha256(b"other").hexdigest()
    manifest["voices"] = [dict(id="other", name="Other")]
    manifest["use_cases"].append("language.translate")

    assignments = data_dir / "assignments.json"
    old_assignments = json.loads(assignments.read_text())
    assert old_assignments["vision.depth"] == "temporarily-unavailable"
    installed = data_dir / "profiles" / f"{profile_id}.json"
    artifact_dir = Path(json.loads(installed.read_text())["artifact_path"])
    manifest["artifacts"][0]["url"] = f"{weight_url}/other"
    (catalog / f"{profile_id}.json").write_text(json.dumps(manifest))
    for path, reason in [(assignments, "automatic use-case assignments"), (installed, "write profile")]:
        saved = path.with_suffix(".saved")
        path.rename(saved)
        path.mkdir()
        try:
            error = management("aileron.Models.InstallManifest", profile_id=profile_id,
                               expected_error="aileron.Models.InstallFailed")
            assert reason in error["reason"], error
        finally:
            path.rmdir()
            saved.rename(path)
        assert json.loads(assignments.read_text()) == old_assignments
        assert (artifact_dir / "model.bin").read_bytes() == b"stub"
        synthesize(sessions[0], "first", False)
        synthesize(sessions[1], "replacement", True)
    for session in sessions:
        session.close(wait_for_impl=False)

    manifest["profile_id"] = "other-speakers"
    for target in [model_id, "stub-speaker-family", f"{model_id}/child"]:
        manifest["model_id"] = target
        (catalog / "other-speakers.json").write_text(json.dumps(manifest))
        management("aileron.Models.InstallManifest", profile_id="other-speakers")
        other = json.loads((installed.parent / "other-speakers.json").read_text())
        assert (Path(other["artifact_path"]) / "model.bin").read_bytes() == b"other"
        assert (artifact_dir / "model.bin").read_bytes() == b"stub"
    print("PASS: named voices follow the installed profile; the default survives reinstallation")
    external_store = data_dir.parent / "model-disk"
    external_store.mkdir()
    (data_dir / "models").symlink_to(external_store, target_is_directory=True)
    manifest.pop("voices")
    manifest["profile_id"] = "default-speaker"
    manifest["model_id"] = "speech/default"
    (catalog / "default-speaker.json").write_text(json.dumps(manifest))
    for _ in range(2):
        management("aileron.Models.InstallManifest", profile_id="default-speaker")
    assert (external_store / "speech/default/model.bin").read_bytes() == b"other"
    print("PASS: default-only installation and reinstallation follow a relocated model store")
    management("aileron.Models.AssignUseCase", profile_id="packaged-speakers", use_case=task)
    legacy = create_session(bus, "legacy", portal, task)
    assert not legacy.results.get("voices")
    xdp.Session.from_response(bus, legacy).close(wait_for_impl=False)
    old_bundle = package_voice(env, "original")
    original = create_session(bus, "packaged", portal, task)
    assert original.results["voices"] == [("original", "Original")]
    old_session = xdp.Session.from_response(bus, original)
    packaged = catalog / "packaged-speakers.json"
    metadata = json.loads(packaged.read_text())
    metadata["voices"][0]["name"] = "Renamed"
    packaged.write_text(json.dumps(metadata))
    renamed = create_session(bus, "renamed", portal, task)
    assert renamed.results["voices"] == [("original", "Renamed")]
    xdp.Session.from_response(bus, renamed).close(wait_for_impl=False)
    package_voice(env, "updated")
    (old_bundle / "model.bin").unlink()
    old_bundle.rmdir()
    synthesize(old_session, "", True)
    availability = management("aileron.Inference.GetUseCaseAvailability", app_id=app_id, use_case=task)
    assert availability["availability"]["is_available"], availability
    updated = create_session(bus, "updated", portal, task)
    assert updated.results["voices"] == [("updated", "Updated")]
    new_session = xdp.Session.from_response(bus, updated)
    synthesize(old_session, "original", False)
    synthesize(new_session, "updated", True)
    old_session.close(wait_for_impl=False)
    new_session.close(wait_for_impl=False)
    print("PASS: package upgrades refresh named voices on a new speech session")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build_dir", type=Path)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument(
        "--check-cancellation",
        action="store_true",
        help="also verify in-flight cancellation and stub termination (enabled in CI)",
    )
    args = parser.parse_args()
    build = args.build_dir.resolve()
    binaries = args.bin_dir.resolve()
    source = Path(__file__).resolve().parents[2] / "xdg-desktop-portal"
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(source))
    import dbus
    import tests.xdp_utils as xdp

    app_id = "org.aileron.StackTest"
    use_case = "language.summarize"
    with (
        tempfile.TemporaryDirectory(prefix="aileron-stack-") as temp,
        ExitStack() as stack,
    ):
        root = Path(temp)
        # Do not inherit developer overrides, prompt helpers or activation paths.
        env = {"PATH": os.environ["PATH"], "LANG": "C.UTF-8"}
        for key in (
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_DATA_DIRS",
            "XDG_CONFIG_DIRS",
            "AILERON_SYSTEM_DATA_DIR",
            "AILERON_MANIFEST_DIRS",
            "XDG_DESKTOP_PORTAL_DIR",
        ):
            path = root / key.lower()
            path.mkdir(mode=0o700)
            env[key] = str(path)
        env.update(
            LD_LIBRARY_PATH=str(build.parent / "deps/lib"),
            GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas",
            GSETTINGS_BACKEND="memory",
            AILERON_DATA_HOME=env["XDG_DATA_HOME"],
            AILERON_RUNTIME_DIR=env["XDG_RUNTIME_DIR"],
            AILERON_VARIANT="cpu",
            AILERON_OCI_STORE=str(root / "oci"),
            AILERON_CONTAINER_MEMORY="512m",
            # Stalled container I/O must not starve the async dispatcher.
            TOKIO_WORKER_THREADS="1",
            XDG_CURRENT_DESKTOP="aileron-test",
            XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL="Language1,SpokenLanguage1,Vision1",
            XDG_DESKTOP_PORTAL_TEST_APP_INFO_KIND="host",
            XDG_DESKTOP_PORTAL_TEST_HOST_APPID=app_id,
        )
        processes = []

        def start(name, command):
            log = stack.enter_context((root / f"{name}.log").open("w+"))
            process = subprocess.Popen(
                command, env=env, cwd=root, stdout=log, stderr=log
            )
            processes.append((name, process, log))

            def stop():
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)

            stack.callback(stop)
            return process

        def wait_for(predicate):
            deadline = time.monotonic() + 15
            while not predicate():
                for name, process, _ in processes:
                    assert (
                        process.poll() is None
                    ), f"{name} exited: {process.returncode}"
                assert time.monotonic() < deadline, "stack readiness/cleanup timed out"
                time.sleep(0.02)

        def management(method, *, expected_error=None, **parameters):
            with socket.socket(socket.AF_UNIX) as connection:
                connection.settimeout(5)
                connection.connect(
                    str(Path(env["AILERON_RUNTIME_DIR"]) / "aileron.socket")
                )
                connection.sendall(
                    json.dumps({"method": method, "parameters": parameters}).encode()
                    + b"\0"
                )
                response = b""
                while b"\0" not in response:
                    chunk = connection.recv(65536)
                    assert chunk, "daemon closed management connection without replying"
                    response += chunk
                result = json.loads(response.split(b"\0", 1)[0])
                if expected_error:
                    assert result.get("error") == expected_error, result
                    return result.get("parameters", {})
                assert "error" not in result, result
                return result.get("parameters", {})

        # Use the actual compiled stub with its ELF libraries, not a protocol mock.
        rootfs = root / "oci/rootfs/aileron_stub_ci"
        rootfs.mkdir(parents=True)
        stub = binaries / "aileron-runtime-stub"
        shutil.copy2(stub, rootfs / "entrypoint")
        libraries = subprocess.check_output(["ldd", str(stub)], text=True)
        assert "not found" not in libraries, libraries
        for library in set(re.findall(r"/[^\s()]+", libraries)):
            destination = rootfs / library.lstrip("/")
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(library, destination)
        for directory in ("proc", "tmp", "dev/shm", "model"):
            (rootfs / directory).mkdir(parents=True, exist_ok=True)

        data = Path(env["AILERON_DATA_HOME"]) / "aileron"
        (data / "profiles").mkdir(parents=True)
        artifacts = root / "artifacts"
        artifacts.mkdir()
        profile = dict(
            profile_id="ci-stub",
            model_id="ci-stub",
            runtime_id="llm-vision-whisper",
            artifact_path=str(artifacts),
            runtime_images=[dict(variant="cpu", image_ref="aileron/stub:ci")],
            use_cases=[use_case, "speech.transcribe", "vision.describe"],
            installed_at="2026-01-01T00:00:00Z",
        )
        (data / "profiles/ci-stub.json").write_text(json.dumps(profile))
        (data / "assignments.json").write_text(
            json.dumps({**dict.fromkeys(profile["use_cases"], "ci-stub"),
                        "vision.depth": "temporarily-unavailable"})
        )
        (data / "permissions.json").write_text(
            json.dumps(
                {
                    f"{app_id}/{use_case}": {"allowed": False, "last_used": None},
                }
            )
        )
        # No <standard_session_servicedirs/>: even accidental activation stays isolated.
        bus_path = root / "bus"
        config = root / "bus.conf"
        config.write_text(
            f"<busconfig><type>session</type><listen>unix:path={bus_path}</listen>"
            '<policy context="default"><allow own="*"/><allow send_destination="*"/>'
            '<allow receive_sender="*"/></policy></busconfig>'
        )
        env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus_path}"
        env["DBUS_SYSTEM_BUS_ADDRESS"] = env["DBUS_SESSION_BUS_ADDRESS"]

        try:
            start("bus", ["dbus-daemon", "--nofork", f"--config-file={config}"])
            wait_for(bus_path.exists)
            bus = dbus.bus.BusConnection(env["DBUS_SESSION_BUS_ADDRESS"])
            stack.callback(bus.close)
            package_voice(env, "legacy", named=False)
            daemon = start("daemon", [str(binaries / "aileron-daemon")])
            wait_for((Path(env["AILERON_RUNTIME_DIR"]) / "aileron.socket").exists)
            start("permissions", [str(build / "document-portal/xdg-permission-store")])
            wait_for(
                lambda: bus.name_has_owner(
                    "org.freedesktop.impl.portal.PermissionStore"
                )
            )
            frontend = start("frontend", [str(build / "desktop-portal/xdg-desktop-portal")])
            wait_for(lambda: bus.name_has_owner("org.freedesktop.portal.Desktop"))
            interface = xdp.get_portal_iface(bus, "experimental.Language1")

            def create_session(connection, token, portal="experimental.Language1", task=use_case):
                return xdp.Request(
                    connection, xdp.get_portal_iface(connection, portal)
                ).call(
                    "CreateSession",
                    parent_window="",
                    use_case=task,
                    instructions="",
                    options={
                        "session_handle_token": dbus.String(token, variant_level=1)
                    },
                )

            denied = create_session(bus, "denied")
            assert denied is not None and denied.response == 2, denied
            assert denied.results["error_name"] == "org.freedesktop.DBus.Error.AccessDenied", denied
            assert management("aileron.Sessions.ListActive")["sessions"] == []
            print(
                "PASS: persisted permission denial reaches public D-Bus; no daemon session"
            )

            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                use_case=use_case,
                allowed=True,
            )
            direct = management(
                "aileron.Inference.CreateSession",
                app_id=app_id,
                use_case=use_case,
                instructions="",
            )
            assert direct["request_scoped_cancellation"]
            direct_id = direct["session_id"]
            management(
                "aileron.Inference.CancelRequest",
                session_id=direct_id,
                request_number=1,
            )
            management(
                "aileron.Inference.GetReasoningCapabilities",
                session_id=direct_id,
                request_number=1,
                expected_error="aileron.Inference.RequestCancelled",
            )
            management(
                "aileron.Inference.GetReasoningCapabilities",
                session_id=direct_id,
                request_number=2,
            )
            print(
                "PASS: cancel before daemon admission rejects the late numbered request"
            )
            management(
                "aileron.Inference.GetReasoningCapabilities", session_id=direct_id
            )
            management("aileron.Inference.EndSession", session_id=direct_id)
            allowed = create_session(bus, "allowed")
            assert allowed is not None and allowed.response == 0, allowed
            session = xdp.Session.from_response(bus, allowed)
            sessions = management("aileron.Sessions.ListActive")["sessions"]
            assert len(sessions) == 1 and sessions[0]["app_id"] == app_id, sessions
            management(
                "aileron.Inference.CancelRequest",
                session_id=sessions[0]["session_id"],
                request_number=1,
            )
            first = xdp.Request(bus, interface).call(
                "StreamResponse",
                session_handle=session.handle,
                input_json='[{"type":"input_text","text":"cancelled before admission"}]',
                media_fds=dbus.Array([], signature="h"),
                options={},
            )
            assert first.response != 0, first
            tokens = []
            match = bus.add_signal_receiver(
                lambda *event: tokens.append(event),
                signal_name="TokenReceived",
                dbus_interface=interface.dbus_interface,
                bus_name="org.freedesktop.portal.Desktop",
                path="/org/freedesktop/portal/desktop",
            )
            stack.callback(match.remove)
            request = xdp.Request(bus, interface)
            response = request.call(
                "StreamResponse",
                session_handle=session.handle,
                input_json='[{"type":"input_text","text":"hello stack"}]',
                media_fds=dbus.Array([], signature="h"),
                options={},
            )
            assert response is not None and response.response == 0, response
            assert tokens and tokens[-1][3], tokens
            assert all(
                str(event[0]) == request.handle and str(event[1]) == str(session.handle)
                for event in tokens
            ), tokens
            assert "hello stack" in "".join(str(event[2]) for event in tokens), tokens

            # Exercise both guided methods through the real daemon/runtime, not
            # only the frontend's Varlink contract fixture.
            guided_events = {}
            for name in ("GuidedSnapshotReceived", "GuidedToolCallsReceived"):
                events = guided_events[name] = []
                match = bus.add_signal_receiver(
                    lambda *event, events=events: events.append(event),
                    signal_name=name,
                    dbus_interface=interface.dbus_interface,
                    bus_name="org.freedesktop.portal.Desktop",
                    path="/org/freedesktop/portal/desktop",
                )
                stack.callback(match.remove)
            fields = dbus.Array([("summary", "string", "Short summary", True)], signature="(sssb)")
            tools = dbus.Array([("lookup", "Look up a value", '{"type":"object"}')], signature="(sss)")
            tool_results = None
            for method, selected_tools, signal_name in (
                ("StreamRespondGuided", dbus.Array([], signature="(sss)"), "GuidedSnapshotReceived"),
                ("StreamRespondGuided", tools, "GuidedToolCallsReceived"),
                ("StreamSubmitToolResultsGuided", tools, "GuidedSnapshotReceived"),
            ):
                for events in guided_events.values():
                    events.clear()
                request = xdp.Request(bus, interface)
                parameters = dict(
                    session_handle=session.handle,
                    prompt="Summarize the lookup result",
                    media_fds=dbus.Array([], signature="h"),
                )
                if method == "StreamSubmitToolResultsGuided":
                    parameters["results"] = tool_results
                parameters.update(fields=fields, tools=selected_tools, options={})
                response = request.call(method, **parameters)
                assert response is not None and response.response == 0, response
                events = guided_events[signal_name]
                assert events and events[-1][3], (method, guided_events)
                assert all(str(event[0]) == request.handle and str(event[1]) == str(session.handle) for event in events)
                if signal_name == "GuidedToolCallsReceived":
                    calls = events[-1][2]
                    assert len(calls) == 1 and str(calls[0][1]) == "lookup", calls
                    tool_results = dbus.Array([(str(calls[0][0]), "lookup complete", '{"ok":true}')], signature="(sss)")
                else:
                    assert "summary" in json.loads(str(events[-1][2])), events
                    assert not guided_events["GuidedToolCallsReceived"], guided_events
            print("PASS: guided snapshots, terminal tool calls and tool-result continuation through the real stub")

            for portal, task, method, signal_name, fd_key, contents, expected in (
                ("experimental.SpokenLanguage1", "speech.transcribe", "StreamTranscribe",
                 "TranscriptionReceived", "audio_fd", bytes(640), "audio received"),
                ("experimental.Vision1", "vision.describe", "StreamDescribe", "VisionTextReceived",
                 "image_fd", b"\x89PNG\r\n\x1a\n", "image was received"),
            ):
                management("aileron.Permissions.SetAppPermission",
                           app_id=app_id, use_case=task, allowed=True)
                created = create_session(bus, method, portal, task)
                assert created.response == 0, created
                media_session = xdp.Session.from_response(bus, created)
                events = []
                match = bus.add_signal_receiver(
                    lambda *event: events.append(event), signal_name=signal_name,
                    dbus_interface=f"org.freedesktop.portal.{portal}",
                    bus_name="org.freedesktop.portal.Desktop",
                    path="/org/freedesktop/portal/desktop",
                )
                fd = os.memfd_create("model-input", os.MFD_ALLOW_SEALING)
                try:
                    os.write(fd, contents)
                    os.lseek(fd, 0, os.SEEK_SET)
                    kwargs = {fd_key: dbus.types.UnixFd(fd)}
                    if portal == "experimental.Vision1":
                        kwargs["instructions"] = ""
                    response = xdp.Request(bus, xdp.get_portal_iface(bus, portal)).call(
                        method, session_handle=media_session.handle, **kwargs, options={}
                    )
                    assert response.response == 0, response
                    assert events and events[-1][3], events
                    assert expected in "".join(str(event[2]) for event in events), events
                finally:
                    os.close(fd)
                    match.remove()
                    media_session.session_interface.Close(timeout=5)
            print("PASS: speech and vision stream from sealed media through the real stub")

            if args.check_cancellation:
                # Stop only our own container's stub, then wait for bytes in its
                # input pipe. Cancellation must happen after the daemon sent work.
                stub_pid, pidfd = find_stub(daemon.pid, rootfs / "entrypoint")
                stack.callback(os.close, pidfd)

                def resume_stub():
                    try:
                        signal.pidfd_send_signal(pidfd, signal.SIGCONT)
                    except ProcessLookupError:
                        pass

                stack.callback(resume_stub)
                signal.pidfd_send_signal(pidfd, signal.SIGSTOP)
                pipe = os.open(f"/proc/{stub_pid}/fd/0", os.O_RDONLY | os.O_NONBLOCK)
                stack.callback(os.close, pipe)
                cancelled = xdp.Request(bus, interface)
                close_errors = []
                replies = []

                def queued_at_runtime():
                    queued = array.array("i", [0])
                    fcntl.ioctl(pipe, termios.FIONREAD, queued)
                    return bool(queued[0] and replies) or bool(close_errors)

                # The runtime is stopped inside a later request. A delayed cancel
                # for the first request on this session must leave it running.
                surviving = xdp.Request(bus, interface)
                interface.StreamResponse(
                    session.handle,
                    '[{"type":"input_text","text":"surviving request"}]',
                    dbus.Array([], signature="h"),
                    {"handle_token": surviving.handle_token},
                    reply_handler=lambda handle: replies.append(str(handle)),
                    error_handler=close_errors.append,
                )
                xdp.wait_for(queued_at_runtime)
                assert not close_errors and replies == [surviving.handle]
                for _ in range(2):
                    management(
                        "aileron.Inference.CancelRequest",
                        session_id=sessions[0]["session_id"],
                        request_number=1,
                    )
                resume_stub()
                xdp.wait_for(lambda: surviving.response is not None)
                assert surviving.response.response == 0, surviving.response
                replies.clear()
                signal.pidfd_send_signal(pidfd, signal.SIGSTOP)
                interface.StreamResponse(
                    session.handle,
                    '[{"type":"input_text","text":"cancel this request"}]',
                    dbus.Array([], signature="h"),
                    {"handle_token": cancelled.handle_token},
                    reply_handler=lambda handle: replies.append(str(handle)),
                    error_handler=close_errors.append,
                )
                xdp.wait_for(queued_at_runtime)
                assert not close_errors and replies == [cancelled.handle], (
                    close_errors,
                    replies,
                )
                # The upstream Request.close helper waits for a mock-only signal.
                cancelled.request_interface.Close(timeout=5)
                exited = select.poll()
                exited.register(pidfd, select.POLLIN)
                assert exited.poll(
                    5000
                ), "Request.Close did not terminate the active stub"
                xdp.wait(100)
                assert cancelled.response is None, cancelled.response
                assert not any(
                    str(event[0]) == cancelled.handle for event in tokens
                ), tokens
                assert len(management("aileron.Sessions.ListActive")["sessions"]) == 1
                later = xdp.Request(bus, interface).call(
                    "StreamResponse",
                    session_handle=session.handle,
                    input_json='[{"type":"input_text","text":"next request"}]',
                    media_fds=dbus.Array([], signature="h"),
                    options={},
                )
                assert later.response == 0, later
                # Disconnect a raw numbered peer without sending CancelRequest or
                # closing the public session, while its runtime cannot reply.
                pid, disconnected_fd = find_stub(daemon.pid, rootfs / "entrypoint")
                stack.callback(os.close, disconnected_fd)
                signal.pidfd_send_signal(disconnected_fd, signal.SIGSTOP)
                with (
                    socket.socket(socket.AF_UNIX) as peer,
                    open(f"/proc/{pid}/fd/0", "rb", buffering=0) as input_pipe,
                ):
                    peer.connect(
                        str(Path(env["AILERON_RUNTIME_DIR"]) / "aileron.socket")
                    )
                    peer.sendall(
                        json.dumps(
                            {
                                "method": "aileron.Inference.StreamResponse",
                                "parameters": {
                                    "session_id": sessions[0]["session_id"],
                                    "request_number": 100,
                                    "input_json": '[{"type":"input_text","text":"disconnect"}]',
                                    "media_paths": [],
                                    "options": {},
                                },
                            }
                        ).encode()
                        + b"\0"
                    )
                    poll_input = select.poll()
                    poll_input.register(input_pipe, select.POLLIN)
                    assert poll_input.poll(
                        5000
                    ), "numbered request never reached runtime"
                exited = select.poll()
                exited.register(disconnected_fd, select.POLLIN)
                assert exited.poll(5000), "Varlink disconnect did not stop runtime"
                print(
                    "PASS: public Request.Close cancels queued daemon work and terminates the stub"
                )
            else:
                print("NOT RUN: in-flight cancellation; use --check-cancellation")

            session.session_interface.Close(timeout=5)
            wait_for(
                lambda: management("aileron.Sessions.ListActive")["sessions"] == []
            )
            print(
                "PASS: permission grant, real OCI stub streaming and explicit session cleanup"
            )

            owner = dbus.bus.BusConnection(env["DBUS_SESSION_BUS_ADDRESS"])
            stack.callback(owner.close)
            disconnected = create_session(owner, "disconnect")
            assert disconnected is not None and disconnected.response == 0, disconnected
            assert len(management("aileron.Sessions.ListActive")["sessions"]) == 1
            owner.close()
            wait_for(
                lambda: management("aileron.Sessions.ListActive")["sessions"] == []
            )
            print("PASS: public client disconnect removes real daemon session")

            revoked_sessions = []
            for token in ("revoke_first", "revoke_second"):
                response = create_session(bus, token)
                assert response is not None and response.response == 0, response
                revoked_sessions.append(xdp.Session.from_response(bus, response))
            assert len(management("aileron.Sessions.ListActive")["sessions"]) == 2
            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                use_case=use_case,
                allowed=False,
            )
            assert management("aileron.Sessions.ListActive")["sessions"] == []
            persisted = json.loads((data / "permissions.json").read_text())
            assert persisted[f"{app_id}/{use_case}"]["allowed"] is False
            denied = create_session(bus, "revoked_permission")
            assert denied is not None and denied.response == 2, denied
            assert (
                denied.results["error_name"]
                == "org.freedesktop.DBus.Error.AccessDenied"
            ), denied

            # A new grant must not restore sessions invalidated by revocation.
            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                use_case=use_case,
                allowed=True,
            )
            for revoked in revoked_sessions:
                request = xdp.Request(bus, interface)
                response = request.call(
                    "StreamResponse",
                    session_handle=revoked.handle,
                    input_json='[{"type":"input_text","text":"revoked session"}]',
                    media_fds=dbus.Array([], signature="h"),
                    options={},
                )
                assert response is not None and response.response == 2, response
                assert "SessionNotFound" in str(response.results), response
                assert not any(str(event[0]) == request.handle for event in tokens)
            assert management("aileron.Sessions.ListActive")["sessions"] == []
            response = create_session(bus, "regranted")
            assert response is not None and response.response == 0, response
            assert len(management("aileron.Sessions.ListActive")["sessions"]) == 1
            xdp.Session.from_response(bus, response).session_interface.Close(timeout=5)
            wait_for(
                lambda: management("aileron.Sessions.ListActive")["sessions"] == []
            )
            print(
                "PASS: persisted revocation invalidates existing sessions; "
                "regrant permits new sessions but does not revive old handles"
            )
            with stub_weights() as weight_url:
                check_synthesis_voices(env, bus, app_id, management, create_session, weight_url)
            response = create_session(bus, "shutdown")
            assert response.response == 0
            frontend.send_signal(signal.SIGHUP)
            frontend.wait(timeout=10)
            wait_for(lambda: management("aileron.Sessions.ListActive")["sessions"] == [])
            print("PASS: frontend shutdown releases the daemon session")
        except BaseException:
            for name, _, log in processes:
                log.flush()
                log.seek(0)
                print(f"\n--- {name} ---\n{log.read()}", file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
