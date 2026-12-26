import copy
import json
import os
from pathlib import Path
import subprocess
import unittest
import uuid


HERE = Path(__file__).resolve().parent
FIXTURES = HERE.parents[1] / "crates/aileron-assist/tests/bin"


def capture(fixture, entry, gdm):
    binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/aileron-assist"
    result = subprocess.run(
        [binary, "check", "services", "--no-ai", "--json"],
        env=dict(os.environ, PATH=f"{FIXTURES}:{os.environ['PATH']}", FIXTURE=fixture),
        capture_output=True,
        timeout=10,
    )
    report = json.loads(result.stdout)
    uuid.UUID(report["boot_id"])
    boot = str(uuid.uuid4())
    return dict(report, boot_id=boot, boot=boot, entry=entry, gdm=gdm, status=result.returncode)


class Recovery(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.records = [
            capture("healthy", "old", "active"),
            capture("desktop", "new", "failed"),
            capture("recovered", "old", "active"),
        ]

    def verify(self, records, expected):
        result = subprocess.run(
            ["jq", "-esf", HERE / "recovery.jq"],
            input="\n".join(map(json.dumps, records)),
            text=True,
            capture_output=True,
            timeout=5,
        )
        self.assertEqual(result.returncode, 0 if expected else 1, result.stderr)
        self.assertEqual(result.stdout.strip(), json.dumps(expected))

    def test_recovery(self):
        self.verify(self.records, True)

    def test_missing_boot(self):
        self.verify(self.records[:2], False)

    def test_insufficient_evidence(self):
        for field, value in [
            ("boot", self.records[0]["boot"]),
            ("boot", "invalid"),
            ("boot_id", "unrelated"),
            ("entry", "old"),
            ("entry", ""),
            ("status", 0),
            ("gdm", "active"),
            ("ai_availability", "available"),
            ("target", "remote"),
            ("checks", []),
            ("gaps", ["denied"]),
            ("outcome", "success"),
            ("evidence", []),
            ("findings", ["Failed: unrelated.service"]),
        ]:
            with self.subTest(field=field, value=value):
                records = copy.deepcopy(self.records)
                failed = records[1]
                if field in failed:
                    failed[field] = value
                else:
                    failed["checks"][0][field] = value
                if field == "boot":
                    failed["boot_id"] = value
                self.verify(records, False)


if __name__ == "__main__":
    unittest.main()
