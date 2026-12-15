use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;

use serde_json::{Value, json};

#[test]
fn export_manifest_prints_only_the_manifest_and_fails_cleanly() {
    let runtime = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let manifest = json!({"profile_id": "example", "runtime_id": "llama-cpp"});
    let success = json!({"parameters": {"manifest": manifest.to_string()}});
    let failure = json!({
        "error": "aileron.Models.InstallFailed",
        "parameters": {"profile_id": "example", "reason": "Missing artifact size"}
    });
    let server = std::thread::spawn(move || {
        for reply in [success, failure] {
            let (mut socket, _) = listener.accept().unwrap();
            let frame = BufReader::new(&socket).split(0).next().unwrap().unwrap();
            let request: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(request["method"], "aileron.Models.ExportManifest");
            assert_eq!(request["parameters"], json!({"profile_id": "example"}));
            write!(socket, "{reply}\0").unwrap();
        }
    });
    let export = || {
        Command::new(env!("CARGO_BIN_EXE_aileronctl"))
            .args(["export-manifest", "example"])
            .env("AILERON_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap()
    };
    let output = export();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        manifest
    );
    let output = export();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Missing artifact size"));
    server.join().unwrap();
}
