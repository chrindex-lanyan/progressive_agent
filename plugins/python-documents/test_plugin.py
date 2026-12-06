"""Real-format and hostile-input tests, run explicitly in the plugin environment."""
import base64
import builtins
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import random
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zipfile

SCRIPT = Path(__file__).with_name('run.py')
SPEC = importlib.util.spec_from_file_location('document_plugin', SCRIPT)
plugin = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(plugin)


def fixtures():
    from docx import Document
    from openpyxl import Workbook
    from pptx import Presentation
    from pptx.util import Inches
    from pypdf import PdfWriter
    from pypdf.generic import DecodedStreamObject, DictionaryObject, NameObject
    result = {}
    document = Document()
    document.add_paragraph('First paragraph: 原件 <script>')
    table = document.add_table(rows=1, cols=2)
    table.cell(0, 0).text = 'left'
    table.cell(0, 1).text = 'right'
    document.add_paragraph('Last paragraph')
    buffer = io.BytesIO(); document.save(buffer); result['docx'] = buffer.getvalue()
    book = Workbook(); sheet = book.active; sheet.title = 'Data'
    sheet.append(['name', 'amount', 'formula'])
    sheet.append(['hello', 2, '=B2*3'])
    book.create_sheet('Second').append(['second sheet'])
    buffer = io.BytesIO(); book.save(buffer); result['xlsx'] = buffer.getvalue(); book.close()
    deck = Presentation()
    slide = deck.slides.add_slide(deck.slide_layouts[6])
    slide.shapes.add_textbox(0, 0, Inches(3), Inches(1)).text = 'First slide'
    shape = slide.shapes.add_table(1, 2, 0, Inches(1), Inches(3), Inches(1))
    shape.table.cell(0, 0).text = 'slide left'; shape.table.cell(0, 1).text = 'slide right'
    deck.slides.add_slide(deck.slide_layouts[6]).shapes.add_textbox(0, 0, Inches(3), Inches(1)).text = 'Second slide'
    buffer = io.BytesIO(); deck.save(buffer); result['pptx'] = buffer.getvalue()
    writer = PdfWriter()
    for body in [b'First PDF page', b'Second PDF page']:
        page = writer.add_blank_page(width=300, height=400)
        font = DictionaryObject({NameObject('/Type'): NameObject('/Font'),
            NameObject('/Subtype'): NameObject('/Type1'), NameObject('/BaseFont'): NameObject('/Helvetica')})
        page[NameObject('/Resources')] = DictionaryObject({NameObject('/Font'): DictionaryObject({NameObject('/F1'): writer._add_object(font)})})
        stream = DecodedStreamObject(); stream.set_data(b'BT /F1 12 Tf 10 100 Td (' + body + b') Tj ET')
        page[NameObject('/Contents')] = writer._add_object(stream)
    buffer = io.BytesIO(); writer.write(buffer); result['pdf'] = buffer.getvalue()
    return result


def params(fmt, raw, **selection):
    return {'format': fmt, 'data': base64.b64encode(raw).decode(), 'sha256': hashlib.sha256(raw).hexdigest(),
            'start': 1, 'limit': 10, 'output_bytes': plugin.MAX_OUTPUT, **selection}


def request(method, body, ordinal=1):
    return {'jsonrpc': '2.0', 'id': ordinal, 'method': method, 'params': body}


def call(body=None, initialize=None, method='document.inspect'):
    rows = [request('initialize', {'protocol_version': 1} if initialize is None else initialize)]
    if body is not None:
        rows.append(request(method, body, 2))
    process = subprocess.run([sys.executable, '-I', '-B', '-u', str(SCRIPT)],
        input=b''.join(plugin.encode(row) + b'\n' for row in rows), stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, timeout=30, env={})
    return process, [json.loads(line) for line in process.stdout.splitlines()]


def alter_zip(raw, name, data):
    target = io.BytesIO()
    with zipfile.ZipFile(io.BytesIO(raw)) as original, zipfile.ZipFile(target, 'w', compression=zipfile.ZIP_DEFLATED) as changed:
        for info in original.infolist():
            if info.filename != name:
                changed.writestr(info, original.read(info))
        changed.writestr(name, data)
    return target.getvalue()


def write_params(fmt, operations, source=None, **overrides):
    result = {'format': fmt, 'operations': operations, 'max_bytes': plugin.MAX_WRITE_BYTES}
    if source is not None:
        result.update(data=base64.b64encode(source).decode('ascii'),
                      sha256=hashlib.sha256(source).hexdigest())
    return {**result, **overrides}


def pdf_with_jbig2_page_stream():
    from pypdf import PdfWriter
    from pypdf.generic import EncodedStreamObject, NameObject
    book = PdfWriter()
    page = book.add_blank_page(300, 400)
    content = EncodedStreamObject()
    content._data = b'not a JBIG2 stream'
    content[NameObject('/Filter')] = NameObject('/JBIG2Decode')
    page[NameObject('/Contents')] = book._add_object(content)
    source = io.BytesIO()
    book.write(source)
    return source.getvalue()


class DocumentTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.samples = fixtures()
        cls.hello = plugin.capabilities()
        for format in cls.hello['formats'].values():
            if not format['inspect']:
                raise AssertionError('Install the pinned test environment explicitly before running format tests')

    def inspect(self, fmt, *, raw: bytes | None = None, **selection):
        source = self.samples[fmt] if raw is None else raw
        process, replies = call(params(fmt, source, **selection))
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(len(replies), 2)
        self.assertNotIn('error', replies[1], replies[1])
        result = replies[1]['result']
        self.assertEqual(result['sha256'], hashlib.sha256(source).hexdigest())
        self.assertEqual(result['limitations'], replies[0]['result']['formats'][fmt]['limitations'])
        self.assertTrue(result['untrusted']); self.assertFalse(result['writes'])
        return result

    def refusal(self, fmt, raw, code, **selection):
        process, replies = call(params(fmt, raw, **selection))
        self.assertEqual(process.returncode, 0)
        self.assertEqual(replies[-1]['error']['data']['code'], code)
        self.assertNotIn('Traceback', process.stderr.decode())

    def test_docx_preserves_body_order_and_local_block_selection(self):
        full = self.inspect('docx')
        self.assertEqual([u['kind'] for u in full['units']], ['paragraph', 'table', 'paragraph'])
        self.assertIn('原件 <script>', full['units'][0]['text'])
        page = self.inspect('docx', start=2, limit=1)
        self.assertEqual(page['units'][0]['rows'][0][1]['text'], 'right')
        self.assertEqual(page['next_start'], 3)

    def test_xlsx_preserves_formula_text_and_sheet_row_column_selection(self):
        page = self.inspect('xlsx', start=2, limit=1, column_start=2, column_limit=2)
        self.assertEqual([cell['value'] for cell in page['units'][0]['cells']], [2, '=B2*3'])
        self.assertFalse(page['structure']['formula_calculation'])
        second = self.inspect('xlsx', sheet=2, limit=1, column_limit=1)
        self.assertEqual(second['units'][0]['cells'][0]['value'], 'second sheet')

    def test_pptx_returns_slide_text_tables_and_local_slide(self):
        full = self.inspect('pptx')
        self.assertEqual(full['total_units'], 2)
        self.assertEqual(full['units'][0]['shapes'][0]['text'], 'First slide')
        self.assertEqual(full['units'][0]['shapes'][1]['rows'][0][0]['text'], 'slide left')
        page = self.inspect('pptx', start=2, limit=1)
        self.assertEqual(page['units'][0]['shapes'][0]['text'], 'Second slide')

    def test_pdf_returns_text_geometry_and_selected_page(self):
        page = self.inspect('pdf', start=2, limit=1)
        self.assertEqual(page['units'][0]['text'], 'Second PDF page')
        self.assertEqual(page['units'][0]['width'], 300)
        self.assertEqual(page['units'][0]['height'], 400)
        self.assertIsNone(page['next_start'])

    def test_pdf_rejects_rotation_outside_quarter_turns(self) -> None:
        from pypdf import PdfWriter
        from pypdf.generic import NameObject, NumberObject

        writer = PdfWriter()
        page = writer.add_blank_page(300, 400)
        page[NameObject('/Rotate')] = NumberObject(45)
        with io.BytesIO() as buffer:
            writer.write(buffer)
            self.refusal('pdf', buffer.getvalue(), 'document_parse_failed')

    def test_capabilities_distinguish_office_write_and_pdf_readiness(self):
        process, replies = call()
        self.assertEqual(process.returncode, 0)
        self.assertEqual(len(replies), 1)
        hello = replies[0]['result']
        self.assertEqual(set(hello['formats']), {'docx', 'xlsx', 'pptx', 'pdf'})
        self.assertEqual(hello['operations'], ['document.inspect', 'document.write', 'document.validate'])
        self.assertTrue(hello['writes'])
        self.assertFalse(hello['os_sandbox'])
        self.assertEqual(hello['limits']['write_bytes'], 8 * 1024 * 1024)
        self.assertEqual(hello['limits']['write_operations'], 128)
        self.assertEqual(hello['limits']['write_spec_bytes'], 256 * 1024)
        for name, format in hello['formats'].items():
            self.assertTrue(format['inspect'])
            self.assertTrue(format['edit'])
            self.assertEqual(format['generate'], name != 'pdf')

    def test_missing_and_incompatible_dependency_disable_only_affected_format(self):
        actual = importlib.metadata.version
        def missing(name):
            if name == 'pypdf': raise importlib.metadata.PackageNotFoundError(name)
            return actual(name)
        with mock.patch.object(plugin.importlib.metadata, 'version', side_effect=missing):
            hello = plugin.capabilities()
        self.assertFalse(hello['formats']['pdf']['inspect'])
        self.assertTrue(hello['formats']['docx']['inspect'])
        with mock.patch.object(plugin.importlib.metadata, 'version', return_value='0.0.0'):
            hello = plugin.capabilities()
        self.assertFalse(any(item['inspect'] for item in hello['formats'].values()))
        self.assertEqual(hello['formats']['pdf']['dependencies'][0]['code'], 'incompatible_dependency')

    def test_protocol_major_unknown_fields_and_duplicate_keys_are_rejected(self):
        _, replies = call(initialize={'protocol_version': 2})
        self.assertEqual(replies[0]['error']['data']['code'], 'unsupported_protocol')
        _, replies = call(initialize={'protocol_version': 1, 'unexpected': True})
        self.assertEqual(replies[0]['error']['data']['code'], 'invalid_params')
        result = subprocess.run([sys.executable, '-I', '-B', str(SCRIPT)],
            input=b'{"jsonrpc":"2.0","id":1,"id":1,"method":"initialize","params":{"protocol_version":1}}\n',
            capture_output=True, timeout=10, env={})
        self.assertEqual(json.loads(result.stdout)['error']['data']['code'], 'invalid_request')

    def test_native_library_diagnostics_stay_off_protocol_stdout(self):
        driver = """import os, runpy, sys
module = runpy.run_path(sys.argv[1])
original = module['capabilities']
def noisy_capabilities():
    os.write(1, b'native diagnostic')
    return original()
module['main'].__globals__['capabilities'] = noisy_capabilities
module['main']()
"""
        proc = subprocess.run([sys.executable, '-I', '-B', '-c', driver, str(SCRIPT)],
            input=plugin.encode(request('initialize', {'protocol_version': 1})) + b'\n',
            capture_output=True, timeout=10, check=True)
        self.assertIn(b'native diagnostic', proc.stderr)
        self.assertEqual(json.loads(proc.stdout)['result']['protocol_version'], 1)

    def test_hash_mismatch_and_paths_urls_are_not_accepted(self):
        body = params('pdf', self.samples['pdf']); body['sha256'] = '0' * 64
        _, replies = call(body)
        self.assertEqual(replies[1]['error']['data']['code'], 'document_source_mismatch')
        for name in ['path', 'url', 'output_path']:
            body = params('pdf', self.samples['pdf']); body[name] = '/secret'
            _, replies = call(body)
            self.assertEqual(replies[1]['error']['data']['code'], 'invalid_params')

    def test_malformed_wrong_format_encrypted_and_active_files_are_refused(self):
        self.refusal('pdf', b'not a pdf', 'document_format_mismatch')
        self.refusal('docx', self.samples['xlsx'], 'document_format_mismatch')
        self.refusal('docx', b'broken zip', 'document_parse_failed')
        from pypdf import PdfReader, PdfWriter
        writer = PdfWriter(clone_from=PdfReader(io.BytesIO(self.samples['pdf'])))
        writer.encrypt('secret'); data = io.BytesIO(); writer.write(data)
        self.refusal('pdf', data.getvalue(), 'encrypted_document_unsupported')
        raw = alter_zip(self.samples['docx'], 'word/vbaProject.bin', b'not executed')
        self.refusal('docx', raw, 'active_document_unsupported')

    def test_xml_entities_and_traversal_are_rejected_before_format_parser(self):
        for xml in [b'<!DOCTYPE x [<!ENTITY a SYSTEM "file:///etc/passwd">]><x>&a;</x>',
                    '<!DOCTYPE x [<!ENTITY a "danger">]><x>&a;</x>'.encode('utf-16')]:
            raw = alter_zip(self.samples['docx'], 'unused.xml', xml)
            self.refusal('docx', raw, 'unsafe_or_invalid_document_xml')
        raw = alter_zip(self.samples['docx'], '../escape.xml', b'<safe/>')
        self.refusal('docx', raw, 'invalid_document_archive')

    def test_archive_and_page_content_limits(self):
        raw = alter_zip(self.samples['docx'], 'unused.xml', b' ' * (plugin.MAX_INPUT + 1))
        self.refusal('docx', raw, 'unsupported_document_archive')
        from pypdf import PdfWriter
        from pypdf.generic import DecodedStreamObject, NameObject
        writer = PdfWriter(); page = writer.add_blank_page(300, 400)
        content = DecodedStreamObject(); content.set_data(b' ' * (plugin.MAX_INPUT + 1))
        page[NameObject('/Contents')] = writer._add_object(content.flate_encode())
        data = io.BytesIO(); writer.write(data)
        self.refusal('pdf', data.getvalue(), 'document_resource_limit')
        with mock.patch.object(plugin, 'MAX_PDF_CONTENT_BYTES', 60):
            with self.assertRaises(plugin.Refused) as failure:
                plugin.inspect(params('pdf', self.samples['pdf']), self.hello)
        self.assertEqual(failure.exception.code, 'document_page_stream_limit')

    def test_output_is_bounded_and_pagination_can_advance(self):
        result = plugin.inspect(params('docx', self.samples['docx'], limit=1), self.hello)
        bound = len(plugin.encode(result)) + 8
        result = plugin.inspect(params('docx', self.samples['docx'], output_bytes=bound), self.hello)
        self.assertEqual(len(result['units']), 1)
        self.assertEqual(result['next_start'], 2)
        self.assertLessEqual(len(plugin.encode(result)), bound)
        self.refusal('docx', self.samples['docx'], 'document_unit_output_limit', output_bytes=100)

    def test_ranges_validate_and_end_page_is_explicit(self):
        for selection in [{'start': 0}, {'limit': 11}, {'sheet': 1}, {'column_limit': 2}, {'start': True}]:
            self.refusal('pdf', self.samples['pdf'], 'invalid_params', **selection)
        self.refusal('pdf', self.samples['pdf'], 'document_range', start=4)
        result = self.inspect('pdf', start=3)
        self.assertEqual(result['units'], []); self.assertIsNone(result['next_start'])

    def test_text_clipping_preserves_utf8_and_reports_loss(self):
        value, cut = plugin.text('汉' * plugin.MAX_TEXT)
        self.assertTrue(cut); self.assertLessEqual(len(value.encode()), plugin.MAX_TEXT)
        self.assertNotIn('\ufffd', value)

    def test_sparse_xlsx_rows_after_ten_thousand_have_usable_pagination(self):
        from openpyxl import Workbook
        book = Workbook(); book.active.cell(10_001, 1, 'later row')
        data = io.BytesIO(); book.save(data); book.close()
        result = plugin.inspect(params('xlsx', data.getvalue(), start=10_000, limit=1, column_limit=1), self.hello)
        self.assertEqual(result['next_start'], 10_001)
        next_page = plugin.inspect(params('xlsx', data.getvalue(), start=result['next_start'], limit=1, column_limit=1), self.hello)
        self.assertEqual(next_page['units'][0]['cells'][0]['value'], 'later row')
        self.assertIsNone(next_page['next_start'])

    def write_document(self, fmt, operations, source=None):
        process, replies = call(write_params(fmt, operations, source), method='document.write')
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(len(replies), 2)
        self.assertNotIn('error', replies[1], replies[1])
        result = replies[1]['result']
        raw = base64.b64decode(result['data'], validate=True)
        self.assertEqual(set(result), {'format', 'data', 'sha256', 'bytes', 'operation_count', 'limitations'})
        self.assertEqual(result['format'], fmt)
        self.assertEqual(result['operation_count'], len(operations))
        self.assertEqual(result['bytes'], len(raw))
        self.assertEqual(result['sha256'], hashlib.sha256(raw).hexdigest())
        self.assertEqual(result['data'], base64.b64encode(raw).decode('ascii'))
        self.assertTrue(any('round-tripping' in item for item in result['limitations']))
        return raw

    def assert_write_refused(self, body, code, hello=None):
        with self.assertRaises(plugin.Refused) as failure:
            plugin.write(body, self.hello if hello is None else hello)
        self.assertEqual(failure.exception.code, code)

    def test_write_docx_create_edit_and_read_back_in_body_order(self):
        from docx import Document
        source = self.write_document('docx', [
            {'op': 'append_paragraph', 'text': 'Heading 段落', 'style': 'Heading 2'},
            {'op': 'append_table', 'rows': [['left', 'right'], ['a', 'b']]},
            {'op': 'append_paragraph', 'text': 'after table'},
        ])
        digest = hashlib.sha256(source).digest()
        edited = self.write_document('docx', [
            {'op': 'replace_paragraph', 'index': 1, 'text': 'new heading'},
            {'op': 'set_table_cell', 'index': 2, 'row': 2, 'column': 2, 'text': 'updated'},
            {'op': 'replace_paragraph', 'index': 3, 'text': 'new last paragraph'},
        ], source)
        self.assertEqual(hashlib.sha256(source).digest(), digest)
        document = Document(io.BytesIO(edited))
        self.assertEqual(document.paragraphs[0].style.name, 'Heading 2')
        units = plugin.inspect(params('docx', edited), self.hello)['units']
        self.assertEqual([unit['kind'] for unit in units], ['paragraph', 'table', 'paragraph'])
        self.assertEqual(units[0]['text'], 'new heading')
        self.assertEqual(units[1]['rows'][1][1]['text'], 'updated')
        self.assertEqual(units[2]['text'], 'new last paragraph')
        self.assertEqual(Document(io.BytesIO(source)).tables[0].cell(1, 1).text, 'b')
        self.assert_write_refused(write_params('docx', [
            {'op': 'replace_paragraph', 'index': 2, 'text': 'not a paragraph'},
        ], source), 'document_target_kind')
        self.assert_write_refused(write_params('docx', [
            {'op': 'set_table_cell', 'index': 2, 'row': 3, 'column': 1, 'text': 'too far'},
        ], source), 'document_range')

    def test_write_xlsx_create_edit_preserves_literal_text_and_formula_type(self):
        def cell(column, value, sheet=1):
            return {'op': 'set_cell', 'sheet': sheet, 'row': 1, 'column': column, 'value': value}
        source = self.write_document('xlsx', [
            {'op': 'rename_sheet', 'sheet': 1, 'name': 'SHEET'},
            {'op': 'add_sheet', 'name': 'Data'},
            cell(1, '=1+2'), cell(2, True), cell(3, '#N/A'), cell(5, 2.5, 2), cell(5, ''),
            {'op': 'set_formula', 'sheet': 1, 'row': 1, 'column': 4, 'formula': '=1+2'},
        ])
        digest = hashlib.sha256(source).digest()
        edited = self.write_document('xlsx', [
            cell(2, None), cell(1, '更新', 2), {'op': 'rename_sheet', 'sheet': 2, 'name': 'Other'},
        ], source)
        self.assertEqual(hashlib.sha256(source).digest(), digest)
        original = plugin.inspect(params('xlsx', source, column_limit=4), self.hello)
        result = plugin.inspect(params('xlsx', edited, column_limit=5), self.hello)
        cells = result['units'][0]['cells']
        self.assertEqual([(item['value'], item['type']) for item in cells],
                         [('=1+2', 's'), (None, 'n'), ('#N/A', 's'), ('=1+2', 'f'), ('', 's')])
        self.assertTrue(original['units'][0]['cells'][1]['value'])
        self.assertEqual([sheet['name'] for sheet in result['structure']['sheets']], ['SHEET', 'Other'])
        other = plugin.inspect(params('xlsx', edited, sheet=2, column_limit=5), self.hello)
        self.assertEqual(other['units'][0]['cells'][0]['value'], '更新')
        self.assertEqual(other['units'][0]['cells'][4]['value'], 2.5)
        self.assert_write_refused(write_params('xlsx', [{'op': 'add_sheet', 'name': 'other'}], edited),
                                  'document_sheet_name_conflict')

    def test_write_pptx_create_edit_targets_shape_id(self):
        source = self.write_document('pptx', [{'op': 'add_slide', 'title': 'Title', 'text': 'Body'}])
        digest = hashlib.sha256(source).digest()
        units = plugin.inspect(params('pptx', source), self.hello)['units']
        self.assertEqual([item['text'] for item in units[0]['shapes']], ['Title', 'Body'])
        edited = self.write_document('pptx', [
            {'op': 'replace_text', 'slide': 1, 'shape': units[0]['shapes'][1]['id'], 'text': '新しい body'},
            {'op': 'add_slide', 'title': 'Second', 'text': 'Second body'},
        ], source)
        self.assertEqual(hashlib.sha256(source).digest(), digest)
        units = plugin.inspect(params('pptx', edited), self.hello)['units']
        self.assertEqual([[shape['text'] for shape in unit['shapes']] for unit in units],
                         [['Title', '新しい body'], ['Second', 'Second body']])
        table = plugin.inspect(params('pptx', self.samples['pptx']), self.hello)['units'][0]['shapes'][1]
        self.assert_write_refused(write_params('pptx', [
            {'op': 'replace_text', 'slide': 1, 'shape': table['id'], 'text': 'not a textbox'},
        ], self.samples['pptx']), 'document_target_kind')

    def test_write_pdf_selects_current_pages_and_rotates_clockwise(self):
        from pypdf import PdfReader, PdfWriter
        book = PdfWriter(clone_from=PdfReader(io.BytesIO(self.samples['pdf'])))
        book.pages[1].mediabox.upper_right = (420, 240)
        book.pages[1].rotate(270)
        book.add_blank_page(400, 500)
        buffer = io.BytesIO()
        book.write(buffer)
        source = buffer.getvalue()
        digest = hashlib.sha256(source).digest()
        output = self.write_document('pdf', [
            {'op': 'select_pages', 'pages': [2, 1]},
            {'op': 'rotate_pages', 'pages': [1], 'degrees': 180},
            {'op': 'rotate_pages', 'pages': [2], 'degrees': 270},
        ], source)
        units = self.inspect('pdf', raw=output)['units']
        self.assertTrue(all(type(unit['rotation']) is int for unit in units))
        self.assertEqual([(unit['index'], unit['text'].strip(), unit['width'], unit['height'], unit['rotation'])
                          for unit in units],
                         [(1, 'Second PDF page', 420, 240, 90), (2, 'First PDF page', 300, 400, 270)])
        self.assertEqual(hashlib.sha256(source).digest(), digest)
        self.assertEqual(len(PdfReader(io.BytesIO(source), strict=True).pages), 3)
        self.assertEqual(PdfReader(io.BytesIO(source), strict=True).pages[1].rotation, 270)

    def test_write_pdf_uses_a_new_page_tree_without_interactive_elements(self):
        from pypdf import PdfReader, PdfWriter
        from pypdf.actions import JavaScript
        from pypdf.generic import DictionaryObject, NameObject, RectangleObject
        book = PdfWriter(clone_from=PdfReader(io.BytesIO(self.samples['pdf'])))
        book.add_open_action(JavaScript('app.alert("never run")'))
        book.add_attachment('file.txt', b'attachment')
        book.add_outline_item('old bookmark', 0)
        book.add_uri(0, 'https://example.invalid/', RectangleObject((0, 0, 100, 100)))
        book.pages[0][NameObject('/AA')] = DictionaryObject()
        buffer = io.BytesIO()
        book.write(buffer)
        output = self.write_document('pdf', [{'op': 'select_pages', 'pages': [1]}], buffer.getvalue())
        check = PdfReader(io.BytesIO(output), strict=True)
        self.assertTrue({'/OpenAction', '/Names', '/Outlines'}.isdisjoint(check.root_object))
        self.assertTrue({'/Annots', '/AA'}.isdisjoint(check.pages[0]))
        self.assertEqual(check.pages[0].extract_text().strip(), 'First PDF page')

    def test_write_pdf_requires_one_source_and_valid_sequential_page_targets(self):
        source = self.samples['pdf']
        select = {'op': 'select_pages', 'pages': [1]}
        rotate = {'op': 'rotate_pages', 'pages': [1], 'degrees': 90}
        for body, code in [
            (write_params('pdf', [select]), 'invalid_params'),
            (write_params('pdf', [select], source, output_path='file.pdf'), 'invalid_params'),
            (write_params('pdf', [select], source, sha256='0' * 64), 'document_source_mismatch'),
            (write_params('pdf', [select], self.samples['docx']), 'document_format_mismatch'),
            (write_params('pdf', [select], source, max_bytes=32), 'document_output_limit'),
            (write_params('pdf', [{**select, 'pages': [3]}], source), 'document_range'),
            (write_params('pdf', [select, {**rotate, 'pages': [2]}], source), 'document_range'),
        ]:
            self.assert_write_refused(body, code)
        for fields in [{'pages': None}, {'pages': []}, {'pages': [0]}, {'pages': [True]}, {'pages': [1.0]},
                       {'pages': [1, 1]}, {'pages': [10_001]}, {'pages': [1] * 10_001}, {'source': 'foo.pdf'}]:
            self.assert_write_refused(write_params('pdf', [{**select, **fields}], source), 'invalid_params')
        for angle in [None, True, 0, -90, 90.0, 135, 360]:
            self.assert_write_refused(write_params('pdf', [{**rotate, 'degrees': angle}], source), 'invalid_params')
        hello = {'formats': {'pdf': {'generate': False, 'edit': False}}}
        self.assert_write_refused(write_params('pdf', [select], source), 'document_dependency_unavailable', hello)

    def test_write_pdf_refuses_encrypted_invalid_and_over_budget_inputs(self):
        from pypdf import PdfWriter
        from pypdf.generic import DecodedStreamObject, NameObject
        select = {'op': 'select_pages', 'pages': [1]}
        encrypted = PdfWriter()
        encrypted.add_blank_page(300, 400)
        encrypted.encrypt('')
        buffer = io.BytesIO()
        encrypted.write(buffer)
        self.assert_write_refused(write_params('pdf', [select], buffer.getvalue()), 'encrypted_document_unsupported')
        _, replies = call(write_params('pdf', [select], b'%PDF-1.7\nnot a PDF\n%%EOF'), method='document.write')
        self.assertEqual(replies[1]['error']['data']['code'], 'document_parse_failed')
        for limit, value, code in [
            ('MAX_UNITS', 1, 'document_units_limit'),
            ('MAX_PDF_XREF_ENTRIES', 1, 'document_units_limit'),
            ('MAX_PDF_PAGE_TREE_ENTRIES', 1, 'document_resource_limit'),
            ('MAX_PDF_GRAPH_ITEMS', 1, 'document_units_limit'),
        ]:
            with self.subTest(limit=limit), mock.patch.object(plugin, limit, value):
                self.assert_write_refused(write_params('pdf', [select], self.samples['pdf']), code)
        book = PdfWriter()
        page = book.add_blank_page(300, 400)
        content = DecodedStreamObject()
        content.set_data(b' ' * (plugin.MAX_INPUT + 1))
        page[NameObject('/Contents')] = book._add_object(content.flate_encode())
        buffer = io.BytesIO()
        book.write(buffer)
        self.assert_write_refused(write_params('pdf', [select], buffer.getvalue()), 'document_resource_limit')

    def assert_external_pdf_decoder_disabled(self, operation, body):
        from pypdf import apply_configuration
        from pypdf.errors import DependencyError
        with (apply_configuration(jbig2dec_binary='/synthetic/jbig2dec', disable_legacy_handling=True),
              mock.patch.object(tempfile, 'TemporaryDirectory', side_effect=AssertionError('temp dir')),
              mock.patch.object(subprocess, 'Popen', side_effect=AssertionError('external decoder')),
              mock.patch('pypdf.filters.TemporaryDirectory', side_effect=AssertionError('temp dir'))):
            with self.assertRaises(DependencyError):
                operation(body, self.hello)

    def test_write_pdf_cannot_invoke_external_decoder_for_hostile_page_stream(self):
        body = write_params('pdf', [{'op': 'select_pages', 'pages': [1]}], pdf_with_jbig2_page_stream())
        self.assert_external_pdf_decoder_disabled(plugin.write, body)

    def test_inspect_pdf_cannot_invoke_external_decoder_for_hostile_page_stream(self):
        self.assert_external_pdf_decoder_disabled(plugin.inspect, params('pdf', pdf_with_jbig2_page_stream()))

    def test_write_pdf_classic_xref_budget_includes_free_records(self):
        from pypdf import PdfReader
        original = self.samples['pdf']
        header = re.search(rb'\nxref\n0 ([0-9]+)\n', original)
        self.assertIsNotNone(header)
        count = int(header[1])
        start = header.start(1)
        end = header.end(1)
        records, trailer = original[end:].split(b'trailer\n', 1)
        padded = (original[:start] + str(count + 4).encode() + records +
                  b'0000000000 65535 f \n' * 4 + b'trailer\n' +
                  trailer.replace(f'/Size {count}'.encode(), f'/Size {count + 4}'.encode(), 1))
        negative = original[:start] + b'-1\n0 ' + original[start:]
        malformed = original[:start] + b'/bad' + original[end:]
        self.assertEqual(len(PdfReader(io.BytesIO(padded), strict=True).pages), 2)
        select = {'op': 'select_pages', 'pages': [1]}
        with mock.patch.object(plugin, 'MAX_PDF_XREF_ENTRIES', count):
            self.assertGreater(plugin.write(write_params('pdf', [select], original), self.hello)['bytes'], 0)
            self.assert_write_refused(write_params('pdf', [select], padded), 'document_units_limit')
            self.assert_write_refused(write_params('pdf', [select], negative), 'document_parse_failed')
            self.assert_write_refused(write_params('pdf', [select], malformed), 'document_parse_failed')

    def test_write_pdf_accepts_bounded_xref_streams(self):
        source = io.BytesIO(b'%PDF-1.5\n')
        source.seek(0, io.SEEK_END)
        offsets = []
        for body in [
            b'<< /Type /Catalog /Pages 2 0 R >>',
            b'<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
            b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>',
        ]:
            offsets.append(source.tell())
            source.write(f'{len(offsets)} 0 obj\n'.encode() + body + b'\nendobj\n')
        xref_offset = source.tell()
        offsets.append(xref_offset)
        records = b'\x00\x00\x00\xff' + b''.join(
            b'\x01' + offset.to_bytes(2, 'big') + b'\x00' for offset in offsets)
        source.write(b'4 0 obj\n<< /Type /XRef /Root 1 0 R /Size 5 /W [1 2 1] /Length 20 >>\nstream\n')
        source.write(records + b'\nendstream\nendobj\n')
        source.write(f'startxref\n{xref_offset}\n%%EOF\n'.encode())
        body = write_params('pdf', [{'op': 'rotate_pages', 'pages': [1], 'degrees': 90}], source.getvalue())
        self.assertGreater(plugin.write(body, self.hello)['bytes'], 0)
        with mock.patch.object(plugin, 'MAX_PDF_XREF_ENTRIES', 4):
            self.assert_write_refused(body, 'document_resource_limit')

    def test_write_pdf_refuses_hybrid_xref_limits_even_if_pypdf_recovers(self):
        import logging
        from pypdf import PdfReader
        raw = self.samples['pdf']
        xref = int(re.search(rb'startxref\s+(\d+)', raw)[1])
        root = re.search(rb'/Root (\d+ \d+ R)', raw)[1]
        table = raw[xref:raw.index(b'trailer', xref)]
        classic_count = int(table.splitlines()[1].split()[1]) + 1
        for count, records in [(20, b'\0' * 60), (20, b'\0' * 3)]:
            # The second stream fails before pypdf increments its entry counter.
            obj = (f'42 0 obj\n<< /Type /XRef /Size {count} /W [1 1 1] /Length {len(records)} >>\nstream\n'.encode()
                   + records + b'\nendstream\nendobj\n')
            supplemental = (f'42 1\n{xref:010} 00000 n \ntrailer\n<< /Size 43 /Root '.encode() + root
                            + f' /XRefStm {xref} >>\nstartxref\n{xref + len(obj)}\n%%EOF\n'.encode())
            source = raw[:xref] + obj + table + supplemental
            with mock.patch.object(logging.getLogger('pypdf._reader'), 'warning'):
                # The primary classic table is sufficient for the pinned reader.
                self.assertEqual(len(PdfReader(io.BytesIO(source), strict=True).pages), 2)
                with mock.patch.object(plugin, 'MAX_PDF_XREF_ENTRIES', classic_count):
                    self.assert_write_refused(
                        write_params('pdf', [{'op': 'select_pages', 'pages': [1]}], source),
                        'document_resource_limit')

    def test_write_pdf_refuses_page_tree_cycles_and_excessive_filter_chains(self):
        from pypdf import PdfReader, PdfWriter
        from pypdf.generic import ArrayObject, EncodedStreamObject, NameObject, NullObject
        book = PdfWriter()
        book.add_blank_page(300, 400)
        book._pages.get_object()[NameObject('/Kids')] = ArrayObject([book._pages])
        buffer = io.BytesIO()
        book.write(buffer)
        select = [{'op': 'select_pages', 'pages': [1]}]
        _, replies = call(write_params('pdf', select, buffer.getvalue()), method='document.write')
        self.assertEqual(replies[1]['error']['data']['code'], 'document_parse_failed')

        book = PdfWriter()
        book.add_blank_page(300, 400)
        book._pages.get_object()['/Kids'].extend([NullObject(), NullObject()])
        buffer = io.BytesIO()
        book.write(buffer)
        source = buffer.getvalue()
        self.assertEqual(len(PdfReader(io.BytesIO(source), strict=True).pages), 1)
        with mock.patch.object(plugin, 'MAX_PDF_PAGE_TREE_ENTRIES', 2):
            self.assert_write_refused(write_params('pdf', select, source), 'document_resource_limit')

        book = PdfWriter()
        page = book.add_blank_page(300, 400)
        content = EncodedStreamObject()
        content._data = b'>'
        content[NameObject('/Filter')] = ArrayObject([NameObject('/ASCIIHexDecode')] * 5)
        page[NameObject('/Contents')] = book._add_object(content)
        buffer = io.BytesIO()
        book.write(buffer)
        self.assert_write_refused(write_params('pdf', select, buffer.getvalue()), 'document_resource_limit')

    def test_write_pdf_rejects_external_stream_references(self):
        from pypdf import PdfWriter
        from pypdf.generic import DecodedStreamObject, NameObject, TextStringObject
        book = PdfWriter()
        page = book.add_blank_page(300, 400)
        content = DecodedStreamObject()
        content.set_data(b'')
        content[NameObject('/F')] = TextStringObject('file:///outside.txt')
        page[NameObject('/Contents')] = book._add_object(content)
        source = io.BytesIO()
        book.write(source)
        self.assert_write_refused(
            write_params('pdf', [{'op': 'select_pages', 'pages': [1]}], source.getvalue()),
            'active_document_unsupported')

    def test_write_rejects_invalid_objects_types_text_and_ranges(self):
        for fmt, operation in [
            ('docx', None),
            ('docx', {'op': []}),
            ('docx', {'op': 'append_paragraph', 'text': None}),
            ('docx', {'op': 'append_paragraph', 'text': 'x', 'style': None}),
            ('docx', {'op': 'append_paragraph', 'text': 'x', 'style': 'Heading 4'}),
            ('docx', {'op': 'append_paragraph', 'text': 'x', 'path': None}),
            ('docx', {'op': 'append_paragraph', 'text': 'control\x0b'}),
            ('docx', {'op': 'append_paragraph', 'text': '\uffff'}),
            ('docx', {'op': 'append_paragraph', 'text': '\ud800'}),
            ('docx', {'op': 'append_paragraph', 'text': '汉' * (plugin.MAX_TEXT // 3 + 1)}),
            ('docx', {'op': 'append_table', 'rows': []}),
            ('docx', {'op': 'append_table', 'rows': [['x'], ['x', 'y']]}),
            ('docx', {'op': 'append_table', 'rows': [['x'] * 65]}),
            ('docx', {'op': 'append_table', 'rows': [['x']] * 65}),
            ('docx', {'op': 'replace_paragraph', 'index': True, 'text': 'x'}),
            ('docx', {'op': 'set_table_cell', 'index': 1, 'row': 65, 'column': 1, 'text': 'x'}),
            ('xlsx', {'op': 'add_sheet', 'name': '[]'}),
            ('xlsx', {'op': 'add_sheet', 'name': "name'"}),
            ('xlsx', {'op': 'add_sheet', 'name': 'a' * 32}),
            ('xlsx', {'op': 'rename_sheet', 'name': 'Data', 'sheet': 101}),
            ('xlsx', {'op': 'set_cell', 'sheet': 1, 'row': 1, 'column': 1}),
            ('xlsx', {'op': 'set_cell', 'sheet': 1, 'row': 1, 'column': 1, 'value': []}),
            ('xlsx', {'op': 'set_cell', 'sheet': 1, 'row': 1, 'column': 1, 'value': float('inf')}),
            ('xlsx', {'op': 'set_formula', 'sheet': 1, 'row': 1, 'column': 1, 'formula': '1'}),
            ('xlsx', {'op': 'set_formula', 'sheet': 1, 'row': 1_048_577, 'column': 1, 'formula': '=1'}),
            ('xlsx', {'op': 'set_formula', 'sheet': 1, 'row': 1, 'column': 16_385, 'formula': '=1'}),
            ('pptx', {'op': 'replace_text', 'slide': 10_001, 'shape': 1, 'text': 'x'}),
            ('pptx', {'op': 'replace_text', 'slide': 1, 'shape': 2**32, 'text': 'x'}),
            ('pptx', {'op': 'append_paragraph', 'text': 'x'}),
        ]:
            with self.subTest(operation=operation):
                self.assert_write_refused(write_params(fmt, [operation]), 'invalid_params')

    def test_write_checks_input_output_dependency_and_operation_limits(self):
        operation = {'op': 'append_paragraph', 'text': 'x'}
        for body, code in [
            (write_params('odt', [operation]), 'unsupported_format'),
            (write_params('docx', [], max_bytes=0), 'invalid_params'),
            (write_params('docx', [operation], max_bytes=True), 'invalid_params'),
            (write_params('docx', [operation], max_bytes=plugin.MAX_WRITE_BYTES + 1), 'invalid_params'),
            (write_params('docx', [operation], data=None), 'invalid_params'),
            (write_params('docx', [operation], data=None, sha256=None), 'invalid_params'),
            (write_params('docx', [operation], path='output.docx'), 'invalid_params'),
            (write_params('docx', [operation] * 129), 'invalid_params'),
            (write_params('docx', [operation], max_bytes=32), 'document_output_limit'),
            (write_params('docx', [{'op': 'append_paragraph', 'text': 'x' * plugin.MAX_TEXT}] * 16),
             'document_write_spec_limit'),
            (write_params('docx', [operation], self.samples['docx'], sha256='0' * 64),
             'document_source_mismatch'),
            (write_params('docx', [operation], self.samples['docx'], data='!!!!'), 'invalid_params'),
            (write_params('docx', [operation], b'x' * (plugin.MAX_INPUT + 1)), 'document_source_mismatch'),
        ]:
            self.assert_write_refused(body, code)
        hello = {'formats': {'docx': {'generate': False, 'edit': False}}}
        for source in [None, self.samples['docx']]:
            self.assert_write_refused(write_params('docx', [operation], source),
                                      'document_dependency_unavailable', hello)
        with mock.patch.object(plugin, 'MAX_UNITS', 2):
            self.assert_write_refused(write_params('docx', [operation] * 3), 'document_units_limit')
            self.assert_write_refused(write_params('pptx', [{'op': 'add_slide', 'title': 'x', 'text': 'y'}] * 3),
                                      'document_units_limit')
        self.assert_write_refused(write_params('xlsx', [
            {'op': 'add_sheet', 'name': f'Sheet {i}'} for i in range(100)
        ]), 'document_units_limit')

    def test_write_preflights_both_archives(self):
        operation = {'op': 'append_paragraph', 'text': 'x'}
        for name, data, code in [
            ('../escape.xml', b'<x/>', 'invalid_document_archive'),
            ('word/vbaProject.bin', b'no macros', 'active_document_unsupported'),
            ('bad.xml', b'<!DOCTYPE x [<!ENTITY x SYSTEM "file:///path">]><x>&x;</x>',
             'unsafe_or_invalid_document_xml'),
        ]:
            raw = alter_zip(self.samples['docx'], name, data)
            self.assert_write_refused(write_params('docx', [operation], raw), code)
            with mock.patch.object(plugin, 'write_docx', side_effect=lambda _, __, target: target.write(raw)):
                self.assert_write_refused(write_params('docx', [operation]), code)

    def test_write_rpc_response_can_exceed_inspection_bound(self):
        from docx import Document
        document = Document()
        document.add_paragraph(base64.b64encode(random.Random(7).randbytes(350_000)).decode('ascii'))
        source = io.BytesIO()
        document.save(source)
        result = self.write_document('docx', [{'op': 'append_paragraph', 'text': 'x'}], source.getvalue())
        self.assertGreater(len(result), plugin.MAX_OUTPUT)

    def test_write_has_no_temporary_files_or_filesystem_writes(self):
        from openpyxl.worksheet import _writer

        def read_only_open(open_file):
            def checked(*args, **kwargs):
                mode = kwargs.get('mode', args[1] if len(args) > 1 else 'r')
                if any(flag in mode for flag in 'wax+'):
                    raise AssertionError(f'attempted file write in {mode} mode')
                return open_file(*args, **kwargs)
            return checked

        with (mock.patch.object(tempfile, 'NamedTemporaryFile', side_effect=AssertionError('temp file')),
              mock.patch.object(tempfile, 'TemporaryFile', side_effect=AssertionError('temp file')),
              mock.patch.object(tempfile, 'TemporaryDirectory', side_effect=AssertionError('temp dir')),
              mock.patch.object(subprocess, 'Popen', side_effect=AssertionError('external process')),
              mock.patch.object(_writer, 'NamedTemporaryFile', side_effect=AssertionError('temp file')),
              mock.patch.object(builtins, 'open', side_effect=read_only_open(builtins.open)),
              mock.patch.object(io, 'open', side_effect=read_only_open(io.open))):
            for fmt, operation in [
                ('docx', {'op': 'append_paragraph', 'text': 'x'}),
                ('xlsx', {'op': 'set_cell', 'sheet': 1, 'row': 1, 'column': 1, 'value': 'x'}),
                ('pptx', {'op': 'add_slide', 'title': 'x', 'text': 'y'}),
            ]:
                for source in [None, self.samples[fmt]]:
                    result = plugin.write(write_params(fmt, [operation], source), self.hello)
                    self.assertGreater(result['bytes'], 0)
            result = plugin.write(write_params('pdf', [{'op': 'select_pages', 'pages': [1]}], self.samples['pdf']),
                                  self.hello)
            self.assertGreater(result['bytes'], 0)



    def upload_body(self, fmt, raw, **overrides):
        return {'format': fmt, 'data': base64.b64encode(raw).decode('ascii'),
                'sha256': hashlib.sha256(raw).hexdigest(), **overrides}

    def validate_upload(self, fmt, raw):
        body = self.upload_body(fmt, raw)
        process, replies = call(body, method='document.validate')
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(len(replies), 2)
        self.assertEqual(replies[1], {'jsonrpc': '2.0', 'id': 2, 'result': {
            'format': fmt, 'sha256': body['sha256'], 'bytes': len(raw),
        }})
        self.assertLess(len(process.stdout.splitlines()[1]), 4096)

    def refuse_upload(self, fmt, raw, code, **overrides):
        process, replies = call(self.upload_body(fmt, raw, **overrides), method='document.validate')
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(len(replies), 2)
        self.assertEqual(replies[1]['error']['data'], {'code': code})
        self.assertNotIn('result', replies[1])

    def test_validate_real_formats_returns_identity_only_without_extraction(self):
        from pypdf import PageObject

        for fmt, raw in self.samples.items():
            with self.subTest(fmt=fmt):
                self.validate_upload(fmt, raw)
                with (mock.patch.object(plugin, 'text_item', side_effect=AssertionError),
                      mock.patch.object(plugin, 'cell_value', side_effect=AssertionError),
                      mock.patch.object(PageObject, 'extract_text', side_effect=AssertionError)):
                    result = plugin.validate_document(self.upload_body(fmt, raw), self.hello)
                self.assertEqual(result['bytes'], len(raw))

    def test_validate_accepts_empty_office_and_blank_pdf(self):
        from docx import Document
        from openpyxl import Workbook
        from pptx import Presentation
        from pypdf import PdfWriter

        pdf = PdfWriter()
        pdf.add_blank_page(width=300, height=400)
        for fmt, document in [('docx', Document()), ('xlsx', Workbook()),
                              ('pptx', Presentation()), ('pdf', pdf)]:
            with self.subTest(fmt=fmt):
                output = io.BytesIO()
                if fmt == 'pdf':
                    document.write(output)
                else:
                    document.save(output)
                self.validate_upload(fmt, output.getvalue())

    def test_validate_does_not_apply_text_or_first_unit_output_limits(self):
        from docx import Document
        from pptx import Presentation
        from pptx.util import Inches

        document = Document()
        document.add_paragraph('a' * (plugin.MAX_TEXT + 500))
        output = io.BytesIO()
        document.save(output)
        raw = output.getvalue()
        self.validate_upload('docx', raw)
        self.assertTrue(plugin.inspect(params('docx', raw, limit=1), self.hello)['units'][0]['text_truncated'])

        document = Document()
        table = document.add_table(rows=1, cols=17)
        for cell in table.rows[0].cells:
            cell.text = 'b' * plugin.MAX_TEXT
        output = io.BytesIO()
        document.save(output)
        raw = output.getvalue()
        self.refusal('docx', raw, 'document_unit_output_limit', limit=1)
        self.validate_upload('docx', raw)

        deck = Presentation()
        slide = deck.slides.add_slide(deck.slide_layouts[6])
        for _ in range(17):
            slide.shapes.add_textbox(0, 0, Inches(1), Inches(1)).text = 'c' * plugin.MAX_TEXT
        output = io.BytesIO()
        deck.save(output)
        raw = output.getvalue()
        self.refusal('pptx', raw, 'document_unit_output_limit', limit=1)
        self.validate_upload('pptx', raw)

    def test_validate_protocol_closes_input_and_canonicalizes_source_binding(self):
        raw = self.samples['docx']
        for fields, code in [({'path': 'sample.docx'}, 'invalid_params'),
                             ({'url': 'file:///sample.docx'}, 'invalid_params'),
                             ({'start': 1}, 'invalid_params'),
                             ({'output_bytes': 1}, 'invalid_params'),
                             ({'sha256': '0' * 64}, 'document_source_mismatch'),
                             ({'data': None}, 'invalid_params')]:
            self.refuse_upload('docx', raw, code, **fields)
        self.refuse_upload('docx', b'a', 'invalid_params', data='YR==')
        self.refuse_upload('docx', b'', 'document_source_mismatch')
        self.refuse_upload('docx', b'a', 'invalid_params',
                           data='A' * ((plugin.MAX_INPUT + 2) // 3 * 4 + 1))
        self.refuse_upload('doc', raw, 'unsupported_format')
        unavailable = {**self.hello, 'formats': {**self.hello['formats'],
            'docx': {**self.hello['formats']['docx'], 'inspect': False}}}
        with self.assertRaises(plugin.Refused) as failure:
            plugin.validate_document(self.upload_body('docx', raw), unavailable)
        self.assertEqual(failure.exception.code, 'document_dependency_unavailable')

    def test_validate_refuses_wrong_format_macro_and_encrypted_pdf(self):
        from pypdf import PdfWriter

        self.refuse_upload('docx', self.samples['pptx'], 'document_format_mismatch')
        self.refuse_upload('pdf', self.samples['docx'], 'document_format_mismatch')
        self.refuse_upload('pdf', b'%PDF-1.7\nno valid index', 'document_parse_failed')
        raw = self.samples['xlsx']
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            types = archive.read('[Content_Types].xml')
        plain = b'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml'
        enabled = b'application/vnd.ms-excel.sheet.macroEnabled.main+xml'
        self.assertIn(plain, types)
        self.refuse_upload('xlsx', alter_zip(raw, '[Content_Types].xml', types.replace(plain, enabled)),
                           'active_document_unsupported')
        self.refuse_upload('docx', alter_zip(self.samples['docx'], 'word/vbaProject.bin', b'macro'),
                           'active_document_unsupported')
        self.refuse_upload('xlsx', alter_zip(raw, 'xl/macrosheets/sheet1.xml', b'<macrosheet/>'),
                           'active_document_unsupported')

        writer = PdfWriter()
        writer.add_blank_page(width=300, height=400)
        writer.encrypt('test-password')
        output = io.BytesIO()
        writer.write(output)
        self.refuse_upload('pdf', output.getvalue(), 'encrypted_document_unsupported')

    def test_validate_checks_unused_members_and_xml_before_libraries(self):
        raw = self.samples['docx']
        self.refuse_upload('docx', alter_zip(raw, '../escape.xml', b'<x/>'), 'invalid_document_archive')
        self.refuse_upload('docx', alter_zip(raw, 'unused.xml', b'<!DOCTYPE x><x/>'),
                           'unsafe_or_invalid_document_xml')
        self.refuse_upload('docx', alter_zip(raw, 'unused.xml', b' ' * (plugin.MAX_INPUT + 1)),
                           'unsupported_document_archive')
        marker = b'stored unused attachment CRC test'
        output = io.BytesIO(raw)
        with zipfile.ZipFile(output, 'a', compression=zipfile.ZIP_STORED) as archive:
            archive.writestr('unused.bin', marker)
        valid = output.getvalue()
        self.validate_upload('docx', valid)
        self.assertEqual(valid.count(marker), 1)
        self.refuse_upload('docx', valid.replace(marker, b'!' + marker[1:]), 'document_parse_failed')

    def test_validate_retains_external_relationships_without_fetching(self):
        from docx import Document
        from docx.opc.constants import RELATIONSHIP_TYPE

        doc = Document()
        doc.part.relate_to('https://example.invalid/document-source', RELATIONSHIP_TYPE.HYPERLINK,
                           is_external=True)
        output = io.BytesIO()
        doc.save(output)
        raw = output.getvalue()
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            relationships = archive.read('word/_rels/document.xml.rels')
        self.assertIn(b'TargetMode="External"', relationships)
        with (mock.patch('socket.socket', side_effect=AssertionError),
              mock.patch('urllib.request.urlopen', side_effect=AssertionError),
              mock.patch('subprocess.Popen', side_effect=AssertionError)):
            result = plugin.validate_document(self.upload_body('docx', raw), self.hello)
        self.assertEqual(result['sha256'], hashlib.sha256(raw).hexdigest())

    def test_validate_checks_later_xlsx_sheets_without_expanding_sparse_cells(self):
        from openpyxl import Workbook

        workbook = Workbook()
        workbook.active['A1'] = 'ordinary'
        workbook.create_sheet('Later')['XFD1048576'] = 42
        output = io.BytesIO()
        workbook.save(output)
        raw = output.getvalue()
        self.validate_upload('xlsx', raw)
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            sheet = archive.read('xl/worksheets/sheet2.xml')
        self.assertIn(b'<v>42</v>', sheet)
        self.refuse_upload('xlsx', alter_zip(raw, 'xl/worksheets/sheet2.xml',
                           sheet.replace(b'<v>42</v>', b'<v>not-a-number</v>')), 'document_parse_failed')
        self.refuse_upload('xlsx', alter_zip(raw, 'xl/worksheets/sheet2.xml',
                           sheet.replace(b'XFD1048576', b'XFE1048576')), 'document_units_limit')

    def test_validate_pdf_checks_decoding_limits_without_external_decoder(self):
        self.assert_external_pdf_decoder_disabled(plugin.validate_document,
            self.upload_body('pdf', pdf_with_jbig2_page_stream()))
        body = self.upload_body('pdf', self.samples['pdf'])
        with mock.patch.object(plugin, 'MAX_PDF_CONTENT_BYTES', 60):
            with self.assertRaises(plugin.Refused) as failure:
                plugin.validate_document(body, self.hello)
        self.assertEqual(failure.exception.code, 'document_page_stream_limit')
        with mock.patch.object(plugin, 'MAX_UNITS', 1):
            with self.assertRaises(plugin.Refused) as failure:
                plugin.validate_document(body, self.hello)
        self.assertEqual(failure.exception.code, 'document_units_limit')

    def test_inspect_pdf_uses_bounded_reader_and_validates_geometry_and_rotation(self):
        from pypdf import PdfWriter
        from pypdf.generic import NameObject, NumberObject, RectangleObject

        for limit, value, code in [
            ('MAX_PDF_XREF_ENTRIES', 1, 'document_units_limit'),
            ('MAX_PDF_PAGE_TREE_ENTRIES', 1, 'document_resource_limit'),
        ]:
            with self.subTest(limit=limit), mock.patch.object(plugin, limit, value):
                with self.assertRaises(plugin.Refused) as failure:
                    plugin.inspect(params('pdf', self.samples['pdf']), self.hello)
                self.assertEqual(failure.exception.code, code)

        # Reject zero-width / negative geometry and non-90-degree rotation.
        bad_geom = PdfWriter()
        page = bad_geom.add_blank_page(width=300, height=400)
        page.mediabox = RectangleObject((0, 0, 0, 400))
        buf = io.BytesIO()
        bad_geom.write(buf)
        self.refusal('pdf', buf.getvalue(), 'document_parse_failed')

        bad_rot = PdfWriter()
        page = bad_rot.add_blank_page(width=300, height=400)
        page[NameObject('/Rotate')] = NumberObject(45)
        buf = io.BytesIO()
        bad_rot.write(buf)
        self.refusal('pdf', buf.getvalue(), 'document_parse_failed')

    def test_inspect_and_write_preflight_zip_reject_encrypted_and_macros(self):
        raw = self.samples['xlsx']
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            types = archive.read('[Content_Types].xml')
        plain = b'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml'
        enabled = b'application/vnd.ms-excel.sheet.macroEnabled.main+xml'
        for mutated in [
            alter_zip(raw, 'EncryptedPackage', b'opaque'),
            alter_zip(raw, 'xl/macrosheets/sheet1.xml', b'<macrosheet/>'),
            alter_zip(raw, '[Content_Types].xml', types.replace(plain, enabled)),
        ]:
            self.refusal('xlsx', mutated, 'active_document_unsupported')
            self.assert_write_refused(
                write_params('xlsx', [{'op': 'add_sheet', 'name': 'Extra'}], mutated),
                'active_document_unsupported',
            )


class PreflightUnitTests(unittest.TestCase):
    """Stdlib-only regression tests for unified ZIP preflight & forged-size defense."""

    def _make_minimal_docx(self, extra_files=None, content_types=None):
        buf = io.BytesIO()
        ct = content_types or (
            b'<?xml version="1.0" encoding="UTF-8"?>'
            b'<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            b'<Default Extension="xml" ContentType="application/xml"/>'
            b'</Types>'
        )
        with zipfile.ZipFile(buf, 'w', compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr('[Content_Types].xml', ct)
            zf.writestr('word/document.xml', b'<document/>')
            for name, payload in (extra_files or {}).items():
                zf.writestr(name, payload)
        return buf.getvalue()

    def _run_preflight(self, raw, fmt='docx'):
        import types
        from xml.etree import ElementTree as stdlib_et

        fake_et = types.SimpleNamespace(
            fromstring=lambda data, **_: stdlib_et.fromstring(data),
        )
        fake_pkg = types.SimpleNamespace(ElementTree=fake_et)
        with mock.patch.dict(
            sys.modules,
            {'defusedxml': fake_pkg, 'defusedxml.ElementTree': fake_et},
        ):
            plugin.preflight_zip(raw, fmt)

    def test_preflight_zip_rejects_root_encrypted_macrosheets_and_macro_content_types(self):
        self._run_preflight(self._make_minimal_docx())
        for name, data in [
            ('EncryptedPackage', b'encrypted'),
            ('sub/EncryptedPackage', b'encrypted'),
            ('xl/macrosheets/sheet1.xml', b'<m/>'),
        ]:
            with self.subTest(name=name), self.assertRaises(plugin.Refused) as err:
                self._run_preflight(self._make_minimal_docx({name: data}))
            self.assertEqual(err.exception.code, 'active_document_unsupported')

        macro_ct = (
            b'<?xml version="1.0" encoding="UTF-8"?>'
            b'<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            b'<Override PartName="/word/document.xml" '
            b'ContentType="application/vnd.ms-word.document.macroEnabled.main+xml"/>'
            b'</Types>'
        )
        with self.assertRaises(plugin.Refused) as err:
            self._run_preflight(self._make_minimal_docx(content_types=macro_ct))
        self.assertEqual(err.exception.code, 'active_document_unsupported')

    def test_preflight_zip_aborts_on_forged_file_size_zip_bomb(self):
        import zlib

        # 1. Forged larger file_size (declared 500 KiB, actual 200 KiB) on both
        #    binary and XML members is rejected as `invalid_document_archive`.
        real_payload = b'A' * (200 * 1024)
        real_size_le = len(real_payload).to_bytes(4, 'little')
        for member_name in ('unused.bin', 'word/extra.xml'):
            with self.subTest(case='larger', member=member_name):
                raw = self._make_minimal_docx({member_name: real_payload})
                self.assertEqual(raw.count(real_size_le), 2)
                forged = raw.replace(real_size_le, (500 * 1024).to_bytes(4, 'little'))
                with self.assertRaises(plugin.Refused) as err:
                    self._run_preflight(forged)
                self.assertEqual(err.exception.code, 'invalid_document_archive')

        # 2. Forged smaller file_size (10 bytes) with matching prefix CRC on a
        #    200 KiB deflated stream is rejected without trusting header size.
        crc_real = zlib.crc32(real_payload).to_bytes(4, 'little')
        crc_10 = zlib.crc32(real_payload[:10]).to_bytes(4, 'little')
        for member_name in ('unused.bin', 'word/extra.xml'):
            with self.subTest(case='smaller_with_forged_crc', member=member_name):
                raw = self._make_minimal_docx({member_name: real_payload})
                forged = (
                    raw.replace(real_size_le, (10).to_bytes(4, 'little'))
                    .replace(crc_real, crc_10)
                )
                with self.assertRaises(plugin.Refused) as err:
                    self._run_preflight(forged)
                self.assertEqual(err.exception.code, 'invalid_document_archive')

    def test_preflight_zip_enforces_cumulative_decompressed_budget(self):
        raw = self._make_minimal_docx({'a.bin': b'x' * 2048, 'b.bin': b'y' * 2048})
        with mock.patch.object(plugin, 'MAX_ZIP_BYTES', 3000):
            with self.assertRaises(plugin.Refused) as err:
                self._run_preflight(raw)
            self.assertEqual(err.exception.code, 'document_archive_limit')

    def test_preflight_zip_accepts_valid_64k_deflate_with_trailing_eob_byte_and_rejects_truncated(self):
        import zlib

        # Deterministic standard-zlib payload where file_size == 65536 and
        # compress_size == 65537: reading 64 KiB exhausts `file_size` while
        # leaving 1 final DEFLATE EOB byte unread (`_decompressor.eof == False`).
        payload = random.Random(0).randbytes(65536 - 55) + b'A' * 55
        raw = self._make_minimal_docx({'media/blob.bin': payload})
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            info = archive.getinfo('media/blob.bin')
            self.assertEqual(info.file_size, 65536)
            self.assertEqual(info.compress_size, 65537)
            with archive.open(info) as member:
                drained = 0
                while chunk := member.read(64 * 1024):
                    drained += len(chunk)
                self.assertEqual(drained, 65536)
                self.assertFalse(member._decompressor.eof)
                self.assertEqual(member._compress_left, 1)

        # Valid standard ZIP must pass preflight_zip.
        self._run_preflight(raw)

        # Truncating that 1 trailing EOB byte (forging compress_size 65537 -> 65536)
        # must still be rejected as invalid_document_archive.
        csize_65537 = (65537).to_bytes(4, 'little')
        self.assertEqual(raw.count(csize_65537), 2)
        truncated = raw.replace(csize_65537, (65536).to_bytes(4, 'little'))
        with self.assertRaises(plugin.Refused) as err:
            self._run_preflight(truncated)
        self.assertEqual(err.exception.code, 'invalid_document_archive')

        # Forging file_size smaller (65536) on a larger payload with matching
        # prefix CRC must still be rejected when draining the remaining tail
        # produces extra plaintext (both via unconsumed_tail and _compress_left).
        for label, extra_payload in [
            ('unconsumed_tail', payload + b'Z' * (8 * 1024)),
            ('compress_left', payload + random.Random(1).randbytes(8 * 1024)),
        ]:
            with self.subTest(forged_case=label):
                extra_raw = self._make_minimal_docx({'media/blob.bin': extra_payload})
                extra_size_le = len(extra_payload).to_bytes(4, 'little')
                crc_full = zlib.crc32(extra_payload).to_bytes(4, 'little')
                self.assertEqual(extra_raw.count(extra_size_le), 2)
                self.assertEqual(extra_raw.count(crc_full), 2)
                forged_oversized = (
                    extra_raw.replace(extra_size_le, (65536).to_bytes(4, 'little'))
                    .replace(crc_full, zlib.crc32(extra_payload[:65536]).to_bytes(4, 'little'))
                )
                with self.assertRaises(plugin.Refused) as err:
                    self._run_preflight(forged_oversized)
                self.assertEqual(err.exception.code, 'invalid_document_archive')


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--fixtures':
        destination = Path(sys.argv[2]); destination.mkdir(parents=True, exist_ok=True)
        for format, content in fixtures().items():
            (destination / ('sample.' + format)).write_bytes(content)
    else:
        unittest.main()
