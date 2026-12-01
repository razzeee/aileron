import importlib.util
from pathlib import Path
import sys
import unittest


SPEC = importlib.util.spec_from_file_location("compare", Path(__file__).resolve().parents[1] / "bench/compare.py")
compare = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(compare)


class CompareTests(unittest.TestCase):
    def test_readiness_requires_named_runtime_and_exact_marker(self):
        for line, ready in [
            ("[] ready", False),
            ("[adapter] weights not ready yet", False),
            ("[adapter] ready model=test", True),
        ]:
            with self.subTest(line=line):
                self.assertEqual(compare.is_ready_line(line), ready)

    def test_embedding_comparison_checks_dimensions_and_direction(self):
        self.assertAlmostEqual(compare.cosine([1, 2], [2, 4]), 1.0)
        self.assertAlmostEqual(compare.cosine([1, 0], [0, 1]), 0.0)
        with self.assertRaises(ValueError):
            compare.cosine([1, 2], [1])
        with self.assertRaises(ValueError):
            compare.cosine([0], [0])

    def test_actual_protocol_and_missing_token_usage(self):
        code = f"""import socket, sys
sys.path.insert(0, {str(Path(compare.wire.__file__).parent)!r})
import aileron_runtime_wire as wire
print("[fake] ready", file=sys.stderr, flush=True)
with socket.socket(fileno=0) as channel:
    for request in wire.requests(channel):
        wire.reply(channel, {{"id": request["id"], "token": "hello", "done": True}})
"""
        session = compare.Session([sys.executable, "-u", "-c", code], timeout=2)
        try:
            result = session.request({"type":"generate"})
            compare.check_result(result["events"], {"kind":"text"})
            self.assertIsNone(result["completion_tokens"])
            self.assertIsNone(result["tokens_per_second"])
            self.assertGreater(result["first_answer_seconds"], 0)
        finally:
            session.close()

    def test_workload_media_reaches_the_runtime(self):
        code = f"""import socket, sys
sys.path.insert(0, {str(Path(compare.wire.__file__).parent)!r})
import aileron_runtime_wire as wire
print("[fake] ready", file=sys.stderr, flush=True)
with socket.socket(fileno=0) as channel:
    for request in wire.requests(channel):
        if request["type"] == "transcribe":
            assert request["audio"] == b"pcm"
        else:
            assert request["input"][0]["content"][0]["image"] == "cG5n"
        wire.reply(channel, {{"id": request["id"], "token": "ok", "done": True}})
"""
        session = compare.Session([sys.executable, "-u", "-c", code], timeout=2)
        try:
            for workload in [
                {"type": "transcribe", "audio": "cGNt"},
                {"type": "generate", "input": [{"role": "user", "content": [
                    {"type": "input_image", "image": "cG5n", "mime_type": "image/png"}]}]},
            ]:
                events = session.request(workload)["events"]
                self.assertEqual(events[-1]["token"], "ok")
        finally:
            session.close()

    def test_invalid_streams_are_failures(self):
        code = f"""import socket, sys
sys.path.insert(0, {str(Path(compare.wire.__file__).parent)!r})
import aileron_runtime_wire as wire
print("[fake] ready", file=sys.stderr, flush=True)
with socket.socket(fileno=0) as channel:
    request = next(wire.requests(channel))
    if sys.argv[1] == "unterminated":
        wire.reply(channel, {{"id": request["id"], "token": "partial"}})
    else:
        event = {{"id": request["id"], "done": True, "error": None, "embedding": [1.0]}}
        wire.write_frame(channel, {{"error": "aileron.Runtime.Failed", "parameters": event}})
"""
        for case in ("unterminated", "invalid_error"):
            with self.subTest(case=case):
                session = compare.Session([sys.executable, "-u", "-c", code, case], timeout=2)
                try:
                    with self.assertRaisesRegex(RuntimeError, "before completion"):
                        session.request({"type": "embed", "prompt": "text"})
                finally:
                    session.close()

    def test_failures_are_not_included_as_fast_successes(self):
        report = compare.report({"runs":[{"backend":"reference", "results":[
            {"workload":"text", "passed":True, "seconds":2},
            {"workload":"text", "passed":False, "seconds":0.01}]}]})
        self.assertIn("1/2 | 2.000000 | 2.000000", report)


if __name__ == "__main__":
    unittest.main()
