"""Check layer downloads through the daemon, Skopeo and a local OCI registry."""

import fcntl
import gzip
import hashlib
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import ClassVar


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


class Registry(BaseHTTPRequestHandler):
    blobs: ClassVar[dict[str, bytes]] = {}
    manifests: ClassVar[dict[str, bytes]] = {}
    transfers: ClassVar[list[str]] = []
    weight_requested = threading.Event()
    release_weight = threading.Event()

    def do_GET(self):
        self.respond(True)

    def do_HEAD(self):
        self.respond(False)

    def respond(self, get):
        if self.path == "/held.gguf":
            self.weight_requested.set()
            assert self.release_weight.wait(15)
            data, mime = b"held weight", "application/octet-stream"
        elif self.path == "/v2/":
            data, mime = b"{}", "application/json"
        elif "/manifests/" in self.path:
            data = self.manifests.get(
                self.path.split("/v2/")[1].replace("/manifests/", ":")
            )
            mime = "application/vnd.oci.image.manifest.v1+json"
        else:
            key = self.path.split("/")[-1]
            data = self.blobs.get(key)
            mime = "application/octet-stream"
            if get and data is not None:
                self.transfers.append(key)
        if data is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Docker-Content-Digest", digest(data))
        self.end_headers()
        if get:
            self.wfile.write(data)

    def log_message(self, *args):
        pass


def publish(repo, files):
    def blob(data, media):
        key = digest(data)
        Registry.blobs[key] = data
        return {
            "digest": key,
            "size": len(data),
            "mediaType": "application/vnd.oci.image." + media,
        }

    layers = []
    diff_ids = []
    for name, contents in files:
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode="w") as tar:
            info = tarfile.TarInfo(name)
            info.size = len(contents)
            tar.addfile(info, io.BytesIO(contents))
        diff_ids.append(digest(archive.getvalue()))
        layers.append(
            blob(gzip.compress(archive.getvalue(), mtime=0), "layer.v1.tar+gzip")
        )
    config = {
        "architecture": "amd64",
        "os": "linux",
        "rootfs": {"type": "layers", "diff_ids": diff_ids},
        "config": {
            "Labels": {"org.aileron.runtime_id": repo, "org.aileron.variant": "cpu"}
        },
    }
    manifest = json.dumps(
        {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": blob(json.dumps(config).encode(), "config.v1+json"),
            "layers": layers,
        }
    ).encode()
    Registry.manifests[repo + ":cpu"] = Registry.manifests[
        repo + ":" + digest(manifest)
    ] = manifest
    return [layer["digest"] for layer in layers]


def wait_for(check):
    deadline = time.monotonic() + 30
    while not check():
        assert time.monotonic() < deadline, "timed out waiting for daemon"
        time.sleep(0.05)


