"""Pin the release catalog to the images published by one Runtime Images build."""

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path


def manifest(ref):
    return subprocess.check_output(["skopeo", "inspect", "--raw", f"docker://{ref}"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", help="full Git commit SHA of the successful build")
    args = parser.parse_args()
    if not re.fullmatch("[0-9a-f]{40}", args.revision):
        parser.error("revision must be a full lowercase Git SHA")

    catalog = Path(__file__).resolve().parents[1] / "manifests/runtimes"
    updates = {}
    paths = set(catalog.glob("*.json")) | {catalog / "asr-sherpa.json"}
    for path in sorted(paths):
        if path.exists():
            runtime = json.loads(path.read_text())
        else:
            runtime = {"runtime_id": "asr-sherpa", "images": {
                "cpu": "ghcr.io/razzeee/aileron-runtime-asr-sherpa:cpu"
            }}
        for variant, ref in runtime["images"].items():
            tagged = ref.partition("@")[0]
            repo, tag = tagged.rsplit(":", 1)
            if tag != variant:
                raise ValueError(f"{path}: expected :{variant} tag on {ref}")
            raw = manifest(f"{repo}:{args.revision}-{variant}")
            digest = "sha256:" + hashlib.sha256(raw).hexdigest()
            if manifest(f"{repo}@{digest}") != raw:
                raise ValueError(f"{repo}@{digest}: registry manifest mismatch")
            runtime["images"][variant] = f"{tagged}@{digest}"
        updates[path] = json.dumps(runtime, indent=2) + "\n"

    model = catalog.parent / "models/whisper-small-en-sherpa.json"
    if not model.exists():
        updates[model] = (catalog.parent / "examples/models" / model.name).read_text()

    for path, contents in updates.items():
        if not path.exists() or path.read_text() != contents:
            path.write_text(contents)


if __name__ == "__main__":
    main()
