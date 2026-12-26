use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};

fn run(args: &[&str], replies: Vec<(&'static str, Value)>) -> Output {
    let runtime = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(runtime.path().join("aileron.socket")).unwrap();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut frames = BufReader::new(&socket).split(0);
        for (method, reply) in replies {
            let frame = frames.next().unwrap().unwrap();
            let request: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(request["method"], format!("aileron.Models.{method}"));
            if matches!(method, "InstallManifest" | "ReinstallRuntime") {
                assert_eq!(request["parameters"], json!({"profile_id":"example"}));
            }
            write!(&socket, "{reply}\0").unwrap();
        }
        assert!(frames.next().is_none());
    });
    let output = Command::new(env!("CARGO_BIN_EXE_aileronctl"))
        .args(args)
        .env("AILERON_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    let _ = std::os::unix::net::UnixStream::connect(runtime.path().join("aileron.socket"));
    server.join().unwrap();
    output
}

fn profiles(missing: bool) -> (&'static str, Value) {
    (
        "List",
        json!({"parameters":{"profiles":[{
            "profile_id":"example","model_id":"model","runtime_id":"llama","artifact_path":"/model",
            "runtime_images":[{"variant":"cuda","image_ref":"image:cuda"},{"variant":"cpu","image_ref":"image:cpu"}],
            "runtime_missing":missing,"use_cases":["language.analyze"],"assigned_use_cases":[],
            "size_bytes":10,"installed_at":"","source":"system"
        }]}}),
    )
}

#[test]
fn offline_profiles_identify_packaged_weights_and_missing_runtime() {
    let output = run(&["profiles"], vec![profiles(true)]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    for label in [
        "example",
        "distribution",
        "llama",
        "missing",
        "cuda",
        "cpu",
        "language.analyze",
    ] {
        assert!(text.contains(label), "{text}");
    }
}

#[test]
fn offline_runtimes_show_installed_and_missing_variants_without_update_checks() {
    let output = run(
        &["runtimes"],
        vec![
            (
                "ListLocalRuntimeImages",
                json!({"parameters":{"images":[
                    {"runtime_id":"llama","variant":"cpu","source":"system","image_ref":"image:cpu"},
                    {"runtime_id":"llama","variant":"cuda","source":"user","image_ref":"image:cuda"}
                ]}}),
            ),
            (
                "ListRuntimeManifests",
                json!({"parameters":{"runtimes":[
                    {"runtime_id":"llama","variants":["cpu","cuda","rocm"]}
                ]}}),
            ),
        ],
    );
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    for label in [
        "llama cpu (distribution)",
        "llama cuda (user)",
        "llama rocm (missing)",
    ] {
        assert!(text.contains(label), "{text}");
    }
}

#[test]
fn profile_install_requires_online_consent_and_checks_completion_on_retry() {
    let args = ["profiles", "install", "example", "--online"];
    let refused = Command::new(env!("CARGO_BIN_EXE_aileronctl"))
        .args(&args[..3])
        .env("AILERON_RUNTIME_DIR", tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--online"));
    let empty = ("List", json!({"parameters":{"profiles":[]}}));
    let install = |done| {
        (
            "InstallManifest",
            json!({"parameters":{
                "progress":{"profile_id":"example","bytes_pulled":1,"total_bytes":2,"done":done},
                "auto_assigned":[],"conflicts":[]
            }}),
        )
    };
    let failed = run(&args, vec![empty.clone(), install(false)]);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("Retry"));
    let retry = run(&args, vec![empty, install(true), profiles(false)]);
    assert!(retry.status.success());
    assert!(String::from_utf8_lossy(&retry.stderr).contains("Installing"));
    assert!(String::from_utf8_lossy(&retry.stdout).contains("example"));
    assert!(run(&args, vec![profiles(false)]).status.success());
}

#[test]
fn local_catalog_shows_profile_ids_and_memory_requirements() {
    let output = run(
        &["profiles", "catalog"],
        vec![(
            "ListCatalog",
            json!({"parameters":{"profiles":[{
                "profile_id":"example","model_id":"model","runtime_id":"llama","llmfit_model_id":"",
                "tier":"small","disk_size_gb":4,"min_ram_gb":8,"recommended_ram_gb":16,"min_vram_gb":2,
                "fit_score":0,"use_case_fit_scores":[],"fit_level":"","recommended":false,
                "installing":false,"recommendation_reason":"","use_cases":["language.analyze"]
            }]}}),
        )],
    );
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    for label in [
        "example",
        "llama",
        "8 GB RAM",
        "2 GB VRAM",
        "language.analyze",
    ] {
        assert!(text.contains(label), "{text}");
    }
}

#[test]
fn runtime_install_only_repairs_an_installed_profile() {
    let args = ["runtimes", "install", "example", "--online"];
    let empty = ("List", json!({"parameters":{"profiles":[]}}));
    let missing = run(&args, vec![empty]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("profiles install"));
    let failed = run(
        &args,
        vec![
            profiles(true),
            (
                "ReinstallRuntime",
                json!({
                    "error":"aileron.Models.InstallFailed","parameters":{"profile_id":"example","reason":"No compatible runtime"}
                }),
            ),
        ],
    );
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("No compatible runtime"));
    let repair = ("ReinstallRuntime", json!({"parameters":{}}));
    let incomplete = run(&args, vec![profiles(true), repair.clone(), profiles(true)]);
    assert!(!incomplete.status.success());
    assert!(incomplete.stdout.is_empty());
    assert!(
        run(&args, vec![profiles(true), repair, profiles(false)])
            .status
            .success()
    );
}
