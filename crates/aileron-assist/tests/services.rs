use std::process::Command;

fn assess(fixture: &str, status: i32, verify: impl Fn(&str)) {
    for args in [vec![], vec!["check", "services"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
            .args(args)
            .env_clear()
            .env(
                "PATH",
                if fixture == "missing" {
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests")
                } else {
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin")
                },
            )
            .env("FIXTURE", fixture)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.contains("Target: local"));
        assert!(report.contains("Boot: "));
        verify(&report);
    }
}

#[test]
fn inaccessible_manager_explains_the_gap_without_terminal_codes() {
    assess("denied", 3, |report| {
        assert!(report.contains("Permission denied"));
        assert!(!report.contains('\x1b'));
        assert!(!report.contains("No failed"));
    });
}

#[test]
fn stalled_manager_times_out() {
    let start = std::time::Instant::now();
    assess("slow", 3, |report| assert!(report.contains("timed out")));
    assert!(start.elapsed().as_secs() < 8);
}

#[test]
fn excessive_dependency_output_preserves_known_failures() {
    assess("large", 1, |report| {
        assert!(report.contains("Failed: gdm.service"));
        assert!(report.contains("output limit"));
        assert!(report.len() < 1024);
    });
}

#[test]
fn missing_systemctl_reports_incomplete_coverage() {
    assess("missing", 3, |report| {
        assert!(report.contains("systemctl was not found"));
        assert!(!report.contains("No failed"));
    });
}

#[test]
fn no_failed_units() {
    assess("healthy", 0, |report| {
        assert!(report.contains("No failed system units"));
    });
}

#[test]
fn failed_display_manager_and_possible_dependency_cause() {
    assess("desktop", 1, |report| {
        assert!(report.contains("Failed: gdm.service"));
        assert!(report.contains("Failed: dbus.service"));
        assert!(report.contains("Requires: dbus.service sysinit.target"));
        assert!(report.contains("Possible cause for gdm.service: dbus.service"));
        assert!(!report.contains("Failed: sysinit.target"));
    });
}
