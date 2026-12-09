from types import SimpleNamespace
import unittest
from unittest.mock import Mock

from runtime import Transcriber, events, segments_with_speakers


class AttributionTests(unittest.TestCase):
    def test_turns_outside_segment_overlap_aligned_words(self):
        transcriber = Transcriber.__new__(Transcriber)
        transcriber.diarizer = Mock()
        transcriber.diarizer.process.return_value.sort_by_start_time.return_value = [
            SimpleNamespace(start=0.8, end=0.95, speaker=0),
            SimpleNamespace(start=2.05, end=2.2, speaker=1),
        ]
        words = [
            SimpleNamespace(start=0.9, end=1.3, word=" One."),
            SimpleNamespace(start=1.8, end=2.1, word=" Two."),
        ]
        segment = SimpleNamespace(start=1, end=2, text=" One. Two.", words=words)
        transcriber.asr = Mock()
        transcriber.asr.transcribe.return_value = ([segment], None)

        chunks = list(transcriber.transcribe([]))
        self.assertEqual([chunk["speaker_spans"] for chunk in chunks], [
            [{"speaker_id": 0, "start_ms": 900, "end_ms": 950}],
            [{"speaker_id": 1, "start_ms": 2050, "end_ms": 2100}],
        ])

    def test_returning_reader_and_overlap_keep_original_text(self):
        words = [
            SimpleNamespace(start=i, end=i + 1, word=text)
            for i, text in enumerate([" One.", " Two.", " Both.", " Again.", " Unknown."])
        ]
        segment = SimpleNamespace(start=0, end=5, text="".join(w.word for w in words), words=words)
        turns = [(0, 1000, 0), (1000, 3000, 1), (2500, 4000, 0)]
        chunks = list(segments_with_speakers(segment, turns))
        self.assertEqual("".join(c["token"] for c in chunks), segment.text)
        self.assertEqual([
            [span["speaker_id"] for span in c["speaker_spans"]] for c in chunks
        ], [[0], [1], [1, 0], [0], []])
        self.assertEqual(chunks[2]["speaker_spans"], [
            {"speaker_id": 1, "start_ms": 2000, "end_ms": 3000},
            {"speaker_id": 0, "start_ms": 2500, "end_ms": 3000},
        ])

    def test_incomplete_word_alignment_keeps_the_segment(self):
        segment = SimpleNamespace(start=1, end=2, text=" Original text.", words=[])
        chunks = list(segments_with_speakers(segment, [(0, 3000, 2)]))
        self.assertEqual(chunks[0]["token"], segment.text)
        self.assertEqual(chunks[0]["speaker_spans"], [
            {"speaker_id": 2, "start_ms": 1000, "end_ms": 2000}
        ])

    def test_silence_and_invalid_input_do_not_run_inference(self):
        request = {"type": "transcribe", "audio": bytes(1600)}
        self.assertEqual(list(events(request, None)), [{"done": True}])
        for overrides, code in [
            ({"language_hint": "de"}, "unsupported_language"),
            ({"task": "translate"}, "unsupported_request"),
            ({"audio": b"\x00"}, "invalid_audio"),
        ]:
            self.assertEqual(list(events(request | overrides, None))[0]["error"], code)
