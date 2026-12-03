#!/bin/sh
set -eu
export OMP_THREAD_LIMIT=1
exec /usr/bin/python3 /app/ocr.py
