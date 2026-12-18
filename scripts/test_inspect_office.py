"""Offline stdlib tests for skills/office/scripts/inspect_office.py."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "skills/office/scripts/inspect_office.py"


def make_docx(path: Path) -> None:
    xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        "<w:body>"
        "<w:p><w:r><w:t>项目报告：鸿蒙适配</w:t></w:r></w:p>"
        "<w:tbl><w:tr>"
        "<w:tc><w:p><w:r><w:t>模块</w:t></w:r></w:p></w:tc>"
        "<w:tc><w:p><w:r><w:t>状态</w:t></w:r></w:p></w:tc>"
        "</w:tr><w:tr>"
        "<w:tc><w:p><w:r><w:t>MCP</w:t></w:r></w:p></w:tc>"
        "<w:tc><w:p><w:r><w:t>完成</w:t></w:r></w:p></w:tc>"
        "</w:tr></w:tbl>"
        "</w:body></w:document>"
    )
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("word/document.xml", xml)


def make_xlsx(path: Path) -> None:
    wb = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
        '<sheets><sheet name="预算" sheetId="1" r:id="rId1"/></sheets>'
        "</workbook>"
    )
    rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" '
        'Target="worksheets/sheet1.xml"/>'
        "</Relationships>"
    )
    shared = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        "<si><t>项目</t></si><si><t>合计</t></si>"
        "</sst>"
    )
    sheet = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        '<dimension ref="A1:B3"/>'
        "<sheetData>"
        '<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>金额</t></is></c></row>'
        '<row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><f>SUM(B1:B1)</f><v>42</v></c></row>'
        '<row r="3"><c r="A3" t="b"><v>1</v></c></row>'
        "</sheetData></worksheet>"
    )
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("xl/workbook.xml", wb)
        zf.writestr("xl/_rels/workbook.xml.rels", rels)
        zf.writestr("xl/sharedStrings.xml", shared)
        zf.writestr("xl/worksheets/sheet1.xml", sheet)


def make_pptx(path: Path) -> None:
    s1 = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
        'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">'
        "<p:cSld><p:spTree><p:sp><p:txBody>"
        "<a:p><a:r><a:t>第一页标题</a:t></a:r></a:p>"
        "</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"
    )
    s2 = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
        'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">'
        "<p:cSld><p:spTree><p:sp><p:txBody>"
        "<a:p><a:r><a:t>第二页正文</a:t></a:r></a:p>"
        "</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"
    )
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("ppt/slides/slide10.xml", s2)
        zf.writestr("ppt/slides/slide2.xml", s1)


class InspectOfficeTests(unittest.TestCase):
    def test_docx_xlsx_pptx_and_stdin_pipe(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            docx = root / "report.docx"
            xlsx = root / "budget.xlsx"
            pptx = root / "deck.pptx"
            make_docx(docx)
            make_xlsx(xlsx)
            make_pptx(pptx)

            # Direct CLI execution on docx
            res = subprocess.run(
                [sys.executable, str(SCRIPT), str(docx)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("paragraphs=1 tables=1", res.stdout)
            self.assertIn("项目报告：鸿蒙适配", res.stdout)
            self.assertIn("| MCP | 完成 |", res.stdout)

            # Stdin pipe mode (matching skill_read -> `python3 - <file>` workflow!)
            res_xlsx = subprocess.run(
                [sys.executable, "-", str(xlsx), "--max-rows", "2"],
                input=SCRIPT.read_text(encoding="utf-8"),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_xlsx.returncode, 0, res_xlsx.stderr)
            self.assertIn("sheets=1 (预算)", res_xlsx.stdout)
            self.assertIn("A1:项目 | B1:金额", res_xlsx.stdout)
            self.assertIn("B2:=SUM(B1:B1) [42]", res_xlsx.stdout)
            self.assertIn("truncated at 2 non-empty rows", res_xlsx.stdout)

            # Slide numeric sorting (slide2 before slide10!)
            res_pptx = subprocess.run(
                [sys.executable, str(SCRIPT), str(pptx)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_pptx.returncode, 0, res_pptx.stderr)
            self.assertIn("slides=2", res_pptx.stdout)
            self.assertLess(res_pptx.stdout.index("第一页标题"), res_pptx.stdout.index("第二页正文"))

    def test_ole2_and_corrupt_files_return_clear_errors(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            legacy = root / "old.doc"
            legacy.write_bytes(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1" + b"\x00" * 32)
            res = subprocess.run(
                [sys.executable, str(SCRIPT), str(legacy)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 1)
            self.assertIn("OLE2", res.stderr)

            bad = root / "broken.docx"
            bad.write_text("not a zip", encoding="utf-8")
            res2 = subprocess.run(
                [sys.executable, str(SCRIPT), str(bad)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res2.returncode, 1)
            self.assertIn("error:", res2.stderr)


    def test_cjk_phonetic_runs_strict_ooxml_sdt_pptx_order_and_bad_deflate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)

            # C5: CJK Excel <rPh> phonetic runs must NOT pollute cell text
            xlsx_rph = root / "cjk_rph.xlsx"
            wb = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<workbook xmlns="http://purl.oclc.org/ooxml/spreadsheetml/main" '
                'xmlns:r="http://purl.oclc.org/ooxml/officeDocument/relationships">'
                '<sheets><sheet name="StrictSheet" sheetId="1" r:id="rId1"/></sheets>'
                "</workbook>"
            )
            rels = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/worksheet" Target="worksheets\\sheet1.xml"/>'
                '<Relationship Id="rId2" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/sharedStrings" Target="customStrings.xml"/>'
                "</Relationships>"
            )
            shared = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<sst xmlns="http://purl.oclc.org/ooxml/spreadsheetml/main">'
                "<si><t>東京</t><rPh sb=\"0\" eb=\"2\"><t>トウキョウ</t></rPh></si>"
                "</sst>"
            )
            sheet = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<worksheet xmlns="http://purl.oclc.org/ooxml/spreadsheetml/main">'
                "<sheetData>"
                '<row r="1"><c r="A1" t="s"><v>0</v></c></row>'
                "</sheetData></worksheet>"
            )
            with zipfile.ZipFile(xlsx_rph, "w") as zf:
                zf.writestr("xl/workbook.xml", wb)
                zf.writestr("xl/_rels/workbook.xml.rels", rels)
                zf.writestr("xl/customStrings.xml", shared)
                zf.writestr("xl/worksheets/sheet1.xml", sheet)

            r_x = subprocess.run([sys.executable, str(SCRIPT), str(xlsx_rph)], capture_output=True, text=True, check=False)
            self.assertEqual(r_x.returncode, 0, r_x.stderr)
            self.assertIn("sheets=1 (StrictSheet)", r_x.stdout)
            self.assertIn("A1:東京", r_x.stdout)
            self.assertNotIn("トウキョウ", r_x.stdout)

            # C6 + C8: ISO Strict DOCX with <w:sdt>/<w:sdtContent>
            docx_sdt = root / "strict_sdt.docx"
            doc_xml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<w:document xmlns:w="http://purl.oclc.org/ooxml/wordprocessingml/main">'
                "<w:body><w:sdt><w:sdtContent>"
                "<w:p><w:r><w:t>封面标题文本</w:t></w:r></w:p>"
                "</w:sdtContent></w:sdt></w:body></w:document>"
            )
            with zipfile.ZipFile(docx_sdt, "w") as zf:
                zf.writestr("word/document.xml", doc_xml)
            r_d = subprocess.run([sys.executable, str(SCRIPT), str(docx_sdt)], capture_output=True, text=True, check=False)
            self.assertEqual(r_d.returncode, 0, r_d.stderr)
            self.assertIn("paragraphs=1", r_d.stdout)
            self.assertIn("封面标题文本", r_d.stdout)

            # C7: PPTX ordered by presentation.xml sldIdLst (slide2 first, slide1 second, orphan slide99 ignored)
            pptx_ord = root / "ordered.pptx"
            pres = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<p:presentation xmlns:p="http://purl.oclc.org/ooxml/presentationml/main" '
                'xmlns:r="http://purl.oclc.org/ooxml/officeDocument/relationships">'
                '<p:sldIdLst><p:sldId id="256" r:id="rId2"/><p:sldId id="257" r:id="rId1"/></p:sldIdLst>'
                "</p:presentation>"
            )
            prels = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/slide" Target="slides/slide1.xml"/>'
                '<Relationship Id="rId2" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/slide" Target="slides/slide2.xml"/>'
                "</Relationships>"
            )
            def mk_slide(txt: str) -> str:
                return (
                    '<?xml version="1.0" encoding="UTF-8"?>'
                    '<p:sld xmlns:p="http://purl.oclc.org/ooxml/presentationml/main" '
                    'xmlns:a="http://purl.oclc.org/ooxml/drawingml/main">'
                    f"<p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>{txt}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"
                )
            with zipfile.ZipFile(pptx_ord, "w") as zf:
                zf.writestr("ppt/presentation.xml", pres)
                zf.writestr("ppt/_rels/presentation.xml.rels", prels)
                zf.writestr("ppt/slides/slide1.xml", mk_slide("ACTUAL_SECOND"))
                zf.writestr("ppt/slides/slide2.xml", mk_slide("ACTUAL_FIRST"))
                zf.writestr("ppt/slides/slide99.xml", mk_slide("ORPHAN_SLIDE"))
            r_p = subprocess.run([sys.executable, str(SCRIPT), str(pptx_ord)], capture_output=True, text=True, check=False)
            self.assertEqual(r_p.returncode, 0, r_p.stderr)
            self.assertIn("slides=2", r_p.stdout)
            self.assertLess(r_p.stdout.index("ACTUAL_FIRST"), r_p.stdout.index("ACTUAL_SECOND"))
            self.assertNotIn("ORPHAN_SLIDE", r_p.stdout)

            # C9: Corrupted deflate payload returns exit 1 cleanly (no traceback)
            bad_deflate = root / "bad_deflate.docx"
            with zipfile.ZipFile(bad_deflate, "w", compression=zipfile.ZIP_DEFLATED) as zf:
                zf.writestr("word/document.xml", "x" * 2000)
            raw = bytearray(bad_deflate.read_bytes())
            for idx in range(50, min(90, len(raw) - 50)):
                raw[idx] ^= 0xFF
            bad_deflate.write_bytes(bytes(raw))
            r_bad = subprocess.run([sys.executable, str(SCRIPT), str(bad_deflate)], capture_output=True, text=True, check=False)
            self.assertEqual(r_bad.returncode, 1)
            self.assertIn("error:", r_bad.stderr)
            self.assertNotIn("Traceback", r_bad.stderr)


if __name__ == "__main__":
    unittest.main()
