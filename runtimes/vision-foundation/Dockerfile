ARG TORCH_IMAGE="ghcr.io/razzeee/aileron-base:torch-cpu"
ARG PREPARED_BASE=runtime-base
FROM ${TORCH_IMAGE} AS runtime-base

RUN numpy_version=$(python -c 'from importlib.metadata import version; print(version("numpy"))') \
    && pip install --no-cache-dir --index-url https://download.pytorch.org/whl/cpu "numpy==$numpy_version" torchvision==0.22.1 \
    && pip install --no-cache-dir "numpy==$numpy_version" pillow ultralytics-opencv-headless==8.4.115 \
    && pip check \
    && python -c 'from ultralytics import SAM, YOLO; from torchvision.ops import nms'

FROM rust:1-bookworm AS wire-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY runtimes/build-python-wire.sh runtimes/
RUN sh runtimes/build-python-wire.sh

FROM ${PREPARED_BASE}
WORKDIR /app
COPY --from=wire-builder /src/target/python/_aileron_runtime_wire.abi3.so ./
COPY runtimes/aileron_runtime_wire.py ./
COPY runtimes/vision-foundation/vision_foundation ./vision_foundation
COPY runtimes/vision-foundation/entrypoint.sh /entrypoint
RUN chmod 0755 /entrypoint

LABEL org.aileron.runtime="true" \
      org.aileron.runtime_id="vision-foundation" \
      org.aileron.variant="cpu" \
      org.opencontainers.image.description="Aileron Torch-based vision foundation runtime for detection, segmentation, and depth." \
      org.opencontainers.image.licenses="GPL-3.0-or-later AND AGPL-3.0-only"

ENTRYPOINT ["/entrypoint"]
