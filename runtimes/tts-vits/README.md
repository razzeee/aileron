# tts-vits

This CPU runtime synthesizes speech offline with generated llmfit VITS
profiles. Aileron mounts a verified, flat Transformers snapshot read-only at
`/model`. The image contains no model weights. It uses pinned versions of
uroman and phonemizer with espeak-ng for the catalog's text normalization modes.

Send a `synthesize` request over the private runtime Varlink interface. Leave
`voice_id` empty for the model's default voice. The runtime emits mono `s16le`
PCM in 50 ms chunks, then sends an empty `done=true` event.

The generated profile sets `SUPPORTED_LANGUAGES` when llmfit provides language
metadata. Language hints accept equivalent ISO 639-1, ISO 639-3 and BCP 47
primary language identifiers.

Run the deterministic unit tests from this directory with:

```sh
PYTHONPATH="$(sh ../build-python-wire.sh):." python3 -m unittest discover -s tests
```

To build from the repository root using the same CPU Torch layer as Vision Foundation:

```sh
podman build -f runtimes/torch-cpu/Dockerfile -t localhost/aileron-torch:cpu .
podman build --build-arg TORCH_IMAGE=localhost/aileron-torch:cpu \
  -f runtimes/tts-vits/Dockerfile -t localhost/aileron-runtime-tts-vits:cpu .
```
