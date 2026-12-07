import fcntl
import gzip
import hashlib
import io
import json
import os
import shutil
import socket
import struct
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


def gguf_part(index):
    data = b"GGUF" + struct.pack("<IQQ", 3, 0, 2)
    for key, value in [(b"split.no", index), (b"split.count", 2)]:
        data += struct.pack("<Q", len(key)) + key + struct.pack("<IH", 2, value)
    return data


class Registry(BaseHTTPRequestHandler):
    blobs: ClassVar[dict[str, bytes]] = {}
    redirects: ClassVar[dict[str, str]] = {}
    manifests: ClassVar[dict[str, bytes]] = {}
    transfers: ClassVar[list[str]] = []
    weight_requested = threading.Event()
    release_weight = threading.Event()

    def do_GET(self):
        self.respond(True)

    def do_HEAD(self):
        self.respond(False)

    def respond(self, get):
        if self.path in self.redirects:
            self.send_response(302)
            self.send_header("Location", self.redirects[self.path])
            self.end_headers()
            return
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


def shared_manifest(root, registry, profile_id, filename, content):
    manifest = {
        "profile_id": profile_id,
        "model_id": "shared-weights",
        "runtime_id": "llama-cpp",
        "use_cases": ["language.summarize"],
        "artifact": {
            "filename": "model.gguf",
            "url": f"http://{registry}/{filename}",
            "sha256": hashlib.sha256(content).hexdigest(),
            "size_bytes": len(content),
        },
    }
    (root / "models" / f"{profile_id}.json").write_text(json.dumps(manifest))


