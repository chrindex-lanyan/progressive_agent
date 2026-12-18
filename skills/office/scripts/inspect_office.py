#!/usr/bin/env python3
"""Read-only structure and text inspector for .docx, .xlsx, and .pptx files.

Uses only the Python standard library (zipfile + xml.etree.ElementTree).
Supports both Transitional and ISO Strict OOXML namespaces.
"""
from __future__ import annotations

import argparse
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path
import posixpath
import re
import sys
import xml.etree.ElementTree as ET
import zipfile
import zlib

MAX_XML_BYTES = 16 * 1024 * 1024
OLE2_MAGIC = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"

REL_ID_ATTRS = (
    "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}id",
    "{http://purl.oclc.org/ooxml/officeDocument/relationships}id",
)
SLIDE_RE = re.compile(r"^ppt/slides/slide(\d+)\.xml$")


@dataclass(frozen=True)
class InspectOptions:
    max_chars: int = 12_000
    max_rows: int = 50


def _local(tag: str) -> str:
    if "}" in tag:
        return tag.rsplit("}", 1)[1]
    return tag


def _rel_id(elem: ET.Element) -> str:
    for attr in REL_ID_ATTRS:
        val = elem.attrib.get(attr)
        if val:
            return val
    return ""


def read_xml_member(zf: zipfile.ZipFile, member: str) -> ET.Element:
    info = zf.getinfo(member)
    if info.file_size > MAX_XML_BYTES:
        raise ValueError(f"XML member too large ({info.file_size} bytes): {member}")
    with zf.open(info) as handle:
        raw = handle.read(MAX_XML_BYTES + 1)
    if len(raw) > MAX_XML_BYTES:
        raise ValueError(f"XML member exceeded {MAX_XML_BYTES} bytes: {member}")
    return ET.fromstring(raw)


def _resolve_zip_target(base_dir: str, target: str) -> str | None:
    unix_target = target.replace("\\", "/")
    cleaned = unix_target.lstrip("/")
    joined = cleaned if unix_target.startswith("/") else posixpath.join(base_dir, unix_target)
    normalized = posixpath.normpath(joined)
    if normalized.startswith("..") or normalized.startswith("/"):
        return None
    return normalized


def _load_rels(zf: zipfile.ZipFile, rels_path: str, base_dir: str) -> tuple[dict[str, str], dict[str, str]]:
    """Return (id -> target, type_suffix -> target) mappings for an OOXML .rels file."""
    by_id: dict[str, str] = {}
    by_type: dict[str, str] = {}
    if rels_path not in zf.namelist():
        return by_id, by_type
    rel_root = read_xml_member(zf, rels_path)
    for rel in rel_root:
        if _local(rel.tag) != "Relationship":
            continue
        rid = rel.attrib.get("Id")
        target = rel.attrib.get("Target")
        if not rid or not target:
            continue
        if rel.attrib.get("TargetMode", "").lower() == "external":
            continue
        resolved = _resolve_zip_target(base_dir, target)
        if resolved:
            by_id[rid] = resolved
            rtype = rel.attrib.get("Type", "")
            if "/" in rtype:
                by_type[rtype.rsplit("/", 1)[1]] = resolved
    return by_id, by_type


def _docx_paragraph_text(elem: ET.Element) -> str:
    parts: list[str] = []
    for node in elem.iter():
        name = _local(node.tag)
        if name == "t" and node.text:
            parts.append(node.text)
        elif name == "tab":
            parts.append("\t")
        elif name in ("br", "cr"):
            parts.append("\n")
    return "".join(parts).strip()


def _iter_docx_blocks(container: ET.Element) -> Iterator[tuple[str, ET.Element]]:
    """Yield (kind, element) for paragraphs and tables, descending into <w:sdt>/<w:sdtContent>."""
    for child in container:
        name = _local(child.tag)
        if name in ("p", "tbl"):
            yield name, child
        elif name == "sdt":
            for sub in child:
                if _local(sub.tag) == "sdtContent":
                    yield from _iter_docx_blocks(sub)


def _docx_cell_text(cell: ET.Element) -> str:
    parts: list[str] = []
    for kind, elem in _iter_docx_blocks(cell):
        if kind == "p":
            text = _docx_paragraph_text(elem)
            if text:
                parts.append(text)
        elif kind == "tbl":
            nested = _docx_table_inline(elem)
            if nested:
                parts.append(nested)
    return " / ".join(parts).replace("|", "\\|")


def _docx_table_inline(tbl: ET.Element) -> str:
    rows: list[str] = []
    for child in tbl:
        if _local(child.tag) != "tr":
            continue
        cells = [_docx_cell_text(c) for c in child if _local(c.tag) == "tc"]
        if any(cells):
            rows.append(" ; ".join(cells))
    return " // ".join(rows)


