#!/usr/bin/env python3
"""One-operation, local document inspector, validator and writer. stdout is NDJSON JSON-RPC.

Core supplies immutable bytes, never a source filesystem path. The trusted plugin
serializes documents in memory and does not render, evaluate formulae, execute
macros or follow external links.
Resource limits reduce parser failures. Core launches this process inside a
bubblewrap sandbox with no network, workspace or user home; the parsed
document bytes remain untrusted input.
"""
from __future__ import annotations

import base64
import binascii
import contextlib
import datetime
import hashlib
import importlib
import importlib.metadata
import io
import json
import logging
import math
from pathlib import PurePosixPath
import sys
import zipfile
import zlib

MAX_INPUT = 8 * 1024 * 1024
MAX_FRAME = 12 * 1024 * 1024
MAX_OUTPUT = 256 * 1024
MAX_ZIP_BYTES = 32 * 1024 * 1024
MAX_UNITS = 10_000
MAX_TEXT = 16_384
MAX_WRITE_BYTES = 8 * 1024 * 1024
MAX_WRITE_OPERATIONS = 128
MAX_WRITE_SPEC = 256 * 1024
MAX_WRITE_FRAME = (MAX_WRITE_BYTES + 2) // 3 * 4 + 4096
MAX_PDF_XREF_ENTRIES = 100_000
MAX_PDF_PAGE_TREE_ENTRIES = 20_000
MAX_PDF_GRAPH_ITEMS = 500_000
MAX_PDF_CONTENT_BYTES = 32 * 1024 * 1024
FORMATS = {
    'docx': ('python-docx', 'docx', '1.2.0', 'block'),
    'xlsx': ('openpyxl', 'openpyxl', '3.1.5', 'row'),
    'pptx': ('python-pptx', 'pptx', '1.0.2', 'slide'),
    'pdf': ('pypdf', 'pypdf', '7.0.0', 'page'),
}
LIMITATIONS = {
    'docx': ['Main body paragraphs and tables only; no layout, revisions, comments, headers, footers or embedded objects.',
             'Table cells use the layout grid; merged cells may repeat. Nested tables are not expanded.'],
    'xlsx': ['Stored values and formula text only; no formula calculation, cached result substitution, charts or external workbook loading.',
             'Row extent follows worksheet metadata and can be inaccurate in malformed producer files.'],
    'pptx': ['Slide text frames, groups and tables only; no notes, charts, SmartArt, media, animation or visual rendering.'],
    'pdf': ['Text and page geometry only; no OCR, tables inferred from layout, forms, attachments, scripts or rendering.',
            'Extracted text order follows the parser; an empty text page may be a scan. Encrypted PDFs are refused.'],
}
WRITE_LIMITATIONS = {
    'docx': ['Replacing paragraph or cell text discards its run formatting.'],
    'xlsx': ['Formula text is stored without calculation or reference updates after sheet renames. '
             'Cached formula values and external workbook links may be lost. Numeric precision follows Excel and the writer.'],
    'pptx': ['Replacing shape text discards its run formatting.'],
    'pdf': ['Page selection and rotation only. Output omits annotations, links, interactive forms, '
            'signatures, attachments, outlines and document-level metadata.'],
}
WRITE_OPERATIONS = {
    'docx': {
        'append_paragraph': (('text',), ('style',)),
        'append_table': (('rows',), ()),
        'replace_paragraph': (('index', 'text'), ()),
        'set_table_cell': (('index', 'row', 'column', 'text'), ()),
    },
    'xlsx': {
        'add_sheet': (('name',), ()),
        'rename_sheet': (('sheet', 'name'), ()),
        'set_cell': (('sheet', 'row', 'column', 'value'), ()),
        'set_formula': (('sheet', 'row', 'column', 'formula'), ()),
    },
    'pptx': {
        'add_slide': (('title', 'text'), ()),
        'replace_text': (('slide', 'shape', 'text'), ()),
    },
    'pdf': {
        'select_pages': (('pages',), ()),
        'rotate_pages': (('pages', 'degrees'), ()),
    },
}


class Refused(Exception):
    def __init__(self, code):
        self.code = code


def refuse(code):
    raise Refused(code)


def closed(value, required, optional=()):
    if not isinstance(value, dict) or set(value) - set(required) - set(optional) or not set(required) <= set(value):
        refuse('invalid_params')
    return value


def integer(value, low, high):
    if type(value) is not int or not low <= value <= high:
        refuse('invalid_params')
    return value


def resource_limits():
    if not sys.platform.startswith('linux'):
        refuse('unsupported_platform')
    import resource
    for kind, maximum in [(resource.RLIMIT_AS, 512 * 1024 * 1024),
                          (resource.RLIMIT_CPU, 20), (resource.RLIMIT_FSIZE, 0),
                          (resource.RLIMIT_NOFILE, 64), (resource.RLIMIT_CORE, 0)]:
        _, hard = resource.getrlimit(kind)
        bound = maximum if hard == resource.RLIM_INFINITY else min(maximum, hard)
        resource.setrlimit(kind, (bound, bound))


def dependency(distribution, module, expected):
    result = {'package': distribution, 'required_version': expected, 'version': None, 'ready': False, 'code': 'missing_dependency'}
    try:
        version = importlib.metadata.version(distribution)
        result['version'] = version[:128]
        if version != expected:
            result['code'] = 'incompatible_dependency'
        else:
            importlib.import_module(module)
            result.update(ready=True, code='ready')
    except importlib.metadata.PackageNotFoundError:
        pass
    except Exception:
        result['code'] = 'dependency_import_failed'
    return result


