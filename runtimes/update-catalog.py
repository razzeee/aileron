"""Pin runtime images or Ultralytics checkpoints in the release catalog."""

import argparse
import hashlib
import json
import re
import subprocess
import urllib.request
from pathlib import Path


def manifest(ref):
    return subprocess.check_output(["skopeo", "inspect", "--raw", f"docker://{ref}"])


def pin_vision_assets(discovery, tag):
    url = f"https://api.github.com/repos/ultralytics/assets/releases/tags/{tag}"
    with urllib.request.urlopen(url, timeout=30) as response:
        release = json.load(response)
    if release["tag_name"] != tag:
        raise ValueError(f"Expected Ultralytics release {tag}")
    assets = {asset["name"]: asset for asset in release["assets"]}
    base = f"https://github.com/ultralytics/assets/releases/download/{tag}"
    for checkpoint in discovery["assets"]:
        name = checkpoint["name"]
        asset = assets.get(name)
        if not asset or asset["browser_download_url"] != f"{base}/{name}":
            raise ValueError(f"Missing checkpoint {name} in {tag}")
        digest = asset.get("digest") or ""
        if not re.fullmatch("sha256:[0-9a-f]{64}", digest) or asset["size"] <= 0:
            raise ValueError(f"Missing digest or size for {name} in {tag}")
        checkpoint.update(sha256=digest.removeprefix("sha256:"), size_bytes=asset["size"])
    discovery["release"] = base


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument(
        "revision", nargs="?", help="full Git commit SHA of the successful build"
    )
    source.add_argument(
        "--ultralytics-release", metavar="TAG", help="pin vision checkpoints from this release"
    )
    args = parser.parse_args()
    catalog = Path(__file__).resolve().parents[1] / "manifests/runtimes"
    if args.ultralytics_release is not None:
        if not re.fullmatch(r"v\d+\.\d+\.\d+", args.ultralytics_release):
            parser.error("expected a release tag such as v8.4.0")
        path = catalog / "vision-foundation.json"
        runtime = json.loads(path.read_text())
        pin_vision_assets(runtime["discovery"], args.ultralytics_release)
        path.write_text(json.dumps(runtime, indent=2) + "\n")
        return

    if not re.fullmatch("[0-9a-f]{40}", args.revision):
        parser.error("revision must be a full lowercase Git SHA")
    updates = {}
    for path in sorted(catalog.glob("*.json")):
        runtime = json.loads(path.read_text())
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

    for path, contents in updates.items():
        if path.read_text() != contents:
            path.write_text(contents)


if __name__ == "__main__":
    main()