def check_shared_weights(root, registry, request, call):
    weights = root / "aileron/models/shared-weights/model.gguf"
    packaged = root / "system/models/shared-weights/model.gguf"
    updated = packaged.read_bytes()
    Registry.blobs["updated.gguf"] = updated
    Registry.weight_requested.clear()
    Registry.release_weight.clear()
    shared_manifest(root, registry, "first", "held.gguf", b"held weight")
    with ThreadPoolExecutor(max_workers=2) as pool:
        first = pool.submit(call, "InstallManifest", profile_id="first")
        try:
            assert Registry.weight_requested.wait(15)
            second = pool.submit(request, "InstallManifest", profile_id="packaged")
            wait_for(lambda: {"first", "packaged"} <= {
                row["profile_id"] for row in call("ListInstalls")["installs"]
            })
        finally:
            Registry.release_weight.set()
        first.result()
        result = second.result()
    assert "shared with profile first" in result["parameters"]["reason"], result
    assert weights.read_bytes() == b"held weight"
    assert packaged.read_bytes() == updated

    license_path = weights.with_name("LICENSE")
    license_path.write_text("model license")
    inode = weights.stat().st_ino
    shared_manifest(root, registry, "packaged", "held.gguf", b"held weight")
    call("InstallManifest", profile_id="packaged")
    assert weights.stat().st_ino == inode and license_path.read_text() == "model license"
    def sources():
        return {p["profile_id"]: p["source"] for p in call("List")["profiles"]}

    assert sources()["packaged"] == "user"
    license_path.unlink()
    shared_manifest(root, registry, "first", "updated.gguf", updated)
    result = request("InstallManifest", profile_id="first")
    assert "shared with profile packaged" in result["parameters"]["reason"], result
    assert weights.read_bytes() == b"held weight"
    call("DeleteProfile", profile_id="packaged", force=True)
    assert sources()["packaged"] == "system"
    call("InstallManifest", profile_id="first")
    assert weights.read_bytes() == updated and not weights.samefile(packaged)
    call("DeleteProfile", profile_id="first", force=True)
    assert not weights.exists() and packaged.read_bytes() == updated
    for profile_id in ["first", "packaged"]:
        (root / "models" / f"{profile_id}.json").unlink()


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
    packaged = root / "system/models/shared-weights/model.gguf"
    packaged.parent.mkdir(parents=True)
    packaged.write_bytes(b"packaged model")
    packaged.chmod(0o444)
    packaged.parent.chmod(0o555)
    shared_manifest(root, registry, "packaged", "updated.gguf", packaged.read_bytes())
    data = root / "aileron"
    base = ("lib/base", b"base")
    speech = publish("whisper-cpp", [base, ("entrypoint", b"whisper")])
    whisper_pin = f"{registry}/whisper-cpp:stable@" + digest(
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
        model_id = f"publisher/{repo}"
        weights = data / "models" / model_id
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
                    "model_id": model_id,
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
                    "model_id": model_id,
                    "runtime_id": "llm-vision-whisper",
                    "artifact_path": str(weights),
                    "use_cases": [use],
                    "installed_at": "2026-01-01T00:00:00Z",
                }
            )
        )
    old_speech = json.loads((data / "profiles/whisper-cpp.json").read_text())
    old_speech.update(profile_id=r"speech\en", model_id="old-speech", runtime_id="whisper-cpp",
                      artifact_path=str(data / "models/old-speech"), use_cases=["speech.translate"])
    (data / "profiles/old-speech.json").write_text(json.dumps(old_speech))
    old_weights = data / "models/old-weights"
    old_weights.mkdir()
    for filename in ["model.gguf", "mmproj.gguf", "notes"]:
        (old_weights / filename).write_bytes(contents)
    old_profile = json.loads((data / "profiles/llama-cpp.json").read_text())
    old_profile.update(profile_id="old-weights", model_id="old-weights", artifact_path=str(old_weights))
    (data / "profiles/old-weights.json").write_text(json.dumps(old_profile))
    invalid = json.loads((root / "models/whisper-cpp.json").read_text())
    invalid.update(profile_id="wrong-engine", use_cases=["language.summarize"])
    (root / "models/wrong-engine.json").write_text(json.dumps(invalid))
    limited = json.loads((root / "models/llama-cpp.json").read_text())
    limited.update(profile_id="limited", min_ram_gb=2)
    (root / "models/limited.json").write_text(json.dumps(limited))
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
        AILERON_CONTAINER_MEMORY="1g",
        AILERON_DATA_HOME=str(root),
        AILERON_RUNTIME_DIR=str(root),
        AILERON_OCI_STORE=str(store),
        AILERON_SYSTEM_DATA_DIR=str(root / "system"),
        AILERON_MANIFEST_DIRS=str(root),
    )
    process = subprocess.Popen([daemon], env=env, cwd=root)
    try:
        wait_for(endpoint.exists)
        assert {r"speech\en", "llama-cpp"} <= {row["profile_id"] for row in call("List")["profiles"]}
        catalog = {
            profile["profile_id"]: profile for profile in call("ListCatalog")["profiles"]
        }
        assert "whisper-cpp" in catalog and "wrong-engine" not in catalog
        assert catalog["limited"]["fit_level"] == "too_large", catalog["limited"]
        assert catalog["limited"]["memory_available_gb"] <= 1
        nested_manifest = json.loads((root / "models/llama-cpp.json").read_text())
        for model_id in ["publisher", "publisher/llama-cpp/child"]:
            profile_id = "overlapping-model"
            nested_manifest.update(profile_id=profile_id, model_id=model_id)
            (root / "models" / f"{profile_id}.json").write_text(json.dumps(nested_manifest))
            result = request("InstallManifest", profile_id=profile_id)
            assert "overlaps" in result["parameters"]["reason"], result
            assert not (data / "profiles" / f"{profile_id}.json").exists()
        (root / "models/overlapping-model.json").unlink()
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

        held_digest = hashlib.sha256(b"held weight").hexdigest()
        held_dir = data / "models" / ("llama-cpp-held-" + held_digest[:12])
        held_dir.mkdir()
        with ThreadPoolExecutor(max_workers=1) as pool:
            install = pool.submit(
                call,
                "InstallUrlProfile",
                runtime_id="llama-cpp",
                url=f"http://{registry}/held.gguf",
                sha256=held_digest,
                mmproj_url="",
                mmproj_sha256="",
                use_cases=["language.summarize"],
            )
            try:
                assert Registry.weight_requested.wait(15)
                orphan = data / "models/publisher/old-orphan"
                orphan.mkdir()
                (orphan / "weights").write_bytes(b"old")
                external = root / "external"
                external.mkdir()
                (data / "models/external").symlink_to(external, target_is_directory=True)
                assert call("PruneUnusedModels")["removed"] == ["publisher/old-orphan"]
                assert external.is_dir() and held_dir.is_dir() and not orphan.exists()
                assert not call("PruneUnusedRuntimeImages")["removed"]
            finally:
                Registry.release_weight.set()
            held_id = install.result()["progress"]["profile_id"]
        check_shared_weights(root, registry, request, call)
        renamed = dict(nested_manifest, profile_id="old-weights", model_id="old-weights")
        renamed["artifacts"] = [dict(nested_manifest["artifacts"][0], filename="new.gguf",
                                     url=f"http://{registry}/held.gguf", sha256=held_digest,
                                     size_bytes=len(b"held weight"))]
        (root / "models/old-weights.json").write_text(json.dumps(renamed))
        refused = request("InstallManifest", profile_id="old-weights")
        assert "unrelated entries" in refused["parameters"]["reason"], refused
        assert (old_weights / "notes").read_bytes() == contents
        (old_weights / "notes").unlink()
        call("InstallManifest", profile_id="old-weights")
        assert (old_weights / "new.gguf").read_bytes() == b"held weight"
        assert not (old_weights / "mmproj.gguf").exists()
        call("DeleteProfile", profile_id="old-weights", force=True)
        (root / "models/old-weights.json").unlink()
        with tempfile.TemporaryDirectory(dir=data / "models") as workspace:
            namespace = Path(workspace)
            parent = namespace / "Publisher"
            moved = namespace / "Moved"
            manifest = dict(nested_manifest, profile_id="moving-model", model_id=f"{namespace.name}/Publisher/Model")
            manifest["artifacts"][0].update(url=f"http://{registry}/held.gguf", sha256=held_digest, size_bytes=len(b"held weight"))
            manifest_path = root / "models/moving-model.json"
            manifest_path.write_text(json.dumps(manifest))
            Registry.weight_requested.clear()
            Registry.release_weight.clear()
            with ThreadPoolExecutor(max_workers=1) as pool:
                install = pool.submit(request, "InstallManifest", profile_id="moving-model")
                try:
                    assert Registry.weight_requested.wait(15)
                    parent.rename(moved)
                    parent.symlink_to(moved, target_is_directory=True)
                finally:
                    Registry.release_weight.set()
                result = install.result()
            assert "directory changed" in result["parameters"]["reason"], result
            assert not (data / "profiles/moving-model.json").exists()
            assert (parent / "Model").samefile(moved / "Model")
            parent.unlink()
            moved.rename(parent)
            call("InstallManifest", profile_id="moving-model")
            assert (parent / "Model/model.gguf").read_bytes() == b"held weight"
            call("DeleteProfile", profile_id="moving-model", force=True)
            manifest_path.unlink()
        transferred(initial)
        call("InstallManifest", profile_id="llama-cpp")
        call("DeleteProfile", profile_id=held_id, force=True)
        assert not (data / "models" / held_id).exists()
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
        malformed = root / "runtimes/broken.json"
        malformed.write_text("{")
        try:
            call("UpdateRuntimeImage", image_ref=image_ref)
            wait_for(lambda: not call("ListInstalls")["installs"])
            transferred([])
        finally:
            malformed.unlink()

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
        shard = gguf_part(0)
        for filename in ["opaque", "M-00001-of-00002.gguf"]:
            Registry.blobs[filename] = shard
        Registry.redirects["/redirected.gguf"] = "/M-00001-of-00002.gguf"
        for filename, reason in [
            ("opaque", "GGUF shard metadata"),
            ("redirected.gguf", "different GGUF shard"),
        ]:
            reply = request(
                "InstallUrlProfile", runtime_id="llama-cpp",
                url=f"http://{registry}/{filename}", sha256=hashlib.sha256(shard).hexdigest(),
                mmproj_url="", mmproj_sha256="", use_cases=["language.summarize"],
            )
            assert reply.get("error") == "aileron.Models.InstallFailed", reply
            assert reason in reply["parameters"]["reason"], reply
        artifacts = []
        for part, stem in [(1, "A"), (2, "B")]:
            content = gguf_part(part - 1)
            remote = f"{stem}-{part:05}-of-00002.gguf"
            Registry.blobs[remote] = content
            Registry.redirects[f"/part{part}"] = f"/{remote}"
            artifacts.append({
                "role": "model" if part == 1 else "model_shard_00002",
                "url": f"http://{registry}/part{part}", "size_bytes": len(content),
                "filename": f"model-{part:05}-of-00002.gguf",
                "sha256": hashlib.sha256(content).hexdigest(),
            })
        (root / "models/redirected-set.json").write_text(json.dumps({
            "runtime_id": "llama-cpp", "artifacts": artifacts,
        }))
        second = Registry.blobs.pop("B-00002-of-00002.gguf")
        reply = request("InstallManifest", profile_id="redirected-set")
        assert "404" in reply["parameters"]["reason"], reply
        partial, = (p for p in data.rglob("*.part") if p.read_bytes() == shard)
        assert partial.with_suffix(".source").is_file()
        partial.with_suffix(".source").unlink()
        reply = request("InstallManifest", profile_id="redirected-set")
        assert "B-00002-of-00002.gguf" in reply["parameters"]["reason"], reply
        assert Registry.transfers.count("A-00001-of-00002.gguf") == 2
        first = Registry.blobs.pop("A-00001-of-00002.gguf")
        reply = request("InstallManifest", profile_id="redirected-set")
        assert "B-00002-of-00002.gguf" in reply["parameters"]["reason"], reply
        Registry.blobs["A-00001-of-00002.gguf"] = first
        Registry.blobs["B-00002-of-00002.gguf"] = second
        reply = request("InstallManifest", profile_id="redirected-set")
        assert "different source models" in reply["parameters"]["reason"], reply
        assert partial.read_bytes() == shard
        assert Registry.transfers.count("A-00001-of-00002.gguf") == 3
        Registry.blobs["B-00001-of-00002.gguf"] = first
        Registry.redirects["/part1"] = "/B-00001-of-00002.gguf"
        call("InstallManifest", profile_id="redirected-set")
        call("DeleteProfile", profile_id="redirected-set", force=True)
        assert not partial.with_suffix(".source").exists()
        Registry.blobs["A-00002-of-00002.gguf"] = gguf_part(1)
        for part, artifact in enumerate(artifacts, 1):
            alias = f"alias-{part:05}-of-00002.gguf"
            artifact["url"] = f"http://{registry}/{alias}"
            Registry.redirects[f"/{alias}"] = f"/A-{part:05}-of-00002.gguf"
        (root / "models/redirected-set.json").write_text(json.dumps({
            "runtime_id": "llama-cpp", "artifacts": artifacts,
        }))
        call("InstallManifest", profile_id="redirected-set")
        call("DeleteProfile", profile_id="redirected-set", force=True)
        artifacts[0]["url"] = f"http://{registry}/Q4_K_M/part1"
        Registry.redirects["/Q4_K_M/part1"] = "/opaque"
        Registry.redirects["/part2"] = "/Q8_0/A-00002-of-00002.gguf"
        artifacts[1]["url"] = f"http://{registry}/part2"
        (root / "models/mixed-quant.json").write_text(json.dumps({
            "runtime_id": "llama-cpp", "artifacts": artifacts,
        }))
        reply = request("InstallManifest", profile_id="mixed-quant")
        assert "different quantizations" in reply["parameters"]["reason"], reply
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
            shared = dict(saved, profile_id="second-speech-profile")
            (data / "profiles/second-speech-profile.json").write_text(json.dumps(shared))
            publisher = data / "models/publisher"
            parent = dict(saved, profile_id="publisher", model_id="publisher", artifact_path=str(publisher))
            (data / "profiles/publisher.json").write_text(json.dumps(parent))
            (publisher / "parent.bin").write_bytes(b"parent")
            legacy_profile_path = data / "profiles" / f"{legacy_id}.json"
            legacy_profile = json.loads(legacy_profile_path.read_text())
            legacy_profile.pop("runtime_images_resolved")
            legacy_profile.pop("runtime_images")
            legacy_profile_path.write_text(json.dumps(legacy_profile))
            label_path = store / "metadata" / (metadata["image_id"] + ".json")
            unlabelled = json.loads(label_path.read_text())
            unlabelled.pop("runtime_id")
            label_path.write_text(json.dumps(unlabelled))
            label_path = store / "metadata" / (whisper["image_id"] + ".json")
            unlabelled = json.loads(label_path.read_text())
            unlabelled.pop("runtime_id")
            unlabelled.pop("variant")
            label_path.write_text(json.dumps(unlabelled))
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
        call("DeleteProfile", profile_id="publisher", force=True)
        assert not (publisher / "parent.bin").exists()
        assert (publisher / "whisper-cpp/model.bin").is_file()
        assert not call("PruneUnusedRuntimeImages")["removed"]
        assert whisper_entry.is_file()
        manifest_path = root / "runtimes/whisper-cpp.json"
        layers = publish("whisper-cpp", [base, ("entrypoint", b"new speech engine")])
        target = whisper_pin.partition("@")[0] + "@" + digest(Registry.manifests["whisper-cpp:cpu"])
        manifest_path.write_text(json.dumps({"runtime_id": "whisper-cpp", "images": {"cpu": target}}))

        def speech_row():
            return next(i for i in call("ListRuntimeImages")["images"] if i["image_ref"] == whisper_pin)

        assert speech_row()["update_available"]
        missing = Registry.blobs.pop(layers[-1])
        call("UpdateRuntimeImage", image_ref=whisper_pin)
        wait_for(lambda: any("Failed" in i["status"] for i in call("ListInstalls")["installs"]))
        assert speech_row()["update_available"] and whisper_entry.is_file()
        Registry.blobs[layers[-1]] = missing
        fresh_catalog = manifest_path.read_text()
        manifest_path.write_text(json.dumps({"runtime_id": "whisper-cpp", "images": saved_images}))
        reinstall_manifest = json.loads((root / "models/whisper-cpp.json").read_text())
        reinstall_manifest.update(profile_id=shared["profile_id"], model_id="second-speech")
        reinstall_manifest["artifacts"][0].update(url=f"http://{registry}/held.gguf", sha256=held_digest, size_bytes=len(b"held weight"))
        Registry.blobs["companion"] = b"companion"
        reinstall_manifest["artifacts"].append({
            "role": "config", "filename": "config", "url": f"http://{registry}/companion",
            "sha256": hashlib.sha256(b"companion").hexdigest(),
        })
        (root / "models/second-speech-profile.json").write_text(json.dumps(reinstall_manifest))
        Registry.weight_requested.clear()
        Registry.release_weight.clear()
        with ThreadPoolExecutor(max_workers=1) as pool:
            reinstall = pool.submit(call, "InstallManifest", profile_id=shared["profile_id"])
            try:
                assert Registry.weight_requested.wait(15)
                progress = next(row for row in call("ListInstalls")["installs"] if row["profile_id"] == shared["profile_id"])
                assert progress["total_bytes"] == 0, progress
                manifest_path.write_text(fresh_catalog)
                call("UpdateRuntimeImage", image_ref=whisper_pin)
                wait_for(lambda: any("profile installation in progress" in row["status"] for row in call("ListInstalls")["installs"]))
            finally:
                Registry.release_weight.set()
            reinstall.result()
        assert speech_row()["update_available"]
        call("UpdateRuntimeImage", image_ref=whisper_pin)
        wait_for(lambda: not speech_row()["in_use"])
        for profile in [saved, shared]:
            disk = json.loads((data / "profiles" / (profile["profile_id"] + ".json")).read_text())
            expected = dict(saved_images, cpu=target)
            assert {i["variant"]: i["image_ref"] for i in disk["runtime_images"]} == expected
        assert call("PruneUnusedRuntimeImages")["removed"] == [whisper_pin]
        call("InstallManifest", profile_id="whisper-cpp")
        installed = json.loads((data / "profiles/whisper-cpp.json").read_text())
        assert {i["variant"]: i["image_ref"] for i in installed["runtime_images"]} == {"cpu": target}
        publish("llama-cpp", [base, engine, ("entrypoint", b"catalog release")])
        llama_pin = image_ref + "@" + digest(Registry.manifests["llama-cpp:cpu"])
        (root / "runtimes/llama-cpp.json").write_text(json.dumps({
            "runtime_id": "llama-cpp", "images": {"cpu": llama_pin},
        }))
        call("UpdateRuntimeImage", image_ref=image_ref)
        wait_for(lambda: not call("ListInstalls")["installs"])
        assert call("PruneUnusedRuntimeImages")["removed"] == [image_ref]
        migrated = json.loads(legacy_profile_path.read_text())
        assert migrated["runtime_images_resolved"] and migrated["runtime_images"] == [{"variant": "cpu", "image_ref": llama_pin}]
        assert (data / "models/publisher/whisper-cpp/model.bin").is_file()
        assert not call("PruneUnusedModels")["removed"]
        speech_dir = data / "models/publisher/whisper-cpp"
        alias = data / "models/weight-links"
        alias.mkdir()
        (alias / "shared.gguf").symlink_to(legacy_dir / legacy_filename)
        link = data / "models/second-speech/shared.gguf"
        traversal = data / "models/traversal"
        traversal.mkdir()
        link.symlink_to(traversal / ".." / alias.name / "shared.gguf")
        call("DeleteProfile", profile_id=legacy_id, force=True)
        assert not call("PruneUnusedModels")["removed"]
        assert link.read_bytes() == contents
        call("DeleteProfile", profile_id=shared["profile_id"], force=True)
        assert not (legacy_dir / legacy_filename).exists()
        assert sorted(call("PruneUnusedModels")["removed"]) == sorted([legacy_id, "traversal", "weight-links"])
        if os.geteuid() != 0:
            speech_dir.chmod(0o555)
            try:
                reply = call("DeleteProfile", profile_id="whisper-cpp", force=True)
                assert reply["cleanup_error"] and speech_dir.exists()
                assert all(p["profile_id"] != "whisper-cpp" for p in call("List")["profiles"])
            finally:
                speech_dir.chmod(0o755)
            assert call("PruneUnusedModels")["removed"] == ["publisher/whisper-cpp"]
        for repo in runtimes:
            if repo == "whisper-cpp" and not speech_dir.exists():
                continue
            call("DeleteProfile", profile_id=repo, force=True)
            assert not (data / "models/publisher" / repo).exists()
        assert sorted(call("PruneUnusedRuntimeImages")["removed"]) == sorted([target, llama_pin])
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
