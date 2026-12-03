"""Opt-in real model checks for stack.py, using the public portal signals."""

import io
import json
import math
import os
from pathlib import Path
import subprocess
import time

import dbus


PROFILES = {
    "tesseract-fast-eng": ("tesseract", "vision.ocr"),
    "e5-small-v2-q8-0": ("llama-cpp", "language.embed"),
}


def check_ocr(call):
    from PIL import Image, ImageDraw, ImageFont

    text = "Invoice 2048\nTotal: 37 dollars"
    image = Image.new("RGB", (480, 150), "white")
    font = ImageFont.truetype("DejaVuSans.ttf", 32)
    ImageDraw.Draw(image).multiline_text((20, 15), text, fill="black", font=font)
    with os.fdopen(os.memfd_create("invalid-ocr", os.MFD_ALLOW_SEALING), "w+b") as file:
        file.write(b"\x89PNG\r\n\x1a\n")
        file.seek(0)
        call("StreamOcr", expect_failure=True, image_fd=dbus.types.UnixFd(file.fileno()), instructions="")
    for fmt, expected in (("PNG", text), ("JPEG", text), ("PNG", "")):
        encoded = io.BytesIO()
        if not expected:
            image.paste("white", (0, 0, *image.size))
        image.save(encoded, fmt)
        with os.fdopen(os.memfd_create("ocr", os.MFD_ALLOW_SEALING), "w+b") as file:
            file.write(encoded.getvalue())
            file.seek(0)
            events = call("StreamOcr", image_fd=dbus.types.UnixFd(file.fileno()), instructions="")
        output = "".join(event[2] for event in events).strip()
        assert output == expected, repr(output)
        print(f"PASS: {fmt} exact transcription: {output!r}")


def check_embeddings(call):
    inputs = (
        "query: How can I reset my password?",
        "passage: To regain access to your account, use the forgot password link.",
        "passage: Saturn has rings made of ice and rock.",
    )
    vectors = []
    pipelines = set()
    for text in inputs:
        [event] = call("StreamEmbed", text=text)
        vector = event[2]
        assert len(vector) == 384 and all(map(math.isfinite, vector)), vector
        pipelines.add(str(event[3]))
        norm = math.hypot(*vector)
        assert norm > 0
        vectors.append([value / norm for value in vector])
    assert len(pipelines) == 1 and "" not in pipelines
    related, unrelated = [sum(a * b for a, b in zip(vectors[0], v)) for v in vectors[1:]]
    assert related > unrelated, (related, unrelated)
    print(f"PASS: 384 dimensions, consistent pipeline ID, cosines {related:.4f} related, {unrelated:.4f} unrelated")


def check_profile(bus, xdp, portal, session, task, env):
    iface = xdp.get_portal_iface(bus, portal)
    events = []
    signal_name = "VisionTextReceived" if task == "vision.ocr" else "EmbeddingReceived"
    match = iface.connect_to_signal(signal_name, lambda *args: events.append(args))
    try:
        start = time.monotonic()
        response = xdp.Request(bus, iface).call("Prewarm", session_handle=session, options={})
        assert response.response == 0, response
        print(f"{task} cold portal Prewarm: {time.monotonic() - start:.3f} s")

        def call(method, *, expect_failure=False, **kwargs):
            events.clear()
            request = xdp.Request(bus, iface)
            response = request.call(method, session_handle=session, **kwargs, options={})
            if expect_failure:
                assert response.response == 2 and not events, response
                return
            assert response.response == 0, response
            assert events and events[-1][-1], events
            assert all(e[0] == request.handle and e[1] == session for e in events)
            return events

        if task == "vision.ocr":
            check_ocr(call)
        else:
            check_embeddings(call)
        try:
            report_memory(task, env)
        except (OSError, ValueError, StopIteration, subprocess.SubprocessError) as error:
            print(f"{task} runtime memory measurements unavailable: {error}")
    finally:
        match.remove()


def report_memory(task, env):
    containers = json.loads(subprocess.check_output(["crun", "list", "--format", "json"], env=env))
    if len(containers) != 1:
        raise ValueError(f"expected one active container, found {len(containers)}")
    container = containers[0]
    groups = Path(f"/proc/{container['pid']}/cgroup").read_text().splitlines()
    group = next((line[3:] for line in groups if line.startswith("0::")), "")
    if container["id"] not in group:
        raise ValueError("could not identify the runtime's private cgroup")
    root = Path("/sys/fs/cgroup") / group.lstrip("/")
    peak = int((root / "memory.peak").read_text())
    print(f"{task} runtime cgroup peak: {peak / 2**20:.1f} MiB")
    for pid in (root / "cgroup.procs").read_text().split():
        status = Path(f"/proc/{pid}/status").read_text().splitlines()
        name = next(line.split()[1] for line in status if line.startswith("Name:"))
        rss_kib = int(next(line.split()[1] for line in status if line.startswith("VmHWM:")))
        print(f"{task} {name} peak RSS: {rss_kib / 1024:.1f} MiB")