def check(root, registry, daemon):
    endpoint = root / "aileron.socket"
    store = root / "oci"
    config = root / ".config/containers"
    config.mkdir(parents=True)
    (config / "registries.conf").write_text(
        f'[[registry]]\nlocation="{registry}"\ninsecure=true\n'
    )
    for kind in ["models", "runtimes"]:
        (root / kind).mkdir()
    data = root / "aileron"
    base = ("lib/base", b"base")
    speech = publish("whisper-cpp", [base, ("entrypoint", b"whisper")])
    whisper_pin = f"{registry}/whisper-cpp:cpu@" + digest(
        Registry.manifests["whisper-cpp:cpu"]
    )
    runtimes = {
        "llama-cpp": ("language.summarize", {"cpu": f"{registry}/llama-cpp:cpu"}),
        "whisper-cpp": (
            "speech.transcribe",
            {"cpu": whisper_pin, "cuda": f"{registry}/whisper-cpp:cuda"},
        ),
    }
    for repo, (use, images) in runtimes.items():
        (root / "runtimes" / f"{repo}.json").write_text(
            json.dumps({"runtime_id": repo, "images": images})
        )
        weights = data / "models" / repo
        weights.mkdir(parents=True)
        filename = "model.bin" if repo == "whisper-cpp" else "model.gguf"
        contents = b"previously installed model"
        (weights / filename).write_bytes(contents)
        artifact = {
            "filename": filename,
            "role": "model",
            "size_bytes": len(contents),
            "sha256": hashlib.sha256(contents).hexdigest(),
            "url": f"http://127.0.0.1:1/{filename}",
        }
        (root / "models" / f"{repo}.json").write_text(
            json.dumps(
                {
                    "profile_id": repo,
                    "model_id": repo,
                    "runtime_id": repo,
                    "use_cases": [use],
                    "artifacts": [artifact],
                }
            )
        )
        (data / "profiles").mkdir(exist_ok=True)
        (data / "profiles" / f"{repo}.json").write_text(
            json.dumps(
                {
                    "profile_id": repo,
                    "model_id": repo,
                    "runtime_id": "llm-vision-whisper",
                    "artifact_path": str(weights),
                    "use_cases": [use],
                    "installed_at": "2026-01-01T00:00:00Z",
                }
            )
        )
    invalid = json.loads((root / "models/whisper-cpp.json").read_text())
    invalid.update(profile_id="wrong-engine", use_cases=["language.summarize"])
    (root / "models/wrong-engine.json").write_text(json.dumps(invalid))
    legacy_filename = "custom-weights.gguf"
    legacy_id = "llm-vision-whisper-custom-weights-" + artifact["sha256"][:12]
    legacy_dir = data / "models" / legacy_id
    legacy_dir.mkdir()
    (legacy_dir / legacy_filename).write_bytes(contents)
    (data / "profiles" / f"{legacy_id}.json").write_text(
        json.dumps(
            {
                "profile_id": legacy_id,
                "model_id": legacy_id,
                "runtime_id": "llm-vision-whisper",
                "artifact_path": str(legacy_dir),
                "use_cases": ["language.summarize"],
                "installed_at": "2026-01-01T00:00:00Z",
            }
        )
    )

    def request(method, **params):
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(30)
            conn.connect(str(endpoint))
            conn.sendall(
                json.dumps(
                    {"method": "aileron.Models." + method, "parameters": params}
                ).encode()
                + b"\0"
            )
            response = bytearray()
            while b"\0" not in response:
                chunk = conn.recv(65536)
                if not chunk:
                    raise EOFError("daemon disconnected before replying")
                response.extend(chunk)
            return json.loads(response.rstrip(b"\0"))

    def call(method, **params):
        reply = request(method, **params)
        assert "error" not in reply, reply
        return reply.get("parameters", {})

    bin_dir = root / "bin"
    bin_dir.mkdir()
    skopeo = bin_dir / "skopeo"
    skopeo.write_text(
        """#!/bin/sh
if [ "$1" = inspect ] && [ -f "$HOME/skip-inspect" ]; then exit 1; fi
if [ "$1" = copy ] && [ -f "$HOME/pause-copy" ]; then
    touch "$HOME/copy-paused"
    while [ -f "$HOME/pause-copy" ]; do sleep 0.05; done
    exit 0
fi
exec "$REAL_SKOPEO" "$@"
"""
    )
    skopeo.chmod(0o755)
    env = dict(
        os.environ,
        HOME=str(root),
        PATH=f"{bin_dir}:{os.environ['PATH']}",
        REAL_SKOPEO=shutil.which("skopeo"),
        XDG_CONFIG_HOME=str(config.parent),
        XDG_CACHE_HOME=str(root / "xdg-cache"),
        AILERON_VARIANT="cpu",
        AILERON_DATA_HOME=str(root),
        AILERON_RUNTIME_DIR=str(root),
        AILERON_OCI_STORE=str(store),
        AILERON_SYSTEM_DATA_DIR=str(root / "system"),
        AILERON_MANIFEST_DIRS=str(root),
    )
    process = subprocess.Popen([daemon], env=env, cwd=root)
    try:
        wait_for(endpoint.exists)
        catalog_ids = {
            profile["profile_id"] for profile in call("ListCatalog")["profiles"]
        }
        assert "whisper-cpp" in catalog_ids and "wrong-engine" not in catalog_ids
        engine = ("bin/llama", b"llama")
        initial = publish("llama-cpp", [base, engine, ("entrypoint", b"v1")])
        publish("whisper-cpp", [base, ("entrypoint", b"moved tag")])
        all_layers = set(initial + speech)

        def transferred(expected):
            actual = [key for key in Registry.transfers if key in all_layers]
            assert sorted(actual) == sorted(expected), (actual, expected)
            print(
                "Registry layer bytes:", sum(len(Registry.blobs[key]) for key in actual)
            )
            Registry.transfers.clear()

        with ThreadPoolExecutor(max_workers=1) as pool:
            install = pool.submit(
                call,
                "InstallUrlProfile",
                runtime_id="llama-cpp",
                url=f"http://{registry}/held.gguf",
                sha256=hashlib.sha256(b"held weight").hexdigest(),
                mmproj_url="",
                mmproj_sha256="",
                use_cases=["language.summarize"],
            )
            try:
                assert Registry.weight_requested.wait(15)
                assert not call("PruneUnusedRuntimeImages")["removed"]
            finally:
                Registry.release_weight.set()
            held_id = install.result()["progress"]["profile_id"]
        transferred(initial)
        call("InstallManifest", profile_id="llama-cpp")
        call("DeleteProfile", profile_id=held_id, force=True)
        legacy_key = whisper_pin.partition("@")[0].translate(str.maketrans(":/", "__"))
        legacy = root / "system/oci/rootfs" / legacy_key
        legacy.mkdir(parents=True)
        (root / "skip-inspect").touch()
        call("InstallManifest", profile_id="whisper-cpp")
        (root / "skip-inspect").unlink()
        transferred(speech[1:])
        whisper = next(
            row for row in call("ListRuntimeImages")["images"]
            if row["image_ref"] == whisper_pin
        )
        whisper_entry = store / "rootfs" / whisper["image_id"] / "entrypoint"
        assert whisper_entry.read_bytes() == b"whisper"
        saved = json.loads((data / "profiles/whisper-cpp.json").read_text())
        saved_images = {i["variant"]: i["image_ref"] for i in saved["runtime_images"]}
        assert saved_images == runtimes["whisper-cpp"][1], saved_images
        call(
            "InstallUrlProfile",
            runtime_id="llama-cpp",
            url=f"http://127.0.0.1:1/{legacy_filename}",
            sha256=artifact["sha256"],
            mmproj_url="",
            mmproj_sha256="",
            use_cases=["language.summarize"],
        )
        migrated = json.loads((data / "profiles" / f"{legacy_id}.json").read_text())
        assert migrated["runtime_id"] == "llama-cpp"
        assert migrated["runtime_options"]["MODEL_PATH"] == f"/model/{legacy_filename}"
        assert {p["runtime_id"] for p in call("List")["profiles"]} == {
            "llama-cpp",
            "whisper-cpp",
        }
        image_ref = f"{registry}/llama-cpp:cpu"
        metadata = next(
            item
            for item in call("ListRuntimeImages")["images"]
            if item["image_ref"] == image_ref
        )
        entry = store / "rootfs" / metadata["image_id"] / "entrypoint"
        original_mode = entry.parent.stat().st_mode
        entry.parent.chmod(0o111)
        journal = store / "activations" / metadata["image_id"]
        try:
            for provisional in [False, True]:
                if provisional:
                    journal.touch(exist_ok=False)
                row = next(
                    item for item in call("ListRuntimeImages")["images"]
                    if item["image_id"] == metadata["image_id"]
                )
                assert row["in_use"] and not row["removable_fallback"]
                reply = request(
                    "RemoveRuntimeImage", image_id=row["image_id"], confirm_fallback=True
                )
                assert reply.get("error") == "aileron.Models.RuntimeImageRemovalFailed", reply
                assert reply["parameters"] == {
                    "image_id": row["image_id"],
                    "reason": f"runtime image is in use: {image_ref}",
                }, reply
                assert entry.exists()
        finally:
            journal.unlink(missing_ok=True)
            entry.parent.chmod(original_mode)
        for new_base, version in [(base, b"v2"), (("lib/base", b"patched"), b"v2")]:
            before = set(initial)
            initial = publish("llama-cpp", [new_base, engine, ("entrypoint", version)])
            all_layers.update(initial)
            call("UpdateRuntimeImage", image_ref=image_ref)
            wait_for(
                lambda version=version, new_base=new_base: (
                    entry.is_file()
                    and entry.read_bytes() == version
                    and (entry.parent / "lib/base").read_bytes() == new_base[1]
                    and not call("ListInstalls")["installs"]
                )
            )
            transferred(set(initial) - before)
        call("UpdateRuntimeImage", image_ref=image_ref)
        wait_for(lambda: not call("ListInstalls")["installs"])
        transferred([])

        cached_engine = (
            store / "cache/blobs/sha256" / initial[1].removeprefix("sha256:")
        )
        cached_engine.write_bytes(b"x" * cached_engine.stat().st_size)
        call("UpdateRuntimeImage", image_ref=image_ref)
        wait_for(lambda: not call("ListInstalls")["installs"])
        transferred([initial[1]])
        assert digest(cached_engine.read_bytes()) == initial[1]
        broken = publish("llama-cpp", [new_base, engine, ("entrypoint", b"missing")])
        del Registry.blobs[broken[-1]]
        call("UpdateRuntimeImage", image_ref=image_ref)
        wait_for(
            lambda: any(
                "Failed" in row["status"] for row in call("ListInstalls")["installs"]
            )
        )
        assert entry.read_bytes() == version
        pause = root / "pause-copy"
        pause.touch()
        try:
            call("UpdateRuntimeImage", image_ref=image_ref)
            wait_for((root / "copy-paused").exists)
            (abandoned,) = (store / "tmp").glob("oci-layout-*")
            staged_blob = abandoned / "blobs/sha256" / cached_engine.name
            assert staged_blob.samefile(cached_engine)
            process.kill()
            process.wait(timeout=10)
            with (abandoned / "copy.lock").open() as lock:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise AssertionError("copy lost its staging lock")
            mirror_catalog = {
                "runtime_id": "whisper-cpp",
                "images": {"cpu": whisper_pin.replace(registry, "mirror.invalid")},
            }
            (root / "runtimes/whisper-cpp.json").write_text(json.dumps(mirror_catalog))
            process = subprocess.Popen([daemon], env=env, cwd=root)

            def serving_profiles():
                try:
                    return any(
                        p["profile_id"] == legacy_id for p in call("List")["profiles"]
                    )
                except (FileNotFoundError, ConnectionRefusedError):
                    return False

            wait_for(serving_profiles)
            assert staged_blob.samefile(cached_engine)
        finally:
            pause.unlink(missing_ok=True)
        wait_for(lambda: not abandoned.exists() and endpoint.exists())
        assert not call("PruneUnusedRuntimeImages")["removed"]
        assert whisper_entry.is_file()
        call("DeleteProfile", profile_id=legacy_id, force=True)
        for repo, (_, images) in runtimes.items():
            call("DeleteProfile", profile_id=repo, force=True)
            result = call("PruneUnusedRuntimeImages")
            assert result["removed"] == [images["cpu"]], result
        assert call("ListRuntimeImages")["cache_bytes"] == 0
        assert not any(p.is_file() and p.stat().st_size for p in store.rglob("*"))
    finally:
        process.terminate()
        process.wait(timeout=10)


if __name__ == "__main__":
    with (
        tempfile.TemporaryDirectory() as root,
        ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server,
    ):
        threading.Thread(target=server.serve_forever, daemon=True).start()
        check(
            Path(root), f"127.0.0.1:{server.server_port}", Path(sys.argv[1]).resolve()
        )
