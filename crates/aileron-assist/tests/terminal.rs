use std::process::Command;

#[test]
fn redirected_and_json_assessments_stay_plain() {
    for args in [
        vec!["--full-screen", "black screen"],
        vec!["--full-screen", "--json"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
            .env_clear()
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
            .env("FIXTURE", "desktop")
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(!text.contains('\x1b') && !text.contains("q to quit"));
        if args.contains(&"--json") {
            assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
        } else {
            assert!(text.contains("graphical login"));
        }
    }
}

#[test]
fn navigate_findings_and_return_from_permission_prompt() {
    let result = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import os, select, subprocess, sys, tempfile, termios, time

master, slave = os.openpty()
termios.tcsetwinsize(slave, (24, 80))
original = termios.tcgetattr(slave)

def expect(value):
    received = b''
    until = time.monotonic() + 3
    while value not in received:
        assert select.select([master], [], [], max(0, until-time.monotonic()))[0], received
        received += os.read(master, 8192)
    return received

with tempfile.TemporaryDirectory() as directory:
    reads = directory + '/reads'
    env = dict(PATH=directory + ':' + sys.argv[1], FIXTURE='desktop', READS=reads, TERM='linux')
    with subprocess.Popen([sys.argv[2], '--full-screen'], stdin=slave, stdout=slave, env=env) as child:
        try:
            expect(b'1. gdm.service')
            os.write(master, b'ask Why?\r')
            expect(b'Model input')
            os.write(master, b'1\r')
            expect(b'y to send')
            os.write(master, b'\x1b')
            expect(b'q to quit')
            os.write(master, b'2\r')
            expect(b'dbus.service failed')
            os.write(master, b'log\r')
            expect(b'[y/N]')
            os.write(master, b'\x1b')
            expect(b'Declined')
            assert not os.path.exists(reads)
            os.write(master, b'log\r')
            expect(b'[y/N]')
            os.write(master, b'y\r')
            data = expect(b'Startup failed')
            assert b'\x1b[31m' not in data
            assert '--unit=dbus.service' in open(reads).read()
            termios.tcsetwinsize(slave, (12, 48))
            expect(b'Startup failed')
            os.write(master, b'\x1b[H')
            expect(b'Target: local system')
            slow = directory + '/journalctl'
            os.mkfifo(directory + '/started')
            started = os.open(directory + '/started', os.O_RDWR | os.O_NONBLOCK)
            with open(slow, 'w') as script:
                script.write('#!/bin/sh\necho $$ > "${READS%/*}/started"\nexec /bin/sleep 10\n')
            os.chmod(slow, 0o700)
            os.write(master, b'log\r')
            expect(b'Esc: stop')
            assert select.select([started], [], [], 1)[0]
            pid = int(os.read(started, 32))
            os.write(master, b'\x1b')
            expect(b'Check stopped')
            try:
                os.kill(pid, 0)
                raise AssertionError('check still running')
            except ProcessLookupError:
                pass
            os.rename(slow, slow + '.saved')
            with open(slow, 'w') as script:
                script.write('#!/bin/sh\necho "Permission denied" >&2\nexit 1\n')
            os.chmod(slow, 0o700)
            os.write(master, b'log\r')
            expect(b'Request system authorization')
            os.write(master, b'\x1b')
            expect(b'Declined')
            os.replace(slow + '.saved', slow)
            os.write(master, b'export\r')
            expect(b'Include these excerpts?')
            os.write(master, b'n\r')
            expect(b'New file')
            os.write(master, b'\x1b')
            expect(b'Cancelled.')
            os.write(master, b'save\r')
            expect(b'Include these excerpts?')
            os.write(master, b'n\r')
            expect(b'Save this investigation?')
            os.write(master, b'\x1b')
            expect(b'Nothing saved.')
            os.write(master, b'boot\r')
            expect(b'Allow this journal read?')
            os.write(master, b'y\r')
            assert select.select([started], [], [], 1)[0]
            os.read(started, 32)
            os.write(master, b'\x1b')
            expect(b'Check stopped')
            os.write(master, b's\r')
            expect(b'Local guide v1: Startup stalled')
            os.write(master, b'q\r')
            assert child.wait(timeout=3) == 1
            expect(b'\x1b[?1049l')
            assert termios.tcgetattr(slave) == original
        finally:
            child.kill()
"#,
        )
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .arg(env!("CARGO_BIN_EXE_aileron-assist"))
        .status()
        .unwrap();
    assert!(result.success());
}
