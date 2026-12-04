use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

fn doctor(runtime: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_aileronctl"))
        .arg("doctor")
        .env("AILERON_RUNTIME_DIR", runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/missing-private-bus")
        .env("PATH", runtime)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains(runtime.to_str().unwrap()));
    assert!(!text.contains("private"));
    text
}

#[test]
fn missing_services_still_report_local_checks() {
    let runtime = tempfile::tempdir().unwrap();
    let report = doctor(runtime.path());
    assert!(report.contains("session bus unreachable"));
    assert!(report.contains("Access backend not checked"));
    assert!(report.contains("crun: missing"));
    assert!(report.contains("Daemon: unreachable"));
    assert!(report.contains("runtime availability not checked"));
}

#[test]
fn unresponsive_socket_is_not_reported_as_a_healthy_daemon() {
    let runtime = tempfile::tempdir().unwrap();
    let _listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let report = doctor(runtime.path());
    assert!(report.contains("socket connected but runtime manifest query failed"));
    assert!(!report.contains("Daemon: reachable"));
}

#[test]
fn only_queries_local_availability_and_omits_raw_service_data() {
    let report = doctor_with_inventory_reply(json!({"parameters": {"count": 2}}));
    assert!(report.contains("Runtime manifests: 1"));
    assert!(report.contains("Installed runtime images: 2"));
    assert!(report.contains("Task unsupported by this daemon: vision.depth"));
    assert!(report.contains("Assigned with a local runtime: language.summarize"));
    assert!(report.contains("Runtime image missing: vision.describe"));
    assert!(report.contains("Task availability unknown: vision.segment"));
    assert!(report.contains("Unassigned"));
}

#[test]
fn older_daemon_can_still_report_task_availability() {
    let report = doctor_with_inventory_reply(json!({
        "error": "org.varlink.service.MethodNotFound",
        "parameters": {"method": "CountInstalledRuntimeImages"}
    }));
    assert!(report.contains("Installed runtime image count unavailable"));
    assert!(report.contains("Assigned with a local runtime: language.summarize"));
    assert!(report.contains("Task unavailable: "));
    assert!(!report.contains("task results are incomplete"));
}

fn doctor_with_inventory_reply(inventory: Value) -> String {
    let runtime = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let reader = BufReader::new(socket.try_clone().unwrap());
        let mut tasks = Vec::new();
        for frame in reader.split(0) {
            let request: Value = serde_json::from_slice(&frame.unwrap()).unwrap();
            let parameters = match request["method"].as_str().unwrap() {
                "aileron.Models.ListRuntimeManifests" => json!({"runtimes": [
                    {"runtime_id": "private-runtime", "variants": ["cpu"]}
                ]}),
                "aileron.Models.CountInstalledRuntimeImages" => {
                    write!(socket, "{inventory}\0").unwrap();
                    continue;
                }
                "aileron.Inference.GetUseCaseAvailability" => {
                    assert_eq!(request["parameters"]["app_id"], "io.github.razzeee.aileron");
                    let task = request["parameters"]["use_case"].as_str().unwrap();
                    tasks.push(task.to_owned());
                    let code = match task {
                        "language.summarize" => "available",
                        "vision.describe" => "runtime_missing",
                        "vision.segment" => "private-unknown-code",
                        "vision.depth" => "unsupported_use_case",
                        _ => "no_profile_assigned",
                    };
                    let mut reply = json!({"availability": {
                        "is_available": code == "available", "code": code,
                        "reason": "private profile from /home/private/model"
                    }});
                    if inventory.get("error").is_some() {
                        reply["availability"]
                            .as_object_mut()
                            .unwrap()
                            .remove("code");
                    }
                    reply
                }
                other => panic!("unexpected doctor request: {other}"),
            };
            write!(socket, "{}\0", json!({"parameters": parameters})).unwrap();
        }
        assert_eq!(tasks, aileron_varlink::SUPPORTED_USE_CASES);
    });
    let report = doctor(runtime.path());
    server.join().unwrap();
    report
}
