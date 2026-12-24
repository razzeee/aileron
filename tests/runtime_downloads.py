import errno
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
        if self.path in ("/held.gguf", "/hub/example/model/resolve/main/held.gguf"):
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
            assert "error" not in second.result(timeout=15)
        finally:
            Registry.release_weight.set()
        first.result()

    def installed(profile_id):
        path = root / "aileron/profiles" / f"{profile_id}.json"
        return Path(json.loads(path.read_text())["artifact_path"]) / "model.gguf"

    assert installed("first").read_bytes() == b"held weight"
    assert installed("packaged").read_bytes() == updated
    assert not installed("packaged").samefile(packaged)
    assert next(p for p in call("List")["profiles"] if p["profile_id"] == "first")["can_check_updates"]
    assert not call("CheckModelUpdate", profile_id="first").get("revision")
    shared_manifest(root, registry, "first", "updated.gguf", updated)
    update = call("CheckModelUpdate", profile_id="first")
    assert update["size_bytes"] == len(updated)
    assert "error" in request("UpdateModel", profile_id="first", revision="stale")
    assert installed("first").read_bytes() == b"held weight"
    call("UpdateModel", profile_id="first", revision=update["revision"])
    assert not call("CheckModelUpdate", profile_id="first").get("revision")
    assert installed("first").samefile(installed("packaged"))
    preview = call("PreviewProfileRemoval", profile_ids=["first"])
    assert "first" in preview["eligible"]
    assert preview["reclaimable_bytes"] == 0
    preview = call("PreviewProfileRemoval", profile_ids=["first", "packaged"])
    assert preview["reclaimable_bytes"] == len(updated)
    saved = packaged.parent.with_name("saved-package")
    packaged.parent.rename(saved)
    try:
        packaged.parent.symlink_to(installed("packaged").parent, target_is_directory=True)
        preview = call("PreviewProfileRemoval", profile_ids=["first", "packaged"])
        assert preview["reclaimable_bytes"] == 0
    finally:
        packaged.parent.unlink(missing_ok=True)
        saved.rename(packaged.parent)
    call("DeleteProfile", profile_id="packaged", force=True)
    assert installed("first").read_bytes() == updated
    call("DeleteProfile", profile_id="first", force=True)
    assert packaged.read_bytes() == updated
    for profile_id in ["first", "packaged"]:
        (root / "models" / f"{profile_id}.json").unlink()


