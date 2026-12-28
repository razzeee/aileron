import hashlib
import json
from pathlib import Path
import subprocess


TASK = "language.analyze"


def prepare(env, data, profile):
    audio = dict(profile, profile_id="audio", use_cases=["speech.transcribe"])
    (data / "profiles/audio.json").write_text(json.dumps(audio))
    models = Path(env["AILERON_SYSTEM_DATA_DIR"]) / "models/packaged"
    models.mkdir(parents=True)
    (models / "model.gguf").write_bytes(b"model")
    catalog = Path(env["AILERON_MANIFEST_DIRS"])
    (catalog / "models").mkdir()
    (catalog / "models/packaged.json").write_text(json.dumps({
        "runtime_id": "llama-cpp",
        "use_cases": [TASK],
        "artifact": {
            "url": "https://example.invalid/model.gguf",
            "sha256": hashlib.sha256(b"model").hexdigest(),
        },
    }))
    (catalog / "runtimes").mkdir()
    (catalog / "runtimes/llama-cpp.json").write_text(json.dumps({
        "runtime_id": "llama-cpp", "images": {"cpu": "aileron/stub:ci"},
    }))


def check(binaries, env, interface, data):
    def tasks(action, *args, success=True):
        result = subprocess.run(
            [binaries / "aileronctl", "tasks", action, TASK, *args],
            env=env, capture_output=True, text=True, timeout=10,
        )
        assert result.returncode == (0 if success else 1), result
        return result.stdout

    permissions = (data / "permissions.json").read_bytes()
    initial = tasks("show")
    assert initial.startswith(f"{TASK}: ci-stub\n"), initial
    assert "packaged (system)" in initial and "audio" not in initial, initial
    tasks("assign", "packaged")
    availability = interface.GetUseCaseAvailability(TASK, {})
    assert availability[0], availability
    for invalid in ("audio", "unknown"):
        tasks("assign", invalid, success=False)
        assert tasks("show").startswith(f"{TASK}: packaged\n")
    tasks("assign", "ci-stub")
    assert tasks("show") == initial
    tasks("unassign")
    assert tasks("show").startswith(f"{TASK}: unassigned\n")
    available, code, _ = interface.GetUseCaseAvailability(TASK, {})
    assert not available and code == "no_profile_assigned", (available, code)
    tasks("assign", "ci-stub")
    assert interface.GetUseCaseAvailability(TASK, {})[0]
    tasks("unassign")
    assert tasks("show").startswith(f"{TASK}: unassigned\n")
    assert (data / "permissions.json").read_bytes() == permissions
    assert not (data / "models").exists() or not any((data / "models").iterdir())
    assert not (data / "profiles/packaged.json").exists()
    print("PASS: offline task assignments and public availability")
