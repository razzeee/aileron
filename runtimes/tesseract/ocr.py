import io
import socket
import sys

import aileron_runtime_wire as wire
from PIL import Image
from tesserocr import OEM, PyTessBaseAPI


def recognize(api, request):
    if request["type"] != "ocr":
        return {"error": "unsupported_request", "reason": "Tesseract only supports OCR"}

    try:
        with Image.open(io.BytesIO(request["image"]), formats=("PNG", "JPEG")) as image:
            if image.width * image.height > 16_000_000:
                return {"error": "invalid_input", "reason": "OCR images must be at most 16 megapixels"}
            api.SetImage(image)
    except (OSError, ValueError, Image.DecompressionBombError):
        return {"error": "invalid_input", "reason": "Expected a PNG or JPEG image"}
    try:
        return {"token": api.GetUTF8Text()}
    finally:
        api.Clear()


def main():
    with (
        PyTessBaseAPI(path="/model", lang="eng", oem=OEM.LSTM_ONLY) as api,
        socket.fromfd(0, socket.AF_UNIX, socket.SOCK_STREAM) as channel,
    ):
        print("[aileron-tesseract] ready", file=sys.stderr, flush=True)
        for request in wire.requests(channel):
            try:
                result = recognize(api, request)
            except RuntimeError:
                result = {"error": "inference_failed", "reason": "Text recognition failed"}
            wire.reply(channel, {"id": request["id"], "done": True, **result})


if __name__ == "__main__":
    main()
