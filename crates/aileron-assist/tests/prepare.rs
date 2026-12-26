use std::process::Command;

#[test]
fn reports_fedora_recovery_options_without_unapproved_boot_reads() {
    for (fixture, expected) in [
        ("ready", "Earlier kernel package: 6.9"),
        ("atomic", "Rollback deployment: 44.1"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
            .arg("prepare")
            .env_clear()
            .env("AILERON_RUNTIME_DIR", "/nonexistent")
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
            .env("FIXTURE", fixture)
            .env("READS", "/dev/null")
            .output()
            .unwrap();
        let report = String::from_utf8(output.stdout).unwrap();
        for finding in [
            expected,
            "journalctl",
            "systemctl available",
            "No full local filesystems",
        ] {
            assert!(report.contains(finding), "{finding}: {report}");
        }
        assert!(!report.contains("Journal retains"));
    }
}

#[test]
fn json_preserves_doctor_failure_and_skips_retention_and_unrelated_deployments() {
    let dir = std::env::temp_dir().join(format!("assist-doctor-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let doctor = dir.join("aileronctl");
    std::fs::write(&doctor, "#!/bin/sh\necho 'Portal missing'\nexit 1\n").unwrap();
    std::fs::set_permissions(&doctor, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
        .args(["prepare", "--json", "--no-ai"])
        .env_clear()
        .env("AILERON_RUNTIME_DIR", "/nonexistent")
        .env(
            "PATH",
            format!("{}:{}/tests/bin", dir.display(), env!("CARGO_MANIFEST_DIR")),
        )
        .env("FIXTURE", "unrelated")
        .env("READS", dir.join("reads"))
        .output()
        .unwrap();
    let reads = std::fs::read_to_string(dir.join("reads")).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(!reads.contains("--list-boots"));
    assert_eq!(output.status.code(), Some(1));
    let data: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        data["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["needs_attention"] == true)
    );
    assert!(!data.to_string().contains("Rollback deployment"));
    assert!(
        data["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "aileron"
                && c["outcome"] == "failure"
                && c["findings"].to_string().contains("Portal missing"))
    );
}

#[test]
fn missing_services_and_tools_leave_recovery_unverified() {
    let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
        .arg("prepare")
        .env_clear()
        .env("AILERON_RUNTIME_DIR", "/nonexistent")
        .env("PATH", "/nonexistent")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "journalctl",
        "systemctl",
        "df",
        "kernel",
        "aileronctl doctor",
        "permission unknown",
        "CPU inference not tested",
        "--test-cpu",
    ] {
        assert!(report.contains(expected), "{expected}: {report}");
    }
}
