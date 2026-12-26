use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;

use serde_json::{Value, json};

#[test]
fn show_lists_only_compatible_installed_profiles_and_the_current_choice() {
    let runtime = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut frame = Vec::new();
        BufReader::new(&socket).read_until(0, &mut frame).unwrap();
        frame.pop();
        let request: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(request["method"], "aileron.Models.List");
        let profile = |id, source, task, assigned: &[&str]| {
            json!({
                "profile_id": id, "model_id": id, "runtime_id": "llama",
                "artifact_path": "/private", "runtime_images": [], "use_cases": [task],
                "assigned_use_cases": assigned, "size_bytes": 1, "installed_at": "",
                "source": source
            })
        };
        let reply = json!({"parameters": {"profiles": [
            profile("local", "user", "language.analyze", &[]),
            profile("packaged", "system", "language.analyze", &["language.analyze"]),
            profile("audio", "user", "speech.transcribe", &[])
        ]}});
        write!(socket, "{reply}\0").unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_aileronctl"))
        .args(["tasks", "show", "language.analyze"])
        .env("AILERON_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("language.analyze: packaged"));
    assert!(text.contains("local (user)"));
    assert!(text.contains("packaged (system)"));
    assert!(!text.contains("audio"));
    assert!(!text.contains("/private"));
}
