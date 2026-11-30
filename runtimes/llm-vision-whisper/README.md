# LLM, Vision, And Whisper Runtime

New profiles use `llama-cpp` for text, embeddings and projector-based vision, or `whisper-cpp` for transcription and translation. Build either image with `--target llama-cpp` or `--target whisper-cpp` using the commands below. Both run `/entrypoint` directly. CI publishes them alongside the combined image for each accelerator.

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

One Dockerfile builds all accelerator variants with build args:

| Variant | Base/build args | Hardware | Notes |
|---|---|---|---|
| `cpu` | default | CPU | Default, works everywhere |
| `cuda` | `BUILDER_IMAGE=docker.io/nvidia/cuda:13.3.0-devel-ubuntu24.04`, `CMAKE_ARGS=-DGGML_CUDA=on` | NVIDIA GPU | Requires NVIDIA driver devices and `libcuda.so.1` on host |
| `rocm` | `BUILDER_IMAGE=docker.io/rocm/dev-ubuntu-22.04:7.2.4`, `CMAKE_ARGS=-DGGML_HIP=on ...` | AMD GPU | Requires ROCm devices on host and a ROCm-supported GPU architecture |
| `vulkan` | `BUILDER_IMAGE=fedora:latest`, `FINAL_IMAGE=fedora:latest`, `CMAKE_ARGS=-DGGML_VULKAN=on` plus Vulkan packages | Vulkan GPU | NVIDIA, AMD, Intel Arc, Xe, and integrated graphics; needs a recent shader compiler for cooperative-matrix shaders |

## Build

Run all commands from the repository root. With Podman, add `--format docker`
so the builder honors the Dockerfile's Bash `SHELL` directive.

```sh
# CPU
podman build \
    -f runtimes/llm-vision-whisper/Dockerfile \
    --build-arg RUNTIME_VARIANT=cpu \
    -t docker.io/example/aileron-runtime-llm-vision-whisper:cpu \
    .

# NVIDIA CUDA
podman build \
    -f runtimes/llm-vision-whisper/Dockerfile \
    --build-arg BUILDER_IMAGE=docker.io/nvidia/cuda:13.3.0-devel-ubuntu24.04 \
    --build-arg FINAL_IMAGE=docker.io/nvidia/cuda:13.3.0-runtime-ubuntu24.04 \
    --build-arg CMAKE_ARGS="-DGGML_CUDA=on" \
    --build-arg CUDA_DOCKER_ARCH=all \
    --build-arg LDFLAGS="-L/usr/local/cuda/lib64/stubs -Wl,-rpath-link,/usr/local/cuda/lib64/stubs" \
    --build-arg RUNTIME_VARIANT=cuda \
    -t docker.io/example/aileron-runtime-llm-vision-whisper:cuda \
    .

# AMD ROCm
podman build \
    -f runtimes/llm-vision-whisper/Dockerfile \
    --build-arg BUILDER_IMAGE=docker.io/rocm/dev-ubuntu-22.04:7.2.4 \
    --build-arg FINAL_IMAGE=docker.io/library/ubuntu:22.04 \
    --build-arg APT_PACKAGES="hipblas-dev rocblas-dev" \
    --build-arg RUNTIME_APT_PACKAGES="libgomp1 libstdc++6 libgcc-s1 ca-certificates hipblas rocblas" \
    --build-arg CMAKE_ARGS="-DGGML_HIP=on -DAMDGPU_TARGETS=gfx900;gfx906;gfx908;gfx90a;gfx942;gfx950;gfx1010;gfx1011;gfx1012;gfx1030;gfx1031;gfx1032;gfx1035;gfx1036;gfx1100;gfx1101;gfx1102;gfx1103;gfx1150;gfx1151;gfx1152;gfx1153;gfx1200;gfx1201" \
    --build-arg FORCE_CMAKE=1 \
    --build-arg RUNTIME_VARIANT=rocm \
    -t docker.io/example/aileron-runtime-llm-vision-whisper:rocm \
    .

# Vulkan
podman build \
    -f runtimes/llm-vision-whisper/Dockerfile \
    --build-arg BUILDER_IMAGE=fedora:latest \
    --build-arg FINAL_IMAGE=fedora:latest \
    --build-arg APT_PACKAGES="vulkan-loader-devel glslc glslang spirv-headers-devel" \
    --build-arg RUNTIME_APT_PACKAGES="libgomp libstdc++ libgcc ca-certificates vulkan-loader mesa-vulkan-drivers" \
    --build-arg CMAKE_ARGS="-DGGML_VULKAN=on" \
    --build-arg RUNTIME_VARIANT=vulkan \
    -t docker.io/example/aileron-runtime-llm-vision-whisper:vulkan \
    .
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
