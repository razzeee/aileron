use std::process::{Command, Output};

fn run(args: &[&str], fixture: &str, status: i32) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
        .args(args)
        .env_clear()
        .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .env("FIXTURE", fixture)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(status), "{output:?}");
    output
}

#[test]
fn named_storage_check_and_combined_reports_include_mount_evidence() {
    for args in [
        &["--json"][..],
        &["check", "all", "--json"],
        &["check", "storage", "--json"],
    ] {
        let output = run(args, "mount", 1);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap();
        let storage = checks.iter().find(|c| c["name"] == "storage").unwrap();
        assert_eq!(storage["outcome"], "failure");
        assert_eq!(
            storage["findings"][0],
            "Mount failed: /srv/data (srv-data.mount)"
        );
    }
}

#[test]
fn full_assessment_skips_unauthorized_service_logs() {
    let output = run(&["--full", "--json"], "desktop", 1);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let logs = &report["checks"][2];
    assert_eq!(logs["name"], "service-journal");
    assert_eq!(logs["outcome"], "skipped");
    assert!(logs["gaps"][0].as_str().unwrap().contains("authorization"));
    assert!(output.stderr.is_empty());
}

#[test]
fn all_reports_missing_boot_and_graphics_coverage_during_startup() {
    let output = run(
        &["check", "all", "--full", "--json", "--no-ai"],
        "starting",
        3,
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["checks"][1]["outcome"], "warning");
    for name in ["boot", "graphics"] {
        assert!(
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name && c["outcome"] == "skipped")
        );
    }
    assert!(
        report["checks"][1]["findings"][0]
            .as_str()
            .unwrap()
            .contains("starting")
    );
}

#[test]
fn missing_optional_ai_does_not_change_health() {
    let output = run(&["--json"], "healthy", 0);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ai_availability"], "unavailable");
}

#[test]
fn unavailable_checks_explain_skips_and_preserve_known_failures() {
    for (fixture, status, reason) in [
        ("denied", 3, "Permission denied"),
        ("large", 1, "output limit"),
    ] {
        let output = run(&["check", "services", "--json"], fixture, status);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(reason));
        assert!(!stderr.contains('\x1b'));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let check = &report["checks"][0];
        assert!(check["gaps"][0].as_str().unwrap().contains(reason));
        if status == 1 {
            assert_eq!(check["outcome"], "failure");
            assert_eq!(check["findings"][0], "Failed: gdm.service");
        } else {
            assert_eq!(check["outcome"], "unavailable");
        }
    }
}

#[test]
fn invalid_usage_only_writes_to_stderr() {
    for args in [
        ["check", "--json"],
        ["--bogus", "--json"],
        ["check", "unknown"],
    ] {
        let output = run(&args, "healthy", 2);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.starts_with(b"Usage:"));
    }
}

#[test]
fn completed_checks_identify_the_evidence_without_ai() {
    for args in [
        &["--json", "--no-ai"][..],
        &["check", "services", "--json", "--no-ai"],
    ] {
        let output = run(args, "healthy", 0);
        assert!(output.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["target"], "local system");
        assert!(report.get("boot_id").is_some());
        assert_eq!(report["ai_availability"], "disabled");
        let services = &report["checks"][0];
        assert_eq!(services["name"], "services");
        assert_eq!(services["outcome"], "success");
        assert_eq!(
            services["evidence"][0],
            "systemctl --system list-units --failed"
        );
        assert_eq!(services["gaps"], serde_json::json!([]));
    }
}