def capabilities():
    xml = dependency('defusedxml', 'defusedxml.ElementTree', '0.7.1')
    formats = {}
    for name, (distribution, module, version, unit) in FORMATS.items():
        dependencies = [dependency(distribution, module, version)]
        if name != 'pdf':
            dependencies.append(xml)
        ready = all(item['ready'] for item in dependencies)
        editable = ready and name in WRITE_OPERATIONS
        limitations = LIMITATIONS[name]
        if name == 'pdf':
            limitations = [*limitations, 'PDF edit copies support select_pages and rotate_pages. '
                           'An input PDF is required. Annotations and document-level features are omitted.']
        formats[name] = {'inspect': ready, 'generate': editable and name != 'pdf', 'edit': editable, 'unit': unit,
                         'dependencies': dependencies, 'limitations': limitations}
    return {'protocol_version': 1, 'name': 'documents', 'operations': ['document.inspect', 'document.write', 'document.validate'],
            'formats': formats, 'limits': {'input_bytes': MAX_INPUT, 'output_bytes': MAX_OUTPUT,
                'archive_bytes': MAX_ZIP_BYTES, 'archive_members': 2048, 'units': MAX_UNITS,
                'selection_units': 64, 'pdf_selection_pages': 10, 'cell_columns': 64,
                'text_utf8_bytes': MAX_TEXT, 'address_space_bytes': 512 * 1024 * 1024, 'cpu_seconds': 20,
                'write_bytes': MAX_WRITE_BYTES, 'write_operations': MAX_WRITE_OPERATIONS,
                'write_spec_bytes': MAX_WRITE_SPEC},
            'local_only': True, 'writes': True, 'os_sandbox': False}


def validate_selection(params):
    closed(params, ('format', 'data', 'sha256', 'start', 'limit', 'output_bytes'),
           ('sheet', 'column_start', 'column_limit'))
    fmt = params['format']
    if not isinstance(fmt, str) or fmt not in FORMATS:
        refuse('unsupported_format')
    integer(params['start'], 1, 1_048_576 if fmt == 'xlsx' else MAX_UNITS)
    integer(params['limit'], 1, 10 if fmt == 'pdf' else 64)
    integer(params['output_bytes'], 1, MAX_OUTPUT)
    for name, maximum in [('sheet', 100), ('column_start', 16_384), ('column_limit', 64)]:
        if name in params:
            if fmt != 'xlsx':
                refuse('invalid_params')
            integer(params[name], 1, maximum)
    if params.get('column_start', 1) + params.get('column_limit', 16) > 16_385:
        refuse('invalid_params')
    return fmt


def read_bounded_zip_member(archive, info, *, max_member, max_total, total_bytes, capture):
    member_bytes = 0
    chunks = [] if capture else None
    with archive.open(info) as member:
        while chunk := member.read(64 * 1024):
            member_bytes += len(chunk)
            total_bytes += len(chunk)
            if member_bytes > max_member or total_bytes > max_total:
                refuse('document_archive_limit')
            if member_bytes > info.file_size:
                refuse('invalid_document_archive')
            if capture:
                chunks.append(chunk)
        decompressor = getattr(member, '_decompressor', None)
        if decompressor is not None and not decompressor.eof:
            tail = decompressor.unconsumed_tail
            compress_left = getattr(member, '_compress_left', 0)
            fileobj = getattr(member, '_fileobj', None)
            if compress_left > 0 and fileobj is not None:
                extra_raw = fileobj.read(min(compress_left, 64))
                member._compress_left = max(0, compress_left - len(extra_raw))
                tail += extra_raw
            try:
                if tail and decompressor.decompress(tail, 1):
                    refuse('invalid_document_archive')
                if not decompressor.eof or decompressor.flush(1):
                    refuse('invalid_document_archive')
            except zlib.error:
                refuse('invalid_document_archive')
    if member_bytes != info.file_size:
        refuse('invalid_document_archive')
    return total_bytes, (b''.join(chunks) if capture else None)


def preflight_zip(raw, fmt):
    from defusedxml.ElementTree import fromstring
    main = {'docx': 'word/document.xml', 'xlsx': 'xl/workbook.xml', 'pptx': 'ppt/presentation.xml'}[fmt]
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = archive.infolist()
        if len(entries) > 2048 or sum(info.file_size for info in entries) > MAX_ZIP_BYTES:
            refuse('document_archive_limit')
        names = set()
        total_bytes = 0
        for info in entries:
            name = info.filename
            parts = PurePosixPath(name).parts
            if (not name or info.orig_filename != name or name in names or name.startswith('/')
                    or '\\' in name or ':' in name or '..' in parts or '\x00' in name):
                refuse('invalid_document_archive')
            names.add(name)
            if info.flag_bits & 1 or info.file_size > MAX_INPUT or info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
                refuse('unsupported_document_archive')
            lower = name.lower()
            if ('vbaproject' in lower
                    or lower.rsplit('/', 1)[-1] == 'encryptedpackage'
                    or 'macrosheets' in lower.split('/')):
                refuse('active_document_unsupported')
            # Check every XML part and verify all binary members with bounded
            # chunked reads before handing the same bytes to a format library.
            is_xml = lower.endswith(('.xml', '.rels'))
            total_bytes, data = read_bounded_zip_member(
                archive,
                info,
                max_member=MAX_INPUT,
                max_total=MAX_ZIP_BYTES,
                total_bytes=total_bytes,
                capture=is_xml,
            )
            if is_xml:
                try:
                    root = fromstring(data, forbid_dtd=True, forbid_entities=True, forbid_external=True)
                except Exception:
                    refuse('unsafe_or_invalid_document_xml')
                if lower == '[content_types].xml' and any(
                        marker in element.get('ContentType', '').lower()
                        for element in root for marker in ('macroenabled', 'vbaproject', 'macrosheet')):
                    refuse('active_document_unsupported')
                del root
        if main not in names or '[Content_Types].xml' not in names:
            refuse('document_format_mismatch')


