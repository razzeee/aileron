import os
import select
import signal
import subprocess


def check(binaries, env, management, wait_for):
    command = [binaries / "aileron-assist", "analyze", "--exclude", "2", "Why?"]
    log = "disk-failed\x1b [31m\nexcluded\npassword=private\n"

    def run():
        return subprocess.run(command, input=log, env=env, text=True, capture_output=True, timeout=15)

    def permission(allowed):
        management("aileron.Permissions.SetAppPermission",
                   app_id="io.github.razzeee.aileron.Assist",
                   capability="language.generate", allowed=allowed)

    permission(False)
    denied = run()
    assert denied.returncode == 3 and "permissions grant" in denied.stderr, denied
    permission(True)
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
