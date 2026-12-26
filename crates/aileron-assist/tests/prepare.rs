use std::process::Command;

#[test]
fn reports_retained_boot_and_fedora_recovery_options() {
    for (fixture, expected) in [
        ("ready", "Earlier kernel package: 6.9"),
        ("atomic", "Rollback deployment: 42"),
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
            "Journal retains",
            "systemctl available",
            "No full local filesystems",
        ] {
            assert!(report.contains(finding), "{finding}: {report}");
        }
    }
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
