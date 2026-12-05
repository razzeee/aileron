ARG BUILDER_IMAGE="rust:1-bookworm@sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94"
ARG FINAL_IMAGE="debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e"
ARG PREPARED_BASE=runtime-base
ARG LLAMA_SERVER_REVISION="5f55650a78f92aff4d48d671423e888fac0469ff"
FROM ${BUILDER_IMAGE} AS builder

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ARG RUNTIME_VARIANT="cpu"
ARG RUNTIME_FEATURES=""
ARG APT_PACKAGES=""
ARG CMAKE_ARGS=""
ARG CUDA_DOCKER_ARCH=""
ARG FORCE_CMAKE=""
ARG LDFLAGS=""
ARG ROCM_PATH="/opt/rocm"
ARG AMDGPU_TARGETS="gfx900;gfx906;gfx908;gfx90a;gfx942;gfx950;gfx1010;gfx1011;gfx1012;gfx1030;gfx1031;gfx1032;gfx1035;gfx1036;gfx1100;gfx1101;gfx1102;gfx1103;gfx1150;gfx1151;gfx1152;gfx1153;gfx1200;gfx1201"
ARG VULKAN_HEADERS_TAG="v1.4.354"
ARG LLAMA_SERVER_REVISION
ARG LLAMA_BUILD_JOBS="2"

ENV CMAKE_ARGS="${CMAKE_ARGS}"
ENV CUDA_DOCKER_ARCH="${CUDA_DOCKER_ARCH}"
ENV FORCE_CMAKE="${FORCE_CMAKE}"
ENV LDFLAGS="${LDFLAGS}"
ENV ROCM_PATH="${ROCM_PATH}"
ENV HIP_PATH="${ROCM_PATH}"
ENV CMAKE_PREFIX_PATH="${ROCM_PATH}"
ENV LD_LIBRARY_PATH="${ROCM_PATH}/lib"
ENV AMDGPU_TARGETS="${AMDGPU_TARGETS}"
ENV PATH="${ROCM_PATH}/bin:${PATH}"

