# Stub runtime

Use the stub to test the daemon, portal and clients together without loading
a model. It implements Aileron's runtime Varlink protocol.

The stub returns deterministic responses for requests including `generate`,
`generate_structured`, `embed`, `transcribe`, `synthesize`, `describe`, `ocr`,
`detect`, `segment` and `depth`. To test streaming or WAV output, call
`synthesize`. It sends 24 kHz mono `s16le` PCM in frame-aligned chunks,
then sends a terminal event.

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

## Runtime manifest

Publish the image ref through a runtime manifest file such as `/usr/share/aileron/manifests/runtimes/stub.json`:

```json
{
  "runtime_id": "stub",
  "images": {
    "cpu": "ghcr.io/<owner>/aileron-runtime-stub:cpu"
  }
}
```

## Model profile

The stub needs no model files. Use a model manifest with an empty `artifacts` list. The [portal integration tests](../../tests/portal/README.md) run the stub with a private frontend and daemon.
