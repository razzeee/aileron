use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn disabled_ai_never_offers_to_send_evidence() {
    let output = conversation(&["--no-ai", "black screen"], "ask Why?\ny\n2\nq\n");
    assert!(output.contains("AI disabled"));
    assert!(!output.contains("Model input") && !output.contains("Answer incomplete"));
    assert!(output.contains("Observed: systemd reports that dbus.service failed."));
}

#[test]
fn review_redacted_evidence_before_asking_and_keep_investigating_offline() {
    let output = conversation(&["black screen"], "log\ny\nask Why?\ny\n2\nq\n");
    let preview = output.split_once("Model input").unwrap().1;
    assert!(preview.contains("Last 20 visible"));
    assert!(preview.contains("Permission denied") && preview.contains("[redacted]"));
    assert!(!preview.contains("secret123") && !preview.contains('\x1b'));
    let after = preview.split_once("Answer incomplete").unwrap().1;
    assert!(after.contains("Observed: systemd reports that dbus.service failed."));
}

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
    session(args, replies, "desktop", i32::from(args != ["export"]))
}

fn session(args: &[&str], replies: &str, fixture: &str, status: i32) -> String {
    let result = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import os, subprocess, sys, tempfile
master, slave = os.openpty()
with tempfile.TemporaryDirectory() as directory:
    reads = directory + '/reads'
    env = dict(PATH=sys.argv[1], FIXTURE=sys.argv[3], READS=reads)
    with subprocess.Popen(sys.argv[5:], stdin=slave, stdout=slave, env=env) as child:
        os.write(master, sys.argv[2].encode())
        try:
            assert child.wait(timeout=5) == int(sys.argv[4])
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
        .arg(fixture)
        .arg(status.to_string())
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
fn json_skips_historical_journal_without_claiming_the_live_boot() {
    let output = assist()
        .args(["check", "boot", "--previous", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["boot_id"].is_null());
    assert_eq!(report["checks"][0]["outcome"], "skipped");
}

#[test]
fn graphics_compares_the_selected_boot_with_the_last_working_driver() {
    let output = session(
        &["check", "graphics"],
        "y\n0\n-3\ny\n",
        "graphics-missing",
        1,
    );
    for evidence in [
        "Linux version 6.12",
        "Linux version 6.13",
        "Initialized nvidia-drm",
        "Started gdm.service",
        "Module nvidia not found",
        "Missing graphics module",
        "modinfo",
    ] {
        assert!(output.contains(evidence), "{output}");
    }
    assert!(!output.contains("--boot=cccc"));
}

#[test]
fn graphics_reports_a_rejected_module_key() {
    let output = session(
        &["check", "graphics"],
        "y\n0\n\ny\n",
        "graphics-rejected",
        1,
    );
    assert!(output.contains("Signature rejection"), "{output}");
    assert!(output.contains("modinfo -F signer"));
    assert!(!output.contains("Missing graphics module"));
}

#[test]
fn graphics_orders_driver_initialization_and_display_manager_failure() {
    let output = session(
        &["check", "graphics"],
        "y\n0\n-3\ny\n",
        "graphics-desktop",
        1,
    );
    assert!(
        output.contains("Display manager failed after graphics driver initialization"),
        "{output}"
    );
    assert!(output.contains("journalctl -b dddddddddddddddddddddddddddddddd -u gdm.service"));
}

#[test]
fn graphics_does_not_blame_a_newer_kernel() {
    let output = session(
        &["check", "graphics"],
        "y\n0\n-3\ny\n",
        "graphics-incomplete",
        3,
    );
    assert!(output.contains("Linux version 6.13"));
    assert!(output.contains("Cannot distinguish"), "{output}");
    assert!(!output.contains("Missing graphics module"));
    let started = session(
        &["check", "graphics"],
        "y\n0\n-3\ny\n",
        "graphics-started",
        0,
    );
    assert!(started.contains("Started gdm.service"));
}

#[test]
fn interactive_all_offers_each_journal_scope_independently() {
    let args = ["check", "all", "--no-ai"];
    let declined = session(&args, "n\nn\n", "healthy", 3);
    assert_eq!(declined.matches("Declined. No journal read.").count(), 2);
    assert!(!declined.contains("READ "));
    let graphics = session(&args, "n\ny\n0\n\ny\n", "graphics-started", 3);
    assert!(graphics.contains("Started gdm.service"), "{graphics}");
    let boot = session(&args, "y\n-1\n\ny\nn\n", "healthy", 1);
    assert!(
        boot.contains("driver error") && !boot.contains("UNIT=gdm.service"),
        "{boot}"
    );
    let json = session(&["check", "all", "--json", "--no-ai"], "", "healthy", 3);
    assert!(serde_json::from_str::<serde_json::Value>(&json).is_ok());
}

#[test]
fn graphics_requires_approval_before_reading_the_journal() {
    let declined = session(&["check", "graphics"], "n\n", "graphics-missing", 3);
    assert!(!declined.contains("READ "));
    let output = session(
        &["check", "graphics", "--json", "--no-ai"],
        "",
        "graphics-missing",
        3,
    );
    let report: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(report["checks"][0]["outcome"], "skipped");
    assert!(report["boot_id"].is_null());
}

#[test]
fn previous_deployment_does_not_identify_a_boot_without_root_evidence() {
    let output = session(&["check", "boot"], "y\n-1\ny\n", "deployments", 3);
    assert!(output.contains("Affected deployment: 44.2"), "{output}");
    assert!(output.contains("Working deployment: unknown"));
    assert!(!output.contains("Working deployment: 44.1"));
    assert!(output.contains("driver error"));
}

#[test]
fn match_the_working_boot_to_its_recorded_ostree_root() {
    let output = session(&["check", "boot"], "y\n-3\ny\n", "deployments", 0);
    assert!(output.contains("Previous: 44.1"));
    assert!(output.contains("Working deployment: 44.1"), "{output}");
    assert!(output.contains("boot menu"));
    assert!(output.contains("rpm-ostree status"));
    let declined = session(&["check", "boot"], "y\n-3\nn\n", "deployments", 3);
    assert!(!declined.contains("RPM "));
    assert!(!declined.contains("--boot="));
    let guided = session(
        &["black screen"],
        "boot\ny\n0\n-3\ny\nq\n",
        "deployments",
        3,
    );
    assert!(guided.contains("Working deployment: 44.1"), "{guided}");
}

#[test]
fn pending_update_is_neither_booted_nor_a_rollback_candidate() {
    let output = session(&["check", "boot"], "y\n\ny\n", "pending", 0);
    assert!(output.contains("Pending: 44.3"), "{output}");
    assert!(output.contains("Booted: 44.2"));
    assert!(output.contains("No previous deployment"));
    assert!(!output.contains("boot menu"));
    assert!(output.contains("firmware error"));
}

#[test]
fn boot_history_requires_approval() {
    let output = session(&["check", "boot"], "n\n", "healthy", 3);
    assert!(output.contains("Declined"));
    assert!(!output.contains("READ "));
    assert!(output.contains("check services"));
    let result = assist()
        .args(["check", "boot", "--previous"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(!String::from_utf8_lossy(&result.stdout).contains("[y/N]"));
}

#[test]
fn select_dates_before_allowing_entries() {
    let output = session(
        &[
            "check",
            "boot",
            "--boot",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ],
        "y\n-3\nn\n",
        "healthy",
        3,
    );
    assert!(output.find("2026-12-02").unwrap() < output.find("worked").unwrap());
    assert!(output.contains("Affected: -2 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    assert!(output.contains("Working: -3 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert_eq!(output.matches("READ ").count(), 1);
    assert!(output.contains("Declined"));
}

#[test]
fn package_history_is_skipped_in_json() {
    let output = assist()
        .args(["check", "boot", "--full", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "packages" && check["outcome"] == "skipped")
    );
}

#[test]
fn package_history_compares_selected_boots_only_with_approval() {
    let args = ["check", "boot", "--previous", "--full"];
    let declined = session(&args, "y\n-3\ny\nn\n", "healthy", 1);
    assert!(!declined.contains("READ dnf5"));
    let output = session(&args, "y\n-3\ny\ny\n", "healthy", 1);
    assert!(output.contains("Upgrade gdm-49-2.fc45.x86_64"), "{output}");
    assert!(output.contains("Replaced gdm-49-1.fc45.x86_64"));
    assert!(output.contains("name matches failed gdm.service"));
    assert!(output.contains("Install game-1-1.noarch\r\n"));
    assert!(output.contains("2026-12-02 22:20:10 UTC"));
    assert!(output.contains("Timing alone cannot prove"));
    for absent in ["old-1", "later-1", "private argument"] {
        assert!(!output.contains(absent), "{output}");
    }
    let guided = conversation(&["black screen"], "boot --full\ny\n-1\n-3\ny\ny\nq\n");
    assert!(guided.contains("Upgrade gdm-49-2.fc45.x86_64"));
}

#[test]
fn package_history_reports_gaps_without_claiming_an_update_completed() {
    let args = ["check", "boot", "--full"];
    let unsupported = session(&args, "y\n-3\ny\ny\n", "unsupported", 3);
    assert!(unsupported.contains("traditional Fedora"));
    assert!(!unsupported.contains("READ dnf5"));
    let missing = session(&args, "y\n-3\ny\ny\n", "unavailable", 3);
    assert!(missing.contains("DNF5 history unavailable"));
    let incomplete = session(&args, "y\n-3\ny\ny\n", "incomplete", 3);
    assert!(incomplete.contains("clock"));
    assert!(incomplete.contains("Started"));
    assert!(incomplete.contains("completion unknown"));
    assert!(incomplete.contains("kernel-7-1.fc45.x86_64"));
}

#[test]
fn compare_previous_failure_with_the_working_boot_despite_healthy_live_services() {
    let output = session(&["check", "boot", "--previous"], "y\n-3\ny\n", "healthy", 1);
    let reads: Vec<_> = output.lines().filter(|l| l.starts_with("READ ")).collect();
    assert_eq!(reads.len(), 3);
    assert!(reads[1].contains("--boot=cccccccccccccccccccccccccccccccc"));
    assert!(reads[2].contains("--boot=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(reads.iter().all(|l| l.contains("--lines=20")));
    assert!(output.contains("driver error"));
    assert!(output.contains("unrelated error"));
    assert!(output.contains("Failure seen only in the affected excerpt: gdm.service"));
    assert!(output.contains("cause"));
}

#[test]
fn incomplete_history_does_not_hide_failures_or_imply_success() {
    let output = session(&["check", "boot"], "y\n-2\ny\nn\n", "healthy", 3);
    assert!(output.contains("protected"), "{output}");
    assert!(output.contains("Declined"));
    assert_eq!(output.matches("READ ").count(), 3);
    assert!(output.contains("firmware error"));
    assert!(output.contains("Permission denied"));
    assert!(output.contains("check services"));
    let output = session(
        &["check", "boot", "--previous"],
        "y\n-2\ny\nn\n",
        "healthy",
        1,
    );
    assert!(output.contains("gdm.service"));
    assert!(output.contains("Permission denied"));
    assert!(!output.contains("only in the affected"));
    let missing = session(&["check", "boot", "--previous"], "y\n", "volatile", 3);
    assert!(missing.contains("persistent"));
    assert_eq!(missing.matches("READ ").count(), 1);
}

#[test]
fn capped_journal_warns_about_missing_earlier_failures() {
    let output = session(&["check", "boot"], "y\n\ny\n", "partial", 3);
    assert!(output.contains("20-entry limit"));
    assert!(output.contains("check services"));
}

#[test]
fn guided_comparison_can_skip_consecutive_failed_boots() {
    let output = conversation(&["black screen"], "boot\ny\n-2\n-3\ny\nq\n");
    assert!(output.contains("Failed again"), "{output}");
    assert!(output.contains("unrelated error"));
    assert!(!output.contains("--boot=cccccccccccccccccccccccccccccccc"));
}

#[test]
fn restricted_history_requires_a_known_boot_for_authorization() {
    let id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let output = session(&["check", "boot", "--boot", id], "y\ny\nn\n", "denied", 3);
    assert!(output.contains(id), "{output}");
    assert!(output.contains("Request system authorization"));
    assert!(output.contains("Declined"));
    let output = session(&["check", "boot", "--previous"], "y\n", "denied", 3);
    assert!(!output.contains("Request system authorization"));
}

#[test]
fn protected_access_is_never_remembered() {
    let output = session(&[], "log\ny\nn\nlog\nn\ns\nq\n", "denied", 3);
    assert_eq!(output.matches("READ ").count(), 2, "{output}");
    assert_eq!(
        output.matches("Request system authorization").count(),
        2,
        "{output}"
    );
    assert_eq!(
        output
            .matches("Allow this read for this investigation")
            .count(),
        1
    );
    assert!(output.contains("Local guide v1: Startup stalled"));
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
