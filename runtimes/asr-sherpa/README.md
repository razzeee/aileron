# English transcription with speaker attribution

Assign `whisper-small-en-sherpa` to `speech.transcribe` for English recordings
on a CPU. Whisper transcribes the 16 kHz mono audio. Sherpa-ONNX uses
the same audio to identify returning speakers within the clip. Once installed,
the profile works offline without a Hugging Face token, a voice sample from
each speaker, or a speaker count.

The worker groups consecutive words by the speakers active during those words.
`speaker_spans` reports the predicted activity within each text segment. A
speaker ID has meaning only within the submitted recording. When two speakers
overlap, the spans do not tell you which speaker said which word.

The [model manifest](../../manifests/examples/models/whisper-small-en-sherpa.json)
pins the weights and tokenizer. The model publishers are
[Systran](https://huggingface.co/Systran/faster-whisper-small.en),
[pyannote](https://huggingface.co/pyannote/segmentation-3.0) (MIT segmentation
weights), and [3D-Speaker](https://modelscope.cn/models/iic/speech_eres2net_base_sv_zh-cn_3dspeaker_16k)
(Apache-2.0 ERes2Net-Base embeddings).

Build the image from the repository root with
`podman build -t aileron-runtime-asr-sherpa:cpu -f runtimes/asr-sherpa/Dockerfile .`.
The Runtime Images workflow publishes the CPU image. After publication,
`runtimes/update-catalog.py` adds the pinned runtime and model to the release
catalog together.

To test the packaged worker with real audio, mount the installed weights
and three 16 kHz mono PCM16 WAV files in A/B/A order. Use two different passages for the
returning reader. The check submits the combined recording and then a solo
clip on the same connection. It runs locally and downloads nothing.
On an SELinux-enforcing host, add `--security-opt label=disable` to this local
check so the container can read the fixtures without relabeling them.

```sh
podman run --rm --network none --read-only --tmpfs /tmp \
  -v "$MODEL_DIR:/model:ro" -v "$PASSAGE_DIR:/audio:ro" \
  -v "$PWD/runtimes/asr-sherpa/tests:/checks:ro" \
  -e PYTHONPATH=/app --entrypoint python aileron-runtime-asr-sherpa:cpu \
  /checks/check_readers.py /audio/a1.wav /audio/b.wav /audio/a2.wav
```
