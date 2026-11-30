"""Opt-in converter tests using a verified bundle and fixed local fixtures."""
from hashlib import sha256
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import tempfile
import time
import unittest
from unittest import mock
from xml.etree import ElementTree

SCRIPT = Path(__file__).resolve().with_name('run.py')
SPEC = importlib.util.spec_from_file_location('office_preview_worker', SCRIPT)
worker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(worker)
SOURCE = SCRIPT.read_text(encoding='utf-8')
ROOT = next(path for path in SCRIPT.parents if (path / 'Cargo.toml').is_file())
TMP = Path(os.environ['TMPDIR']).resolve() if 'TMPDIR' in os.environ else (ROOT / 'tmp').resolve()
BUNDLE = Path(os.environ['PA_OFFICE_PREVIEW_BUNDLE']).resolve() if 'PA_OFFICE_PREVIEW_BUNDLE' in os.environ else None
FIXTURES = Path(os.environ['PA_OFFICE_PREVIEW_FIXTURES']).resolve() if 'PA_OFFICE_PREVIEW_FIXTURES' in os.environ else None


def request(ordinal, method, params):
    return {'jsonrpc': '2.0', 'id': ordinal, 'method': method, 'params': params}


def encode(value):
    return json.dumps(value, separators=(',', ':')).encode() + b'\n'


HELLO = encode(request(1, 'initialize', {'protocol_version': 1}))


def convert_request(fmt, raw, **overrides):
    return encode(request(2, 'office.convert', {
        'format': fmt, 'sha256': sha256(raw).hexdigest(), 'bytes': len(raw), **overrides,
    })) + raw


def command(source, info):
    return [
        '/usr/bin/bwrap',
        '--die-with-parent', '--new-session', '--unshare-all', '--unshare-user',
        '--unshare-net', '--unshare-pid', '--disable-userns', '--cap-drop', 'ALL',
        '--clearenv', '--ro-bind', '/usr', '/usr', '--proc', '/proc', '--dev', '/dev',
        '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib', '/lib', '--symlink', 'usr/lib64', '/lib64',
        '--ro-bind', '/etc/fonts', '/etc/fonts', '--ro-bind', '/etc/ld.so.cache', '/etc/ld.so.cache',
        '--ro-bind', str(BUNDLE), '/opt/office', '--size', '100663296', '--tmpfs', '/work',
        '--symlink', 'work', '/scratch',
        '--symlink', 'work', '/tmp', '--remount-ro', '/', '--setenv', 'HOME', '/nonexistent',
        '--setenv', 'TMPDIR', '/work', '--chdir', '/work', '--info-fd', str(info.fileno()),
        '/usr/bin/python3', '-I', '-B', '-u', '-c', source,
    ]


class OfficePreviewTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if BUNDLE is None or FIXTURES is None:
            raise RuntimeError('PA_OFFICE_PREVIEW_BUNDLE and PA_OFFICE_PREVIEW_FIXTURES must be set')
        if TMP != ROOT / 'tmp' or not BUNDLE.is_relative_to(TMP) or not FIXTURES.is_relative_to(TMP):
            raise RuntimeError('all test inputs and temporary files must be under repo/tmp')

    def assert_reaped(self, pid):
        proc = Path('/proc', str(pid))
        deadline = time.monotonic() + 1
        while proc.exists() and time.monotonic() < deadline:
            time.sleep(0.005)
        self.assertFalse(proc.exists(), f'sandbox child {pid} was not reaped')

    def call(self, data, *, trace=False, source=SOURCE):
        if trace:
            source = source.replace(
                '        limits()\n',
                '        limits()\n'
                "        assert 1 <= len(os.sched_getaffinity(0)) <= 2\n"
                "        for ns in ('user', 'mnt', 'net', 'pid'):\n"
                "            print(ns, os.readlink('/proc/self/ns/' + ns), file=sys.stderr)\n",
            )
        with tempfile.TemporaryFile(dir=TMP) as info:
            argv = ['/usr/bin/timeout', '--kill-after=1s', '19s', *command(source, info)]
            result = subprocess.run(argv, input=data, capture_output=True, timeout=21,
                                    env={'TMPDIR': str(TMP)}, pass_fds=(info.fileno(),))
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
            info.seek(0)
            sandbox = json.load(info)
            self.assert_reaped(sandbox['child-pid'])
        if trace:
            host = {ns: os.readlink('/proc/self/ns/' + ns) for ns in ('user', 'mnt', 'net', 'pid')}
            inside = dict(line.split(' ', 1) for line in result.stderr.decode().splitlines()[:4])
            self.assertEqual(set(inside), set(host))
            self.assertTrue(all(inside[ns] != host[ns] for ns in host))
            print('OFFICE_WORKER_SANDBOX ' + json.dumps({
                'command': [*argv[:-1], '<worker source supplied by -c>'],
                'worker_sha256': sha256(SOURCE.encode()).hexdigest(), 'host_namespaces': host,
                'worker_namespaces': inside, 'sandbox_info': sandbox, 'stdin_bytes': len(data),
                'child_reaped': True,
            }, separators=(',', ':')), flush=True)
        self.assertLessEqual(len(result.stdout), 2 * worker.HEADER + worker.PDF_BYTES)
        return io.BytesIO(result.stdout)

    def hello(self, stream):
        value = json.loads(stream.readline())
        self.assertEqual(value['jsonrpc'], '2.0')
        self.assertEqual(value['id'], 1)
        result = value['result']
        self.assertRegex(result['converter_version'], r'^[0-9]+(?:\.[0-9]+){2,3}$')
        self.assertEqual(result, {
            'protocol_version': 1, 'name': 'office-preview', 'converter': 'libreoffice',
            'converter_version': result['converter_version'],
            'limits': {'input_bytes': 8388608, 'pdf_bytes': 8388608},
            'os_sandbox': False,
        })

    def assert_refused(self, data, code, hello=True, source=SOURCE):
        stream = self.call(data, source=source)
        if hello:
            self.hello(stream)
        value = json.loads(stream.readline())
        self.assertEqual(value['error'], {'code': -32000, 'message': 'Office preview refused', 'data': {'code': code}})
        self.assertEqual(stream.read(), b'')

    def test_originals_and_edited_copies_convert_and_strictly_read_back(self):
        from pypdf import PdfReader, apply_configuration
        expected = {
            'docx': (1, 'First paragraph', 'Edited Writer fixture'),
            'xlsx': (2, 'hello', 'Edited Calc'),
            'pptx': (2, 'First slide', 'Edited Impress fixture'),
        }
        for fmt, (pages, original, edited) in expected.items():
            for sample, marker in [('original', original), ('edited', edited)]:
                with self.subTest(format=fmt, sample=sample):
                    path = FIXTURES / (sample + '.' + fmt)
                    raw = path.read_bytes()
                    result = self.call(HELLO + convert_request(fmt, raw),
                                       trace=(fmt == 'docx' and sample == 'original'))
                    self.hello(result)
                    metadata = json.loads(result.readline())['result']
                    pdf = result.read()
                    self.assertEqual(metadata, {
                        'source_format': fmt, 'source_sha256': sha256(raw).hexdigest(),
                        'pdf_bytes': len(pdf), 'pdf_sha256': sha256(pdf).hexdigest(),
                    })
                    self.assertEqual(path.read_bytes(), raw)
                    with apply_configuration(jbig2dec_binary=None, disable_legacy_handling=True):
                        document = PdfReader(io.BytesIO(pdf), strict=True)
                        self.assertEqual(len(document.pages), pages)
                        self.assertIn(marker, '\n'.join(page.extract_text() for page in document.pages))

    def test_closed_headers_raw_length_eof_and_hash(self):
        raw = (FIXTURES / 'original.docx').read_bytes()
        for field in [{'path': 'sample.docx'}, {'url': 'https://example.invalid'}, {'password': 'x'},
                      {'bytes': True}, {'format': 'pdf'}, {'sha256': 'A' * 64}]:
            self.assert_refused(HELLO + convert_request('docx', raw, **field), 'invalid_params')
        self.assert_refused(HELLO + convert_request('docx', raw, bytes=len(raw) + 1), 'source_length_mismatch')
        self.assert_refused(HELLO + convert_request('docx', raw) + b'\n', 'source_length_mismatch')
        self.assert_refused(HELLO + convert_request('docx', raw, sha256='0' * 64), 'source_mismatch')
        self.assert_refused(HELLO + convert_request('docx', raw, bytes=worker.INPUT_BYTES + 1), 'input_limit')
        self.assert_refused(HELLO + convert_request('xlsx', raw), 'invalid_office')

    def test_frame_bounds_and_pinned_converter(self):
        self.assert_refused(b' ' * worker.HEADER + b'\n', 'frame_limit', hello=False)
        self.assert_refused(HELLO + b' ' * worker.HEADER + b'\n', 'frame_limit')
        self.assert_refused(
            HELLO,
            'converter_version_mismatch',
            hello=False,
            source=SOURCE.replace(
                "run_converter(work, ['--version'], log, deadline, 'converter_unavailable')",
                "log.write_bytes(b'LibreOffice bad-version\\n')",
            ),
        )

    def test_output_limit_refuses_before_returning_a_pdf(self):
        raw = (FIXTURES / 'original.docx').read_bytes()
        with tempfile.TemporaryDirectory(dir=TMP) as directory:
            work = Path(directory)
            worker.configure(work)

            def oversized(*_):
                (work / 'out/source.pdf').write_bytes(b'%PDF-1.4\n%%EOF')

            params = {'format': 'docx', 'bytes': len(raw), 'sha256': sha256(raw).hexdigest()}
            with (mock.patch.object(worker, 'PDF_BYTES', 5),
                  mock.patch.object(worker, 'run_converter', side_effect=oversized)):
                with self.assertRaisesRegex(worker.Refused, '^pdf_limit$'):
                    worker.convert(params, io.BytesIO(raw), work, time.monotonic() + 2)

    def test_profile_sets_security_and_recovery_controls(self):
        with tempfile.TemporaryDirectory(dir=TMP) as directory:
            path = Path(directory)
            worker.configure(path)
            xml = ElementTree.parse(path / 'profile/user/registrymodifications.xcu')
            prefix = '{' + worker.REGISTRY_NS + '}'
            settings = {(item.get(prefix + 'path'), prop.get(prefix + 'name')): prop.findtext('value')
                        for item in xml.getroot() for prop in item}
            self.assertEqual(settings['/org.openoffice.Office.Common/Security/Scripting', 'DisableMacrosExecution'], 'true')
            self.assertEqual(settings['/org.openoffice.Office.Writer/Content/Update', 'Link'], '0')
            self.assertEqual(settings['/org.openoffice.Office.Calc/Content/Update', 'Link'], '1')
            self.assertEqual(settings['/org.openoffice.Office.Recovery/RecoveryInfo', 'Enabled'], 'false')

    def test_conversion_timeout_kills_stopped_converter_and_returns_no_pdf(self):
        raw = (FIXTURES / 'original.docx').read_bytes()
        source = SOURCE.replace('DEADLINE_SECONDS = 20', 'DEADLINE_SECONDS = 2')
        source = source.replace('        with child:\n',
                                "        if failure == 'conversion_failed':\n"
                                "            os.killpg(child.pid, signal.SIGSTOP)\n"
                                '        with child:\n')
        self.assert_refused(HELLO + convert_request('docx', raw), 'conversion_timeout', source=source)

    def test_killing_outer_sandbox_reaps_an_active_conversion(self):
        raw = (FIXTURES / 'original.docx').read_bytes()
        source = SOURCE.replace('        with child:\n',
                                "        if failure == 'conversion_failed':\n"
                                "            os.killpg(child.pid, signal.SIGSTOP)\n"
                                "            print('converter-active', file=sys.stderr, flush=True)\n"
                                '        with child:\n')
        with tempfile.TemporaryFile(dir=TMP) as info:
            with subprocess.Popen(command(source, info), stdin=subprocess.PIPE,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                  pass_fds=(info.fileno(),), env={'TMPDIR': str(TMP)}) as child:
                try:
                    child.stdin.write(HELLO + convert_request('docx', raw))
                    child.stdin.close()
                    with selectors.DefaultSelector() as events:
                        events.register(child.stderr, selectors.EVENT_READ)
                        self.assertTrue(events.select(timeout=3))
                        self.assertEqual(child.stderr.readline(), b'converter-active\n')
                    info.seek(0)
                    sandbox = json.load(info)
                    self.assertTrue(Path('/proc', str(sandbox['child-pid'])).exists())
                finally:
                    child.kill()
                    self.assertEqual(child.wait(timeout=2), -9)
            self.assert_reaped(sandbox['child-pid'])


