"""Public D-Bus -> patched frontend -> daemon -> OCI stub.

No installed services, session bus, model downloads or user data are used.
Run after cargo build -p aileron-daemon -p aileron-runtime.
"""

import argparse
import base64
import wave
from contextlib import ExitStack
import itertools
import json
import os
from pathlib import Path
import shlex
import shutil
import select
import signal
import socket
import subprocess
import sys
import tempfile
import time


def runtime_has_input(pid):
    inode = str(os.stat(f"/proc/{pid}/fd/0").st_ino)
    sockets = subprocess.check_output(["ss", "-xanH"], text=True)
    for row in sockets.splitlines():
        fields = row.split()
        if fields[0] == "u_str" and fields[5] == inode:
            return int(fields[2]) > 0
    return False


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


def resume_stub(pidfd):
    try:
        signal.pidfd_send_signal(pidfd, signal.SIGCONT)
    except ProcessLookupError:
        pass


def stop_stub(stack, daemon_pid, executable):
    pid, pidfd = find_stub(daemon_pid, executable)
    stack.callback(os.close, pidfd)
    stack.callback(resume_stub, pidfd)
    signal.pidfd_send_signal(pidfd, signal.SIGSTOP)
    return pid, pidfd


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build_dir", type=Path)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument(
        "--check-cancellation",
        action="store_true",
        help="also verify in-flight cancellation and stub termination (enabled in CI)",
    )
    parser.add_argument("--systemone", nargs=2, type=Path, metavar=("MODEL_DIR", "ROOTFS"),
                        help="also install and exercise the real CPU classifier using local artifacts")
    args = parser.parse_args()
    build = args.build_dir.resolve()
    binaries = args.bin_dir.resolve()
    source = Path(__file__).resolve().parents[2] / "xdg-desktop-portal"
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(source))
    import dbus
    if args.systemone:
        cold_classification_timeout_ms = 6 * 60 * 1000
        os.environ.setdefault("XDP_DBUS_TIMEOUT", str(cold_classification_timeout_ms))
    import tests.xdp_utils as xdp

    app_id = "org.aileron.StackTest"
    use_case = "language.summarize"
    generation_tasks = [use_case, "language.translate", "language.rephrase",
                        "language.extract", "language.analyze"]
    with (
        tempfile.TemporaryDirectory(prefix="aileron-stack-") as temp,
        ExitStack() as stack,
    ):
        root = Path(temp)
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
        for directory in ("glycin-loaders", "mime"):
            (Path(env["XDG_DATA_DIRS"]) / directory).symlink_to(Path("/usr/share") / directory)
        env.update(
            LD_LIBRARY_PATH=str(build.parent / "deps/lib"),
            GSETTINGS_SCHEMA_DIR="/usr/share/glib-2.0/schemas",
            GSETTINGS_BACKEND="memory",
            AILERON_DATA_HOME=env["XDG_DATA_HOME"],
            AILERON_RUNTIME_DIR=env["XDG_RUNTIME_DIR"],
            AILERON_VARIANT="cpu",
            AILERON_OCI_STORE=str(root / "oci"),
            AILERON_CONTAINER_MEMORY="8g" if args.systemone else "512m",
            NO_COLOR="1",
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

        def management(method, *, expected_error=None, timeout=5, **parameters):
            with socket.socket(socket.AF_UNIX) as connection:
                connection.settimeout(timeout)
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

        from probe_crun import copy_trusted_executable

        def runtime_rootfs(name):
            rootfs = root / "oci/rootfs" / name
            for directory in ("proc", "tmp", "dev/shm", "model"):
                (rootfs / directory).mkdir(parents=True, exist_ok=True)
            return rootfs

        rootfs = runtime_rootfs("aileron_stub_ci")
        stub = binaries / "aileron-runtime-stub"
        copy_trusted_executable(stub, rootfs, "entrypoint")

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
            use_cases=[*generation_tasks, "speech.transcribe", "vision.describe", "vision.ocr"],
            installed_at="2026-01-01T00:00:00Z",
        )
        (data / "profiles/ci-stub.json").write_text(json.dumps(profile))
        assignments = dict.fromkeys(profile["use_cases"], "ci-stub")
        mixed_rootfs = runtime_rootfs("aileron_mixed_ci")
        copy_trusted_executable(stub, mixed_rootfs, "stub")
        copy_trusted_executable(Path("/bin/bash"), mixed_rootfs, "bin/bash")
        entrypoint = mixed_rootfs / "entrypoint"
        entrypoint.write_text("#!/bin/bash\n"
                              """echo '[aileron-runtime-metadata] {"image_prompts":true,"audio_prompts":true}' >&2\n"""
                              "exec /stub\n")
        entrypoint.chmod(0o755)
        mixed_profile = dict(profile, profile_id="ci-mixed", use_cases=["language.analyze"],
                             runtime_images=[dict(variant="cpu", image_ref="aileron/mixed:ci")])
        (data / "profiles/ci-mixed.json").write_text(json.dumps(mixed_profile))
        assignments["language.analyze"] = "ci-mixed"
        speech_rootfs = runtime_rootfs("aileron_speech_ci")
        copy_trusted_executable(stub, speech_rootfs, "entrypoint")
        speech_profile = dict(profile, profile_id="ci-speech", runtime_id="tts-vits", use_cases=["speech.synthesize"],
                              runtime_images=[dict(variant="cpu", image_ref="aileron/speech:ci")])
        (data / "profiles/ci-speech.json").write_text(json.dumps(speech_profile))
        assignments["speech.synthesize"] = "ci-speech"
        if args.systemone:
            model_dir, classifier_rootfs = [path.resolve(strict=True) for path in args.systemone]
            assert (model_dir / "model.gguf").is_file() and (classifier_rootfs / "entrypoint").is_file()
            catalog = Path(env["AILERON_MANIFEST_DIRS"])
            (catalog / "models").mkdir()
            shutil.copy2(source.parent / "manifests/models/elephant-1-q4-k-m.json", catalog / "models")
            (catalog / "runtimes").mkdir()
            (catalog / "runtimes/systemone.json").write_text(json.dumps({
                "runtime_id": "systemone", "images": {"cpu": "localhost/systemone:cpu"}
            }))
            (data / "models").mkdir()
            (data / "models/elephant-1-q4-k-m").symlink_to(model_dir)
            (rootfs.parent / "localhost_systemone_cpu").symlink_to(classifier_rootfs)
        else:
            def get_info_response(interfaces):
                reply = json.dumps({"parameters": {
                    "vendor": "Test",
                    "product": "Legacy runtime",
                    "version": "1",
                    "url": "https://example.org",
                    "interfaces": interfaces,
                }})
                return (
                    "IFS= read -r -d '' request || exit 1\n"
                    f"printf '%s\\0' {shlex.quote(reply)} >&0\n"
                )

            probe_cases = (
                ("silent", "", "runtime did not answer the Varlink startup probe"),
                ("closed", "IFS= read -r -d '' request\nexit 0\n", "runtime closed the protocol socket"),
                ("malformed", get_info_response("not found"), "invalid Varlink GetInfo reply"),
                (
                    "incompatible",
                    get_info_response(["org.varlink.service"]),
                    "runtime protocol is incompatible; update the runtime image",
                ),
            )
            for name, response, _ in probe_cases:
                fixture = runtime_rootfs(f"aileron_{name}_ci")
                copy_trusted_executable(Path("/bin/bash"), fixture, "bin/bash")
                entrypoint = fixture / "entrypoint"
                entrypoint.write_text(
                    "#!/bin/bash\n"
                    "printf '[test-runtime] ready\\n' >&2\n"
                    + response
                    + "while IFS= read -r line; do :; done\n"
                )
                entrypoint.chmod(0o755)
                classify_profile = dict(
                    profile, profile_id=f"ci-{name}", runtime_id="systemone",
                    runtime_images=[dict(variant="cpu", image_ref=f"aileron/{name}:ci")],
                    use_cases=["language.classify"],
                )
                (data / f"profiles/ci-{name}.json").write_text(json.dumps(classify_profile))
            assignments["language.classify"] = "ci-silent"
        (data / "assignments.json").write_text(json.dumps(assignments))
        (data / "permissions.json").write_text(
            json.dumps(
                {
                    f"{app_id}/language.generate": {"allowed": False, "last_used": None},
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

            if args.systemone:
                installation = management("aileron.Models.InstallManifest", profile_id="elephant-1-q4-k-m", timeout=600)
                assert installation["auto_assigned"] == ["language.classify"], installation
            for task in [*generation_tasks, "language.classify"]:
                denied = create_session(bus, task.replace(".", "_"), task=task)
                assert denied is not None and denied.response == 2, denied
                assert denied.results["error_name"] == "org.freedesktop.DBus.Error.AccessDenied", denied
            assert management("aileron.Sessions.ListActive")["sessions"] == []
            print(
                "PASS: persisted permission denial reaches public D-Bus; no daemon session"
            )

            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                capability="language.generate",
                allowed=True,
            )
            def classify(token, questions):
                created = create_session(bus, token, task="language.classify")
                assert created.response == 0, created
                session = xdp.Session.from_response(bus, created)
                result = xdp.Request(bus, interface).call(
                    "StreamClassify", session_handle=session.handle, text="Please refund the duplicate charge.",
                    questions_json=json.dumps(questions), options={},
                )
                session.session_interface.Close(timeout=5)
                return result

            questions = {
                "urgent": {"type": "noul", "instructions": "Is immediate action required?"},
            }
            if args.systemone:
                questions.update({
                    "route": {"type": "choice", "instructions": "Which team handles this?",
                              "criteria": {"billing": "Charges and refunds", "shipping": "Deliveries"}},
                    "priority": {"type": "score", "instructions": "How urgent is it?",
                                 "criteria": ["Can wait", "Today", "Immediately"]},
                })
            if args.systemone:
                result = classify("classify", questions)
                assert result.response == 0, result
                answers = json.loads(result.results["answers_json"])
                assert answers["route"]["choice"] == "billing", answers
                assert 0 <= answers["urgent"]["noul"] <= 1 and 0 <= answers["priority"]["score"] <= 2, answers
                print("PASS: installed Elephant and received choice, yes/no and score answers through the portal")
            else:
                for name, _, expected_error in probe_cases:
                    management("aileron.Models.AssignUseCase", profile_id=f"ci-{name}", use_case="language.classify")
                    result = classify(f"{name}_classify", questions)
                    assert result.response == 2, result
                    assert expected_error in result.results.get("error", ""), result
                daemon_events = (root / "daemon.log").read_text().splitlines()
                assert any(
                    'event="runtime_start_failed"' in line
                    and "image_ref=aileron/malformed:ci " in line
                    and "failure_code=start_failed " in line
                    for line in daemon_events
                ), "malformed GetInfo reply should be logged as a startup failure"
                print("PASS: incompatible cached runtime returns an update error through the portal")
            direct = management(
                "aileron.Inference.CreateSession",
                app_id=app_id,
                use_case=use_case,
                instructions="",
            )
            assert direct["request_scoped_cancellation"]
            direct_id = direct["session_id"]
            management(
                "aileron.Inference.EnableImageInput",
                session_id=direct_id,
                media_count=1,
                input_json='[ {"type":"input_image","fd_index":0,"mime_type":"image/png"} ]',
                expected_error="aileron.Inference.PermissionPromptRequired",
            )
            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                capability="vision.image_to_text",
                allowed=False,
            )
            management(
                "aileron.Inference.EnableImageInput",
                session_id=direct_id,
                media_count=1,
                input_json='[ {"type":"input_image","fd_index":0,"mime_type":"image/png"} ]',
                expected_error="aileron.Inference.PermissionDenied",
            )
            rejected = management(
                "aileron.Inference.MeasureRequest",
                session_id=direct_id,
                input_json='[{"type":"input_image","fd_index":0,"mime_type":"image/png"}]',
                media_paths=[str(root / "unread-image")],
                guided=False,
                fields=[],
                tools=[],
                options={"response_schema": '{"type":"object","properties":{}}'},
                expected_error="aileron.Inference.InvalidInput",
            )
            assert "image-to-text" in rejected["reason"], rejected
            for task in ("vision.ocr", "vision.describe"):
                denied = create_session(bus, task.replace(".", "_"), "experimental.Vision1", task)
                assert denied.response == 2 and denied.results["error_name"] == "org.freedesktop.DBus.Error.AccessDenied"
            management("aileron.Permissions.SetAppPermission", app_id=app_id,
                       capability="vision.image_to_text", allowed=True)
            image = root / "pixel.png"
            image.write_bytes(base64.b64decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC"
            ))
            image_input = '[{"type":"input_image","fd_index":0,"mime_type":"image/png"}]'
            image_args = dict(input_json=image_input, media_paths=[str(image)], options={})
            management("aileron.Inference.EnableImageInput", session_id=direct_id,
                       media_count=1, input_json=image_input)
            reply = management("aileron.Inference.StreamResponse", session_id=direct_id, **image_args)
            assert "[image]" in reply["event"]["text"], reply
            management("aileron.Permissions.SetAppPermission", app_id=app_id,
                       capability="language.audio_input", allowed=True)
            audio_input = '[{"type":"input_audio","fd_index":0,"mime_type":"audio/wav"}]'
            wav = root / "clip.wav"
            with wave.open(str(wav), "wb") as clip:
                clip.setparams((1, 2, 16000, 0, "NONE", ""))
                clip.writeframes(bytes(320))
            management("aileron.Inference.EnableAudioInput", session_id=direct_id,
                       media_count=1, input_json=audio_input)
            management("aileron.Inference.StreamResponse", session_id=direct_id,
                       input_json=audio_input, media_paths=[str(wav)], options={},
                       expected_error="aileron.Inference.UnsupportedInput")
            sibling = management("aileron.Inference.CreateSession", app_id=app_id,
                                 use_case=use_case, instructions="")["session_id"]
            rejected = management("aileron.Inference.StreamResponse", session_id=sibling,
                                  **image_args, expected_error="aileron.Inference.InvalidInput")
            assert "image-to-text" in rejected["reason"], rejected
            management("aileron.Inference.EndSession", session_id=sibling)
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

            images = []
            match = bus.add_signal_receiver(
                lambda *event: images.append(event), signal_name="ImageReceived",
                dbus_interface=interface.dbus_interface, bus_name="org.freedesktop.portal.Desktop",
                path="/org/freedesktop/portal/desktop",
            )
            stack.callback(match.remove)
            opened = create_session(bus, "mixed", task="language.analyze")
            assert opened.response == 0, opened
            mixed_session = xdp.Session.from_response(bus, opened)
            def mixed_request(request, method):
                parts = [{"type": "input_audio", "fd_index": 0, "mime_type": "audio/wav"},
                         {"type": "input_text", "text": "compare"},
                         {"type": "input_image", "fd_index": 1, "mime_type": "Image/PnG"}]
                with ExitStack() as media:
                    fds = dbus.Array([], signature="h")
                    for path in (wav, image):
                        fd = os.memfd_create(path.name, os.MFD_ALLOW_SEALING)
                        media.callback(os.close, fd)
                        os.write(fd, path.read_bytes())
                        fds.append(dbus.types.UnixFd(fd))
                    return request.call(method, session_handle=mixed_session.handle, input_json=json.dumps(parts),
                                        media_fds=fds, options={})
            annotation = xdp.Request(bus, interface)
            reply = mixed_request(annotation, "StreamAnnotate")
            assert reply is not None and reply.response == 0, reply
            assert tuple(tokens[-1]) == (annotation.handle, mixed_session.handle, "stub", True), tokens[-1]
            [(handle, owner, mime, output)] = images
            assert (handle, owner, mime) == (annotation.handle, mixed_session.handle, "image/svg+xml")
            with os.fdopen(output.take(), "rb") as document:
                svg = document.read()
                assert base64.b64encode(image.read_bytes()) in svg and b"<rect " in svg
            print("PASS: one Language1 request returns text and an annotated screenshot")

            management("aileron.Permissions.SetAppPermission", app_id=app_id,
                       capability="speech.synthesize", allowed=True)
            chunks = []
            match = bus.add_signal_receiver(
                lambda *event: chunks.append(event), signal_name="AudioReceived",
                dbus_interface=interface.dbus_interface, bus_name="org.freedesktop.portal.Desktop",
                path="/org/freedesktop/portal/desktop",
            )
            stack.callback(match.remove)
            spoken = xdp.Request(bus, interface)
            reply = mixed_request(spoken, "StreamSpokenResponse")
            assert reply is not None and reply.response == 0, reply
            answer = [event for event in tokens if event[0] == spoken.handle]
            assert answer[-1][3] and "[audio] compare [image]" in "".join(event[2] for event in answer)
            assert chunks and all(event[:2] == (spoken.handle, mixed_session.handle) for event in chunks)
            assert chunks[0][2] and not chunks[-1][2] and chunks[-1][-1]
            mixed_session.session_interface.Close(timeout=5)
            print("PASS: one Language1 request returns answer text and synthesized PCM")
            if args.check_cancellation:
                with ExitStack() as stopped:
                    pid, pidfd = stop_stub(stopped, daemon.pid, speech_rootfs / "entrypoint")
                    cancelled = xdp.Request(bus, interface)
                    handle = interface.StreamSpokenResponse(
                        session.handle, '[{"type":"input_text","text":"stop speaking"}]',
                        dbus.Array([], signature="h"), {"handle_token": cancelled.handle_token},
                    )
                    assert handle == cancelled.handle
                    wait_for(lambda: runtime_has_input(pid))
                    cancelled.request_interface.Close(timeout=5)
                    exited = select.poll()
                    exited.register(pidfd, select.POLLIN)
                    assert exited.poll(5000), "closing the spoken reply did not stop synthesis"
                retry = xdp.Request(bus, interface)
                reply = retry.call("StreamSpokenResponse", session_handle=session.handle,
                                   input_json='[{"type":"input_text","text":"speak again"}]',
                                   media_fds=dbus.Array([], signature="h"), options={})
                assert reply is not None and reply.response == 0 and chunks[-1][0] == retry.handle
                assert chunks[-1][-1] and not any(event[0] == cancelled.handle for event in chunks)
                print("PASS: closing a spoken reply stops synthesis; the same session speaks again")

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
                    with ExitStack() as media:
                        fds = dbus.Array([], signature="h")
                        parts = []
                        for kind, mime, path in (("input_image", "image/png", image), ("input_audio", "audio/wav", wav)):
                            fd = os.memfd_create(kind, os.MFD_ALLOW_SEALING)
                            media.callback(os.close, fd)
                            os.write(fd, path.read_bytes())
                            parts.append(dict(type=kind, mime_type=mime, fd_index=len(fds)))
                            fds.append(dbus.types.UnixFd(fd))
                        rejected = xdp.Request(bus, interface).call(
                            "StreamRespondGuided", session_handle=session.handle, prompt=json.dumps(parts),
                            media_fds=fds, fields=fields, tools=tools, options={},
                        )
                        assert rejected.results["error_name"] == "org.freedesktop.portal.Error.UnsupportedInput", rejected
                else:
                    assert "summary" in json.loads(str(events[-1][2])), events
                    assert not guided_events["GuidedToolCallsReceived"], guided_events
            print("PASS: guided snapshots, terminal tool calls and tool-result continuation through the real stub")

            turn = dict(session_handle=session.handle, prompt="Summarize the lookup result",
                        media_fds=dbus.Array([], signature="h"))
            request = xdp.Request(bus, interface)
            reply = request.call("StreamRespondGuided", **turn, fields=fields, tools=tools, options={})
            assert reply is not None and reply.response == 0, reply
            handle, owner, calls, done = guided_events["GuidedToolCallsReceived"][-1]
            assert (handle, owner, done) == (request.handle, session.handle, True)
            [(call_id, name, _)] = calls
            assert name == "lookup", calls
            with os.fdopen(os.memfd_create("screenshot", os.MFD_ALLOW_SEALING), "wb", buffering=0) as png:
                png.write(image.read_bytes())
                annotation = xdp.Request(bus, interface)
                reply = annotation.call("StreamAnnotate", session_handle=session.handle, input_json=image_input,
                                        media_fds=dbus.Array([dbus.types.UnixFd(png.fileno())], signature="h"),
                                        options={})
            assert reply is not None and reply.response == 0, reply
            assert images[-1][:3] == (annotation.handle, session.handle, "image/svg+xml")
            os.close(images[-1][3].take())
            request = xdp.Request(bus, interface)
            reply = request.call("StreamSubmitToolResultsGuided", **turn,
                                 results=dbus.Array([(call_id, "lookup complete", '{"ok":true}')], signature="(sss)"),
                                 fields=fields, tools=tools, options={})
            assert reply is not None and reply.response == 0, reply
            handle, owner, snapshot, done = guided_events["GuidedSnapshotReceived"][-1]
            assert (handle, owner, done) == (request.handle, session.handle, True)
            assert "summary" in json.loads(snapshot), snapshot
            print("PASS: annotation preserves a pending tool call on the same language session")

            for portal, task, method, signal_name, fd_key, contents, expected in (
                ("experimental.SpokenLanguage1", "speech.transcribe", "StreamTranscribe",
                 "TranscriptionReceived", "audio_fd", b"\x00\x00\x80\x3e" * 160, "audio received"),
                ("experimental.Vision1", "vision.describe", "StreamDescribe", "VisionTextReceived",
                 "image_fd", b"\x89PNG\r\n\x1a\n", "image was received"),
            ):
                management("aileron.Permissions.SetAppPermission",
                           app_id=app_id, capability="vision.image_to_text" if task == "vision.describe" else task, allowed=True)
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
                    if method == "StreamTranscribe":
                        clips = []
                        clip_match = bus.add_signal_receiver(
                            lambda *event: clips.append(event),
                            signal_name="ClipTranscriptionReceived",
                            dbus_interface=f"org.freedesktop.portal.{portal}",
                            bus_name="org.freedesktop.portal.Desktop",
                            path="/org/freedesktop/portal/desktop",
                        )
                        try:
                            def transcribe_clips(*descriptors, **options):
                                return xdp.Request(bus, xdp.get_portal_iface(bus, portal)).call(
                                    "StreamTranscribeClips", session_handle=media_session.handle,
                                    audio_fds=dbus.Array([dbus.types.UnixFd(item) for item in descriptors], signature="h"),
                                    options=options,
                                )

                            daemon_log = root / "daemon.log"
                            def dispatched_methods():
                                return [line for line in daemon_log.read_text().splitlines()
                                        if 'event="inference_dispatched"' in line]

                            assert 'method="StreamTranscribe"' in dispatched_methods()[-1]
                            assert transcribe_clips(fd).response == 0
                            assert 'method="StreamTranscribeClips"' in dispatched_methods()[-1]
                            clips.clear()
                            empty = os.memfd_create("empty-clip", os.MFD_ALLOW_SEALING)
                            try:
                                try:
                                    transcribe_clips(fd, empty)
                                except dbus.exceptions.DBusException as error:
                                    assert error.get_dbus_name() == "org.freedesktop.portal.Error.InvalidArgument"
                                    assert error.get_dbus_message().startswith("clip 1:")
                                else:
                                    raise AssertionError("an empty clip was accepted")
                                assert not clips
                            finally:
                                os.close(empty)
                            if args.check_cancellation:
                                with ExitStack() as stopped:
                                    pid, pidfd = stop_stub(stopped, daemon.pid, rootfs / "entrypoint")
                                    speech = xdp.get_portal_iface(bus, portal)
                                    batch = xdp.Request(bus, speech)
                                    replies, errors = [], []
                                    speech.StreamTranscribeClips(
                                        media_session.handle,
                                        dbus.Array([dbus.types.UnixFd(fd), dbus.types.UnixFd(fd)], signature="h"),
                                        {"handle_token": batch.handle_token},
                                        reply_handler=replies.append,
                                        error_handler=errors.append,
                                    )
                                    xdp.wait_for(lambda: errors or (replies and runtime_has_input(pid)))
                                    assert not errors and replies == [batch.handle]
                                    batch.request_interface.Close(timeout=5)
                                    exited = select.poll()
                                    exited.register(pidfd, select.POLLIN)
                                    assert exited.poll(5000), "closing batch did not terminate active transcription"
                                    assert not clips and batch.response is None
                            silent = os.memfd_create("silent-clip", os.MFD_ALLOW_SEALING)
                            try:
                                os.write(silent, bytes(640))
                                failure = transcribe_clips(silent, silent, source_language_hint="zxx")
                                assert failure.response == 2 and not clips, failure
                                assert failure.results["error_name"] == "org.freedesktop.portal.Error.UnsupportedLanguage", failure
                                success = transcribe_clips(silent, silent, source_language_hint="en")
                                assert success.response == 0, success
                                assert [(int(e[2]), str(e[3]), bool(e[4])) for e in clips] == [(0, "", True), (1, "", True)], clips
                                clips.clear()
                                failure = transcribe_clips(silent, fd, source_language_hint="zxx")
                                assert failure.response == 2, failure
                                assert failure.results["error_name"] == "org.freedesktop.portal.Error.UnsupportedLanguage", failure
                                assert failure.results["error"] == "clip 1: Unsupported language", failure
                                assert [(int(e[2]), bool(e[4])) for e in clips] == [(0, True)], clips
                                clips.clear()
                                response = transcribe_clips(fd, silent, fd)
                            finally:
                                os.close(silent)
                            assert response.response == 0, response
                            assert [int(e[2]) for e in clips if e[4]] == [0, 1, 2], clips
                            for index in (0, 2):
                                assert expected in "".join(str(e[3]) for e in clips if e[2] == index)
                            assert [str(e[3]) for e in clips if e[2] == 1] == [""], clips
                        finally:
                            clip_match.remove()
                finally:
                    os.close(fd)
                    match.remove()
                    media_session.session_interface.Close(timeout=5)
            print("PASS: speech and vision stream from sealed media through the real stub")

            if args.check_cancellation:
                stub_pid, pidfd = stop_stub(stack, daemon.pid, rootfs / "entrypoint")
                cancelled = xdp.Request(bus, interface)
                close_errors = []
                replies = []

                def queued_at_runtime():
                    return bool(close_errors or (replies and runtime_has_input(stub_pid)))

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
                resume_stub(pidfd)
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
                pid, disconnected_fd = stop_stub(stack, daemon.pid, rootfs / "entrypoint")
                with socket.socket(socket.AF_UNIX) as peer:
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
                    xdp.wait_for(lambda: runtime_has_input(pid))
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
            for token, task in (("revoke_first", use_case), ("revoke_second", "language.translate")):
                response = create_session(bus, token, task=task)
                assert response is not None and response.response == 0, response
                revoked_sessions.append(xdp.Session.from_response(bus, response))
            assert len(management("aileron.Sessions.ListActive")["sessions"]) == 2
            if args.check_cancellation:
                active_session = revoked_sessions[0]
                ready = xdp.Request(bus, interface).call(
                    "Prewarm", session_handle=active_session.handle, options={}
                )
                assert ready.response == 0, ready
                pid, revoke_fd = stop_stub(stack, daemon.pid, rootfs / "entrypoint")
                pending = []
                accepted = []
                errors = []
                for text in ("active", "queued"):
                    request = xdp.Request(bus, interface)
                    pending.append(request)
                    interface.StreamResponse(
                        active_session.handle,
                        json.dumps([{"type": "input_text", "text": text}]),
                        dbus.Array([], signature="h"),
                        {"handle_token": request.handle_token},
                        reply_handler=lambda handle: accepted.append(str(handle)),
                        error_handler=errors.append,
                    )
                    xdp.wait_for(lambda: len(accepted) == len(pending) or errors)
                    assert not errors and accepted[-1] == request.handle
                xdp.wait_for(lambda: runtime_has_input(pid))
            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                capability="language.generate",
                allowed=False,
            )
            if args.check_cancellation:
                exited = select.poll()
                exited.register(revoke_fd, select.POLLIN)
                assert exited.poll(5000), "revocation did not stop the active runtime"
                xdp.wait_for(lambda: all(req.response is not None for req in pending))
                assert all(req.response.response != 0 for req in pending)
                assert not any(str(event[0]) in accepted for event in tokens)
            assert management("aileron.Sessions.ListActive")["sessions"] == []
            persisted = json.loads((data / "permissions.json").read_text())
            assert persisted[f"{app_id}/language.generate"]["allowed"] is False
            denied = create_session(bus, "revoked_permission")
            assert denied is not None and denied.response == 2, denied
            assert (
                denied.results["error_name"]
                == "org.freedesktop.DBus.Error.AccessDenied"
            ), denied

            guided = dict(prompt="Summarize", media_fds=dbus.Array([], signature="h"))
            for method, params in (
                ("GetReasoningCapabilities", {}),
                ("StreamRespondGuided", dict(**guided, fields=fields, tools=tools)),
                ("StreamSubmitToolResultsGuided", dict(**guided, results=tool_results, fields=fields, tools=tools)),
            ):
                request = xdp.Request(bus, interface)
                response = request.call(method, session_handle=revoked_sessions[0].handle,
                                        **params, options={})
                assert response.response == 2 and "SessionNotFound" in str(response.results), response
                for events in [tokens, *guided_events.values()]:
                    assert not any(str(event[0]) == request.handle for event in events)

            management(
                "aileron.Permissions.SetAppPermission",
                app_id=app_id,
                capability="language.generate",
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
                revoked.session_interface.Close(timeout=5)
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
            if args.check_cancellation:
                for capability, runtime in itertools.product(
                    ("speech.synthesize", "language.generate"), (rootfs, speech_rootfs)
                ):
                    response = create_session(bus, "spoken_revocation")
                    assert response.response == 0, response
                    owner_session = xdp.Session.from_response(bus, response)
                    params = dict(session_handle=owner_session.handle,
                                  input_json='[{"type":"input_text","text":"read aloud"}]',
                                  media_fds=dbus.Array([], signature="h"))
                    reply = xdp.Request(bus, interface).call("StreamSpokenResponse", **params, options={})
                    assert reply.response == 0, reply
                    with ExitStack() as stopped:
                        pid, pidfd = stop_stub(stopped, daemon.pid, runtime / "entrypoint")
                        pending = [xdp.Request(bus, interface) for _ in range(2)]
                        for request in pending:
                            handle = interface.StreamSpokenResponse(
                                owner_session.handle, params["input_json"], params["media_fds"],
                                {"handle_token": request.handle_token},
                            )
                            assert handle == request.handle
                        wait_for(lambda: runtime_has_input(pid))
                        management("aileron.Permissions.SetAppPermission", app_id=app_id,
                                   capability=capability, allowed=False)
                        exited = select.poll()
                        exited.register(pidfd, select.POLLIN)
                        assert exited.poll(5000), f"{capability} revocation left the other phase running"
                        xdp.wait_for(lambda: all(req.response is not None for req in pending))
                        assert all(req.response.response != 0 for req in pending)
                        assert not any(event[0] == pending[1].handle for event in tokens + chunks)
                    management("aileron.Permissions.SetAppPermission", app_id=app_id,
                               capability=capability, allowed=True)
                    reply = xdp.Request(bus, interface).call("StreamSpokenResponse", **params, options={})
                    assert reply.response != 0 and "SessionNotFound" in str(reply.results), reply
                    owner_session.session_interface.Close(timeout=5)
                print("PASS: either grant stops the other phase and rejects queued spoken replies")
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
