"""Compare offline discovery with a base revision's dependencies and the working tree's."""

import argparse
from collections import defaultdict
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib


ROOT = Path(__file__).resolve().parents[1]


def discover(workspace, revision=None):
    for name in ("Cargo.toml", "Cargo.lock"):
        if revision:
            data = subprocess.check_output(["git", "show", f"{revision}:{name}"], cwd=ROOT)
        else:
            data = (ROOT / name).read_bytes()
        (workspace / name).write_bytes(data)

    lock = tomllib.loads((workspace / "Cargo.lock").read_text())
    (version,) = [p["version"] for p in lock["package"] if p["name"] == "llmfit-core"]
    output = workspace / f"{'before' if revision else 'after'}.json"
    result = subprocess.run(
        [
            "cargo", "test", "--frozen", "--quiet", "--manifest-path", workspace / "Cargo.toml",
            "-p", "aileron-daemon", "--lib", "--", "--ignored", "--exact",
            "manifests::tests::export_discovery",
        ],
        cwd=ROOT,
        env={
            "CARGO_TARGET_DIR": str(ROOT / "target"),
            **os.environ,
            "AILERON_DISCOVERY_OUTPUT": str(output),
        },
        stdout=subprocess.PIPE,
        text=True,
    )
    if result.returncode or not output.exists():
        sys.exit(f"Discovery failed for llmfit-core {version}:\n{result.stdout}")
    return version, json.loads(output.read_text())


def unique_index(rows, key):
    groups = defaultdict(list)
    for row in rows:
        groups[key(row)].append(row)
    return {k: group[0] for k, group in groups.items() if k and len(group) == 1}


def differences(a, b):
    if a["id"] != b["id"]:
        yield f"id -> {b['id']}"
    for field in ("model", "runtime"):
        if a[field] != b[field]:
            yield f"{field} {a[field]} -> {b[field]}"
    for field in ("tasks", "sources"):
        lost = sorted(set(a[field]) - set(b[field]))
        if lost:
            yield f"lost {field}: {', '.join(lost)}"
    if a["gib"] != b["gib"] and not 0.8 * a["gib"] < b["gib"] < 1.2 * a["gib"]:
        yield f"disk {a['gib']:.3g} -> {b['gib']:.3g} GiB"


def compare(before, after):
    old = {row["id"]: row for row in before}
    new = {row["id"]: row for row in after}
    changes = []
    # Match stable models first, even if a different model takes over an ID.
    for basis, key in (
        ("model", lambda r: (r["runtime"], r["model"])),
        ("id", lambda r: r["id"]),
        ("sources", lambda r: (r["runtime"], frozenset(r["sources"])) if r["sources"] else None),
    ):
        left = unique_index(before, key)
        right = unique_index(after, key)
        for match in left.keys() & right.keys():
            a, b = left[match], right[match]
            if a["id"] not in old or b["id"] not in new:
                continue
            del old[a["id"]], new[b["id"]]
            details = list(differences(a, b))
            if basis == "sources":
                details.insert(0, "possible rename (same sources)")
            if details:
                changes.append(f"{a['id']}: {'; '.join(details)}")
    changes.extend(f"{profile}: removed ({row['model']})" for profile, row in old.items())
    return sorted(changes), len(new)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="Git revision before the llmfit-core upgrade")
    parser.add_argument(
        "--base-code", action="store_true",
        help="Use the base revision's crates for the first run if the llmfit API changed",
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        workspace = Path(directory)
        for name in ("crates", "manifests"):
            shutil.copytree(ROOT / name, workspace / name)
        baseline = workspace
        if args.base_code:
            baseline = workspace / "baseline"
            archive = subprocess.check_output(["git", "archive", args.base, "crates"], cwd=ROOT)
            with tarfile.open(fileobj=io.BytesIO(archive)) as files:
                files.extractall(baseline, filter="data")
            shutil.copytree(ROOT / "manifests", baseline / "manifests")
        previous, before = discover(baseline, args.base)
        current, after = discover(workspace)
    changes, added = compare(before, after)
    print(f"llmfit-core {previous} -> {current}: {len(before)} -> {len(after)} profiles, "
          f"{added} added, {len(changes)} to review")
    for change in changes:
        print(change)
    return int(bool(changes))


if __name__ == "__main__":
    sys.exit(main())