def text(value):
    raw = str(value).encode('utf-8')
    return raw[:MAX_TEXT].decode('utf-8', errors='ignore'), len(raw) > MAX_TEXT


def text_item(value):
    body, truncated = text(value)
    return {'text': body, 'text_truncated': truncated}


def selected(total, params):
    if total > (1_048_576 if params['format'] == 'xlsx' else MAX_UNITS):
        refuse('document_units_limit')
    start = params['start'] - 1
    if start > total:
        refuse('document_range')
    return range(start, min(total, start + params['limit']))


def inspect_docx(raw, params):
    from docx import Document
    from docx.text.paragraph import Paragraph
    document = Document(io.BytesIO(raw))
    blocks = list(document.iter_inner_content())
    units = []
    for index in selected(len(blocks), params):
        block = blocks[index]
        item = {'index': index + 1}
        if isinstance(block, Paragraph):
            item.update(kind='paragraph', **text_item(block.text))
        else:
            if len(block.rows) > 256 or len(block.columns) > 64:
                refuse('document_table_limit')
            item.update(kind='table', rows=[
                [{'column': column + 1, **text_item(cell.text)} for column, cell in enumerate(row.cells)]
                for row in block.rows])
        units.append(item)
    return len(blocks), units, {}


def cell_value(cell):
    value = cell.value
    if isinstance(value, (datetime.datetime, datetime.date, datetime.time)):
        return value.isoformat()
    if value is None or isinstance(value, (str, bool, int)):
        return value
    if isinstance(value, float) and math.isfinite(value):
        return value
    # Array/data-table formula objects are not strings and need a separate contract.
    refuse('unsupported_cell_value')


def inspect_xlsx(raw, params):
    from openpyxl import load_workbook
    book = load_workbook(io.BytesIO(raw), read_only=True, data_only=False, keep_links=False, keep_vba=False)
    try:
        if len(book.worksheets) > 100:
            refuse('document_units_limit')
        ordinal = params.get('sheet', 1)
        if ordinal > len(book.worksheets):
            refuse('document_range')
        sheet = book.worksheets[ordinal - 1]
        # Missing producer dimensions: count in streaming mode, bounded by CPU and
        # archive limits. Do not infer a false zero-row workbook from None.
        if sheet.max_row is None:
            sheet.calculate_dimension(force=True)
        total = sheet.max_row or 0
        indices = selected(total, params)
        units = []
        if indices:
            first_column = params.get('column_start', 1)
            last_column = first_column + params.get('column_limit', 16) - 1
            for row_index, row in zip(indices, sheet.iter_rows(min_row=indices.start + 1,
                    max_row=indices.stop, min_col=first_column, max_col=last_column)):
                cells = []
                for column, cell in enumerate(row, first_column):
                    value = cell_value(cell)
                    cut = False
                    if isinstance(value, str):
                        value, cut = text(value)
                    cells.append({'column': column, 'value': value, 'type': cell.data_type,
                                  'text_truncated': cut})
                units.append({'index': row_index + 1, 'kind': 'row', 'cells': cells})
        sheets = [{'index': index + 1, 'name': item.title} for index, item in enumerate(book.worksheets)]
        return total, units, {'sheet': ordinal, 'sheets': sheets, 'formula_calculation': False,
                              'column_start': params.get('column_start', 1), 'column_limit': params.get('column_limit', 16)}
    finally:
        book.close()


def inspect_pptx(raw, params):
    from pptx import Presentation
    from pptx.enum.shapes import MSO_SHAPE_TYPE
    deck = Presentation(io.BytesIO(raw))
    units = []
    for index in selected(len(deck.slides), params):
        shapes = []
        pending = [(item, 0) for item in reversed(deck.slides[index].shapes)]
        while pending:
            shape, depth = pending.pop()
            if len(shapes) >= 512 or depth > 16:
                refuse('document_shape_limit')
            item = {'id': shape.shape_id}
            if shape.shape_type == MSO_SHAPE_TYPE.GROUP:
                pending.extend((item, depth + 1) for item in reversed(shape.shapes))
                item.update(kind='group')
            elif shape.has_text_frame:
                item.update(kind='text', **text_item(shape.text))
            elif shape.has_table:
                table = shape.table
                if len(table.rows) > 256 or len(table.columns) > 64:
                    refuse('document_table_limit')
                item.update(kind='table', rows=[
                    [{'column': column + 1, **text_item(cell.text)} for column, cell in enumerate(row.cells)]
                    for row in table.rows])
            else:
                item.update(kind='omitted')
            shapes.append(item)
        units.append({'index': index + 1, 'kind': 'slide', 'shapes': shapes})
    return len(deck.slides), units, {}


