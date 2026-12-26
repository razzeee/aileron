use std::process::Command;

fn assess(fixture: &str, status: i32, verify: impl Fn(&str)) {
    for args in [vec!["check", "storage"], vec![]] {
        let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
            .args(args)
            .env_clear()
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
            .env("FIXTURE", fixture)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        verify(&String::from_utf8(output.stdout).unwrap());
    }
}

#[test]
fn healthy_storage_reports_coverage() {
    assess("healthy", 0, |report| {
        assert!(report.contains("No full local filesystems or failed mount units"));
    });
}

#[test]
fn incomplete_observations_cannot_establish_healthy_storage() {
    for (fixture, reason) in [
        ("unreadable", "Permission denied"),
        ("malformed", "df"),
        ("denied", "Permission denied"),
    ] {
        assess(fixture, 3, |report| {
            assert!(report.contains(reason));
            assert!(!report.contains("No full"));
            assert!(!report.contains('\x1b'));
        });
    }
}

#[test]
fn missing_required_mount_identifies_dependent_service() {
    assess("mount", 1, |report| {
        assert!(report.contains("Mount failed: /srv/data (srv-data.mount)"));
        assert!(report.contains("backup.service"));
        assert!(report.contains("systemctl"));
        assert!(!report.contains("Full filesystem"));
    });
}

#[test]
fn full_partition_only_implicates_writers_on_that_mount() {
    assess("full", 1, |report| {
        assert!(report.contains("/var: 0 bytes available"));
        assert!(report.contains("df -h"));
        assert!(!report.contains("Possible cause for gdm.service"));
    });
}
