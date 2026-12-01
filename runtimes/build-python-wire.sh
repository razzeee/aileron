#!/bin/sh
# Print the directory to add to PYTHONPATH when running outside an image.
set -eu
cd "$(dirname "$0")/.."
target=${CARGO_TARGET_DIR:-"$PWD/target"}
PYO3_BUILD_EXTENSION_MODULE=1 PYO3_NO_PYTHON=1 cargo rustc --locked --release \
    --target-dir "$target" -p aileron-runtime-wire --features python --lib --crate-type cdylib
mkdir -p "$target/python"
cp "$target/release/libaileron_runtime_wire.so" "$target/python/_aileron_runtime_wire.abi3.so"
realpath "$target/python"