def inspect_pdf(raw, params):
    from pypdf.generic import ArrayObject, StreamObject
    with bounded_pdf_configuration(), bounded_pdf_errors():
        reader = pdf_reader(io.BytesIO(raw))
        units = []
        content_bytes = 0
        for index in selected(len(reader.pages), params):
            page = reader.pages[index]
            width = float(page.mediabox.width)
            height = float(page.mediabox.height)
            if not (math.isfinite(width) and math.isfinite(height) and width > 0 and height > 0):
                refuse('document_parse_failed')
            rotation = page.rotation
            if not isinstance(rotation, int) or isinstance(rotation, bool) or rotation % 90 != 0:
                refuse('document_parse_failed')
            contents = page.get('/Contents')
            if contents is not None:
                contents = contents.get_object()
                streams = contents if isinstance(contents, ArrayObject) else (contents,)
                for stream in streams:
                    stream = stream.get_object()
                    if isinstance(stream, StreamObject) and any(
                            key in stream for key in ('/F', '/FFilter', '/FDecodeParms')):
                        refuse('active_document_unsupported')
            content = page.get_contents()
            if content is not None:
                length = len(content.get_data())
                content_bytes += length
                if length > MAX_INPUT or content_bytes > MAX_PDF_CONTENT_BYTES:
                    refuse('document_page_stream_limit')
            units.append({'index': index + 1, 'kind': 'page', **text_item(page.extract_text()),
                          'width': width, 'height': height, 'rotation': int(rotation)})
        return len(reader.pages), units, {}


def source_bytes(params):
    data, digest = params['data'], params['sha256']
    if not isinstance(data, str) or len(data) > (MAX_INPUT + 2) // 3 * 4 or not isinstance(digest, str):
        refuse('invalid_params')
    try:
        raw = base64.b64decode(data, validate=True)
    except (ValueError, binascii.Error):
        refuse('invalid_params')
    if not raw or len(raw) > MAX_INPUT or hashlib.sha256(raw).hexdigest() != digest:
        refuse('document_source_mismatch')
    return raw


def inspect(params, hello):
    fmt = validate_selection(params)
    if not hello['formats'][fmt]['inspect']:
        refuse('document_dependency_unavailable')
    raw = source_bytes(params)
    if fmt != 'pdf':
        preflight_zip(raw, fmt)
    total, units, structure = globals()['inspect_' + fmt](raw, params)
    result = {'format': fmt, 'sha256': params['sha256'], 'unit': FORMATS[fmt][3], 'total_units': total,
              'start': params['start'], 'next_start': None, 'units': [], 'structure': structure,
              'limitations': hello['formats'][fmt]['limitations'], 'untrusted': True, 'writes': False}
    # Whole units form pagination boundaries. If one unit cannot fit, fail rather
    # than returning an empty page with a cursor that can never advance.
    for unit in units:
        result['units'].append(unit)
        result['next_start'] = unit['index'] + 1 if unit['index'] < total else None
        if len(encode(result)) > params['output_bytes']:
            result['units'].pop()
            if not result['units']:
                refuse('document_unit_output_limit')
            result['next_start'] = unit['index']
            break
    if len(encode(result)) > params['output_bytes']:
        refuse('document_output_limit')
    return result


def validate_docx(raw):
    from docx import Document

    document = Document(io.BytesIO(raw))
    for count, _ in enumerate(document.iter_inner_content(), 1):
        if count > MAX_UNITS:
            refuse('document_units_limit')


def validate_xlsx(raw):
    from openpyxl import load_workbook
    from openpyxl.worksheet._reader import WorkSheetParser

    book = load_workbook(io.BytesIO(raw), read_only=True, data_only=False, keep_links=False, keep_vba=False)
    try:
        if not 1 <= len(book.sheetnames) <= 100:
            refuse('document_units_limit')
        for sheet in book.worksheets:
            # The pinned read-only reader uses this parser too. Parse actual
            # rows, including later ones, without materializing sparse blanks.
            with sheet._get_source() as source:
                parser = WorkSheetParser(source, sheet._shared_strings, data_only=book.data_only,
                                         epoch=book.epoch, date_formats=book._date_formats,
                                         timedelta_formats=book._timedelta_formats)
                for row, cells in parser.parse():
                    if not 1 <= row <= 1_048_576 or any(
                            not 1 <= cell['row'] <= 1_048_576 or not 1 <= cell['column'] <= 16_384
                            for cell in cells):
                        refuse('document_units_limit')
    finally:
        book.close()


def validate_pptx(raw):
    from pptx import Presentation

    deck = Presentation(io.BytesIO(raw))
    if len(deck.slides) > MAX_UNITS:
        refuse('document_units_limit')
    # Resolve all slide relationships without accessing shape text.
    for _ in deck.slides:
        pass


def validate_document(params, hello):
    closed(params, ('format', 'data', 'sha256'))
    fmt = params['format']
    if not isinstance(fmt, str) or fmt not in FORMATS:
        refuse('unsupported_format')
    if not hello['formats'][fmt]['inspect']:
        refuse('document_dependency_unavailable')
    raw = source_bytes(params)
    if base64.b64encode(raw).decode('ascii') != params['data']:
        refuse('invalid_params')
    if fmt != 'pdf':
        preflight_zip(raw, fmt)
    globals()['validate_' + fmt](raw)
    return {'format': fmt, 'sha256': params['sha256'], 'bytes': len(raw)}


def write_text(value):
    if not isinstance(value, str) or len(value) > MAX_TEXT:
        refuse('invalid_params')
    if any(not (char in '\t\n\r' or '\x20' <= char <= '\ud7ff' or
                '\ue000' <= char <= '\ufffd' or '\U00010000' <= char <= '\U0010ffff')
           for char in value):
        refuse('invalid_params')
    if len(value.encode('utf-8')) > MAX_TEXT:
        refuse('invalid_params')


