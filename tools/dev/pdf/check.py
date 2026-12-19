"""Exercise optional PDF pack examples using only a synthetic document."""

import shutil
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

import pandas as pd
import pdfplumber
import pytesseract
from openpyxl import load_workbook
from pdf2image import convert_from_path
from pypdf import PdfWriter
from reportlab.pdfgen.canvas import Canvas


def check(root: Path) -> None:
    commands = ("pdftotext", "pdfinfo", "pdftoppm", "qpdf", "tesseract")
    missing = [name for name in commands if not shutil.which(name)]
    if missing:
        raise SystemExit("Missing PDF commands on PATH: " + ", ".join(missing))

    labels = ["PAGE ONE", "PAGE TWO"]
    merged = root / "merged.pdf"
    with PdfWriter() as writer:
        for index, label in enumerate(labels):
            source = root / f"page-{index}.pdf"
            canvas = Canvas(str(source), pagesize=(400, 128))
            canvas.setFont("Helvetica-Bold", 40)
            canvas.drawString(50, 50, label)
            canvas.save()
            writer.append(source)
        writer.write(merged)

    subprocess.run(["qpdf", "--check", merged], check=True, timeout=15)
    text = subprocess.check_output(["pdftotext", merged, "-"], text=True, timeout=15)
    with pdfplumber.open(merged) as pdf:
        pages = [p.extract_text().strip() for p in pdf.pages]
    if pages != labels or text.split() != " ".join(labels).split():
        raise SystemExit("PDF extraction or page order mismatch")

    images = convert_from_path(merged, dpi=150, timeout=15)
    ocr = [
        pytesseract.image_to_string(page, lang="eng", config="--psm 7", timeout=15).strip()
        for page in images
    ]
    if ocr != labels:
        raise SystemExit(f"Unexpected OCR result: {ocr!r}")
    sheet = root / "pages.xlsx"
    pd.DataFrame({"page": pages}).to_excel(sheet, index=False, engine="openpyxl")
    if list(load_workbook(sheet).active.values) != [("page",), ("PAGE ONE",), ("PAGE TWO",)]:
        raise SystemExit("Spreadsheet round trip mismatch")
    print("PDF merge, validation, text extraction, OCR and spreadsheet export passed.")


if __name__ == "__main__":
    with TemporaryDirectory() as temp:
        check(Path(temp))
