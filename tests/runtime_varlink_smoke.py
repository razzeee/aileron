import base64
import struct
import json
from pathlib import Path
import socket
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtimes"))
import aileron_runtime_wire as wire


def main(binary):
    client, peer = socket.socketpair()
    with client, peer, subprocess.Popen([binary], stdin=peer) as proc:
        try:
            peer.close()
            client.setsockopt(socket.SOL_SOCKET, socket.SO_RCVTIMEO, struct.pack("@ll", 5, 0))
            wire.write_frame(client, {"method":"org.varlink.service.GetInfo"})
            with wire.read_frame(client) as (info, _):
                assert "aileron.Runtime" in info["parameters"]["interfaces"]
            wire.write_frame(client, {"method":"org.varlink.service.GetInterfaceDescription",
                                      "parameters":{"interface":"aileron.Runtime"}})
            with wire.read_frame(client) as (frame, _):
                description = frame["parameters"]["description"]
                assert "method Detect(" in description and "detections: []Detection" in description
            with wire.attachments() as files:
                wire.write_frame(client, {"method":"aileron.Runtime.Detect",
                                          "parameters":{"id":"image","image":files.add(b"image")}}, files)
            with wire.read_frame(client) as (frame, _):
                assert not frame.get("continues")
                assert frame["parameters"]["detections"][0]["label"] == "stub object"
            wire.write_frame(client, {"method":"aileron.Runtime.Embed", "parameters":{"id":"invalid"}})
            with wire.read_frame(client) as (frame, _):
                assert frame["error"] == "aileron.Runtime.Failed"
                assert frame["parameters"]["id"] == "invalid"
            for request in [
                {"type":"generate", "prompt":"hello world"},
                {"type":"generate_structured", "prompt":"extract", "response_format":{
                    "type":"json_schema", "schema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}},
                {"type":"transcribe", "audio":base64.b64encode(bytes(64)).decode("ascii")},
                {"type":"transcribe", "task":"translate", "audio":base64.b64encode(bytes(64)).decode("ascii")},
            ]:
                request["id"] = request["type"]
                wire.call(client, request)
                events = []
                while True:
                    with wire.read_frame(client) as (frame, _):
                        assert "error" not in frame, frame
                        event = frame["parameters"]
                        assert event["id"] == request["id"]
                        events.append(event)
                        assert bool(frame.get("continues")) != bool(event.get("done"))
                        if event.get("done"):
                            break
                if request["type"] == "generate":
                    assert "".join(e["token"] for e in events) == "hello world"
                elif request["type"] == "generate_structured":
                    assert "name" in json.loads(events[-1]["result"])
                elif request["type"] == "transcribe":
                    verb = "translation" if request.get("task") == "translate" else "transcription"
                    assert "".join(e["token"] for e in events) == f"Stub {verb}: audio received."
            client.close()
            assert proc.wait(timeout=5) == 0
        finally:
            if proc.poll() is None:
                proc.kill()


if __name__ == "__main__":
    main(sys.argv[1])