def inspect_docx(zf: zipfile.ZipFile, filename: str) -> str:
    root = read_xml_member(zf, "word/document.xml")
    body = next((c for c in root if _local(c.tag) == "body"), None)
    if body is None:
        raise ValueError("Missing word/document.xml body")

    blocks: list[str] = []
    para_count = 0
    table_count = 0
    for kind, child in _iter_docx_blocks(body):
        if kind == "p":
            text = _docx_paragraph_text(child)
            if text:
                para_count += 1
                blocks.append(text)
        elif kind == "tbl":
            table_count += 1
            rows_out: list[str] = [f"[Table {table_count}]"]
            for row in child:
                if _local(row.tag) != "tr":
                    continue
                cells = [_docx_cell_text(c) for c in row if _local(c.tag) == "tc"]
                if cells:
                    rows_out.append("| " + " | ".join(cells) + " |")
            blocks.append("\n".join(rows_out))

    header = f"[docx] {filename} | paragraphs={para_count} tables={table_count}"
    return header + ("\n\n" + "\n\n".join(blocks) if blocks else "\n(empty)")


def _xlsx_rich_text(container: ET.Element) -> str:
    """Extract visible text from <si> or <is>, ignoring <rPh> phonetic runs."""
    parts: list[str] = []
    for child in container:
        name = _local(child.tag)
        if name == "t" and child.text:
            parts.append(child.text)
        elif name == "r":
            for sub in child:
                if _local(sub.tag) == "t" and sub.text:
                    parts.append(sub.text)
    return "".join(parts)


def _load_shared_strings(zf: zipfile.ZipFile, rels_by_type: dict[str, str]) -> list[str]:
    members = set(zf.namelist())
    target = rels_by_type.get("sharedStrings") or "xl/sharedStrings.xml"
    if target not in members:
        return []
    root = read_xml_member(zf, target)
    return [_xlsx_rich_text(si) for si in root if _local(si.tag) == "si"]


def _cell_display(cell: ET.Element, shared: list[str]) -> str:
    cell_type = cell.attrib.get("t", "")
    formula_el = next((c for c in cell if _local(c.tag) == "f"), None)
    val_el = next((c for c in cell if _local(c.tag) == "v"), None)
    is_el = next((c for c in cell if _local(c.tag) == "is"), None)
    formula = (formula_el.text or "").strip() if formula_el is not None else ""

    value = ""
    if cell_type == "s" and val_el is not None and val_el.text is not None:
        try:
            idx = int(val_el.text)
            value = shared[idx] if 0 <= idx < len(shared) else val_el.text
        except ValueError:
            value = val_el.text
    elif cell_type == "inlineStr" and is_el is not None:
        value = _xlsx_rich_text(is_el)
    elif cell_type == "b" and val_el is not None:
        value = "TRUE" if val_el.text == "1" else "FALSE"
    elif val_el is not None and val_el.text is not None:
        value = val_el.text

    if formula:
        return f"={formula} [{value}]" if value else f"={formula}"
    return value


def inspect_xlsx(zf: zipfile.ZipFile, filename: str, opts: InspectOptions) -> str:
    wb = read_xml_member(zf, "xl/workbook.xml")
    rels_by_id, rels_by_type = _load_rels(zf, "xl/_rels/workbook.xml.rels", "xl")
    shared = _load_shared_strings(zf, rels_by_type)

    sheet_nodes = [
        node
        for sheets in wb
        if _local(sheets.tag) == "sheets"
        for node in sheets
        if _local(node.tag) == "sheet"
    ]
    sheet_names = [s.attrib.get("name", "?") for s in sheet_nodes]
    sections: list[str] = [
        f"[xlsx] {filename} | sheets={len(sheet_nodes)} ({', '.join(sheet_names)})"
    ]
    members = set(zf.namelist())

    for node in sheet_nodes:
        name = node.attrib.get("name", "?")
        target = rels_by_id.get(_rel_id(node))
        if not target or target not in members:
            sections.append(f"--- Sheet: {name} (missing xml) ---")
            continue
        sheet_xml = read_xml_member(zf, target)
        dim_el = next((c for c in sheet_xml if _local(c.tag) == "dimension"), None)
        dim = dim_el.attrib.get("ref", "") if dim_el is not None else ""
        lines: list[str] = [f"--- Sheet: {name}" + (f" ({dim})" if dim else "") + " ---"]
        sheet_data = next((c for c in sheet_xml if _local(c.tag) == "sheetData"), None)
        rows = [r for r in sheet_data if _local(r.tag) == "row"] if sheet_data is not None else []
        shown = 0
        for row in rows:
            vals = [
                f"{c.attrib.get('r', '')}:{v}"
                for c in row
                if _local(c.tag) == "c" and (v := _cell_display(c, shared)) != ""
            ]
            if not vals:
                continue
            shown += 1
            if shown > opts.max_rows:
                lines.append(f"... (truncated at {opts.max_rows} non-empty rows; total rows={len(rows)})")
                break
            lines.append(" | ".join(vals))
        if shown == 0:
            lines.append("(empty)")
        sections.append("\n".join(lines))

    return "\n\n".join(sections)