RUN set -eux; \
    if command -v apt-get >/dev/null 2>&1; then \
    apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl build-essential cmake clang libclang-dev pkg-config git ninja-build ${APT_PACKAGES} && \
    rm -rf /var/lib/apt/lists/*; \
    elif command -v dnf >/dev/null 2>&1; then \
    dnf install -y --allowerasing --setopt=install_weak_deps=False ca-certificates curl gcc gcc-c++ cmake clang-devel pkgconf-pkg-config git ninja-build ${APT_PACKAGES} && \
    dnf clean all; \
    else \
    echo "unsupported builder package manager" >&2; exit 1; \
    fi \
    && case " ${APT_PACKAGES} ${CMAKE_ARGS} " in \
    *[Vv][Uu][Ll][Kk][Aa][Nn]* ) \
    git clone --depth 1 --branch "${VULKAN_HEADERS_TAG}" https://github.com/KhronosGroup/Vulkan-Headers.git /tmp/vulkan-headers \
    && cp -r /tmp/vulkan-headers/include/* /usr/include/ \
    && rm -rf /tmp/vulkan-headers ;; \
    * ) ;; \
    esac \
    && if ! command -v cargo >/dev/null 2>&1; then \
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal; \
    fi \
    && if [ -f /usr/local/cuda/lib64/stubs/libcuda.so ] && [ ! -e /usr/local/cuda/lib64/stubs/libcuda.so.1 ]; then \
    ln -s libcuda.so /usr/local/cuda/lib64/stubs/libcuda.so.1; \
    fi

ENV PATH="/root/.cargo/bin:${PATH}"

FROM builder AS server
COPY runtimes/llm-vision-whisper/build-server.sh /build-server.sh
RUN bash /build-server.sh

FROM builder AS decision-server
ARG LLAMA_SERVER_REVISION=30322097581f70126705570def8810013787af47
COPY runtimes/llm-vision-whisper/build-server.sh /build-server.sh
RUN bash /build-server.sh

FROM builder AS runtime-builder
ARG RUNTIME_VARIANT=cpu
ARG RUNTIME_FEATURES=
ARG LLAMA_BUILD_JOBS=2
ARG WHISPER_NATIVE=OFF

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY runtimes/llm-vision-whisper/build-adapter.sh /build-adapter.sh

FROM runtime-builder AS llama-adapter
RUN --mount=type=cache,id=aileron-runtime-registry,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=aileron-runtime-registry-root,sharing=locked,target=/root/.cargo/registry \
    --mount=type=cache,id=aileron-runtime-target-${RUNTIME_VARIANT}-${WHISPER_NATIVE},sharing=locked,target=/src/target \
    bash /build-adapter.sh aileron-runtime-llm-llama-server llama-server

FROM runtime-builder AS whisper-adapter
RUN --mount=type=cache,id=aileron-runtime-registry,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=aileron-runtime-registry-root,sharing=locked,target=/root/.cargo/registry \
    --mount=type=cache,id=aileron-runtime-target-${RUNTIME_VARIANT}-${WHISPER_NATIVE},sharing=locked,target=/src/target \
    GGML_NATIVE="${WHISPER_NATIVE}" bash /build-adapter.sh aileron-runtime-asr-whisper-cpp whisper

FROM ${FINAL_IMAGE} AS runtime-base

ARG RUNTIME_VARIANT="cpu"
ARG RUNTIME_APT_PACKAGES="libgomp1 libstdc++6 libgcc-s1 ca-certificates"
ARG ROCM_PATH="/opt/rocm"

ENV XDG_CACHE_HOME=/tmp
ENV ROCM_PATH="${ROCM_PATH}"
ENV HIP_PATH="${ROCM_PATH}"
ENV LD_LIBRARY_PATH="${ROCM_PATH}/lib"
ENV PATH="${ROCM_PATH}/bin:${PATH}"

RUN set -eux; \
    if command -v apt-get >/dev/null 2>&1; then \
    if [ "$RUNTIME_VARIANT" = rocm ] && [ ! -f /etc/apt/sources.list.d/rocm.list ]; then \
        apt-get update; \
        apt-get install -y --no-install-recommends ca-certificates curl; \
        curl -fsSL https://repo.radeon.com/rocm/rocm.gpg.key -o /usr/share/keyrings/rocm.asc; \
        echo "2de99e2354646a90d9903e2a669fc4e36b02c1bbff7075c481e12d7edab2c88b  /usr/share/keyrings/rocm.asc" | sha256sum -c -; \
        echo 'deb [arch=amd64 signed-by=/usr/share/keyrings/rocm.asc] https://repo.radeon.com/rocm/apt/7.2.4 jammy main' > /etc/apt/sources.list.d/rocm.list; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends ${RUNTIME_APT_PACKAGES}; \
    rm -rf /var/lib/apt/lists/*; \
    elif command -v dnf >/dev/null 2>&1; then \
    dnf install -y --setopt=install_weak_deps=False ${RUNTIME_APT_PACKAGES}; \
    dnf clean all; \
    else \
    echo "unsupported runtime package manager" >&2; exit 1; \
    fi; \
    if [ "$RUNTIME_VARIANT" = "rocm" ]; then \
        echo "${ROCM_PATH}/lib" > /etc/ld.so.conf.d/aileron-rocm.conf; \
        ldconfig; \
    elif [ "$RUNTIME_VARIANT" = "vulkan" ]; then \
        rm -f /usr/share/vulkan/icd.d/lvp_icd*.json /usr/share/vulkan/icd.d/lavapipe*.json; \
    fi; \
    mkdir -p /usr/local/nvidia/lib64

FROM ${PREPARED_BASE} AS engine-base
ARG RUNTIME_VARIANT=cpu
LABEL org.aileron.runtime="true" org.aileron.variant="${RUNTIME_VARIANT}" org.opencontainers.image.licenses="GPL-3.0-or-later"
ENTRYPOINT ["/entrypoint"]

FROM engine-base AS whisper-cpp
COPY --link --from=whisper-adapter /runtime-bins/aileron-runtime-asr-whisper-cpp /usr/local/bin/
RUN ln -s usr/local/bin/aileron-runtime-asr-whisper-cpp /entrypoint
LABEL org.aileron.runtime_id="whisper-cpp"

FROM engine-base AS systemone
COPY --from=decision-server /runtime-bins/llama-server /usr/local/bin/
COPY --from=decision-server /runtime-licenses/ /usr/share/licenses/aileron-runtime/
COPY --from=decision-server /runtime-provenance.json /usr/share/aileron/runtime-provenance.json
COPY --link --from=llama-adapter /runtime-bins/aileron-runtime-llm-llama-server /usr/local/bin/
RUN ln -s usr/local/bin/aileron-runtime-llm-llama-server /entrypoint
LABEL org.aileron.runtime_id="systemone"

FROM engine-base AS llama-engine
ARG LLAMA_SERVER_REVISION
COPY --from=server /runtime-bins/llama-server /usr/local/bin/
COPY --from=server /runtime-licenses/ /usr/share/licenses/aileron-runtime/
COPY --from=server /runtime-provenance.json /usr/share/aileron/runtime-provenance.json
COPY --link --from=llama-adapter /runtime-bins/aileron-runtime-llm-llama-server /usr/local/bin/
LABEL org.aileron.llama-server.revision="${LLAMA_SERVER_REVISION}"

FROM llama-engine AS llama-cpp
RUN ln -s usr/local/bin/aileron-runtime-llm-llama-server /entrypoint
LABEL org.aileron.runtime_id="llama-cpp"

FROM llama-engine AS llm-vision-whisper
ARG RUNTIME_ID=llm-vision-whisper
ARG RUNTIME_DESCRIPTION="Aileron combined LLM, vision, and Whisper runtime."
COPY --link --from=whisper-adapter /runtime-bins/aileron-runtime-asr-whisper-cpp /usr/local/bin/
COPY --chmod=755 runtimes/llm-vision-whisper/entrypoint.sh /entrypoint
LABEL org.aileron.runtime_id="${RUNTIME_ID}" org.opencontainers.image.description="${RUNTIME_DESCRIPTION}"