def validate_cell_value(value):
    if isinstance(value, str):
        write_text(value)
    elif type(value) in (int, float):
        try:
            if math.isfinite(value):
                return
        except OverflowError:
            pass
        refuse('invalid_params')
    elif value is not None and type(value) is not bool:
        refuse('invalid_params')


def validate_write(params):
    closed(params, ('format', 'operations', 'max_bytes'), ('data', 'sha256'))
    fmt = params['format']
    if not isinstance(fmt, str) or fmt not in WRITE_OPERATIONS:
        refuse('unsupported_format')
    if ('data' in params) != ('sha256' in params):
        refuse('invalid_params')
    if fmt == 'pdf' and 'data' not in params:
        refuse('invalid_params')
    integer(params['max_bytes'], 1, MAX_WRITE_BYTES)
    operations = params['operations']
    if not isinstance(operations, list) or not 1 <= len(operations) <= MAX_WRITE_OPERATIONS:
        refuse('invalid_params')
    for operation in operations:
        kind = operation.get('op') if isinstance(operation, dict) else None
        if not isinstance(kind, str) or kind not in WRITE_OPERATIONS[fmt]:
            refuse('invalid_params')
        required, optional = WRITE_OPERATIONS[fmt][kind]
        closed(operation, ('op', *required), optional)
        for field in ('text', 'title', 'formula', 'name'):
            if field in operation:
                write_text(operation[field])
        if 'style' in operation and operation['style'] not in ('Normal', 'Title', 'Heading 1', 'Heading 2', 'Heading 3'):
            refuse('invalid_params')
        if 'rows' in operation:
            rows = operation['rows']
            if not isinstance(rows, list) or not 1 <= len(rows) <= 64:
                refuse('invalid_params')
            if not isinstance(rows[0], list) or not 1 <= len(rows[0]) <= 64:
                refuse('invalid_params')
            for row in rows:
                if not isinstance(row, list) or len(row) != len(rows[0]):
                    refuse('invalid_params')
                for cell in row:
                    write_text(cell)
        if 'name' in operation:
            name = operation['name']
            if (not 1 <= len(name) <= 31 or name.startswith("'") or name.endswith("'")
                    or any(char in '[]:*?/\\' for char in name)):
                refuse('invalid_params')
        if 'value' in operation:
            validate_cell_value(operation['value'])
        if 'formula' in operation and not operation['formula'].startswith('='):
            refuse('invalid_params')
        if 'pages' in operation:
            pages = operation['pages']
            if not isinstance(pages, list) or not 1 <= len(pages) <= MAX_UNITS:
                refuse('invalid_params')
            for page in pages:
                integer(page, 1, MAX_UNITS)
            if len(set(pages)) != len(pages):
                refuse('invalid_params')
        if 'degrees' in operation:
            degrees = integer(operation['degrees'], 90, 270)
            if degrees % 90:
                refuse('invalid_params')
        for field, maximum in [('index', MAX_UNITS), ('sheet', 100), ('slide', MAX_UNITS),
                               ('shape', 2**32 - 1), ('row', 1_048_576 if fmt == 'xlsx' else 64),
                               ('column', 16_384 if fmt == 'xlsx' else 64)]:
            if field in operation:
                integer(operation[field], 1, maximum)
    if len(encode(operations)) > MAX_WRITE_SPEC:
        refuse('document_write_spec_limit')
    return fmt


def at(items, ordinal):
    if ordinal > len(items):
        refuse('document_range')
    return items[ordinal - 1]


def write_docx(source, operations, target):
    from docx import Document
    from docx.table import Table
    from docx.text.paragraph import Paragraph
    document = Document(source)
    blocks = list(document.iter_inner_content())
    if len(blocks) > MAX_UNITS:
        refuse('document_units_limit')
    for operation in operations:
        kind = operation['op']
        if kind in ('append_paragraph', 'append_table'):
            if len(blocks) == MAX_UNITS:
                refuse('document_units_limit')
            if kind == 'append_paragraph':
                block = document.add_paragraph(operation['text'], style=operation.get('style'))
            else:
                rows = operation['rows']
                block = document.add_table(rows=len(rows), cols=len(rows[0]))
                for row, values in zip(block.rows, rows):
                    for cell, value in zip(row.cells, values):
                        cell.text = value
            blocks.append(block)
            continue
        block = at(blocks, operation['index'])
        if kind == 'replace_paragraph' and isinstance(block, Paragraph):
            block.text = operation['text']
        elif kind == 'set_table_cell' and isinstance(block, Table):
            cell = at(at(block.rows, operation['row']).cells, operation['column'])
            cell.text = operation['text']
        else:
            refuse('document_target_kind')
    document.save(target)


def save_xlsx(book, target):
    from openpyxl.cell.rich_text import CellRichText
    from openpyxl.drawing.spreadsheet_drawing import SpreadsheetDrawing
    from openpyxl.worksheet._writer import WorksheetWriter
    from openpyxl.writer.excel import ExcelWriter

    class InMemoryExcelWriter(ExcelWriter):
        def write_worksheet(self, sheet):
            # The pinned writer otherwise stages worksheet XML in a temporary file,
            # even when the workbook's ZIP is saved to BytesIO.
            for cell in sheet._cells.values():
                if cell.value == '':
                    # The default serializer omits empty inline text. Keep
                    # empty strings distinct from null through later edits.
                    cell.value = CellRichText([''])
            sheet._drawing = SpreadsheetDrawing()
            sheet._drawing.charts = sheet._charts
            sheet._drawing.images = sheet._images
            with io.BytesIO() as buffer:
                writer = WorksheetWriter(sheet, out=buffer)
                writer.write()
                sheet._rels = writer._rels
                self._archive.writestr(sheet.path[1:], writer.read())
            self.manifest.append(sheet)

    with zipfile.ZipFile(target, 'w', zipfile.ZIP_DEFLATED) as archive:
        InMemoryExcelWriter(book, archive).write_data()


