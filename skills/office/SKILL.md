---
name: office
description: Inspect, read, create, and edit .docx/.xlsx/.pptx files with Python stdlib or local libraries.
---

# Office Documents (.docx / .xlsx / .pptx)

Work safely with Word, Excel, and PowerPoint files in the workspace sandbox. Keep original files untouched unless the user explicitly asks to overwrite them.

## 1. Zero-Dependency Read-Only Inspection

For fast structure and text inspection without third-party packages, load the bundled pure-stdlib helper script via `skill_read(id="builtin:office", path="scripts/inspect_office.py")`, then run it through `bash` (either piping via a quoted heredoc or saving to `/tmp/inspect_office.py`):

```bash
python3 - path/to/file.docx --max-chars 12000 <<'EOF'
<paste scripts/inspect_office.py content>
EOF
```

It uses only Python's standard library (`zipfile` + `xml.etree.ElementTree`) and supports both Transitional and ISO Strict OOXML for `.docx` (paragraphs, tables, content controls), `.xlsx` (sheets, formulas, cached values), and `.pptx` (presentation-ordered slides).

## 2. Probe Local Environment Before Editing or Converting

Run one quick probe before writing creation or editing scripts:

```bash
python3 -c "import importlib.util as u; print({m: bool(u.find_spec(m)) for m in ('docx','openpyxl','pptx','pypdf','pandas')})"
for cmd in soffice libreoffice pdftoppm; do command -v "$cmd" || true; done
```

- Legacy binary formats (`.doc`, `.xls`, `.ppt`) cannot be opened by `python-docx` / `openpyxl` / `python-pptx`; convert to `.docx`/`.xlsx`/`.pptx` with `soffice --headless --convert-to ...` when LibreOffice is available, otherwise inform the user.
- Do not run `pip install` without user permission. If a library is unavailable, use stdlib OOXML zip/XML editing for targeted changes or inform the user which package is needed.

## 3. Format Editing Rules

- **Word (`.docx`)**:
  - Update text inside individual `run.text` elements instead of assigning `paragraph.text`, which wipes run-level formatting.
  - For Chinese/CJK text, set both `run.font.name` and the East Asian font attribute (`w:rFonts w:eastAsia="..."`).
- **Excel (`.xlsx`)**:
  - `openpyxl` writes formulas without evaluating cached results. When evaluated values are needed and `soffice` is available, recalculate via LibreOffice; otherwise note that Excel/LibreOffice will recalculate on open.
  - Never overwrite an existing multi-sheet or styled workbook with `pandas.DataFrame.to_excel()` (it drops other sheets, formulas, and styles); edit in place with `openpyxl.load_workbook(...)` and save to a new path unless overwriting was requested.
- **PowerPoint (`.pptx`)**:
  - `python-pptx` cannot reliably detect overflowing text boxes. Keep slide copy concise; if `soffice` and `pdftoppm` are available, you can convert slides to PDF/PNG for user visual review.

## 4. Verify Output Before Finishing

After writing or editing an Office file, re-inspect the generated file (with `inspect_office.py` or the writing library) to confirm the archive opens cleanly and expected text, sheets, or slides are intact.
