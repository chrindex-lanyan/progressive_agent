import base64
import json
import os
from pathlib import Path
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from uuid import UUID

import browser_smoke as base
from browser_smoke import Failure
from browser_smoke_document_uploads import (
    FORMATS, HOLD, MIXED, OTHER, asset, document_upload_reply, png_bytes,
    require_document_pages, require_download_baseline, upload_jpeg,
)


class DocumentBrowserFixtureTests(unittest.TestCase):
    def fixture(self):
        return SimpleNamespace(lock=threading.Lock(), document_expected={
            fmt:asset(fmt.encode()) for fmt in FORMATS
        }, document_verified=[])

    def body(self, text, *, images=(), results=()):
        attached = 'document_id' in text
        schema = {'properties':{'document_id':{'type':'string'}} if attached else {'path':{'type':'string'}}}
        messages = [{'role':'user','content':text}]
        if images:
            messages[0]['content'] = [{'type':'text','text':text}, *[
                {'type':'image_url','image_url':{'url':f'data:{mime};base64,{base64.b64encode(raw).decode()}'}}
                for mime, raw in images]]
        messages.extend({'role':'tool','tool_call_id':label,'content':json.dumps(result)} for label,result in results)
        return {'tools':[{'function':{'name':'document_inspect','parameters':schema}}], 'messages':messages}

    def attachment_text(self, message, formats):
        return message+'\n'+'\n'.join(f'- document_id={UUID(int=index)} format={fmt}'
                                     for index,fmt in enumerate(formats,1))

    def test_provider_fixture_requires_order_and_never_accepts_inlined_documents(self):
        fixture = self.fixture()
        held = document_upload_reply(fixture,1,self.body(HOLD))
        self.assertEqual(held[1]['tool_calls'][0]['function']['name'],'command_execute')
        interrupted = {'status': 'interrupted', 'effect': 'none', 'artifacts': [],
                       'result': {'code': 'approval_denied', 'not_executed': True}}
        denied = self.body(HOLD, results=[('hold-document-fixture', interrupted)])
        self.assertEqual(document_upload_reply(fixture, 2, denied)[1]['content'], 'DOCUMENT HOLD DENIED')
        for bad in (
            {**interrupted, 'status': 'denied'},
            {**interrupted, 'effect': 'unknown'},
            {**interrupted, 'artifacts': [{}]},
            {**interrupted, 'result': {'code': 'timeout', 'not_executed': True}},
            {**interrupted, 'result': {'code': 'approval_denied'}},
            {**interrupted, 'result': {'code': 'approval_denied', 'not_executed': 1}},
            {**interrupted, 'extra': True},
        ):
            with self.subTest(bad=bad), self.assertRaises(Failure):
                document_upload_reply(fixture, 2, self.body(HOLD, results=[('hold-document-fixture', bad)]))
        mixed_images = (('image/png', png_bytes()), ('image/jpeg', upload_jpeg()))
        for pair,ordinal,message,images in [
            (FORMATS[:2],3,MIXED,mixed_images), (FORMATS[2:],5,OTHER,()),
        ]:
            text = self.attachment_text(message,pair)
            payload = self.body(text,images=images)
            calls = document_upload_reply(fixture,ordinal,payload)[1]['tool_calls']
            args = [json.loads(call['function']['arguments']) for call in calls]
            self.assertEqual([arg['format'] for arg in args],list(pair))
            results = [('read-upload-'+arg['format'],{'status':'completed','effect':'none','result':{'source':{
                'document_id':arg['document_id'],**fixture.document_expected[arg['format']]
            }}}) for arg in args]
            self.assertEqual(document_upload_reply(fixture,ordinal+1,self.body(text,images=images,results=results))[2],'stop')
            for bad in [
                self.body(self.attachment_text(message,reversed(pair)),images=images),
                self.body(text,images=(*images,('image/png', b'not an expected inline image'))),
                self.body(text+'\n'+fixture.document_expected[pair[0]]['sha256'],images=images),
            ] + ([
                self.body(text, images=tuple(reversed(mixed_images))),
                self.body(text, images=(mixed_images[0], ('image/png', upload_jpeg()))),
                self.body(text, images=(mixed_images[0], ('image/jpeg', b'changed JPEG bytes'))),
            ] if images else []):
                with self.assertRaises(Failure):
                    document_upload_reply(fixture,ordinal,bad)
        self.assertEqual([row['format'] for row in fixture.document_verified],list(FORMATS))

    def test_strict_full_mode_enables_document_python_without_artifact_timeouts(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            python=root/'tmp'/'fixture-python'
            python.parent.mkdir()
            with patch.object(base,'ROOT',root), patch.dict(os.environ,{
                'PA_SMOKE_EXPECT_DOCUMENT_UPLOADS':'1', 'PA_SMOKE_DOCUMENT_UPLOADS':'0',
                'PA_SMOKE_ARTIFACTS':'0', 'PA_DOCUMENT_TEST_PYTHON':str(python),
            }):
                config=base.write_config(root,root/'core',41234,root/'webui').read_text()
            self.assertIn('document_python = '+json.dumps(str(python)),config)
            self.assertIn('timeout_ms = 300\n',config)
            self.assertNotIn('preview_bytes = 70000',config)


class DocumentOriginalDownloadTests(unittest.TestCase):
    reference = {'sha256': 'a' * 64, 'bytes': 49_159}

    def pages(self):
        def reply(index, start, length, eof):
            return {'rpc_index': index, 'method': 'session.asset', 'http': 200, 'error': None,
                    'params': {'session_id': 'selected', 'reference': self.reference,
                               'offset': start, 'limit': 49_152},
                    'result': {'bytes': self.reference['bytes'], 'decoded_bytes': length,
                               'next_offset': start + length, 'eof': eof}}
        return [reply(8, 0, 49_152, False), reply(11, 49_152, 7, True)]

    def check_pages(self, pages, prepare=8, ready=12):
        return require_document_pages(pages, prepare, ready, session_id='selected',
                                      reference=self.reference, label='pdf')

    def test_new_prepare_reads_each_contiguous_page_before_link(self):
        self.assertEqual(self.check_pages(self.pages()), [49_152, 7])

    def test_preexisting_late_or_duplicate_replies_do_not_count(self):
        first, second = self.pages()
        for changes in (
            ([first, second], 9, 12), ([first, second], 8, 11), ([first, first, second], 8, 12),
            ([], 8, 12),
        ):
            with self.subTest(changes=changes), self.assertRaises(Failure):
                self.check_pages(*changes)

    def test_wrong_session_asset_export_and_preview_are_not_original_pages(self):
        first, second = self.pages()
        for changes in ({'session_id': 'another'}, {'reference': {**self.reference, 'sha256': 'b' * 64}},
                        {'reference': {**self.reference, 'bytes': 15}}, {'export_id': 'archive'}):
            with self.subTest(changes=changes), self.assertRaises(Failure):
                self.check_pages([{**first, 'params': {**first['params'], **changes}}, second])
        with self.assertRaises(Failure):
            self.check_pages([{**first, 'method': 'session.input.documents.preview'}, second])

    def test_failure_incomplete_or_bad_decoded_length_cannot_prepare(self):
        first, second = self.pages()
        for changes in ({'http': 403}, {'error': {'code': -32602}}, {'result': None},
                        {'result': {**second['result'], 'decoded_bytes': None}},
                        {'result': {**second['result'], 'decoded_bytes': 6}},
                        {'result': {**second['result'], 'eof': False}}):
            with self.subTest(changes=changes), self.assertRaises(Failure):
                self.check_pages([first, {**second, **changes}])
        with self.assertRaises(Failure):
            self.check_pages([first])

    def test_earlier_identical_file_and_partial_download_are_not_fresh(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            previous = 'document-already-verified.docx'
            (directory / previous).write_bytes(b'known first original')
            require_download_baseline(directory, {previous})
            filename = 'document-next-original.pdf'
            (directory / (filename + '.part')).write_bytes(b'early bytes')
            with self.assertRaisesRegex(Failure, 'before the native save click'):
                require_download_baseline(directory, {previous})
            (directory / (filename + '.part')).rename(directory / filename)
            with self.assertRaisesRegex(Failure, 'before the native save click'):
                require_download_baseline(directory, {previous})


if __name__ == '__main__':
    unittest.main()