def check_shared_model_installs(root, registry, request, call):
    models = root / "models"
    profiles = root / "aileron/profiles"
    template = json.loads((models / "llama-cpp.json").read_text())
    base = root / "aileron/models" / template["model_id"]
    packaged = root / "system/models" / template["model_id"]
    packaged.mkdir(parents=True)
    original = (base / "model.gguf").read_bytes()
    (packaged / "model.gguf").write_bytes(original)

    def install(profile_id, content, url, companions=(), model_id=template["model_id"], failure=False):
        artifact = dict(template["artifacts"][0], url=url, size_bytes=len(content),
                        sha256=hashlib.sha256(content).hexdigest())
        manifest = dict(template, profile_id=profile_id, model_id=model_id, artifacts=[artifact, *companions])
        (models / f"{profile_id}.json").write_text(json.dumps(manifest))
        if failure:
            reply = request("InstallManifest", profile_id=profile_id)
            assert reply.get("error") == "aileron.Models.InstallFailed", reply
            return reply["parameters"]["reason"]
        call("InstallManifest", profile_id=profile_id)
        return Path(json.loads((profiles / f"{profile_id}.json").read_text())["artifact_path"])

    offline = "http://127.0.0.1:1/unreachable"
    mirrored = b"weights from a content-addressed mirror"
    key = hashlib.sha256(mirrored).hexdigest()
    Registry.blobs[key] = mirrored
    directory = install("mirrored", mirrored, offline, model_id="publisher/mirrored")
    assert (directory / "model.gguf").read_bytes() == mirrored
    assert key in Registry.transfers
    call("DeleteProfile", profile_id="mirrored", force=True)
    (models / "mirrored.json").unlink()
    partial_name = "-".join(hashlib.sha256(value).hexdigest() for value in
                            (base.name.encode(), b"model.gguf", original))
    partial = base.with_name(f".aileron-{partial_name}.part")
    partial.write_bytes(original[:4])
    assert install("same-user", original, offline) == base
    assert not partial.exists()
    legacy_bytes = b"previously saved download"
    legacy_name = "-".join(hashlib.sha256(value).hexdigest() for value in
                           (base.name.encode(), b"model.gguf", legacy_bytes))
    legacy_partial = base.with_name(f".aileron-{legacy_name}.part")
    legacy_partial.write_bytes(legacy_bytes)
    install("same-user", original, offline)
    assert legacy_partial.read_bytes() == legacy_bytes
    recovered = install("legacy-partial", legacy_bytes, offline)
    assert not legacy_partial.exists() and (recovered / "model.gguf").read_bytes() == legacy_bytes
    call("DeleteProfile", profile_id="legacy-partial", force=True)
    assert not recovered.exists()

    publisher = root / "aileron/models/old-publisher"
    publisher.mkdir()
    nested_partial = publisher / f".aileron-{legacy_name}.part"
    nested_partial.write_bytes(legacy_bytes)
    orphan = publisher / "unused"
    orphan.mkdir()
    assert "old-publisher/unused" in call("PruneUnusedModels")["removed"]
    assert nested_partial.read_bytes() == legacy_bytes and not orphan.exists()
    recovered = install("nested-retry", legacy_bytes, offline, model_id=f"old-publisher/{base.name}")
    assert (recovered / "model.gguf").read_bytes() == legacy_bytes and not nested_partial.exists()
    call("DeleteProfile", profile_id="nested-retry", force=True)
    assert "old-publisher" in call("PruneUnusedModels")["removed"]

    (packaged / "model.gguf").write_bytes(b"packaged")
    pinned = install("same-package", b"packaged", offline)
    assert pinned.is_relative_to(root / "aileron/models") and pinned != base
    (packaged / "model.gguf").write_bytes(b"upgraded")
    assert (pinned / "model.gguf").read_bytes() == b"packaged"
    call("DeleteProfile", profile_id="same-package", force=True)
    assert not pinned.exists() and (packaged / "model.gguf").read_bytes() == b"upgraded"

    Registry.weight_requested.clear()
    Registry.release_weight.clear()
    shared_id = "parallel-revisions"
    shared_package = root / "system/models" / shared_id
    shared_package.mkdir()
    (shared_package / "model.gguf").write_bytes(b"packaged revision")
    with ThreadPoolExecutor(max_workers=2) as pool:
        online = pool.submit(install, "held-revision", b"held weight",
                             f"http://{registry}/held.gguf", model_id=shared_id)
        try:
            assert Registry.weight_requested.wait(10)
            cached = pool.submit(install, "cached-revision", b"packaged revision", offline,
                                 model_id=shared_id).result(timeout=10)
            assert (cached / "model.gguf").read_bytes() == b"packaged revision"
            call("PruneUnusedModels")
        finally:
            Registry.release_weight.set()
        downloaded = online.result()
    assert cached == root / "aileron/models" / shared_id
    assert (cached / "model.gguf").read_bytes() == b"packaged revision"
    assert cached != downloaded and (downloaded / "model.gguf").read_bytes() == b"held weight"
    for profile in ["cached-revision", "held-revision"]:
        call("DeleteProfile", profile_id=profile, force=True)
        (models / f"{profile}.json").unlink()

    Registry.blobs["resumable"] = b"saved before disconnect"
    saved_content = Registry.blobs["resumable"]
    missing = dict(role="config", filename="config", url=offline, size_bytes=1,
                   sha256=hashlib.sha256(b"x").hexdigest())
    install("interrupted-profile", saved_content, f"http://{registry}/resumable", [missing], failure=True)
    del Registry.blobs["resumable"]
    install("same-user", original, offline)
    (packaged / "config").write_bytes(b"x")
    resumed = install("interrupted-profile", saved_content, offline, [missing])
    assert (resumed / "model.gguf").read_bytes() == saved_content
    call("DeleteProfile", profile_id="interrupted-profile", force=True)
    assert not resumed.exists()

    parent_files = set(base.iterdir())
    child_model = template["model_id"] + "/child"
    Registry.blobs["nested"] = b"nested"
    nested_url = f"http://{registry}/nested"
    child = install("nested-child", b"nested", nested_url, model_id=child_model)
    assert not child.is_relative_to(base) and set(base.iterdir()) == parent_files
    call("DeleteProfile", profile_id="nested-child", force=True)
    assert not child.exists() and set(base.iterdir()) == parent_files

    Registry.weight_requested.clear()
    Registry.release_weight.clear()
    with ThreadPoolExecutor(max_workers=1) as pool:
        parent = pool.submit(install, "parallel-parent", b"held weight",
                             f"http://{registry}/held.gguf", (), "new-publisher/model")
        try:
            assert Registry.weight_requested.wait(15)
            child = install("parallel-child", b"nested", nested_url, model_id="new-publisher/model/child")
        finally:
            Registry.release_weight.set()
        parent_dir = parent.result()
    assert not child.is_relative_to(parent_dir)
    assert {p.name for p in parent_dir.iterdir()} == {"model.gguf"}
    call("DeleteProfile", profile_id="parallel-child", force=True)
    assert not child.exists() and (parent_dir / "model.gguf").read_bytes() == b"held weight"
    call("DeleteProfile", profile_id="parallel-parent", force=True)
    assert not parent_dir.exists()

    external = root / "outside-model-store"
    external.mkdir()
    alias = root / "aileron/models/external-publisher"
    alias.symlink_to(external, target_is_directory=True)
    reason = install("external-child", b"nested", nested_url, model_id="external-publisher/absent/child", failure=True)
    assert "outside the user store" in reason and not list(external.iterdir())
    alias.unlink()

    with ThreadPoolExecutor(max_workers=2) as pool:
        jobs = {}
        for key in ["revision-a", "revision-b"]:
            Registry.blobs[key] = key.encode()
            jobs[key] = pool.submit(install, key, key.encode(), f"http://{registry}/{key}")
        revisions = {key: job.result() for key, job in jobs.items()}
    for key, directory in revisions.items():
        assert (directory / "model.gguf").read_bytes() == key.encode()
        assert install(key + "-copy", key.encode(), offline) == directory
        if key == "revision-a":
            (directory / "model.gguf").write_bytes(b"damaged")
            repaired = install(key, key.encode(), f"http://{registry}/{key}")
            assert repaired != directory and (repaired / "model.gguf").read_bytes() == key.encode()
            assert (directory / "model.gguf").read_bytes() == b"damaged"
            call("DeleteProfile", profile_id=key, force=True)
            assert not repaired.exists()
        else:
            call("DeleteProfile", profile_id=key, force=True)
            assert (directory / "model.gguf").read_bytes() == key.encode()
        call("DeleteProfile", profile_id=key + "-copy", force=True)
        assert not directory.exists()

    Registry.blobs["with-projector"] = b"vision"
    weights_url = f"http://{registry}/with-projector"
    projector = dict(role="mmproj", filename="mmproj.gguf", url=weights_url,
                     sha256=hashlib.sha256(b"vision").hexdigest())
    with_projector = install("image-model", b"vision", weights_url, [projector])
    text_only = install("text-model", b"vision", offline)
    assert with_projector != text_only and not (text_only / "mmproj.gguf").exists()
    assert install("image-model", b"vision", offline, [projector]) == with_projector
    call("DeleteProfile", profile_id="text-model", force=True)
    assert (with_projector / "mmproj.gguf").read_bytes() == b"vision"
    call("DeleteProfile", profile_id="image-model", force=True)

    assert "same-user" in call("PreviewProfileRemoval", profile_ids=[])["eligible"]
    call("AssignUseCase", profile_id="same-user", use_case="language.summarize")
    preview = call("PreviewProfileRemoval", profile_ids=["same-user"])
    assert "same-user" not in preview["eligible"]
    assert preview["reclaimable_bytes"] == 0
    assignments = root / "aileron/assignments.json"
    saved = assignments.with_suffix(".saved")
    assignments.rename(saved)
    assignments.mkdir()
    try:
        failed = request("AssignUseCase", profile_id="llama-cpp", use_case="language.summarize")
        assert failed["error"] == "aileron.Models.AssignmentFailed", failed
        assert failed["parameters"]["profile_id"] == "llama-cpp"
        assert request("DeleteProfile", profile_id="same-user", force=True)["error"] == "aileron.Models.ProfileRemovalFailed"
        assert (profiles / "same-user.json").is_file()
        assert "ProfileInUse" in request("DeleteProfile", profile_id="same-user", force=False)["error"]
    finally:
        assignments.rmdir()
        saved.rename(assignments)
    call("DeleteProfile", profile_id="same-user", force=True)
    assert "same-user" not in json.loads(assignments.read_text()).values()
    assert (base / "model.gguf").read_bytes() == original
    assert (packaged / "model.gguf").read_bytes() == b"upgraded"
    call("AssignUseCase", profile_id="llama-cpp", use_case="language.summarize")


