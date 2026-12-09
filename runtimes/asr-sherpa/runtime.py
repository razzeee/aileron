import os
from bisect import bisect_left, bisect_right
from pathlib import Path
import socket
import sys
from itertools import accumulate, groupby
from typing import NamedTuple

import aileron_runtime_wire as wire
import numpy as np


class SpeakerTurn(NamedTuple):
    start_ms: int
    end_ms: int
    speaker_id: int


def intersections(turns, start, end):
    return [
        {"speaker_id": speaker, "start_ms": max(start, left), "end_ms": min(end, right)}
        for left, right, speaker in turns
        if left < end and start < right and start < end
    ]


def segments_with_speakers(segment, turns):
    words = segment.words
    if not words or "".join(word.word for word in words) != segment.text:
        groups = [(segment.start, segment.end, segment.text)]
    else:
        def speakers(word):
            spans = intersections(turns, round(word.start * 1000), round(word.end * 1000))
            return frozenset(span["speaker_id"] for span in spans)

        groups = []
        for _, group in groupby(words, speakers):
            group = list(group)
            groups.append((group[0].start, group[-1].end, "".join(word.word for word in group)))
    for start, end, text in groups:
        if text:
            left, right = round(start * 1000), round(end * 1000)
            yield {
                "token": text,
                "timing": {"start_ms": left, "end_ms": right},
                "speaker_spans": intersections(turns, left, right),
            }


class Transcriber:
    def __init__(self, directory):
        import sherpa_onnx as sherpa
        from faster_whisper import WhisperModel

        threads = max(1, min(4, len(os.sched_getaffinity(0))))
        self.asr = WhisperModel(str(directory), device="cpu", compute_type="int8",
                                local_files_only=True, cpu_threads=threads)
        config = sherpa.OfflineSpeakerDiarizationConfig(
            segmentation=sherpa.OfflineSpeakerSegmentationModelConfig(
                pyannote=sherpa.OfflineSpeakerSegmentationPyannoteModelConfig(
                    model=str(directory / "segmentation.onnx")
                ),
                num_threads=threads,
            ),
            embedding=sherpa.SpeakerEmbeddingExtractorConfig(
                model=str(directory / "embedding.onnx"), num_threads=threads
            ),
            clustering=sherpa.FastClusteringConfig(num_clusters=-1, threshold=0.5),
            min_duration_on=0.3,
            min_duration_off=0.5,
        )
        if not config.validate():
            raise ValueError("Invalid Sherpa speaker diarization configuration")
        self.diarizer = sherpa.OfflineSpeakerDiarization(config)

    def transcribe(self, audio):
        turns = [
            SpeakerTurn(round(turn.start * 1000), round(turn.end * 1000), turn.speaker)
            for turn in self.diarizer.process(audio).sort_by_start_time()
        ]
        starts = [turn.start_ms for turn in turns]
        latest_ends = list(accumulate((turn.end_ms for turn in turns), max))
        segments, _ = self.asr.transcribe(audio, language="en", word_timestamps=True,
                                          condition_on_previous_text=False, vad_filter=False)
        for segment in segments:
            start, end = segment.start, segment.end
            for word in segment.words or ():
                start = min(start, word.start)
                end = max(end, word.end)
            first = bisect_right(latest_ends, round(start * 1000))
            last = bisect_left(starts, round(end * 1000))
            yield from segments_with_speakers(segment, turns[first:last])


def events(request, engine):
    if request["type"] != "transcribe" or request.get("task") not in (None, "transcribe"):
        yield {"error": "unsupported_request", "reason": "This profile only transcribes English"}
        return
    hint = (request.get("language_hint") or "").lower().replace("_", "-").split("-")[0]
    if hint not in ("", "en", "eng"):
        yield {"error": "unsupported_language", "reason": "This profile supports English only"}
        return
    raw = request.get("audio")
    if not isinstance(raw, bytes) or len(raw) % 4:
        yield {"error": "invalid_audio", "reason": "Expected mono 16 kHz f32le audio"}
        return
    audio = np.frombuffer(raw, dtype="<f4")
    if not np.isfinite(audio).all():
        yield {"error": "invalid_audio", "reason": "Audio contains a non-finite sample"}
        return
    if audio.any():
        yield from engine.transcribe(audio)
    yield {"done": True}


def main():
    engine = Transcriber(Path(os.environ.get("MODEL_DIR", "/model")))
    print("[aileron-asr-sherpa] ready", file=sys.stderr, flush=True)
    with socket.fromfd(0, socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        for request in wire.requests(channel):
            try:
                for event in events(request, engine):
                    wire.reply(channel, {"id": request["id"], **event})
            except Exception as exc:
                wire.reply(channel, {"id": request["id"], "error": "inference_failed", "reason": str(exc)})


if __name__ == "__main__":
    main()