def write_xlsx(source, operations, target):
    from openpyxl import Workbook, load_workbook
    book = Workbook() if source is None else load_workbook(
        source, data_only=False, keep_links=False, keep_vba=False, rich_text=True)
    try:
        if len(book.sheetnames) > 100:
            refuse('document_units_limit')
        for operation in operations:
            kind = operation['op']
            sheet = None if kind == 'add_sheet' else at(book.worksheets, operation['sheet'])
            if kind in ('add_sheet', 'rename_sheet'):
                name = operation['name']
                previous = None if sheet is None else sheet.title
                if any(title != previous and title.casefold() == name.casefold() for title in book.sheetnames):
                    refuse('document_sheet_name_conflict')
                if sheet is None:
                    if len(book.sheetnames) == 100:
                        refuse('document_units_limit')
                    book.create_sheet(name)
                elif previous != name:
                    # openpyxl's rename helper counts the worksheet's old name as
                    # a duplicate during case-only renames. Assign the validated
                    # title directly instead of letting the helper add a suffix.
                    sheet._WorkbookChild__title = name
            else:
                cell = sheet.cell(operation['row'], operation['column'])
                if kind == 'set_formula':
                    cell.value = operation['formula']
                    cell.data_type = 'f'
                else:
                    value = operation['value']
                    cell.value = value
                    if isinstance(value, str):
                        cell.data_type = 's'
        save_xlsx(book, target)
    finally:
        book.close()


def pptx_shape(slide, shape_id):
    from pptx.enum.shapes import MSO_SHAPE_TYPE
    pending = [(shape, 0) for shape in reversed(slide.shapes)]
    match = None
    visited = 0
    while pending:
        shape, depth = pending.pop()
        visited += 1
        if visited > 512 or depth > 16:
            refuse('document_shape_limit')
        if shape.shape_id == shape_id:
            if match is not None:
                refuse('document_target_kind')
            match = shape
        if shape.shape_type == MSO_SHAPE_TYPE.GROUP:
            pending.extend((child, depth + 1) for child in reversed(shape.shapes))
    if match is None:
        refuse('document_range')
    if not match.has_text_frame:
        refuse('document_target_kind')
    return match


def write_pptx(source, operations, target):
    from pptx import Presentation
    from pptx.util import Pt
    deck = Presentation(source)
    if len(deck.slides) > MAX_UNITS:
        refuse('document_units_limit')
    for operation in operations:
        if operation['op'] == 'replace_text':
            slide = at(deck.slides, operation['slide'])
            pptx_shape(slide, operation['shape']).text = operation['text']
        else:
            if len(deck.slides) == MAX_UNITS:
                refuse('document_units_limit')
            layout = deck.slide_layouts.get_by_name('Blank')
            if layout is None:
                layout = min(deck.slide_layouts, key=lambda item: len(item.placeholders))
            slide = deck.slides.add_slide(layout)
            for placeholder in list(slide.placeholders):
                element = placeholder._element
                element.getparent().remove(element)
            width, height = deck.slide_width, deck.slide_height
            for value, top, box_height, size in [('title', 0.08, 0.18, 30), ('text', 0.29, 0.63, 18)]:
                shape = slide.shapes.add_textbox(int(width * 0.07), int(height * top),
                                                int(width * 0.86), int(height * box_height))
                shape.text = operation[value]
                shape.text_frame.word_wrap = True
                for paragraph in shape.text_frame.paragraphs:
                    paragraph.font.size = Pt(size)
    deck.save(target)


PDF_PAGE_FIELDS = frozenset(('/Type', '/MediaBox', '/CropBox', '/BleedBox', '/TrimBox',
                             '/ArtBox', '/Resources', '/Contents', '/Rotate', '/UserUnit', '/Group'))


class BoundedPdfOutput(io.BytesIO):
    def __init__(self, max_bytes):
        super().__init__()
        self.max_bytes = max_bytes

    def write(self, data):
        if self.tell() + len(data) > self.max_bytes:
            refuse('document_output_limit')
        return super().write(data)


