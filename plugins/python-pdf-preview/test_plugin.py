"""Run on the renderer host with system Python and TMPDIR set to repo/tmp."""
import base64
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import random
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock
import zlib

import cairo

SCRIPT = Path(__file__).with_name('run.py')
SPEC = importlib.util.spec_from_file_location('preview_worker', SCRIPT)
worker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(worker)
STAGE = SCRIPT.resolve().parents[2]
ROOT = next(parent for parent in SCRIPT.resolve().parents if (parent / 'Cargo.toml').is_file())
SOURCE = SCRIPT.read_text(encoding='utf-8')
TMP = Path(os.environ['TMPDIR']).resolve()
SAMPLE = TMP / 'h07-documents-fixtures' / 'sample.pdf'
TRACE_PATH = (TMP if STAGE == ROOT else STAGE) / 'worker-sandbox.json'


def pdf_stream(data, fields=b''):
    return b'<< /Length ' + str(len(data)).encode() + b' ' + fields + b' >>\nstream\n' + data + b'\nendstream'


def pdf(pages, width=300, height=400, image=None, padding=0):
    # Each fixture has a real xref and one content stream per page.
    kids = b' '.join(f'{4 + n * 2} 0 R'.encode() for n in range(len(pages)))
    objects = [
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Kids [' + kids + b'] /Count ' + str(len(pages)).encode() + b' >>',
        b'<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>',
    ]
    image_id = 4 + len(pages) * 2
    for data in pages:
        resources = '/Font << /F1 3 0 R >>'
        if image is not None:
            resources += f' /XObject << /Im {image_id} 0 R >>'
        objects.append(
            (f'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] '
             f'/Contents {len(objects) + 2} 0 R /Resources << {resources} >> >>').encode())
        objects.append(pdf_stream(data))
    if image is not None:
        objects.append(pdf_stream(zlib.compress(image),
            b'/Type /XObject /Subtype /Image /Width 800 /Height 800 /ColorSpace /DeviceRGB '
            b'/BitsPerComponent 8 /Filter /FlateDecode'))
    out = io.BytesIO()
    out.write(b'%PDF-1.4\n')
    offsets = []
    for ordinal, obj in enumerate(objects, 1):
        offsets.append(out.tell())
        out.write(f'{ordinal} 0 obj\n'.encode() + obj + b'\nendobj\n')
    out.write((b'%' + b' ' * 62 + b'\n') * (padding // 64) + b' ' * (padding % 64))
    xref = out.tell()
    out.write(f'xref\n0 {len(offsets) + 1}\n0000000000 65535 f \n'.encode())
    for offset in offsets:
        out.write(f'{offset:010} 00000 n \n'.encode())
    out.write(f'trailer\n<< /Size {len(offsets) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n'.encode())
    return out.getvalue()


def request(ordinal, method, params):
    return {'jsonrpc': '2.0', 'id': ordinal, 'method': method, 'params': params}


def wire(*requests):
    return b''.join(json.dumps(row, separators=(',', ':')).encode() + b'\n' for row in requests)


HELLO = request(1, 'initialize', {'protocol_version': 1})


def render_wire(source, page=1, **extra):
    return wire(HELLO, request(2, 'pdf.render', {
        'bytes': len(source),
        'sha256': hashlib.sha256(source).hexdigest(),
        'page': page,
        **extra,
    })) + source


def sandbox_command(info, source):
    return [
        '/usr/bin/bwrap', '--die-with-parent', '--new-session', '--unshare-all', '--unshare-user',
        '--unshare-net', '--unshare-pid', '--disable-userns', '--cap-drop', 'ALL', '--clearenv',
        '--ro-bind', '/usr', '/usr', '--proc', '/proc', '--dev', '/dev',
        '--dir', '/tmp', '--symlink', 'usr/bin', '/bin',
        '--symlink', 'usr/lib', '/lib', '--symlink', 'usr/lib64', '/lib64',
        '--ro-bind', '/etc/fonts', '/etc/fonts', '--ro-bind', '/etc/ld.so.cache', '/etc/ld.so.cache',
        '--remount-ro', '/', '--setenv', 'HOME', '/nonexistent', '--setenv', 'XDG_CACHE_HOME', '/tmp',
        '--setenv', 'TMPDIR', '/tmp', '--setenv', 'LANG', 'C.UTF-8', '--chdir', '/tmp',
        '--info-fd', str(info.fileno()), '/usr/bin/python3', '-I', '-B', '-u', '-c', source,
    ]


class PreviewTests(unittest.TestCase):
    def assert_reaped(self, pid, grace=0.25):
        child = Path('/proc', str(pid))
        # The sandbox supervisor can return just before the kernel removes its child.
        deadline = time.monotonic() + grace
        while child.exists() and time.monotonic() < deadline:
            time.sleep(0.005)
        self.assertFalse(child.exists(), f"sandbox child {child.name} was not reaped")

    def call(self, data, *, trace=False):
        self.assertEqual(TMP, (ROOT / 'tmp').resolve())
        with tempfile.TemporaryDirectory(prefix='pdf-preview-sandbox.', dir=TMP) as directory:
            source = SOURCE
            if trace:
                source = SOURCE.replace(
                    '                resource_limits()\n',
                    '                resource_limits()\n'
                    '                import resource\n'
                    "                for name in ('user','mnt','net','pid'):\n"
                    "                    print(name, os.readlink('/proc/self/ns/' + name), file=sys.stderr)\n"
                    '                print(f"fsize {resource.getrlimit(resource.RLIMIT_FSIZE)}", file=sys.stderr)\n',
                )
            with (Path(directory) / 'info.json').open('w+b') as info:
                command = ['/usr/bin/timeout', '--kill-after=1s', '8.5s', *sandbox_command(info, source)]
                process = subprocess.run(command, input=data, capture_output=True, pass_fds=(info.fileno(),),
                                         timeout=10, env={'TMPDIR': str(TMP)})
                self.assertEqual(process.returncode, 0, process.stderr.decode(errors='replace'))
                info.seek(0)
                sandbox = json.load(info)
                self.assert_reaped(sandbox['child-pid'])
            if trace:
                host = {name: os.readlink('/proc/self/ns/' + name) for name in ('user', 'mnt', 'net', 'pid')}
                inside = dict(line.split(' ', 1) for line in process.stderr.decode().splitlines()[:5])
                self.assertEqual(inside.pop('fsize'), '(0, 0)')
                for name, value in host.items():
                    self.assertNotEqual(value, inside[name])
                record = {
                    'command': [*command[:-1], '<worker source supplied by -c>'],
                    'worker_sha256': hashlib.sha256(SOURCE.encode()).hexdigest(),
                    'host_namespaces': host,
                    'sandbox_namespaces': inside,
                    'sandbox_info': sandbox,
                    'stdin_bytes': len(data),
                    'request_header_limit': worker.REQUEST_FRAME,
                    'raw_pdf_byte_limit': worker.LIMITS['input_bytes'],
                    'rlimit_fsize': [0, 0],
                    'exit': process.returncode,
                    'child_reaped': True,
                }
                TRACE_PATH.write_text(json.dumps(record, indent=2) + '\n')
        self.assertLessEqual(len(process.stdout), worker.REQUEST_FRAME + worker.REPLY_FRAME)
        return [json.loads(line) for line in process.stdout.splitlines()]

    def assert_refused(self, data, code):
        result = self.call(data)[-1]
        self.assertEqual(result['error'], {'code': -32000, 'message': 'PDF preview refused', 'data': {'code': code}})

    def assert_png(self, source, page=1, trace=False):
        replies = self.call(render_wire(source, page), trace=trace)
        self.assertEqual(len(replies), 2)
        hello = replies[0]['result']
        self.assertEqual(set(hello), {'protocol_version', 'name', 'renderer', 'renderer_version', 'limits', 'os_sandbox'})
        self.assertEqual(hello['protocol_version'], 1)
        self.assertEqual(hello['name'], 'pdf-preview')
        self.assertEqual(hello['renderer'], 'poppler-glib')
        self.assertRegex(hello['renderer_version'], r'^\d+\.\d+\.\d+$')
        self.assertEqual(hello['limits'], worker.LIMITS)
        self.assertIs(hello['os_sandbox'], False)
        result = replies[1]['result']
        self.assertEqual(set(result), {'source_sha256', 'page', 'pages', 'width', 'height', 'sha256', 'bytes', 'data'})
        self.assertEqual(result['source_sha256'], hashlib.sha256(source).hexdigest())
        self.assertEqual(result['page'], page)
        data = base64.b64decode(result['data'], validate=True)
        self.assertEqual(result['sha256'], hashlib.sha256(data).hexdigest())
        self.assertEqual(result['bytes'], len(data))
        self.assertLessEqual(result['bytes'], worker.LIMITS['png_bytes'])
        self.assertEqual(data[:8], b'\x89PNG\r\n\x1a\n')
        self.assertEqual(struct.unpack('>II', data[16:24]), (result['width'], result['height']))
        surface = cairo.ImageSurface.create_from_png(io.BytesIO(data))
        self.assertEqual((surface.get_width(), surface.get_height()), (result['width'], result['height']))
        return result, surface

    def test_legal_fixture_renders_with_zero_file_write_limit_and_namespaces(self):
        result, _ = self.assert_png(SAMPLE.read_bytes(), trace=True)
        self.assertEqual((result['pages'], result['width'], result['height']), (2, 600, 800))

    def test_raw_pdf_at_eight_mib_is_not_subject_to_json_frame_limit(self):
        limit = worker.LIMITS['input_bytes']
        padding = limit - len(pdf([b''])) - 16
        source = pdf([b''], padding=padding)
        source = pdf([b''], padding=padding + limit - len(source))
        self.assertEqual(len(source), limit)
        result, _ = self.assert_png(source)
        self.assertEqual(result['pages'], 1)

    def test_killing_bwrap_reaps_worker_waiting_for_stdin(self):
        with tempfile.TemporaryFile(dir=TMP) as info:
            with subprocess.Popen(sandbox_command(info, SOURCE), stdin=subprocess.PIPE,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  pass_fds=(info.fileno(),), env={'TMPDIR': str(TMP)}) as process:
                try:
                    deadline = time.monotonic() + 2
                    while True:
                        try:
                            sandbox = json.loads(os.pread(info.fileno(), 4096, 0))
                            break
                        except ValueError:
                            self.assertIsNone(process.poll())
                            self.assertLess(time.monotonic(), deadline)
                            time.sleep(0.005)
                    self.assertTrue(Path('/proc', str(sandbox['child-pid'])).exists())
                finally:
                    process.kill()
                    self.assertEqual(process.wait(timeout=2), -9)
        self.assert_reaped(sandbox['child-pid'], grace=1)

    def test_two_pages_differ_in_color_and_visible_ink(self):
        source = pdf([
            b'1 0 0 rg 0 0 300 400 re f 1 1 1 rg BT /F1 24 Tf 40 250 Td (FIRST) Tj ET',
            b'0 0 1 rg 0 0 300 400 re f 1 1 1 rg BT /F1 24 Tf 40 250 Td (SECOND) Tj ET',
        ])
        rendered = []
        for page, color in [(1, 0xFF0000), (2, 0x0000FF)]:
            result, surface = self.assert_png(source, page)
            data = bytes(surface.get_data())
            self.assertEqual(int.from_bytes(data[:4], sys.byteorder) & 0xFFFFFF, color)
            self.assertIn(b'\xff\xff\xff', data)
            rendered.append(result['sha256'])
        self.assertNotEqual(*rendered)

    def test_large_page_is_scaled_to_edge_and_pixel_caps(self):
        result, _ = self.assert_png(pdf([b''], 1000, 500))
        self.assertEqual((result['width'], result['height']), (1600, 800))
        result, _ = self.assert_png(pdf([b''], 1000, 1000))
        self.assertLessEqual(result['width'] * result['height'], worker.LIMITS['pixels'])
        self.assertEqual(result['width'], result['height'])

    def test_closed_params_and_source_validation(self):
        source = SAMPLE.read_bytes()
        for field in [{'path': 'sample.pdf'}, {'url': 'https://example.invalid'}, {'password': 'fixture'},
                      {'page': True}, {'page': 0}, {'page': 1.0}, {'page': 1001}, {'data': '==='},
                      {'sha256': 'A' * 64}, {'bytes': None}, {'bytes': True}, {'bytes': 0}]:
            self.assert_refused(render_wire(source, **field), 'invalid_params')
        self.assert_refused(render_wire(source, sha256='0' * 64), 'source_mismatch')
        self.assert_refused(render_wire(b'not a PDF'), 'invalid_pdf')
        self.assert_refused(render_wire(b'%PDF-1.4\ntruncated'), 'invalid_pdf')
        self.assert_refused(render_wire(source, page=3), 'page_out_of_range')
        self.assert_refused(render_wire(source, bytes=len(source) + 1), 'source_length_mismatch')
        self.assert_refused(render_wire(source) + b'\n', 'source_length_mismatch')

    def test_init_and_frame_validation(self):
        self.assert_refused(wire(request(1, 'initialize', {'protocol_version': 2})), 'unsupported_protocol')
        self.assert_refused(wire(request(1, 'initialize', {'protocol_version': True})), 'unsupported_protocol')
        self.assert_refused(wire(request(1, 'pdf.render', {})), 'initialize_required')
        self.assert_refused(wire(HELLO, request(2, 'initialize', {})), 'unsupported_operation')
        self.assert_refused(b'{"jsonrpc":"2.0","id":1,"id":1,"method":"initialize","params":{}}\n', 'invalid_request')
        self.assert_refused(wire(HELLO).rstrip(b'\n'), 'invalid_request')
        self.assert_refused(wire(HELLO) + b'\xff\n', 'invalid_request')
        self.assert_refused(b' ' * worker.REQUEST_FRAME + b'\n', 'frame_limit')
        self.assert_refused(wire(HELLO) + b' ' * worker.REQUEST_FRAME + b'\n', 'frame_limit')
        source = SAMPLE.read_bytes()
        self.assert_refused(render_wire(source) + wire(request(3, 'pdf.render', {})), 'source_length_mismatch')

    def test_source_page_and_png_limits(self):
        self.assert_refused(render_wire(b'x', bytes=worker.LIMITS['input_bytes'] + 1), 'input_limit')
        self.assert_refused(render_wire(pdf([b''] * 1001)), 'page_limit')
        noisy = random.Random(5).randbytes(800 * 800 * 3)
        source = pdf([b'q 400 0 0 400 0 0 cm /Im Do Q'], 400, 400, noisy)
        self.assert_refused(render_wire(source), 'png_output_limit')

    def test_native_dependency_and_renderer_failure_are_diagnostic(self):
        with mock.patch.dict(sys.modules, {'gi': None}):
            with self.assertRaisesRegex(worker.Refused, '^renderer_unavailable$'):
                worker.load_renderer()
        data = render_wire(SAMPLE.read_bytes())
        output = io.BytesIO()
        with (mock.patch.object(sys, 'stdin', io.TextIOWrapper(io.BytesIO(data))),
              mock.patch.object(worker, 'resource_limits'),
              mock.patch.object(worker, 'load_renderer', return_value=(None, None, None, '23.12.0')),
              mock.patch.object(worker, 'render', side_effect=RuntimeError('private fixture detail'))):
            worker.serve(output)
        self.assertNotIn(b'private fixture detail', output.getvalue())
        error = json.loads(output.getvalue().splitlines()[-1])
        self.assertEqual(error['error']['data']['code'], 'renderer_failed')


if __name__ == '__main__':
    unittest.main()
