# LLM, Vision, And Whisper Runtime

New profiles use `llama-cpp` for generation, embeddings and projector-based vision, `systemone` for text classification, or `whisper-cpp` for transcription and translation. The `systemone` target pins a decision-capable llama-server and uses the private `/v1/systemone` endpoint with decision GGUF weights. These images run `/entrypoint` directly.

The Runtime Images workflow reuses published dependency images by digest across releases. For distribution package updates, run it with `refresh_bases` enabled; to update an upstream image, change its pinned digest. The same workflow rebuilds all runtime images against the resulting bases.

The default build target is the compatibility image for existing `llm-vision-whisper` profiles. This image contains a private llama-server, its Rust protocol adapter, and the
Rust whisper.cpp runtime. Its entrypoint dispatches by mounted artifacts:

| Artifacts under `/model` | Runtime binary |
|---|---|
| `model.bin` | Whisper speech transcription and translation |
| `model.gguf` plus `mmproj.gguf` | Private server for vision, OCR, detection, and language operations |
| `model.gguf` | Private server for generation, structured output, tools, and embeddings |

Model weights are not baked into the image. Model manifests download artifacts separately and reference this runtime by `runtime_id`.

## Runtime ID

```json
{
  "runtime_id": "llm-vision-whisper"
}
```

## Platforms

All variants use the [same build arguments as CI and publication](build-args.json).

| Variant | Hardware | Host requirement |
|---|---|---|
| `cpu` | CPU | No accelerator required |
| `cuda` | NVIDIA GPU | NVIDIA driver devices and `libcuda.so.1` |
| `rocm` | AMD GPU | ROCm devices and a GPU architecture supported by rocBLAS |
| `vulkan` | Vulkan GPU | Vulkan driver for NVIDIA, AMD, Intel Arc, Xe, or integrated graphics |

## Build

The published x86-64 Whisper adapters target Haswell-class instructions, including AVX2, BMI2, F16C and FMA. To build Whisper for an older CPU, build on that machine and pass `--build-arg WHISPER_NATIVE=ON`. Use that image only on compatible CPUs.

Run from the repository root. Select `llama-cpp`, `systemone`, `whisper-cpp`, or the combined compatibility target. Podman needs `--format docker` to honor the Dockerfile's Bash `SHELL` directive.

```bash
variant=cpu
target=llama-cpp
jq -er --arg variant "$variant" '.[$variant][]' runtimes/llm-vision-whisper/build-args.json | \
    podman build --format docker --build-arg-file /dev/stdin \
        -f runtimes/llm-vision-whisper/Dockerfile --target "$target" \
        -t "localhost/aileron-runtime-$target:$variant" .
```

## Runtime Manifest

Publish image refs through a runtime manifest such as `/usr/share/aileron/manifests/runtimes/llm-vision-whisper.json`:

```json
{
  "runtime_id": "llm-vision-whisper",
  "images": {
    "cpu": "docker.io/example/aileron-runtime-llm-vision-whisper:cpu",
    "cuda": "docker.io/example/aileron-runtime-llm-vision-whisper:cuda",
    "rocm": "docker.io/example/aileron-runtime-llm-vision-whisper:rocm",
    "vulkan": "docker.io/example/aileron-runtime-llm-vision-whisper:vulkan"
  }
}
```

The upstream catalog uses rolling variant tags so the daemon can check for updates. Distributions that roll out runtime updates with their catalog package can pin refs such as `image@sha256:...` in that package.

## Environment

| Variable | Default | Description |
|---|---|---|
| `MODEL_PATH` | derived from `/model/model.bin` or `/model/model.gguf` | Mounted model path |
| `MMPROJ_PATH` | `/model/mmproj.gguf` | Projection file that selects the vision runtime when present |
| `N_CTX` | `4096`, or llmfit's effective context for llmfit-backed GGUF profiles | llama.cpp context window size |
| `N_GPU_LAYERS` | `0` on CPU; `-1` on GPU variants unless llmfit selects CPU-only or the manifest sets an explicit value | llama.cpp layers to offload; daemon starts GPU variants at `-1` and retries lower values unless explicitly set |
| `N_THREADS` | all cores on CPU, up to 4 on accelerators | CPU helper threads used by llama.cpp and whisper.cpp |
| `AILERON_DEVICE` | `cpu` | Device selected by the daemon (`cpu`, `cuda`, `rocm`, or `vulkan`) |

For text-generation-only profiles on Vulkan, the adapter bounds the physical
prompt batch when a single render device reports its VRAM capacity. Long prompts
are processed in chunks within the same `N_CTX` context window. Profiles that
support embeddings retain full-context batches so that one input can be pooled
as a whole.

To benchmark an already authorized `language.summarize` app, run:

```sh
python3 runtimes/llm-vision-whisper/bench/time_generation.py \
  --socket "$XDG_RUNTIME_DIR/aileron.socket" --app-id org.aileron.Benchmark --tokens 1024
```

The report separates prewarm time, time to the first answer, and completion
time. A `null` first-answer time means no answer text arrived; check the finish
reason and token usage. For supported thinking models, `--include-reasoning`
also records time to the first reasoning event. By default each repetition
uses a fresh session. Pass `--reuse-session` to measure repeated prompts with
session-scoped prefix reuse.
