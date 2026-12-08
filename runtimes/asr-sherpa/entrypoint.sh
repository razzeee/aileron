#!/bin/sh
export HF_HUB_OFFLINE=1 HF_HUB_DISABLE_TELEMETRY=1 HOME=/tmp PYTHONDONTWRITEBYTECODE=1
exec /usr/local/bin/python /app/runtime.py
