FROM rust:1-bookworm AS wire-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY runtimes/build-python-wire.sh runtimes/
RUN sh runtimes/build-python-wire.sh

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update && apt-get install -y --no-install-recommends python3-tesserocr python3-pil \
    && rm -rf /var/lib/apt/lists/*
COPY --from=wire-builder /src/target/python/_aileron_runtime_wire.abi3.so /app/
COPY runtimes/aileron_runtime_wire.py runtimes/tesseract/ocr.py /app/
COPY --chmod=755 runtimes/tesseract/entrypoint.sh /entrypoint
LABEL org.aileron.runtime="true" \
      org.aileron.runtime_id="tesseract" \
      org.aileron.variant="cpu" \
      org.opencontainers.image.description="Aileron CPU runtime for printed-text recognition with Tesseract."
ENTRYPOINT ["/entrypoint"]
