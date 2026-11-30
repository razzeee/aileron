ARG TORCH_IMAGE="ghcr.io/razzeee/aileron-base:torch-cpu"
ARG PREPARED_BASE=runtime-base
FROM ${TORCH_IMAGE} AS runtime-base

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends espeak-ng; \
    rm -rf /var/lib/apt/lists/*

RUN pip install --no-cache-dir transformers==4.53.2 safetensors==0.5.3 \
      phonemizer==3.3.0 pycountry==26.2.16 uroman==1.3.1.1 \
    && pip check \
    && python -c 'from transformers import VitsModel'
FROM ${PREPARED_BASE}
WORKDIR /app
COPY runtimes/tts-vits/tts_vits ./tts_vits
COPY runtimes/tts-vits/entrypoint.sh /entrypoint
RUN chmod 0755 /entrypoint

LABEL org.aileron.runtime="true" \
      org.aileron.runtime_id="tts-vits" \
      org.aileron.variant="cpu" \
      org.opencontainers.image.description="Aileron offline CPU VITS text-to-speech runtime." \
      org.opencontainers.image.licenses="GPL-3.0-or-later"

ENTRYPOINT ["/entrypoint"]