def pdf_reader(source):
    from pypdf import PdfReader
    from pypdf.errors import LimitReachedError
    from pypdf.generic import ArrayObject

    class BoundedPdfReader(PdfReader):
        # pypdf's public limit covers xref streams. Count classic subsection
        # entries before iteration as well, including free and repeated records.
        classic_entries = 0
        page_tree_children = 0
        xref_budget_failed = False
        xref_rebuild_requested = False

        def _read_standard_xref_table__handle_size(self, stream):
            size = super()._read_standard_xref_table__handle_size(stream)
            if size is not None:
                if size < 0:
                    refuse('document_parse_failed')
                self.classic_entries += size
                if self.classic_entries + self._xref_stream_entry_count > MAX_PDF_XREF_ENTRIES:
                    refuse('document_units_limit')
                self._xref_stream_maximum_entries = MAX_PDF_XREF_ENTRIES - self.classic_entries
            return size

        def _read_pdf15_xref_stream(self, stream):
            try:
                return super()._read_pdf15_xref_stream(stream)
            except LimitReachedError:
                # pypdf may recover from a failed supplemental or older stream.
                self.xref_budget_failed = True
                raise

        def _rebuild_xref_table(self, stream):
            self.xref_rebuild_requested = True
            refuse('document_parse_failed')

        def _enter_page_tree_node(self, item):
            frame = super()._enter_page_tree_node(item)
            kids = item.node.get('/Kids')
            if kids is not None:
                children = kids.get_object()
                if isinstance(children, ArrayObject):
                    # Count skipped children and each visit to a shared array.
                    self.page_tree_children += len(children)
                    if self.page_tree_children > MAX_PDF_PAGE_TREE_ENTRIES:
                        refuse('document_resource_limit')
            return frame

    if source.getbuffer()[:5] != b'%PDF-':
        refuse('document_format_mismatch')
    source.seek(0)
    reader = BoundedPdfReader(source, strict=True, xref_stream_maximum_entries=MAX_PDF_XREF_ENTRIES)
    if reader.xref_budget_failed:
        refuse('document_resource_limit')
    if reader.xref_rebuild_requested:
        refuse('document_parse_failed')
    if reader.is_encrypted:
        refuse('encrypted_document_unsupported')
    # Bound the final index separately from the number of processed records.
    if sum(len(entries) for entries in reader.xref.values()) + len(reader.xref_objStm) > MAX_PDF_XREF_ENTRIES:
        refuse('document_units_limit')
    if not 1 <= len(reader.pages) <= MAX_UNITS:
        refuse('document_units_limit')
    return reader


def verify_pdf_objects(root):
    from pypdf.generic import ArrayObject, DictionaryObject, IndirectObject, StreamObject
    seen = set()
    pending = [iter((root,))]
    visited = 0
    while pending:
        item = next(pending[-1], None)
        if item is None:
            pending.pop()
            continue
        visited += 1
        if visited > MAX_PDF_GRAPH_ITEMS or len(pending) > 128:
            refuse('document_units_limit')
        if isinstance(item, IndirectObject):
            key = (item.idnum, item.generation)
            if key in seen:
                continue
            seen.add(key)
            item = item.get_object()
        if isinstance(item, DictionaryObject):
            # Reject known active objects and external stream references in the
            # copied graph before returning the document.
            if (item.get('/Type') in ('/Action', '/EmbeddedFile', '/Filespec')
                    or item.get('/S') in ('/JavaScript', '/Launch', '/URI', '/GoToR', '/GoToE',
                                         '/SubmitForm', '/ImportData', '/Rendition')
                    or isinstance(item, StreamObject) and any(key in item for key in ('/F', '/FFilter', '/FDecodeParms'))):
                refuse('active_document_unsupported')
            pending.append(iter(item.values()))
        elif isinstance(item, ArrayObject):
            pending.append(iter(item))


def verify_pdf_output(target, rotations):
    reader = pdf_reader(target)
    if len(reader.pages) != len(rotations):
        refuse('document_parse_failed')
    verify_pdf_objects(reader.root_object)
    content_bytes = 0
    for page, expected in zip(reader.pages, rotations):
        if page.rotation != expected:
            refuse('document_parse_failed')
        for dimension in (float(page.mediabox.width), float(page.mediabox.height)):
            if not math.isfinite(dimension) or dimension <= 0:
                refuse('document_parse_failed')
        # Check page content streams, without decoding media/XObject resources.
        content = page.get_contents()
        if content is not None:
            length = len(content.get_data())
            content_bytes += length
            if length > MAX_INPUT or content_bytes > MAX_PDF_CONTENT_BYTES:
                refuse('document_page_stream_limit')


def bounded_pdf_configuration():
    from pypdf import apply_configuration

    # Guard xref/object-stream decoding and page-tree expansion before traversal.
    # Disable JBIG2's external decoder, which creates files and launches a child.
    return apply_configuration(
            jbig2dec_binary=None, disable_legacy_handling=True,
            page_tree_maximum_entries=MAX_PDF_PAGE_TREE_ENTRIES, page_tree_maximum_depth=64,
            page_tree_maximum_page_entries=MAX_UNITS * 64,
            maximum_declared_stream_length=MAX_INPUT,
            array_based_stream_maximum_output_length=MAX_INPUT,
            zlib_maximum_output_length=MAX_INPUT, lzw_maximum_output_length=MAX_INPUT,
            run_length_maximum_output_length=MAX_INPUT, brotli_maximum_output_length=MAX_INPUT,
            image_maximum_buffer_size=MAX_INPUT, stream_filters_maximum_length=4,
            stream_decoding_work_maximum_length=MAX_PDF_CONTENT_BYTES)


@contextlib.contextmanager
def bounded_pdf_errors():
    from pypdf.errors import LimitReachedError, PdfReadError

    try:
        yield
    except LimitReachedError:
        refuse('document_resource_limit')
    except PdfReadError as error:
        if isinstance(error.__cause__, LimitReachedError):
            refuse('document_resource_limit')
        raise


