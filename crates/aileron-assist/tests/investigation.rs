use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn export_can_hide_unit_names_and_retry_after_failed_writes() {
    let dir = std::env::temp_dir().join(format!("assist-retry-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let existing = dir.join("existing");
    fs::write(&existing, "original").unwrap();
    let output = conversation(
        &[],
        &format!(
            "export\n{}\ny\nexport\n{}/missing/file\ny\nexport\nhide\n{}/report\ny\nq\n",
            existing.display(),
            dir.display(),
            dir.display()
        ),
    );
    assert_eq!(
        output.matches("Cannot export report").count(),
        2,
        "{output}"
    );
    assert_eq!(fs::read_to_string(existing).unwrap(), "original");
    let report = fs::read_to_string(dir.join("report")).unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(!report.contains("gdm.service"));
    assert!(report.contains("[2] may have blocked [1]"));
}

#[test]
fn active_export_requires_separate_approval_for_sanitized_excerpts() {
    let path = std::env::temp_dir().join(format!("assist-active-{}", std::process::id()));
    for (answer, included) in [("n", false), ("y", true)] {
        let output = conversation(
            &["black screen"],
            &format!("log\ny\nexport\n{answer}\n{}\ny\nq\n", path.display()),
        );
        assert_eq!(output.matches("READ ").count(), 1);
        let report = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(
            report.contains("[J1:2] [1] [redacted] Permission denied"),
            included,
            "{report}"
        );
        for secret in [
            "alice",
            "laptop",
            "secret123",
            "abcdef",
            "192.0.2.1",
            "/home",
            "\x1b",
        ] {
            assert!(!report.contains(secret), "{report}");
        }
    }
}

#[test]
fn export_writes_only_the_confirmed_preview() {
    let path = std::env::temp_dir().join(format!("assist-report-{}", std::process::id()));
    let destination = path.display();
    let cancelled = conversation(&["export"], &format!("{destination}\nn\n"));
    assert!(!path.exists());
    assert!(cancelled.contains("Cancelled"), "{cancelled}");

    let output = conversation(&["export"], &format!("{destination}\ny\n"));
    let report = fs::read_to_string(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::remove_file(path).unwrap();
    assert!(output.replace("\r\n", "\n").contains(&report));
    assert!(report.contains("[1] gdm.service failed"));
    assert!(report.contains("[2] may have blocked [1]"));
    for heading in [
        "Observed facts",
        "Approved excerpts",
        "Hypotheses",
        "Skipped checks",
        "Open questions",
    ] {
        assert!(report.contains(heading), "{report}");
    }
    assert!(!output.contains("READ "));
}

fn conversation(args: &[&str], replies: &str) -> String {
    let result = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import os, subprocess, sys, tempfile
master, slave = os.openpty()
with tempfile.TemporaryDirectory() as directory:
    reads = directory + '/reads'
    env = dict(PATH=sys.argv[1], FIXTURE='desktop', READS=reads)
    with subprocess.Popen(sys.argv[3:], stdin=slave, stdout=slave, env=env) as child:
        os.write(master, sys.argv[2].encode())
        try:
            assert child.wait(timeout=5) == (0 if sys.argv[4:] == ['export'] else 1)
        finally:
            child.kill()
    os.close(slave)
    while True:
        try:
            data = os.read(master, 8192)
        except OSError:
            break
        if not data:
            break
        sys.stdout.buffer.write(data)
    if os.path.exists(reads):
        print('\n' + open(reads).read())
"#,
        )
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .arg(replies)
        .arg(env!("CARGO_BIN_EXE_aileron-assist"))
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn json_never_starts_a_conversation_on_a_terminal() {
    let output = conversation(&["--json", "--full"], "");
    let report: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(report["checks"][0]["outcome"], "failure");
}

#[test]
fn journal_approval_is_limited_to_the_selected_scope_and_conversation() {
    let output = conversation(&["black screen"], "log\ny\nlog\ns\nlog\nn\n2\nlog\ny\nq\n");
    assert_eq!(output.matches("[y/N]").count(), 3, "{output}");
    assert!(output.contains("local system"));
    assert!(output.contains("current boot"));
    assert!(output.contains("Declined"));
    let reads: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("READ "))
        .collect();
    assert_eq!(reads.len(), 3, "{output}");
    assert!(reads[0].contains("--unit=gdm.service"));
    assert_eq!(reads[0], reads[1]);
    assert!(reads[2].contains("--unit=dbus.service"));
    assert!(output.contains("Startup failed"));
    assert!(!output.contains('\x1b'));

    let refused = conversation(&["black screen"], "log\nn\ns\nq\n");
    assert!(refused.contains("[y/N]"));
    assert!(!refused.contains("READ "));
    assert!(refused.contains("Local guide v1: Startup stalled"));
}

#[test]
fn investigate_a_finding_then_describe_a_symptom_offline() {
    let output = conversation(&[], "1\nblack screen\nq\n");
    assert!(output.contains("1. gdm.service"), "{output}");
    assert!(output.contains("Black screen"));
    assert!(output.contains("gdm.service needs dbus.service"));
    assert!(output.contains("graphical login"));
    assert_eq!(output.matches("Local guide v1").count(), 2);
}

fn assist() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aileron-assist"));
    command
        .env_clear()
        .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .env("FIXTURE", "desktop");
    command
}

#[test]
fn exact_commands_win_unless_escaped() {
    assert_eq!(
        assist().arg("check").output().unwrap().status.code(),
        Some(2)
    );
    for question in [vec!["--", "check"], vec!["check my black screen"]] {
        let result = assist().args(question).output().unwrap();
        let output = String::from_utf8(result.stdout).unwrap();
        assert!(output.contains("Local guide v1"), "{output}");
        assert!(output.contains("Unknown:"));
        assert!(output.contains("Next:"));
        assert!(!output.contains("[y/N]"));
    }
}
