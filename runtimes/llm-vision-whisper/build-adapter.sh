#!/bin/bash
set -euo pipefail

bin=$1
features=$2
if [[ $features == whisper ]]; then
    case "$RUNTIME_VARIANT" in
        cpu) ;;
        cuda|rocm|vulkan) features="whisper-$RUNTIME_VARIANT" ;;
        *) echo "unsupported RUNTIME_VARIANT=$RUNTIME_VARIANT" >&2; exit 1 ;;
    esac
    features=${RUNTIME_FEATURES:-$features}
fi
export CARGO_BUILD_JOBS="$LLAMA_BUILD_JOBS"
args=(--locked --release -p aileron-runtime --no-default-features --features "$features")
if [[ $RUNTIME_VARIANT == rocm ]]; then
    export CMAKE_ARGS="-DAMDGPU_TARGETS=${AMDGPU_TARGETS:?missing AMDGPU_TARGETS} ${CMAKE_ARGS:-}"
    cargo build "${args[@]}" --lib
    cargo rustc "${args[@]}" --bin "$bin" -- -C link-arg=-no-pie
else
    cargo build "${args[@]}" --bin "$bin"
fi
install -Dm755 "target/release/$bin" "/runtime-bins/$bin"
touch -d @0 "/runtime-bins/$bin"
