import os
import select
import signal
import subprocess
import termios
from pathlib import Path


def investigate(binaries, env, replies, *args, on_partial=None):
    fixtures = Path(__file__).resolve().parents[2] / "crates/aileron-assist/tests/bin"
    env = dict(env, PATH=str(fixtures), FIXTURE="desktop", READS=os.devnull)
    master, slave = os.openpty()
    termios.tcsetwinsize(slave, (24, 80))
    with os.fdopen(master, "rb", buffering=0) as terminal, os.fdopen(slave, "wb") as console:
        with subprocess.Popen([binaries / "aileron-assist", *args], env=env,
                              stdin=slave, stdout=console, stderr=console) as child:
            try:
                output = bytearray()

                def expect(marker):
                    while marker not in output:
                        assert select.select([terminal], [], [], 15)[0], output
                        output.extend(terminal.read(8192))

                if "--full-screen" in args:
                    expect(b"q to quit")
                os.write(master, replies.encode())
                if on_partial:
                    expect(b"partial\\u{1b}[31m")
                    on_partial(child, master)
                if "--full-screen" in args:
                    expect(b"Answer incomplete: Cancelled")
                    os.write(master, b"s\rq\r")
                expect(b"Local guide v1: Startup stalled")
                assert child.wait(timeout=5) == 1, output
                return output.decode()
            finally:
                child.kill()


def check(binaries, env, management, wait_for):
    command = [binaries / "aileron-assist", "analyze", "--exclude", "2", "Why?"]
    log = "disk-failed\x1b [31m\nexcluded\npassword=private\n"

    def run():
        return subprocess.run(command, input=log, env=env, text=True, capture_output=True, timeout=15)

    def permission(allowed):
        management("aileron.Permissions.SetAppPermission",
                   app_id="io.github.razzeee.aileron.Assist",
                   capability="language.generate", allowed=allowed)

    def prepare(*args, expected=0, **overrides):
        tools = Path(__file__).resolve().parents[2] / "crates/aileron-assist/tests/bin"
        local = dict(env, PATH=f"{tools}:{env['PATH']}", FIXTURE="ready", READS=os.devnull)
        local.update(overrides)
        result = subprocess.run([binaries / "aileron-assist", "prepare", *args],
                                env=local, text=True, capture_output=True, timeout=20)
        assert result.returncode == expected, result
        assert "Daemon: reachable." in result.stdout, result
        return result.stdout

    permission(False)
    denied_chat = investigate(binaries, env, "ask Why?\ny\ns\nq\n")
    assert "Answer incomplete" in denied_chat and "permissions grant" in denied_chat, denied_chat
    readiness = prepare("--test-cpu", expected=3)
    assert "Assist permission denied" in readiness and "CPU inference not tested" in readiness, readiness
    denied = run()
    assert denied.returncode == 3 and "permissions grant" in denied.stderr, denied
    permission(True)
    assert "language.analyze: unassigned" in prepare()
    missing = run()
    assert missing.returncode == 3 and "no profile" in missing.stderr.lower(), missing
    management("aileron.Models.AssignUseCase", profile_id="ci-partial", use_case="language.analyze")
    with subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as child:
        try:
            child.stdin.write(log.encode())
            child.stdin.close()
            assert select.select([child.stdout], [], [], 15)[0], "no partial output"
            assert child.stdout.readline() == b"partial\\u{1b}[31m\n"
            child.send_signal(signal.SIGINT)
            assert child.wait(timeout=5) == 3
            assert b"Cancelled" in child.stderr.read()
            assert not child.stdout.read()
        finally:
            child.kill()
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    screen = investigate(binaries, env, "ask Why?\ry\r", "--full-screen",
                         on_partial=lambda child, master: os.write(master, b"\x1b"))
    assert "Answer incomplete: Cancelled" in screen, screen
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    cancelled = investigate(binaries, env, "ask Why?\ny\ns\nq\n",
                            on_partial=lambda child, master: child.send_signal(signal.SIGINT))
    assert "Answer incomplete: Cancelled" in cancelled, cancelled
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    revoked = investigate(binaries, env, "ask Why?\ny\ns\nq\n",
                          on_partial=lambda child, master: permission(False))
    assert "Answer incomplete" in revoked and "partial" in revoked, revoked
    permission(True)
    management("aileron.Models.AssignUseCase", profile_id="ci-stub", use_case="language.analyze")
    reader, writer = os.pipe()
    os.close(reader)
    with os.fdopen(writer, "w") as pipe:
        closed = subprocess.run(command, input=log, env=env, text=True, stdout=pipe,
                                stderr=subprocess.PIPE, timeout=15)
        assert closed.returncode == 3 and "Broken pipe" in closed.stderr, closed
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    result = run()
    assert result.returncode == 0, result
    for word in ["Why?", "disk-failed", "[redacted]"]:
        assert word in result.stdout, result
    for word in ["excluded", "private", "\x1b"]:
        assert word not in result.stdout, result
    print("PASS: registered Assist streams only reviewed stdin through language.analyze")
    chat = investigate(binaries, env, "ask First?\n1\ny\ndetail Second?\ny\ns\nq\n", "black screen")
    answers = [part.split("Finding number")[0] for part in chat.split("Ctrl+C cancels.")[1:]]
    assert len(answers) == 2, chat
    assert "gdm.service" not in answers[0] and "dbus.service" in answers[0], chat
    assert "First?" in answers[1] and "Second?" in answers[1], chat
    assert "Previous answer" in answers[1], chat
    offline = investigate(binaries, env, "ask Why?\ny\ns\nq\n", "--no-ai")
    assert "AI disabled" in offline and "Ctrl+C cancels." not in offline, offline
    print("PASS: Assist reviews evidence and continues after denial and text-only answers")
    readiness = prepare()
    assert "ci-stub (user)" in readiness and "CPU inference not tested" in readiness, readiness
    missing = prepare("--test-cpu", expected=3, DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
    assert "CPU inference failed" in missing and "CPU inference succeeded" not in missing, missing
    tested = prepare("--test-cpu")
    assert "CPU inference succeeded" in tested, tested
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    management("aileron.Models.AssignUseCase", profile_id="ci-gpu", use_case="language.analyze")
    readiness = prepare("--test-cpu", expected=3)
    assert "GPU-only" in readiness and "CPU inference not tested" in readiness, readiness
    management("aileron.Models.AssignUseCase", profile_id="packaged", use_case="language.analyze")
    readiness = prepare()
    assert "packaged (distribution)" in readiness and "CPU inference not tested" in readiness, readiness
    assert "local runtime for this CPU-only profile" in readiness, readiness
    tested = prepare("--test-cpu")
    assert "CPU inference succeeded" in tested, tested
    wait_for(lambda: not management("aileron.Sessions.ListActive")["sessions"])
    print("PASS: offline readiness and explicit CPU requests for user and distribution profiles")
