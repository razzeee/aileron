use std::process::Command;

fn sessions(scenario: &str) {
    let result = Command::new("python3")
        .arg("-c")
        .arg(format!(r#"
import os, subprocess, sys, tempfile
from pathlib import Path

temp = tempfile.TemporaryDirectory()
home = Path(temp.name)
reads = home / 'reads'
env = dict(PATH=sys.argv[1], HOME=str(home), FIXTURE='desktop', READS=str(reads))

def run(args, answers=None):
    command = [sys.argv[2], *args]
    if answers is None:
        return subprocess.check_output(command, env=env, stdin=subprocess.DEVNULL, timeout=5, text=True)
    master, slave = os.openpty()
    with subprocess.Popen(command, stdin=slave, stdout=slave, env=env) as child:
        os.write(master, answers.encode())
        status = child.wait(timeout=5)
    os.close(slave)
    data = b''
    try:
        while chunk := os.read(master, 8192):
            data += chunk
    except OSError:
        pass
    os.close(master)
    assert status in (0, 1), (status, data)
    return data.decode()

{scenario}
"#))
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .arg(env!("CARGO_BIN_EXE_aileron-assist"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn restart_preserves_findings_and_pending_checks_but_requires_fresh_consent() {
    sessions(
        r#"
preview = run(['black screen password=hunter2'], 'log\ny\nsave\ny\ny\nq\n')
assert 'Save this investigation?' in preview, preview
record, = home.rglob('*.json')
assert record.stat().st_mode & 0o077 == record.parent.stat().st_mode & 0o077 == 0
assert not any(value in record.read_text() for value in ['hunter2', 'Dec 01', 'secret123', 'Bearer', 'alice'])
assert '[J1:2]' in record.read_text() and 'Permission denied' in record.read_text()
assert 'gdm.service' in run(['history'])
env['FIXTURE'] = 'healthy'
output = run(['resume'], 'y\nlog\nn\nq\n')
assert output.index('Earlier observations') < output.index('Startup failed') < output.index('New observations')
assert 'Pending:' in output and 'gdm.service' in output and 'No failed system units' in output
assert 'original symptom gone' in output and 'Declined' in output
assert len(reads.read_text().splitlines()) == 1
"#,
    );
}

#[test]
fn choose_an_older_investigation_even_when_another_record_is_corrupt() {
    sessions(
        r#"
run([], '1\nsave\ny\nq\n')
first, = home.rglob('*.json')
run([], '2\nsave\ny\nq\n')
bad = first.with_name('broken.json')
bad.write_text('{')
bad.chmod(0o600)
listing = run(['history'])
assert 'Skipped' in listing and listing.count('Saved at') == 2, listing
assert listing.index('dbus.service') < listing.index('gdm.service')
output = run(['resume'], '2\nn\nlog\ny\nsave\nn\ny\nq\n')
assert '--unit=gdm.service' in reads.read_text()
assert 'Symptom still present' in output
assert 'Startup failed' not in output.split('Private save preview')[-1]
assert len(list(home.rglob('*.json'))) == 4
"#,
    );
}

#[test]
fn declined_or_failed_saves_keep_the_conversation_in_memory() {
    sessions(
        r#"
assert 'Nothing saved' in run([], 'save\nn\nq\n')
assert not list(home.iterdir())
env['HOME'] = '/proc/self'
output = run([], 'save\ny\nb\nq\n')
assert 'Cannot save' in output and 'Continue in memory' in output
assert 'Local guide v1: Black screen' in output
"#,
    );
}

#[test]
fn do_not_resume_checks_on_a_different_machine() {
    sessions(
        r#"
import json
run([], 'save\ny\nq\n')
path, = home.rglob('*.json')
record = json.loads(path.read_text())
record['machine'] = '0' * 32
path.write_text(json.dumps(record))
assert 'another system' in run(['resume'], 'y\nq\n')
"#,
    );
}
