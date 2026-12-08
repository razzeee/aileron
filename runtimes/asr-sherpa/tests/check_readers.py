import argparse
from collections import Counter
from contextlib import contextmanager
import socket
import subprocess
import wave

import aileron_runtime_wire as wire
import numpy as np


def read_passage(path):
    with wave.open(path, "rb") as wav:
        if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (16000, 1, 2):
            raise ValueError(f"{path}: expected a 16 kHz mono PCM16 WAV")
        return np.frombuffer(wav.readframes(wav.getnframes()), dtype="<i2") / np.float32(32768)


def transcribe(channel, samples):
    with wire.attachments() as files:
        wire.write_frame(channel, {
            "method": "aileron.Runtime.Transcribe",
            "more": True,
            "parameters": {"id": "test", "audio": files.add(samples.astype("<f4").tobytes())},
        }, files)
    spans = []
    while True:
        with wire.read_frame(channel) as (reply, _):
            assert reply and "error" not in reply, reply
            result = reply["parameters"]
            for span in result.get("speaker_spans", []):
                timing = result["timing"]
                assert timing["start_ms"] <= span["start_ms"] < span["end_ms"] <= timing["end_ms"]
                spans.append(span)
            if not reply.get("continues"):
                return spans


def main():
    parser = argparse.ArgumentParser(description="Check returning readers on the packaged worker")
    parser.add_argument("passages", nargs=3, metavar="WAV", help="Three solo passages in A/B/A order")
    args = parser.parse_args()
    passages = [read_passage(path) for path in args.passages]
    with packaged_worker() as channel:
        spans = transcribe(channel, np.concatenate(passages))
        labels = []
        offset = 0
        for passage in passages:
            end = offset + len(passage)
            durations = Counter()
            for span in spans:
                start_ms = max(offset / 16, span["start_ms"])
                end_ms = min(end / 16, span["end_ms"])
                if end_ms > start_ms:
                    durations[span["speaker_id"]] += end_ms - start_ms
            assert durations, "no speaker activity in passage"
            labels.append(durations.most_common(1)[0][0])
            offset = end
        assert labels[0] == labels[2] != labels[1], labels
        solo = {span["speaker_id"] for span in transcribe(channel, passages[1])}
        assert len(solo) == 1, solo
        print(f"Returning readers: {labels}; solo: {solo}")


@contextmanager
def packaged_worker():
    client, worker = socket.socketpair()
    with client, worker, subprocess.Popen(["/entrypoint"], stdin=worker) as process:
        worker.close()
        try:
            yield client
        finally:
            client.close()
        assert process.wait(timeout=30) == 0


if __name__ == "__main__":
    main()