class OfficePreviewUnitTests(unittest.TestCase):
    """Stdlib-only tests for dynamic LibreOffice version parsing."""

    def test_initialize_parses_dynamic_libreoffice_version_and_rejects_malformed(self):
        with tempfile.TemporaryDirectory(dir=TMP) as directory:
            for output, expected in [
                (b'LibreOffice 26.8.2.2 9dea406ab7695df6325b11b0e19fdca8db4b7276\n', '26.8.2.2'),
                (b'LibreOffice 27.1.0 0123456789ABCDEF\n', '27.1.0'),
                (b'LibreOffice 26.8.3.1 abcdef1\r\n', '26.8.3.1'),
            ]:
                with self.subTest(expected=expected):
                    work = Path(directory) / ('ok_' + expected.replace('.', '_'))
                    work.mkdir()

                    def fake_run(_work, _args, log, _deadline, _failure, payload=output):
                        log.write_bytes(payload)

                    with mock.patch.object(worker, 'run_converter', side_effect=fake_run):
                        hello = worker.initialize(work, time.monotonic() + 2)
                    self.assertEqual(hello['converter_version'], expected)
                    self.assertEqual(hello['converter'], 'libreoffice')

            for bad in [
                b'',
                b'LibreOffice 26.8 abcdef1\n',
                b'LibreOffice 26.8.2.2.1 abcdef1\n',
                b'LibreOffice 26.8.2.2 123456\n',
                b'LibreOffice 26.8.2.2 ' + b'a' * 65 + b'\n',
                b'LibreOffice 26.8.2.2 nothex!\n',
                b'OpenOffice 26.8.2.2 abcdef1\n',
                b'LibreOffice 26.8.2.2 abcdef1\nextra line\n',
                b'LibreOffice 26.8.2.2 ' + b'a' * 250 + b'\n',
            ]:
                with self.subTest(bad=bad[:40]):
                    with self.assertRaisesRegex(worker.Refused, '^converter_version_mismatch$'):
                        worker.parse_version_output(bad)


if __name__ == '__main__':
    unittest.main(verbosity=2)
