use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};

use serde_json::{Value, json};

const APP: &str = "org.aileron.StackTest";
const CAPABILITY: &str = "language.generate";

#[test]
fn reports_a_visible_change_that_might_not_survive_restart() {
    let (output, _) = permissions(
        &["revoke", APP, CAPABILITY],
        json!({
            "error": "aileron.Permissions.UpdateFailed",
            "parameters": {"reason": "sync failed", "applied": true}
        }),
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("sync failed") && error.contains("restart"));
}

#[test]
fn list_identifies_each_saved_decision() {
    let (output, request) = permissions(
        &["list"],
        json!({"parameters": {"permissions": [
            {"app_id": APP, "capability": CAPABILITY, "allowed": false},
            {"app_id": APP, "capability": "language.embed", "allowed": true}
        ]}}),
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(request["method"], "aileron.Permissions.ListAppPermissions");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("org.aileron.StackTest language.generate denied"));
    assert!(text.contains("org.aileron.StackTest language.embed allowed"));
}

fn permissions(args: &[&str], reply: Value) -> (Output, Value) {
    let runtime = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let frame = BufReader::new(&socket).split(0).next().unwrap().unwrap();
        write!(socket, "{reply}\0").unwrap();
        serde_json::from_slice(&frame).unwrap()
    });
    let output = Command::new(env!("CARGO_BIN_EXE_aileronctl"))
        .arg("permissions")
        .args(args)
        .env("AILERON_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(2), "{output:?}");
    (output, server.join().unwrap())
}

#[test]
fn inspecting_first_use_leaves_consent_unset() {
    let (output, request) = permissions(&["show", APP, CAPABILITY], json!({"parameters": {}}));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(request["method"], "aileron.Permissions.GetAppPermission");
    assert_eq!(
        request["parameters"],
        json!({"app_id": APP, "capability": CAPABILITY})
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("unset"));
    assert!(text.contains(&format!("aileronctl permissions grant {APP} {CAPABILITY}")));
}

#[test]
fn explicit_decisions_replace_saved_access_for_one_capability() {
    for (action, allowed, state) in [("grant", true, "allowed"), ("revoke", false, "denied")] {
        let (output, request) = permissions(&[action, APP, CAPABILITY], json!({"parameters": {}}));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(request["method"], "aileron.Permissions.SetAppPermission");
        assert_eq!(
            request["parameters"],
            json!({
                "app_id": APP, "capability": CAPABILITY, "allowed": allowed, "only_if_unset": false
            })
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("{APP} {CAPABILITY} {state}")
        );
    }
}