def check_registration(root, request, call):
    stale = next(p for p in call("List")["profiles"] if p["profile_id"] == "old-whisper")
    assert stale["use_cases"] == [] and stale["assigned_use_cases"] == []
    models = root / "models"
    profiles = root / "aileron/profiles"
    assignments = root / "aileron/assignments.json"
    template = json.loads((models / "llama-cpp.json").read_text())
    model = models / "llama-cpp.json"
    original_manifest = model.read_bytes()
    old_profile = (profiles / model.name).read_bytes()
    updated = dict(template, use_cases=["language.extract", "language.analyze"])
    model.write_text(json.dumps(updated))
    new = "registration-check"
    (models / f"{new}.json").write_text(json.dumps(dict(updated, profile_id=new)))
    old_assignments = json.loads(assignments.read_text())
    saved = assignments.with_suffix(".before-registration")
    assignments.rename(saved)
    assignments.mkdir()
    try:
        for profile_id in ["llama-cpp", new]:
            assert "InstallFailed" in request("InstallManifest", profile_id=profile_id)["error"]
        installed = {p["profile_id"]: p for p in call("List")["profiles"]}
        assert installed["llama-cpp"]["use_cases"] == template["use_cases"]
        assert (profiles / model.name).read_bytes() == old_profile
        assert new not in installed and not (profiles / f"{new}.json").exists()
    finally:
        assignments.rmdir()
        saved.rename(assignments)
        model.write_bytes(original_manifest)
    call("InstallManifest", profile_id="llama-cpp")
    blocked = profiles / f"{new}.json"
    blocked.mkdir()
    try:
        assert "InstallFailed" in request("InstallManifest", profile_id=new)["error"]
        assert json.loads(assignments.read_text()) == old_assignments
    finally:
        blocked.rmdir()
    assert call("InstallManifest", profile_id=new)["auto_assigned"] == updated["use_cases"]
    assigned = json.loads(assignments.read_text())
    old = blocked.with_suffix(".before-delete")
    blocked.rename(old)
    blocked.mkdir()
    try:
        assert "ProfileRemovalFailed" in request("DeleteProfile", profile_id=new, force=True)["error"]
        installed = next(p for p in call("List")["profiles"] if p["profile_id"] == new)
        assert installed["assigned_use_cases"] == sorted(updated["use_cases"])
        assert json.loads(assignments.read_text()) == assigned
    finally:
        blocked.rmdir()
        old.rename(blocked)
    remaining = ["language.analyze"]
    (models / f"{new}.json").write_text(json.dumps(dict(updated, profile_id=new, use_cases=remaining)))
    call("InstallManifest", profile_id=new)
    installed = next(p for p in call("List")["profiles"] if p["profile_id"] == new)
    assert installed["assigned_use_cases"] == remaining
    assert "language.extract" not in json.loads(assignments.read_text())
    call("DeleteProfile", profile_id=new, force=True)
    (models / f"{new}.json").unlink()

    classifier = "registration-classifier"
    runtimes = root / "runtimes"
    runtime = json.loads((runtimes / "llama-cpp.json").read_text())
    (runtimes / "systemone.json").write_text(json.dumps(dict(runtime, runtime_id="systemone")))
    (models / f"{classifier}.json").write_text(json.dumps(dict(
        template, profile_id=classifier, runtime_id="systemone", use_cases=["language.classify"]
    )))
    installed = call("InstallManifest", profile_id=classifier)
    assert installed["auto_assigned"] == ["language.classify"] and not installed["conflicts"]
    assert json.loads(assignments.read_text())["language.classify"] == classifier
    (models / f"{classifier}.json").write_text(json.dumps(dict(template, profile_id=classifier)))
    call("InstallManifest", profile_id=classifier)
    row = next(p for p in call("List")["profiles"] if p["profile_id"] == classifier)
    assert not row["assigned_use_cases"]
    call("DeleteProfile", profile_id=classifier, force=False)
    assert "language.classify" not in json.loads(assignments.read_text())
    (models / f"{classifier}.json").unlink()
    (runtimes / "systemone.json").unlink()


