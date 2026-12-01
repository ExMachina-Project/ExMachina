#!/usr/bin/env python3
"""Generate, extract, and reread small PDF, DOCX, and XLSX fixtures."""

from __future__ import annotations

import importlib
import importlib.util
from importlib import metadata
from pathlib import Path
import tempfile


REQUIRED_MODULES = {
    "pypdf": "pypdf",
    "reportlab": "reportlab",
    "docx": "python-docx",
    "openpyxl": "openpyxl",
}


def load_dependencies() -> dict[str, object]:
    loaded: dict[str, object] = {}
    missing: list[str] = []
    broken_imports: list[str] = []
    for module_name, distribution_name in REQUIRED_MODULES.items():
        try:
            loaded[module_name] = importlib.import_module(module_name)
        except ImportError as exc:
            if importlib.util.find_spec(module_name) is None:
                missing.append(distribution_name)
            else:
                broken_imports.append(f"{distribution_name}: {exc}")

    if missing or broken_imports:
        reasons = []
        if missing:
            reasons.append("missing: " + ", ".join(missing))
        if broken_imports:
            reasons.append("import failed: " + "; ".join(broken_imports))
        raise SystemExit("BLOCKED: document dependencies unavailable (" + "; ".join(reasons) + ")")

    for distribution_name in REQUIRED_MODULES.values():
        print(f"dependency {distribution_name}=={metadata.version(distribution_name)}")
    return loaded


def validate_pdf(directory: Path, modules: dict[str, object]) -> None:
    canvas_module = importlib.import_module("reportlab.pdfgen.canvas")
    reader_class = modules["pypdf"].PdfReader
    path = directory / "fixture.pdf"
    marker = "ExMachina PDF fixture roundtrip"

    canvas = canvas_module.Canvas(str(path), pagesize=(300, 200))
    canvas.drawString(24, 150, marker)
    canvas.save()
    extracted = "\n".join(page.extract_text() or "" for page in reader_class(path).pages)
    if marker not in extracted:
        raise AssertionError(f"PDF text extraction did not find {marker!r}: {extracted!r}")
    print("PASS PDF generated and text extracted")


def validate_docx(directory: Path, modules: dict[str, object]) -> None:
    document_class = modules["docx"].Document
    path = directory / "fixture.docx"
    marker = "ExMachina DOCX fixture roundtrip"

    document = document_class()
    document.add_paragraph(marker)
    document.save(path)
    reread = document_class(path)
    extracted = "\n".join(paragraph.text for paragraph in reread.paragraphs)
    if marker not in extracted:
        raise AssertionError(f"DOCX text extraction did not find {marker!r}: {extracted!r}")
    print("PASS DOCX generated and text extracted")


def validate_xlsx(directory: Path, modules: dict[str, object]) -> None:
    workbook_class = modules["openpyxl"].Workbook
    load_workbook = modules["openpyxl"].load_workbook
    path = directory / "fixture.xlsx"
    marker = "ExMachina XLSX fixture roundtrip"

    workbook = workbook_class()
    sheet = workbook.active
    sheet["A1"] = marker
    sheet["B1"] = 42
    workbook.save(path)
    reread = load_workbook(path, read_only=True, data_only=True)
    try:
        sheet = reread.active
        if sheet["A1"].value != marker or sheet["B1"].value != 42:
            raise AssertionError(
                f"XLSX values did not roundtrip: {sheet['A1'].value!r}, {sheet['B1'].value!r}"
            )
    finally:
        reread.close()
    print("PASS XLSX generated and values reread")


def main() -> None:
    modules = load_dependencies()
    with tempfile.TemporaryDirectory(prefix="exm-doc-validation-") as temporary_directory:
        directory = Path(temporary_directory)
        validate_pdf(directory, modules)
        validate_docx(directory, modules)
        validate_xlsx(directory, modules)
    print("PASS all declared document formats validated")


if __name__ == "__main__":
    main()
