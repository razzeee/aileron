# tts-vits

Offline CPU runtime for generated llmfit VITS profiles. Aileron mounts a verified, flat Transformers snapshot read-only at `/model`; the image contains no model weights and uses local files only. Pinned uroman and phonemizer dependencies plus the espeak-ng backend cover the text-normalization modes used by the supported VITS catalog.

The runtime accepts `synthesize` requests over the private runtime Varlink interface, supports the model's default voice through an empty `voice_id`, emits mono `s16le` PCM in 50 ms chunks, and terminates each request with an empty `done=true` event. `SUPPORTED_LANGUAGES` is supplied by the generated profile when llmfit language metadata exists. Language hints accept equivalent ISO 639-1, ISO 639-3, and BCP 47 primary language identifiers.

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