def check_profile_recovery(root, env, daemon, call):
    profile_id = "llama-cpp"
    original = json.loads((root / "aileron/profiles/llama-cpp.json").read_text())
    replacement = dict(original, runtime_id="llama-cpp", installed_at="replacement")
    old_assignments = {"language.summarize": profile_id}
    new_assignments = {**old_assignments, "language.analyze": profile_id}
    replacement["use_cases"] = list(new_assignments)
    home = root / "recovery"
    data = home / "aileron"
    (data / "profiles").mkdir(parents=True)
    package = home / "system/models" / original["model_id"]
    shutil.copytree(original["artifact_path"], package)
    env = dict(env, AILERON_DATA_HOME=str(home), AILERON_SYSTEM_DATA_DIR=str(home / "system"))
    profile = data / "profiles/llama-cpp.json"
    assignments = data / "assignments.json"
    journal = data / "pending-profile-change.json"
    endpoint = root / "aileron.socket"

    def store(path, value):
        if value is None:
            path.unlink(missing_ok=True)
        else:
            path.write_text(json.dumps(value))

    for before, after, old, new in [
        (None, replacement, None, new_assignments),
        (original, replacement, old_assignments, new_assignments),
        (original, None, old_assignments, {}),
    ]:
        for boundary in ["journal", "assignments", "profile", "committed"]:
            committed = boundary == "committed"
            store(profile, after if boundary in ["profile", "committed"] else before)
            store(assignments, old if boundary == "journal" else new)
            store(journal, None if committed else {
                "profile_id": profile_id,
                "previous_user_profile": json.dumps(before) if before is not None else None,
                "previous_assignments": json.dumps(old) if old is not None else None,
            })
            process = subprocess.Popen([daemon], env=env, cwd=root)
            try:
                wait_for(endpoint.exists)
                recovered = next(p for p in call("List")["profiles"] if p["profile_id"] == profile_id)
                expected = after if committed else before
                expected_assignments = new if committed else old
                assert recovered["source"] == ("system" if expected is None else "user")
                assert recovered["assigned_use_cases"] == sorted(expected_assignments or {})
                assert (json.loads(profile.read_text()) if profile.exists() else None) == expected
                assert (json.loads(assignments.read_text()) if assignments.exists() else None) == expected_assignments
                assert not journal.exists()
            finally:
                process.terminate()
                process.wait(timeout=10)
                endpoint.unlink(missing_ok=True)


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

    stale = json.loads((data / "profiles/whisper-cpp.json").read_text())
    stale.update(profile_id="old-whisper", runtime_id="whisper-cpp", use_cases=["language.analyze"])
    (data / "profiles/old-whisper.json").write_text(json.dumps(stale))
    (data / "assignments.json").write_text(json.dumps({
        "language.classify": "llama-cpp",
        "language.extract": legacy_id,
        "language.analyze": "old-whisper",
    }))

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
        AILERON_DOWNLOAD_SOURCES=f"http://{registry}/objects/{{sha256}},http://{registry}/hub/{{hf_path}}",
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
    check_profile_recovery(root, env, daemon, call)
    mirror_id = "whisper-medium-q5-0"
    mirror_dir = data / "models" / mirror_id
    mirror_dir.mkdir()
    (mirror_dir / "model.bin").write_bytes(b"mirror")
    mirror = dict(
        json.loads((data / "profiles/whisper-cpp.json").read_text()),
        profile_id=mirror_id, model_id=mirror_id, artifact_path=str(mirror_dir),
        runtime_id="whisper-cpp", llmfit_model_id="openai/whisper-medium",
        discovery_repo="example/whisper-mirror",
        artifact_hashes=[dict(role="model", filename="model.bin", sha256=hashlib.sha256(b"mirror").hexdigest())],
    )
    (data / "profiles" / f"{mirror_id}.json").write_text(json.dumps(mirror))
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
        vision_path = root / "runtimes/vision-foundation.json"
        shipped = Path(__file__).resolve().parents[1] / "manifests/runtimes"
        vision = json.loads((shipped / "vision-foundation.json").read_text())
        vision_path.write_text(json.dumps(vision))
        assert any(p["profile_id"] == "yolo26n" for p in call("ListCatalog")["profiles"])
        del vision["discovery"]
        vision_path.write_text(json.dumps(vision))
        assert not any(p["profile_id"] == "yolo26n" for p in call("ListCatalog")["profiles"])
        vision_path.unlink()
        whisper_path = root / "runtimes/whisper-cpp.json"
        original = whisper_path.read_text()
        whisper = json.loads(original)
        whisper["discovery"] = json.loads((shipped / "whisper-cpp.json").read_text())["discovery"]
        whisper["discovery"]["repository"] = mirror["discovery_repo"]
        whisper_path.write_text(json.dumps(whisper))

        def mirror_can_update():
            return next(p for p in call("List")["profiles"] if p["profile_id"] == mirror_id)["can_check_updates"]

        assert mirror_can_update()
        whisper["discovery"]["quantization"] = "Q8_0"
        whisper_path.write_text(json.dumps(whisper))
        reply = request("CheckModelUpdate", profile_id=mirror_id)
        assert "no longer in the catalog" in reply["parameters"]["reason"], reply
        whisper_path.write_text(original)
        assert not mirror_can_update()
        reply = request("CheckModelUpdate", profile_id=mirror_id)
        assert "Only models installed through discovery" in reply["parameters"]["reason"], reply
        call("DeleteProfile", profile_id=mirror_id, force=True)
        nested_manifest = json.loads((root / "models/llama-cpp.json").read_text())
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
        Registry.blobs[held_digest] = b"bad content"
        held_dir = data / "models" / ("llama-cpp-held-" + held_digest[:12])
        held_dir.mkdir()
        with ThreadPoolExecutor(max_workers=1) as pool:
            install = pool.submit(
                call,
                "InstallUrlProfile",
                runtime_id="llama-cpp",
                url="https://huggingface.co/example/model/resolve/main/held.gguf",
                sha256=held_digest,
                mmproj_url="",
                mmproj_sha256="",
                use_cases=["language.summarize"],
            )
            try:
                assert Registry.weight_requested.wait(15)
                assert held_digest in Registry.transfers
                del Registry.blobs[held_digest]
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
        call("InstallManifest", profile_id="old-weights")
        new_dir = Path(json.loads((data / "profiles/old-weights.json").read_text())["artifact_path"])
        assert (new_dir / "new.gguf").read_bytes() == b"held weight"
        assert (old_weights / "notes").read_bytes() == contents
        call("DeleteProfile", profile_id="old-weights", force=True)
        (root / "models/old-weights.json").unlink()
        parent = data / "models"
        moved = data / "moved-models"
        manifest = dict(nested_manifest, profile_id="moving-model", model_id="Publisher/Model")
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
                parent.mkdir()
            finally:
                Registry.release_weight.set()
            result = install.result()
        assert "directory changed" in result["parameters"]["reason"], result
        assert not (data / "profiles/moving-model.json").exists()
        assert not list(parent.iterdir())
        parent.rmdir()
        moved.rename(parent)
        call("InstallManifest", profile_id="moving-model")
        installed = json.loads((data / "profiles/moving-model.json").read_text())
        assert (Path(installed["artifact_path"]) / "model.gguf").read_bytes() == b"held weight"
        call("DeleteProfile", profile_id="moving-model", force=True)
        manifest_path.unlink()
        transferred(initial)
        call("InstallManifest", profile_id="llama-cpp")
        check_registration(root, request, call)
        call("DeleteProfile", profile_id="old-whisper", force=False)
        check_shared_model_installs(root, registry, request, call)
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
        impact = metadata.get("removal_impact")
        assert impact and sorted(p["profile_id"] for p in impact) == sorted(metadata["used_by_profiles"])
        assert any(p["tasks"] for p in impact)
        assert "error" in request("RemoveRuntimeImage", image_id=metadata["image_id"],
                                  confirm_impact=impact[:-1])
        stale = [dict(p, tasks=[]) for p in impact]
        assert "error" in request("RemoveRuntimeImage", image_id=metadata["image_id"],
                                  confirm_impact=stale)
        assert entry.exists()
        saved_profiles = {p: p.read_bytes() for p in (data / "profiles").glob("*.json")}
        assignments = (data / "assignments.json").read_bytes()
        call("RemoveRuntimeImage", image_id=metadata["image_id"], confirm_impact=impact)
        assert not entry.exists()
        def missing():
            return {p["profile_id"] for p in call("List")["profiles"] if p["runtime_missing"]}
        assert set(metadata["used_by_profiles"]) <= missing()
        call("ReinstallRuntime", profile_id=legacy_id)
        assert entry.exists() and missing().isdisjoint(metadata["used_by_profiles"])
        journal.write_text(json.dumps({
            "new_rootfs_inode": entry.parent.stat().st_ino,
            "old_metadata_inode": None,
            "had_rootfs": False,
        }))
        assert legacy_id in missing()
        call("ReinstallRuntime", profile_id=legacy_id)
        assert not journal.exists() and legacy_id not in missing()
        assert all(p.read_bytes() == contents for p, contents in saved_profiles.items())
        assert (legacy_dir / legacy_filename).read_bytes() == contents
        assert (data / "assignments.json").read_bytes() == assignments
        Registry.transfers.clear()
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
        Registry.redirects["/part1"] = "/A-00001-of-00002.gguf"
        mixed = root / "models/mixed-shards.json"
        packaged = root / "system/models/mixed-shards"
        packaged.mkdir()
        first = packaged / artifacts[0]["filename"]
        first.write_bytes(shard)
        try:
            os.setxattr(first, "user.aileron.shard-source", b"{}")
            os.removexattr(first, "user.aileron.shard-source")
            saved_source = True
        except OSError as error:
            if error.errno != errno.ENOTSUP:
                raise
            saved_source = False
        for with_metadata in ([True, False] if saved_source else [False]):
            profile_id = "mixed-recorded" if with_metadata else "mixed-legacy"
            (root / "models" / f"{profile_id}.json").write_text(json.dumps({
                "profile_id": profile_id, "model_id": "mixed-shards",
                "runtime_id": "llama-cpp", "artifacts": artifacts,
            }))
            if with_metadata:
                os.setxattr(first, "user.aileron.shard-source", b'{"stem":"A","quantization":null}')
                user_first = data / "models/mixed-shards" / first.name
                user_first.parent.mkdir()
                user_first.write_bytes(shard)
            before = Registry.transfers.count("A-00001-of-00002.gguf")
            reply = request("InstallManifest", profile_id=profile_id)
            assert "different source models" in reply["parameters"]["reason"], reply
            fetched = Registry.transfers.count("A-00001-of-00002.gguf") - before
            assert fetched == (0 if with_metadata else 1)
            Registry.blobs["A-00002-of-00002.gguf"] = second
            Registry.redirects["/part2"] = "/A-00002-of-00002.gguf"
            call("InstallManifest", profile_id=profile_id)
            installed = json.loads((data / "profiles" / f"{profile_id}.json").read_text())
            copied = Path(installed["artifact_path"]) / first.name
            assert copied.read_bytes() == shard
            if saved_source:
                assert json.loads(os.getxattr(copied, "user.aileron.shard-source"))["stem"] == "A"
            call("DeleteProfile", profile_id=profile_id, force=True)
            Registry.redirects["/part2"] = "/B-00002-of-00002.gguf"
            if with_metadata:
                os.removexattr(first, "user.aileron.shard-source")
                user_first.unlink()
                user_first.parent.rmdir()
        offline_shards = [dict(a, url=f"http://127.0.0.1:1/part{i}") for i, a in enumerate(artifacts)]
        mixed.write_text(json.dumps({"runtime_id": "llama-cpp", "artifacts": offline_shards}))
        legacy_name = "-".join(hashlib.sha256(value).hexdigest() for value in
                               (b"mixed-shards", artifacts[1]["filename"].encode(), second))
        checkpoint = data / "models" / f".aileron-{legacy_name}.part"
        checkpoint.write_bytes(second)
        call("InstallManifest", profile_id="mixed-shards")
        assert not checkpoint.exists()
        call("DeleteProfile", profile_id="mixed-shards", force=True)
        (packaged / artifacts[1]["filename"]).write_bytes(second)
        call("InstallManifest", profile_id="mixed-shards")
        call("DeleteProfile", profile_id="mixed-shards", force=True)
        for file in packaged.iterdir():
            file.unlink()
        packaged.rmdir()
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
            snapshot = next(i for i in call("ListRuntimeImages")["images"] if i["image_ref"] == image_ref)
            assert snapshot["removal_impact"]
            call("UpdateRuntimeImage", image_ref=image_ref)
            wait_for((root / "copy-paused").exists)
            assert "error" in request("RemoveRuntimeImage", image_id=snapshot["image_id"],
                                      confirm_impact=snapshot["removal_impact"])
            assert entry.is_file()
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

        call("RefreshRuntimeUpdates")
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
