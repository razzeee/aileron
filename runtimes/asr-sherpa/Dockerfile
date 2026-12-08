FROM rust:1-bookworm AS wire-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY runtimes/build-python-wire.sh runtimes/
RUN sh runtimes/build-python-wire.sh

FROM python:3.12-slim-bookworm@sha256:44cf1793efa7c7a476bb0f2cff81443f4a072c90c1cb127e2924933daa3e8c64
ENV HF_HUB_OFFLINE=1 HF_HUB_DISABLE_TELEMETRY=1 HOME=/tmp XDG_CACHE_HOME=/tmp \
    PYTHONUNBUFFERED=1 PYTHONDONTWRITEBYTECODE=1
RUN apt-get update && apt-get install -y --no-install-recommends libgomp1 && \
    rm -rf /var/lib/apt/lists/* && \
    pip install --no-cache-dir sherpa-onnx==2.0.3 faster-whisper==1.2.1 && \
    python -c 'from sherpa_onnx import OfflineSpeakerDiarization; from faster_whisper import WhisperModel'
WORKDIR /app
COPY --from=wire-builder /src/target/python/_aileron_runtime_wire.abi3.so ./
COPY runtimes/aileron_runtime_wire.py runtimes/asr-sherpa/runtime.py ./
LABEL org.aileron.runtime="true" org.aileron.runtime_id="asr-sherpa" org.aileron.variant="cpu" \
      org.opencontainers.image.licenses="GPL-3.0-or-later"
COPY --chmod=755 runtimes/asr-sherpa/entrypoint.sh /entrypoint
ENTRYPOINT ["/entrypoint"]