def _ordered_pptx_slides(zf: zipfile.ZipFile) -> list[str]:
    members = set(zf.namelist())
    if "ppt/presentation.xml" in members:
        pres = read_xml_member(zf, "ppt/presentation.xml")
        rels_by_id, _ = _load_rels(zf, "ppt/_rels/presentation.xml.rels", "ppt")
        ordered: list[str] = []
        for sld_list in pres:
            if _local(sld_list.tag) != "sldIdLst":
                continue
            for sld in sld_list:
                if _local(sld.tag) != "sldId":
                    continue
                target = rels_by_id.get(_rel_id(sld))
                if target and target in members:
                    ordered.append(target)
        if ordered:
            return ordered
    # Fallback if presentation.xml or rels are absent.
    fallback: list[tuple[int, str]] = []
    for name in members:
        match = SLIDE_RE.match(name)
        if match:
            fallback.append((int(match.group(1)), name))
    fallback.sort(key=lambda item: item[0])
    return [name for _, name in fallback]


def inspect_pptx(zf: zipfile.ZipFile, filename: str) -> str:
    slide_members = _ordered_pptx_slides(zf)
    sections: list[str] = [f"[pptx] {filename} | slides={len(slide_members)}"]
    for idx, member in enumerate(slide_members, start=1):
        root = read_xml_member(zf, member)
        lines: list[str] = [f"--- Slide {idx} ---"]
        for para in root.iter():
            if _local(para.tag) != "p":
                continue
            parts: list[str] = []
            for node in para.iter():
                name = _local(node.tag)
                if name == "t" and node.text:
                    parts.append(node.text)
                elif name == "br":
                    parts.append("\n")
            text = "".join(parts).strip()
            if text:
                lines.append(text)
        if len(lines) == 1:
            lines.append("(no text)")
        sections.append("\n".join(lines))
    return "\n\n".join(sections)


def inspect_file(path: Path, opts: InspectOptions) -> str:
    if not path.is_file():
        raise FileNotFoundError(f"File not found: {path}")
    with path.open("rb") as handle:
        magic = handle.read(8)
    if magic == OLE2_MAGIC:
        raise ValueError(
            "OLE2 binary Office file (.doc/.xls/.ppt) or password-protected OOXML; "
            "convert with LibreOffice (soffice --headless) or decrypt first."
        )

    suffix = path.suffix.lower()
    with zipfile.ZipFile(path, "r") as zf:
        names = set(zf.namelist())
        if suffix == ".docx" or "word/document.xml" in names:
            output = inspect_docx(zf, path.name)
        elif suffix == ".xlsx" or "xl/workbook.xml" in names:
            output = inspect_xlsx(zf, path.name, opts)
        elif suffix == ".pptx" or "ppt/presentation.xml" in names or any(SLIDE_RE.match(n) for n in names):
            output = inspect_pptx(zf, path.name)
        else:
            raise ValueError(f"Unsupported or unrecognized Office archive: {path.name}")

    if len(output) > opts.max_chars:
        output = output[: opts.max_chars].rstrip() + f"\n... [truncated at {opts.max_chars} chars]"
    return output


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Read-only stdlib inspector for .docx, .xlsx, and .pptx files."
    )
    parser.add_argument("file", type=Path, help="Path to Office file")
    parser.add_argument("--max-chars", type=int, default=12_000, help="Max output characters")
    parser.add_argument("--max-rows", type=int, default=50, help="Max non-empty rows per xlsx sheet")
    args = parser.parse_args(argv)
    if args.max_chars < 100 or args.max_rows < 1:
        sys.stderr.write("error: --max-chars must be >= 100 and --max-rows >= 1\n")
        return 2
    try:
        text = inspect_file(args.file, InspectOptions(max_chars=args.max_chars, max_rows=args.max_rows))
    except (
        OSError,
        zipfile.BadZipFile,
        zlib.error,
        RuntimeError,
        NotImplementedError,
        ET.ParseError,
        KeyError,
        ValueError,
    ) as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 1
    sys.stdout.write(text + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
