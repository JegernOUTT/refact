# Optional PDF skill environment

Use this for PDF examples in an approved shell, **not** in the restricted Code Mode
interpreter. It does not install a skill or change the engine's PATH. From the
repository root, start in a fresh checkout with `uv` and Python 3.13:

```bash
cd tools/dev/pdf
uv venv --python 3.13 .venv
uv pip install --python .venv/bin/python -r requirements.txt
```

Add `--offline` to both `uv` commands if the interpreter and wheels are cached.
For the full check, the shell also needs Poppler (`pdfinfo`, `pdftoppm`,
`pdftotext`), `qpdf`, and Tesseract with English data. If those are on PATH,
run `.venv/bin/python check.py`. This creates synthetic PDFs in a temporary
directory, merges them, verifies text and page order, OCRs rendered pages, and
checks spreadsheet export. It never reads your documents.

## Ubuntu 22.04 x86-64 without system-wide installation

On Jammy with Poppler and the base shared libraries already installed, download
missing packages from the configured, authenticated distribution archives and
extract them under the ignored virtual environment. Run once from `tools/dev/pdf`:

```bash
(
  set -eu
  mkdir .venv/debs
  cd .venv/debs
  apt-get download qpdf libqpdf28 tesseract-ocr tesseract-ocr-eng tesseract-ocr-osd liblept5 libtesseract4
  for deb in ./*.deb; do dpkg-deb -x "$deb" ../native; done
)
```

Use a subshell so these binaries and libraries are visible only to the example.
Replace `python check.py` with the desired PDF script or command after checking.

```bash
(
  export PATH="$PWD/.venv/bin:$PWD/.venv/native/usr/bin:$PATH"
  export LD_LIBRARY_PATH="$PWD/.venv/native/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  export TESSDATA_PREFIX="$PWD/.venv/native/usr/share/tesseract-ocr/4.00/tessdata"
  python check.py
)
```

Package names, library paths and language data vary by distribution. A successful
check in this shell does not satisfy a missing engine-side `requires.bins` check.
