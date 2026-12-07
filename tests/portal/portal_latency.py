"""Compare client-observed streaming latency on two builds of the private stack."""

import argparse
import json
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile
import time


def measure(bus, interface, session, xdp, dbus):
    samples = []
    for index in range(6):
        request = xdp.Request(bus, interface)
        first = None

        def token_received(handle, session_handle, text, done):
            nonlocal first
            if handle == request.handle and session_handle == session.handle and text and first is None:
                first = time.perf_counter_ns()

        match = bus.add_signal_receiver(
            token_received, signal_name="TokenReceived", dbus_interface=interface.dbus_interface,
            bus_name="org.freedesktop.portal.Desktop", path="/org/freedesktop/portal/desktop",
        )
        try:
            media = dbus.Array([], signature="h")
            start = time.perf_counter_ns()
            response = request.call(
                "StreamResponse", session_handle=session.handle,
                input_json='[{"type":"input_text","text":"hello stack"}]', media_fds=media, options={},
            )
            end = time.perf_counter_ns()
            assert response is not None and response.response == 0, response
            assert first is not None, "no nonempty token received for this request"
            samples.append({
                "state": "cold" if index == 0 else "warm",
                "first_ms": (first - start) / 1e6,
                "complete_ms": (end - start) / 1e6,
            })
        finally:
            match.remove()
    return samples


def summary(results):
    lines = [
        "## Portal latency",
        "",
        "The client measures `StreamResponse` in milliseconds using the CPU stub. "
        "Timings exclude session creation. A positive change means the proposed merge was slower. "
        "Timing differences do not fail the check.",
        "",
        "| Container state | Metric | Base median and range | Proposed merge median and range | Median change |",
        "|---|---|---:|---:|---:|",
    ]
    for state in ("cold", "warm"):
        for key, label in (("first_ms", "First nonempty token"), ("complete_ms", "Completion")):
            columns = []
            medians = []
            for revision in ("base", "merge"):
                values = [row[key] for row in results[revision] if row["state"] == state]
                middle = median(values)
                medians.append(middle)
                columns.append(f"{middle:.2f} ({min(values):.2f} to {max(values):.2f})")
            base, merge = medians
            change = (merge / base - 1) * 100
            lines.append(f"| {state} | {label} | {columns[0]} | {columns[1]} | {change:+.1f}% |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", nargs=2, required=True, metavar=("FRONTEND_BUILD", "BIN_DIR"))
    parser.add_argument("--merge", nargs=2, required=True, metavar=("FRONTEND_BUILD", "BIN_DIR"))
    parser.add_argument("--summary", type=Path, required=True)
    args = parser.parse_args()
    builds = {"base": args.base, "merge": args.merge}
    results = {revision: [] for revision in builds}
    with tempfile.TemporaryDirectory() as temp:
        output = Path(temp) / "samples.json"
        for order in (("base", "merge"), ("merge", "base")) * 2:
            for revision in order:
                frontend, binaries = builds[revision]
                subprocess.run([sys.executable, Path(__file__).with_name("stack.py"), frontend,
                                "--bin-dir", binaries, "--latency-json", output], check=True)
                results[revision].extend(json.loads(output.read_text()))
    report = summary(results)
    print(report)
    with args.summary.open("a") as out:
        print(report, file=out)


if __name__ == "__main__":
    main()
