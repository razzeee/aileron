The shipped model catalog lives in `manifests/models/` as editable JSON files
for packagers and distributions. Include a matching `llmfit_model_id` when
available so the UI can show fit data. For models such as E5-small-v2 without
a matching entry, provide the artifact size and a minimum RAM estimate.

Additional examples can be kept here when they are useful for local testing, but
files under this directory are not loaded by Aileron's default catalog discovery.

The `tesseract-fast-eng` model and `tesseract` runtime manifests are staged here
until the first Tesseract image is published. After a successful Runtime Images
build includes Tesseract, move both JSON files into the matching release catalog
directories and run `python3 runtimes/update-catalog.py <full-build-commit-sha>`.
Ship the model and the verified runtime digest together.
