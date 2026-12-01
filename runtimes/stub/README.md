# Stub Runtime

This runtime implements the Aileron runtime Varlink protocol without loading a model. It is intended for end-to-end tests of the daemon, portal, and clients.

The stub supports the runtime Varlink request types with deterministic fake responses, including `generate`, `generate_structured`, `embed`, `transcribe`, `synthesize`, `describe`, `ocr`, `detect`, `segment`, and `depth`. Synthesis returns deterministic 24 kHz mono `s16le` PCM in multiple frame-aligned chunks followed by a terminal event, so callers can test streaming and WAV output without model weights.

Run all commands below from the repository root.

## Runtime ID

```json
{
  "runtime_id": "stub"
}
```

## Build

```sh
podman build -f runtimes/stub/Dockerfile -t docker.io/example/aileron-runtime-stub:cpu .
```

The project also publishes this runtime to GHCR from the runtime image workflow:

```sh
podman pull ghcr.io/<owner>/aileron-runtime-stub:cpu
```

## Runtime Manifest

Publish the image ref through a runtime manifest file such as `/usr/share/aileron/manifests/runtimes/stub.json`:

```json
{
  "runtime_id": "stub",
  "images": {
    "cpu": "ghcr.io/<owner>/aileron-runtime-stub:cpu"
  }
}
```

## Model Profile

The stub needs no model files. Use a model manifest with an empty `artifacts` list. The [portal integration tests](../../tests/portal/README.md) run the stub with a private frontend and daemon.
