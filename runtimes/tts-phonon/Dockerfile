FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p aileron-runtime --features phonon --bin aileron-runtime-tts-phonon

FROM debian:bookworm-slim
COPY --from=builder /src/target/release/aileron-runtime-tts-phonon /entrypoint
LABEL org.aileron.runtime="true" \
      org.aileron.runtime_id="tts-phonon" \
      org.aileron.variant="cpu" \
      org.opencontainers.image.description="Aileron offline CPU Phonon text-to-speech runtime." \
      org.opencontainers.image.licenses="GPL-3.0-or-later"
ENTRYPOINT ["/entrypoint"]