def validate_pdf(raw):
    from pypdf.generic import ArrayObject, StreamObject

    with bounded_pdf_configuration(), bounded_pdf_errors():
        reader = pdf_reader(io.BytesIO(raw))
        content_bytes = 0
        for page in reader.pages:
            for dimension in (float(page.mediabox.width), float(page.mediabox.height)):
                if not math.isfinite(dimension) or dimension <= 0:
                    refuse('document_parse_failed')
            contents = page.get('/Contents')
            if contents is not None:
                contents = contents.get_object()
                streams = contents if isinstance(contents, ArrayObject) else (contents,)
                for stream in streams:
                    stream = stream.get_object()
                    if isinstance(stream, StreamObject) and any(
                            key in stream for key in ('/F', '/FFilter', '/FDecodeParms')):
                        refuse('active_document_unsupported')
            content = page.get_contents()
            if content is not None:
                length = len(content.get_data())
                content_bytes += length
                if length > MAX_INPUT or content_bytes > MAX_PDF_CONTENT_BYTES:
                    refuse('document_page_stream_limit')


def write_pdf(source, operations, target):
    from pypdf import PdfWriter

    with bounded_pdf_configuration(), bounded_pdf_errors():
        reader = pdf_reader(source)
        pages = []
        for page in reader.pages:
            if page.rotation % 90:
                refuse('document_parse_failed')
            pages.append((page, page.rotation % 360))
        for operation in operations:
            ordinals = operation['pages']
            selected_pages = [at(pages, ordinal) for ordinal in ordinals]
            if operation['op'] == 'select_pages':
                pages = selected_pages
            else:
                for ordinal, (page, rotation) in zip(ordinals, selected_pages):
                    pages[ordinal - 1] = (page, (rotation + operation['degrees']) % 360)
        writer = PdfWriter()
        for page, rotation in pages:
            # Only import page content and geometry into the new document.
            copied = writer.add_page(page, excluded_keys=page.keys() - PDF_PAGE_FIELDS)
            copied.rotation = rotation
        writer.write(target)
        verify_pdf_output(target, [rotation for _, rotation in pages])


def write(params, hello):
    fmt = validate_write(params)
    capability = 'edit' if 'data' in params else 'generate'
    if not hello['formats'][fmt][capability]:
        refuse('document_dependency_unavailable')
    source = None
    if 'data' in params:
        raw = source_bytes(params)
        if fmt != 'pdf':
            preflight_zip(raw, fmt)
        source = io.BytesIO(raw)
    operations = params['operations']
    target = BoundedPdfOutput(params['max_bytes']) if fmt == 'pdf' else io.BytesIO()
    globals()['write_' + fmt](source, operations, target)
    raw = target.getvalue()
    if not raw or len(raw) > params['max_bytes']:
        refuse('document_output_limit')
    if fmt != 'pdf':
        preflight_zip(raw, fmt)
    limitations = ['Library round-tripping may change formatting and omit unsupported features. '
                   'The output has no rendering or full-fidelity verification.', *WRITE_LIMITATIONS[fmt]]
    return {'format': fmt, 'sha256': hashlib.sha256(raw).hexdigest(),
            'data': base64.b64encode(raw).decode('ascii'), 'bytes': len(raw),
            'operation_count': len(operations), 'limitations': limitations}


def encode(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(',', ':')).encode('utf-8')


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            refuse('invalid_request')
        result[key] = value
    return result


def main():
    logging.disable(logging.CRITICAL)
    resource_limits()
    protocol_stdout = sys.stdout.buffer
    hello = None
    for ordinal in range(2):
        raw = sys.stdin.buffer.readline(MAX_FRAME + 1)
        if not raw:
            return
        if len(raw) > MAX_FRAME or not raw.endswith(b'\n'):
            return
        request_id = None
        response_limit = MAX_OUTPUT + 4096
        try:
            request = json.loads(raw, object_pairs_hook=unique_object,
                                 parse_constant=lambda _: refuse('invalid_request'))
            closed(request, ('jsonrpc', 'id', 'method', 'params'))
            request_id = integer(request['id'], 1, 2)
            if request['jsonrpc'] != '2.0' or request_id != ordinal + 1:
                refuse('invalid_request')
            # Libraries may print warnings or diagnostics. Keep their stdout off
            # the protocol channel, and never reproduce exception/document text.
            with contextlib.redirect_stdout(sys.stderr):
                if ordinal == 0:
                    if request['method'] != 'initialize':
                        refuse('initialize_required')
                    closed(request['params'], ('protocol_version',))
                    if type(request['params']['protocol_version']) is not int or request['params']['protocol_version'] != 1:
                        refuse('unsupported_protocol')
                    hello = capabilities()
                    result = hello
                else:
                    if hello is None:
                        refuse('unsupported_operation')
                    if request['method'] == 'document.inspect':
                        result = inspect(request['params'], hello)
                    elif request['method'] == 'document.validate':
                        response_limit = 4096
                        result = validate_document(request['params'], hello)
                    elif request['method'] == 'document.write':
                        response_limit = MAX_WRITE_FRAME
                        result = write(request['params'], hello)
                    else:
                        refuse('unsupported_operation')
            response = {'jsonrpc': '2.0', 'id': request_id, 'result': result}
        except Refused as error:
            response = {'jsonrpc': '2.0', 'id': request_id, 'error': {'code': -32000, 'message': 'Document operation refused', 'data': {'code': error.code}}}
        except Exception:
            response = {'jsonrpc': '2.0', 'id': request_id, 'error': {'code': -32000, 'message': 'Document operation failed', 'data': {'code': 'document_parse_failed'}}}
        payload = encode(response)
        if len(payload) > response_limit:
            return
        protocol_stdout.write(payload + b'\n')
        protocol_stdout.flush()
        if 'error' in response:
            return


if __name__ == '__main__':
    main()
