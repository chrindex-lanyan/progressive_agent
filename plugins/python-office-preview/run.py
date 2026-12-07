#!/usr/bin/env python3
"""One Office-to-PDF conversion in a caller-provided Linux sandbox."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import signal
import stat
import subprocess
import sys
import tempfile
import time
from xml.etree import ElementTree
from xml.parsers import expat
import zipfile

CONVERTER = '/opt/office/program/soffice'
VERSION_PATTERN = re.compile(rb'^LibreOffice ([0-9]+(?:\.[0-9]+){2,3}) (?:[0-9a-fA-F]{7,64}|[0-9]+\(Build:[0-9]+\))$')
HEADER = 4096
INPUT_BYTES = 8 * 1024 * 1024
PDF_BYTES = 8 * 1024 * 1024
DEADLINE_SECONDS = 20
FORMATS = {
    'docx': ('word/document.xml', 'writer_pdf_Export'),
    'xlsx': ('xl/workbook.xml', 'calc_pdf_Export'),
    'pptx': ('ppt/presentation.xml', 'impress_pdf_Export'),
}
SETTINGS = {
    '/org.openoffice.Office.Common/Security/Scripting': {
        'DisableMacrosExecution': 'true', 'DisableActiveContent': 'true',
        'DisablePythonRuntime': 'true', 'DisableOLEAutomation': 'true',
        'BlockUntrustedRefererLinks': 'true',
    },
    '/org.openoffice.Office.Writer/Content/Update': {'Link': '0', 'Field': 'false', 'Chart': 'false'},
    '/org.openoffice.Office.Calc/Content/Update': {'Link': '1'},
    '/org.openoffice.Office.Recovery/RecoveryInfo': {'Enabled': 'false'},
    '/org.openoffice.Office.Recovery/AutoSave': {'Enabled': 'false', 'UserAutoSaveEnabled': 'false'},
    "/org.openoffice.Office.Jobs/Jobs/org.openoffice.Office.Jobs:Job['UpdateCheck']/Arguments": {
        'AutoCheckEnabled': 'false', 'AutoDownloadEnabled': 'false',
    },
}
REGISTRY_NS = 'http://openoffice.org/2001/registry'


class Refused(Exception):
    pass


def limits():
    if not sys.platform.startswith('linux'):
        raise Refused('converter_unavailable')
    cpus = sorted(os.sched_getaffinity(0))
    if not cpus:
        raise Refused('converter_unavailable')
    if len(cpus) > 2:
        os.sched_setaffinity(0, cpus[:2])
    import resource
    for kind, cap in (
        (resource.RLIMIT_AS, 3 * 1024 * 1024 * 1024), (resource.RLIMIT_CPU, 12),
        (resource.RLIMIT_FSIZE, PDF_BYTES), (resource.RLIMIT_NOFILE, 96), (resource.RLIMIT_CORE, 0),
    ):
        _, hard = resource.getrlimit(kind)
        bound = cap if hard == resource.RLIM_INFINITY else min(cap, hard)
        resource.setrlimit(kind, (bound, bound))


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Refused('invalid_request')
        result[key] = value
    return result


def reject_constant(_):
    raise Refused('invalid_request')


def closed(value, fields, code):
    if not isinstance(value, dict) or value.keys() != set(fields):
        raise Refused(code)


def read_request(stream, ordinal):
    raw = stream.readline(HEADER + 1)
    if not raw:
        return None
    if len(raw) > HEADER:
        raise Refused('frame_limit')
    if not raw.endswith(b'\n'):
        raise Refused('invalid_request')
    try:
        request = json.loads(raw.decode('utf-8'), object_pairs_hook=unique_object, parse_constant=reject_constant)
    except (ValueError, RecursionError):
        raise Refused('invalid_request') from None
    closed(request, ('jsonrpc', 'id', 'method', 'params'), 'invalid_request')
    if request['jsonrpc'] != '2.0' or type(request['id']) is not int or request['id'] != ordinal:
        raise Refused('invalid_request')
    return request


def read_source(params, stream):
    closed(params, ('format', 'sha256', 'bytes'), 'invalid_params')
    fmt, digest, size = params['format'], params['sha256'], params['bytes']
    if (not isinstance(fmt, str) or fmt not in FORMATS or not isinstance(digest, str)
            or not re.fullmatch('[0-9a-f]{64}', digest) or type(size) is not int or size <= 0):
        raise Refused('invalid_params')
    if size > INPUT_BYTES:
        raise Refused('input_limit')
    raw = stream.read(size)
    if len(raw) != size or stream.read(1):
        raise Refused('source_length_mismatch')
    if hashlib.sha256(raw).hexdigest() != digest:
        raise Refused('source_mismatch')
    return fmt, digest, raw


def check_xml(data):
    parser = expat.ParserCreate(namespace_separator='}')

    def deny_dtd(*_):
        raise Refused('unsafe_archive')

    def start_element(name, attrs):
        local = name.rsplit('}', 1)[-1]
        if local == 'Relationship':
            target = attrs.get('Target', '')
            mode = attrs.get('TargetMode', 'Internal').strip().casefold()
            if mode != 'internal' or target.startswith(('//', '\\')) or re.match(r'^[a-zA-Z][a-zA-Z0-9+.-]*:', target):
                raise Refused('active_document')
        if local in ('Override', 'Default'):
            content_type = attrs.get('ContentType', '').casefold()
            if any(token in content_type for token in ('macroenabled', 'vbaproject', 'macrosheet', 'activex', 'oleobject')):
                raise Refused('active_document')

    parser.StartDoctypeDeclHandler = deny_dtd
    parser.ExternalEntityRefHandler = deny_dtd
    parser.StartElementHandler = start_element
    parser.Parse(data, True)


def preflight(raw, fmt):
    try:
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            members = archive.infolist()
            if len(members) > 2048 or sum(item.file_size for item in members) > 32 * 1024 * 1024:
                raise Refused('archive_limit')
            names = set()
            for item in members:
                name = item.filename
                parts = PurePosixPath(name).parts
                if (not name or item.orig_filename != name or name in names or name.startswith('/')
                        or '\\' in name or ':' in name or '..' in parts or item.flag_bits & 1
                        or item.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)):
                    raise Refused('unsafe_archive')
                names.add(name)
                if item.file_size > INPUT_BYTES:
                    raise Refused('archive_limit')
                lower = name.casefold()
                if (any(token in lower for token in ('vbaproject', 'vbadata'))
                        or any(part in lower.split('/') for part in ('embeddings', 'activex', 'macrosheets',
                                   'externallinks', 'querytables', 'connections.xml'))):
                    raise Refused('active_document')
                if lower.endswith(('.xml', '.rels')):
                    with archive.open(item) as stream:
                        data = stream.read(INPUT_BYTES + 1)
                    if len(data) != item.file_size:
                        raise Refused('unsafe_archive')
                    check_xml(data)
            if not {'[Content_Types].xml', '_rels/.rels', FORMATS[fmt][0]} <= names:
                raise Refused('invalid_office')
    except (zipfile.BadZipFile, expat.ExpatError, UnicodeError):
        raise Refused('invalid_office') from None


def configure(work):
    for name in ('home', 'tmp', 'cache', 'config', 'profile/user', 'out'):
        (work / name).mkdir(parents=True, exist_ok=True)
    ElementTree.register_namespace('oor', REGISTRY_NS)
    oor = '{' + REGISTRY_NS + '}'
    registry = ElementTree.Element(oor + 'items')
    for path, settings in SETTINGS.items():
        item = ElementTree.SubElement(registry, 'item', {oor + 'path': path})
        for key, value in settings.items():
            prop = ElementTree.SubElement(item, 'prop', {oor + 'name': key, oor + 'op': 'fuse'})
            ElementTree.SubElement(prop, 'value').text = value
    (work / 'profile/user/registrymodifications.xcu').write_bytes(
        ElementTree.tostring(registry, encoding='utf-8', xml_declaration=True))


def run_converter(work, args, log, deadline, failure):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise Refused('conversion_timeout')
    env = {
        'HOME': str(work / 'home'), 'TMPDIR': str(work / 'tmp'),
        'XDG_CACHE_HOME': str(work / 'cache'), 'XDG_CONFIG_HOME': str(work / 'config'),
        'SAL_USE_VCLPLUGIN': 'svp', 'MALLOC_ARENA_MAX': '2', 'PATH': '/usr/bin', 'LANG': 'C.UTF-8',
    }
    command = [CONVERTER, '-env:UserInstallation=' + (work / 'profile').as_uri(), *args]
    with log.open('xb') as output:
        try:
            child = subprocess.Popen(command, cwd=work, env=env, stdin=subprocess.DEVNULL,
                                     stdout=output, stderr=output, start_new_session=True)
        except OSError:
            raise Refused(failure) from None
        with child:
            try:
                status = child.wait(timeout=remaining)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
                raise Refused('conversion_timeout') from None
    if status != 0:
        raise Refused(failure)


def parse_version_output(raw):
    if len(raw) > 256:
        raise Refused('converter_version_mismatch')
    match = VERSION_PATTERN.fullmatch(raw.strip())
    if match is None:
        raise Refused('converter_version_mismatch')
    version = match.group(1).decode('ascii')
    if len(version) > 64:
        raise Refused('converter_version_mismatch')
    return version


def initialize(work, deadline):
    log = work / 'version.log'
    run_converter(work, ['--version'], log, deadline, 'converter_unavailable')
    with log.open('rb') as stream:
        version = parse_version_output(stream.read(257))
    return {'protocol_version': 1, 'name': 'office-preview', 'converter': 'libreoffice',
            'converter_version': version, 'limits': {'input_bytes': INPUT_BYTES, 'pdf_bytes': PDF_BYTES},
            'os_sandbox': False}


def convert(params, stream, work, deadline):
    fmt, digest, raw = read_source(params, stream)
    preflight(raw, fmt)
    source = work / ('source.' + fmt)
    source.write_bytes(raw)
    with contextlib.suppress(OSError):
        source.chmod(0o400)
    run_converter(work,
        ['--headless', '--nologo', '--nodefault', '--norestore',
         '--convert-to', 'pdf:' + FORMATS[fmt][1], '--outdir', str(work / 'out'), str(source)],
        work / 'conversion.log', deadline, 'conversion_failed')
    try:
        fd = os.open(work / 'out/source.pdf', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        raise Refused('conversion_failed') from None
    with os.fdopen(fd, 'rb') as output:
        meta = os.fstat(output.fileno())
        if not stat.S_ISREG(meta.st_mode) or meta.st_size <= 0:
            raise Refused('conversion_failed')
        if meta.st_size > PDF_BYTES:
            raise Refused('pdf_limit')
        pdf = output.read(PDF_BYTES + 1)
    if len(pdf) > PDF_BYTES:
        raise Refused('pdf_limit')
    if len(pdf) != meta.st_size or not pdf.startswith(b'%PDF-') or not pdf.rstrip().endswith(b'%%EOF'):
        raise Refused('conversion_failed')
    if time.monotonic() >= deadline:
        raise Refused('conversion_timeout')
    return {'source_format': fmt, 'source_sha256': digest, 'pdf_bytes': len(pdf),
            'pdf_sha256': hashlib.sha256(pdf).hexdigest()}, pdf


def send(stream, message, data=b''):
    header = json.dumps(message, ensure_ascii=True, allow_nan=False, separators=(',', ':')).encode('ascii') + b'\n'
    if len(header) > HEADER:
        raise Refused('frame_limit')
    stream.write(header)
    if data:
        stream.write(data)
    stream.flush()


def serve(protocol, stream):
    deadline = time.monotonic() + DEADLINE_SECONDS
    request_id = None
    try:
        request = read_request(stream, 1)
        if request is None:
            return
        request_id = 1
        if request['method'] != 'initialize':
            raise Refused('initialize_required')
        params = request['params']
        closed(params, ('protocol_version',), 'invalid_params')
        if type(params['protocol_version']) is not int or params['protocol_version'] != 1:
            raise Refused('unsupported_protocol')
        limits()
        with tempfile.TemporaryDirectory(dir='/scratch', prefix='office-preview.') as directory:
            work = Path(directory)
            configure(work)
            hello = initialize(work, deadline)
            send(protocol, {'jsonrpc': '2.0', 'id': 1, 'result': hello})
            request_id = None
            request = read_request(stream, 2)
            if request is None:
                return
            request_id = 2
            if request['method'] != 'office.convert':
                raise Refused('unsupported_operation')
            metadata, pdf = convert(request['params'], stream, work, deadline)
        send(protocol, {'jsonrpc': '2.0', 'id': 2, 'result': metadata}, pdf)
    except Refused as error:
        send_error(protocol, request_id, str(error))
    except Exception:
        send_error(protocol, request_id, 'converter_unavailable' if request_id == 1 else 'conversion_failed')


def send_error(protocol, request_id, code):
    send(protocol, {'jsonrpc': '2.0', 'id': request_id,
                    'error': {'code': -32000, 'message': 'Office preview refused', 'data': {'code': code}}})


def main():
    with os.fdopen(os.dup(sys.stdout.fileno()), 'wb') as protocol:
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        with contextlib.redirect_stdout(sys.stderr):
            serve(protocol, sys.stdin.buffer)


if __name__ == '__main__':
    main()
