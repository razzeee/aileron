use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

struct State(PathBuf);

impl State {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "assist-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, action: &str, fixture: &str, status: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
            .args(["baseline", action])
            .env_clear()
            .env("XDG_STATE_HOME", &self.0)
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
            .env("FIXTURE", fixture)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
    }

    fn file(&self) -> PathBuf {
        self.0.join("aileron-assist/baseline")
    }
}

impl Drop for State {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn compare_and_remove_private_snapshot() {
    let state = State::new();
    state.run("save", "healthy", 0);
    let mode = fs::metadata(state.file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let report = state.run("compare", "desktop", 0);
    assert!(report.contains("Unchanged: kernel"));
    assert!(report.contains("Changed: failed system units: 0 to 2"));
    state.run("remove", "", 0);
    assert!(!state.file().exists());
    assert!(state.run("compare", "", 3).contains("No saved baseline"));
}

#[test]
fn refuse_non_private_or_redirected_baseline() {
    let state = State::new();
    state.run("save", "healthy", 0);
    fs::set_permissions(state.file(), fs::Permissions::from_mode(0o644)).unwrap();
    state.run("compare", "healthy", 3);
    let other = state.0.join("other");
    fs::rename(state.file(), &other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(other, state.file()).unwrap();
    state.run("compare", "healthy", 3);
}

#[test]
fn failed_write_preserves_previous_snapshot() {
    let state = State::new();
    state.run("save", "healthy", 0);
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            "trap '' XFSZ && ulimit -f 0 && exec \"$0\" baseline save",
            env!("CARGO_BIN_EXE_aileron-assist"),
        ])
        .env_clear()
        .env("XDG_STATE_HOME", &state.0)
        .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin"))
        .env("FIXTURE", "desktop")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        state
            .run("compare", "healthy", 0)
            .contains("Unchanged: failed system units: 0")
    );
}

#[test]
fn reject_foreign_and_corrupt_snapshots_before_comparing() {
    let state = State::new();
    state.run("save", "healthy", 0);
    let record = fs::read_to_string(state.file()).unwrap();
    let (_, facts) = record.split_once('\n').unwrap();
    fs::write(
        state.file(),
        format!("0123456789abcdef0123456789abcdef\n{facts}"),
    )
    .unwrap();
    let report = state.run("compare", "denied", 3);
    assert!(report.contains("Target mismatch"));
    assert!(!report.contains("kernel"));
    assert!(!report.contains("Unavailable"));

    fs::write(state.file(), record.replace("\n0\n", "\n\x1b[31m\n")).unwrap();
    let report = state.run("compare", "healthy", 3);
    assert!(report.contains("Corrupt baseline"));
    assert!(!report.contains('\x1b'));
}

#[test]
fn incomplete_service_check_does_not_replace_baseline_or_claim_health() {
    let state = State::new();
    state.run("save", "healthy", 0);
    state.run("save", "denied", 3);
    let report = state.run("compare", "denied", 3);
    assert!(report.contains("Unchanged: kernel"));
    assert!(report.contains("Unavailable: failed system units"));
    assert!(!report.contains('\x1b'));
    assert!(
        state
            .run("compare", "healthy", 0)
            .contains("Unchanged: failed system units: 0")
    );
}
