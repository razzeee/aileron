FROM python:3.12-slim-bookworm@sha256:44cf1793efa7c7a476bb0f2cff81443f4a072c90c1cb127e2924933daa3e8c64 AS runtime-base

ENV PIP_DISABLE_PIP_VERSION_CHECK=1 \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    HF_HUB_OFFLINE=1 \
    TRANSFORMERS_OFFLINE=1 \
    XDG_CACHE_HOME=/tmp

RUN pip install --no-cache-dir --index-url https://download.pytorch.org/whl/cpu torch==2.7.1 \
    && pip install --no-cache-dir numpy==2.3.1 \
    && torch_dir="$(python -c 'import sysconfig; print(sysconfig.get_path("platlib") + "/torch")')" \
    && rm -rf "$torch_dir/test" \
    && rm -f "$torch_dir"/bin/test_* "$torch_dir"/bin/*StoreTest
