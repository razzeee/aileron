use std::process::Command;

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
            assert child.wait(timeout=5) == 1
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
