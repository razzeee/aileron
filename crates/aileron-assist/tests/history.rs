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
        try:
            status = child.wait(timeout=5)
        finally:
            child.kill()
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
fn selected_history_survives_save_export_and_verification() {
    sessions(
        r#"
import json
dest = home / 'report'
output = run([], f'boot\ny\n-1\n-3\ny\nask What changed?\nn\nsave\ny\ny\nexport\ny\n{dest}\ny\nq\n')
preview = output.split('Model input')[1].split('Enter a number')[0]
assert 'c'*32 in preview and 'a'*32 in preview and 'Affected journal failure: gdm.service' in preview
path, = home.rglob('*.json')
saved = json.loads(path.read_text())['snapshots'][0]
assert saved['boot'] == 'c'*32 and saved['comparison']['working'] == 'a'*32, output
for data in [path.read_text(), dest.read_text()]:
    assert 'driver error' in data and '2026-12-03' in data and '2026-12-01' in data, data
    assert not any(token in data for token in ['hunter2', 'alice', 'ghp_'])
assert 'affected' in dest.read_text().lower() and 'storage' in dest.read_text()
assert 'c'*32 not in dest.read_text() and 'a'*32 not in dest.read_text()
env['FIXTURE'] = 'healthy'
output = run(['resume'], f'y\ny\ny\ny\nexport\nn\ny\n{home}/verified\ny\nq\n')
assert 'driver error' in output.split('New observations')[0]
assert 'driver error' in (home / 'verified').read_text()
assert '--boot=' + 'c'*32 in reads.read_text().splitlines()[-1], output
assert 'No longer listed as failed: gdm.service' in output and 'No longer listed as failed: dbus' not in output
assert 'Using a workaround' in (home / 'verified').read_text()
"#,
    );
}

#[test]
fn declining_selected_boot_excerpts_keeps_only_the_summary() {
    sessions(
        r#"
dest = home / 'report'
run([], f'boot\ny\n-1\n-3\ny\nsave\nn\ny\nexport\nn\n{dest}\ny\nq\n')
path, = home.rglob('*.json')
for data in [path.read_text(), dest.read_text()]:
    assert 'Affected boot' in data and 'driver error' not in data and 'hunter2' not in data
"#,
    );
}

#[test]
fn recovery_compares_space_on_the_same_mount_and_reports_missing_samples() {
    sessions(
        r#"
env['FIXTURE'] = 'full'
run([], 'save\ny\nq\n')
path, = home.rglob('*.json')
assert '/var' in path.read_text() and '0 bytes available' in path.read_text()
for fixture, expected in [('healthy','unknown'),('recovered','8192 bytes available'),('full','still full')]:
    env['FIXTURE'] = fixture
    dest = home / fixture
    output = run(['resume'], f'unsure\nunsure\nn\nexport\n{dest}\ny\nq\n')
    for data in [output, dest.read_text()]:
        assert '/var' in data and '0 bytes available' in data and expected in data, data
    if fixture == 'recovered':
        assert 'improved' in dest.read_text()
for data in [path.read_text(), (home / 'full').read_text()]:
    assert 'alice' not in data and 'ghp_' not in data
"#,
    );
}

#[test]
fn failed_mount_recovery_requires_a_current_mount_observation() {
    sessions(
        r#"
env['FIXTURE'] = 'mount'
run([], 'save\ny\nq\n')
for fixture, expected in [('healthy','unknown'),('recovered','4096 bytes available')]:
    env['FIXTURE'] = fixture
    dest = home / fixture
    run(['resume'], f'y\nn\nn\nexport\n{dest}\ny\nq\n')
    assert '/srv/data' in dest.read_text() and expected in dest.read_text(), dest.read_text()
"#,
    );
}

#[test]
fn private_unit_cannot_be_saved_or_widened_to_system_errors() {
    sessions(
        r#"
env['FIXTURE'] = 'private'
run([], '1\nlog\ny\nsave\ny\ny\nq\n')
path, = home.rglob('*.json')
assert 'ghp_' not in path.read_text()
output = run(['resume'], 'n\nn\ny\nq\n')
assert len(reads.read_text().splitlines()) == 1, output
"#,
    );
}

#[test]
fn restored_desktop_records_the_workaround_and_compares_the_affected_boot() {
    sessions(
        r#"
import json
run([], '1\nsave\ny\nq\n')
path, = home.rglob('*.json')
record = json.loads(path.read_text())
record['snapshots'][0]['boot'] = 'cccccccc-cccc-cccc-cccc-cccccccccccc'
path.write_text(json.dumps(record))
env['FIXTURE'] = 'healthy'
output = run(['resume'], 'y\ny\nn\nsave\ny\nq\n')
assert 'Boot changed' in output, output
assert 'No longer listed as failed: gdm.service' in output
assert 'does not prove the cause' in output
assert not reads.exists()
saved, = set(home.rglob('*.json')) - {path}
before, after = json.loads(saved.read_text())['snapshots']
assert before == record['snapshots'][0]
assert 'Symptom cleared.' in after['findings']
assert 'Using a workaround.' in after['findings']
assert 'No longer listed as failed: gdm.service' in after['findings']
"#,
    );
}

#[test]
fn persistent_symptom_checks_the_saved_boot_even_after_several_reboots() {
    sessions(
        r#"
import json
run([], '1\nsave\ny\nq\n')
path, = home.rglob('*.json')
record = json.loads(path.read_text())
record['snapshots'][0]['boot'] = 'b' * 32
path.write_text(json.dumps(record))
output = run(['resume'], 'n\nn\ny\ny\nq\n')
assert 'Still failed: gdm.service' in output and 'Symptom still present' in output
assert 'Affected boot journal' in output and 'Failed again' in output, output
current, listing, previous = reads.read_text().splitlines()
assert '--boot=0' in current and '--unit=gdm.service' in current
assert '--list-boots' in listing
assert '--boot=' + 'b' * 32 in previous and '_SYSTEMD_UNIT=gdm.service' in previous
"#,
    );
}

#[test]
fn missing_earlier_evidence_leaves_the_comparison_open() {
    sessions(
        r#"
import json
run([], 'save\ny\nq\n')
path, = home.rglob('*.json')
record = json.loads(path.read_text())
record['snapshots'][0].update(boot='e' * 32, findings=['System services unavailable.'], failed_units=[], services_complete=False)
path.write_text(json.dumps(record))
env['FIXTURE'] = 'healthy'
output = run(['resume'], 'unsure\nunsure\ny\ny\nq\n')
assert 'Earlier service state unknown' in output, output
assert 'Journal comparison incomplete' in output
assert 'Symptom status unknown' in output
assert len(reads.read_text().splitlines()) == 2
"#,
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
output = run(['resume'], 'y\nunsure\nn\nq\n')
assert 'No reboot' in output, output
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
output = run(['resume'], '2\nn\nn\nn\nlog\ny\nsave\nn\ny\nq\n')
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
