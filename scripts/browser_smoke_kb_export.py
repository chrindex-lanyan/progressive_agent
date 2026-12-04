"""Explicit workspace KB export and download in the default isolated browser journey."""

import hashlib
import json
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


_EXPORT_WARNING = ('导出当前 workspace 知识库的敏感原文归档？归档是临时的，不是完整备份，'
                   '过期或 Core 重启后失效；本页不会自动上传、自动重试或自动下载。继续？')


def _confirm_export(ui: Any, *, accept: bool) -> int:
    return ui.click_with_native_confirmation('#settings-kb-export-start', accept=accept, expected_text=_EXPORT_WARNING)


def _export_calls(ui: Any, cursor: int) -> list[dict[str, Any]]:
    return ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(x=>x.method==='kb.export');",
                 cursor)


def _read_export_start(ui: Any, cursor: int) -> dict[str, Any]:
    def completed():
        calls = _export_calls(ui, cursor)
        base.require(len(calls) <= 1, 'KB export confirmation sent multiple starts')
        if calls and (calls[0].get('http') is not None or calls[0].get('transportError')):
            return calls[0]
        return None

    receipt = base.wait_for('KB export start response', completed)
    params, result = receipt.get('params'), receipt.get('result')
    base.require(receipt.get('http') == 200 and not (receipt.get('error') or receipt.get('transportError'))
                 and isinstance(params, dict) and isinstance(result, dict)
                 and params.get('confirm') is True and params.get('scope') == result.get('scope') == 'workspace'
                 and isinstance(result.get('export_id'), str) and bool(result['export_id'])
                 and isinstance(result.get('operation_id'), str) and bool(result['operation_id'])
                 and params.get('operation_id') == result['operation_id'],
                 'KB export start did not return a fresh scoped receipt')
    return result


def _asset_pages(ui: Any) -> list[dict[str, Any]]:
    return ui.js("""return window.smokeObservations.rpc.flatMap((call,index)=>
        call.method==='kb.export.asset'?[{...call,rpc_index:index}]:[]);""")


def _verify_asset_pages(pages: list[dict[str, Any]], cursor: int, export_id: str,
                        archive_bytes: int, archive_sha256: str) -> list[int]:
    base.require(bool(pages), 'KB export download has no asset request')
    reference = {'sha256': archive_sha256, 'bytes': archive_bytes}
    offset, last_index = 0, cursor - 1
    lengths = []
    for page in pages:
        index, params, result = page.get('rpc_index'), page.get('params'), page.get('result')
        base.require(type(index) is int and index > last_index,
                     'KB export asset request preceded the trusted download click or was out of order')
        base.require(page.get('http') == 200 and not (page.get('error') or page.get('transportError'))
                     and isinstance(params, dict) and isinstance(result, dict)
                     and params.get('scope') == 'workspace' and params.get('export_id') == export_id
                     and params.get('reference') == reference,
                     'KB export asset request lacks a successful receipt for the confirmed archive')
        size, limit, end = result.get('decoded_bytes'), params.get('limit'), result.get('next_offset')
        base.require(type(limit) is int and 1 <= limit <= 65_536
                     and type(size) is int and 0 < size <= limit
                     and type(params.get('offset')) is int and params['offset'] == offset
                     and type(result.get('bytes')) is int and result['bytes'] == archive_bytes
                     and type(end) is int and end == offset + size and end <= archive_bytes
                     and result.get('eof') is (end == archive_bytes),
                     'KB export asset pages are not a contiguous bounded download with final EOF')
        lengths.append(size)
        offset, last_index = end, index
    base.require(offset == archive_bytes, 'KB export asset pages do not cover the archive')
    return lengths


def exercise_kb_export(ui: Any, workspace: Path, downloads: Path, output: Path, report: dict[str, Any]) -> None:
    base.wait_for('KB export details available', lambda: ui.js(
        "const d=document.querySelector('#settings-kb-export-details');return !!d&&!d.hidden;"))
    ui.js("const d=document.querySelector('#settings-kb-export-details');d.open=true;"
          "d.scrollIntoView({block:'center'});return true;")
    base.wait_for('KB export options button visible', lambda: ui.js(
        "const b=document.querySelector('#settings-kb-export-options');"
        "return !!b&&!b.disabled&&b.getClientRects().length>0;"))
    ui.click('#settings-kb-export-options')
    base.wait_for('KB export options response', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.export.options'&&x.result);"))
    ui.check('KB export options are temporary sensitive and not a full backup', """(() => {
          const r=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export.options'&&x.result)?.result||{};
          return r.scope==='workspace'&&r.temporary===true&&r.not_full_backup===true&&r.sensitive===true
            &&Number.isSafeInteger(r.max_archive_bytes)&&r.max_archive_bytes>0
            &&Number.isSafeInteger(r.settings?.ttl_seconds)&&r.settings.ttl_seconds>0;
        })()""")

    export_dir = workspace / '.state' / 'exports'
    existing_archives, existing = set(export_dir.glob('*.zip')), set(downloads.glob('*.zip'))
    cancel_cursor = _confirm_export(ui, accept=False)
    base.wait_for('KB export confirmation cancelled', lambda: ui.js(
        "return (document.querySelector('#settings-kb-export-status')?.textContent||'').includes('已取消导出');"))
    base.require(_export_calls(ui, cancel_cursor) == [], 'cancelled KB export sent a start request')
    base.require(set(export_dir.glob('*.zip')) == existing_archives and set(downloads.glob('*.zip')) == existing,
                 'cancelled KB export produced a new ZIP')
    report['checks'].append('KB export cancelled confirmation sends zero RPC')

    first_result = _read_export_start(ui, _confirm_export(ui, accept=True))
    first_export_id, first_operation_id = first_result['export_id'], first_result['operation_id']

    def wait_kb_export_ready(export_id):
        def probe():
            latest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>"
                           "(x.method==='kb.export'||x.method==='kb.export.status')"
                           "&&x.result&&x.result.export_id===" + json.dumps(export_id) + ");")
            if isinstance(latest, dict) and latest.get('result', {}).get('state') == 'ready':
                return latest['result']
            ui.js("const b=document.querySelector('#settings-kb-export-refresh');"
                  "if(b&&!b.disabled)b.click();return true;")
            return None
        return base.wait_for('KB export ready ' + export_id, probe)

    first_ready = wait_kb_export_ready(first_export_id)
    archive_ref = first_ready.get('archive') or {}
    archive_bytes = archive_ref.get('bytes')
    archive_sha256 = archive_ref.get('sha256')
    base.require(first_ready.get('format') == 'kb-export-v1'
                 and isinstance(archive_bytes, int) and archive_bytes > 0
                 and isinstance(archive_sha256, str) and len(archive_sha256) == 64,
                 'KB export ready metadata invalid')
    server_archive = export_dir / (first_export_id + '.zip')
    base.require(server_archive.is_file(), 'KB export server artifact missing')
    base.require(server_archive.stat().st_mode & 0o777 == 0o600,
                 'KB export server artifact is not 0600')

    def new_downloads():
        return set(downloads.glob('*.zip')) - existing

    report['stage'] = 'KB export does not download before the explicit click'
    base.require(not _asset_pages(ui) and not new_downloads() and not list(downloads.glob('*.part')),
                 'KB export began downloading before the explicit click')
    download_cursor, _ = ui.click_with_rpc_cursor('#settings-kb-export-download')

    def completed_zip():
        paths = new_downloads()
        base.require(len(paths) <= 1, 'KB export click downloaded more than one ZIP')
        path = next(iter(paths), None)
        return path if path and not list(downloads.glob('*.part')) and base.zipfile.is_zipfile(path) else None

    downloaded = base.wait_for('KB export ZIP downloaded', completed_zip)
    report['stage'] = 'KB export click downloaded exactly the confirmed archive'
    pages = _asset_pages(ui)
    page_bytes = _verify_asset_pages(pages, download_cursor, first_export_id, archive_bytes, archive_sha256)
    raw = downloaded.read_bytes()
    base.require(len(raw) == archive_bytes and hashlib.sha256(raw).hexdigest() == archive_sha256,
                 'KB export browser size or digest mismatch')
    base.require(raw == server_archive.read_bytes(), 'KB export paged browser bytes differ from server artifact')
    with base.zipfile.ZipFile(downloaded) as bundle:
        names = set(bundle.namelist())
        required = {'manifest.json','categories.jsonl','tags.jsonl','items.jsonl',
                    'evidence.jsonl','relations.jsonl','revisions.jsonl','proposals.jsonl'}
        base.require(required <= names, 'KB export ZIP entries incomplete')
        manifest = json.loads(bundle.read('manifest.json'))
        base.require(manifest.get('format') == 'kb-export-v1'
                     and manifest.get('scope') == 'workspace'
                     and manifest.get('temporary') is True
                     and manifest.get('not_full_backup') is True
                     and manifest.get('sensitive') is True,
                     'KB export manifest boundary mismatch')
        records = {}
        for name in sorted(required - {'manifest.json'}):
            rows = [json.loads(line) for line in bundle.read(name).splitlines() if line.strip()]
            records[name] = rows
            base.require(manifest['counts'][name.removesuffix('.jsonl')] == len(rows),
                         'KB export manifest count mismatch: ' + name)
            base.require(manifest['files'][name]['sha256']
                         == hashlib.sha256(bundle.read(name)).hexdigest(),
                         'KB export entry digest mismatch: ' + name)
    items = records['items.jsonl']
    proposals = records['proposals.jsonl']
    base.require(any(row.get('title') == 'Smoke knowledge item external'
                     and row.get('status') == 'active' and row.get('scope') == 'workspace'
                     and row.get('created_by') for row in items),
                 'KB export active item or creator missing')
    statuses = {row.get('status') for row in proposals}
    base.require({'approved','rejected'} <= statuses
                 and statuses <= {'approved','rejected','pending_review'},
                 'KB export proposal review states incomplete')
    base.require(any(row.get('depth') and row.get('updated_at') for row in records['categories.jsonl']),
                 'KB export category metadata missing')
    base.require(any(isinstance(row.get('candidate'), dict) and row['candidate'].get('evidence')
                     for row in proposals), 'KB export candidate evidence missing')
    base.require(any(isinstance(row.get('candidate'), dict) and row['candidate'].get('relations')
                     for row in proposals), 'KB export candidate relations missing')
    base.require(bool(records['revisions.jsonl']) and bool(records['relations.jsonl']),
                 'KB export revisions or relations missing')
    report['checks'].append(report['stage'])

    ui.check('KB export ready offers an explicit new export', """(() => {
          const b=document.querySelector('#settings-kb-export-start');
          return !!b&&!b.disabled&&b.textContent.includes('开始新导出');
        })()""")
    second_result = _read_export_start(ui, _confirm_export(ui, accept=True))
    second_export_id = second_result['export_id']
    base.require(second_export_id != first_export_id and second_result['operation_id'] != first_operation_id,
                 'KB export second operation was not distinct')
    second_ready = wait_kb_export_ready(second_export_id)
    base.require(len(_export_calls(ui, cancel_cursor)) == 2, 'KB export confirmation flow sent extra starts')
    ui.snapshot(output, 'desktop-dialog-kb-export', 1440, 1000)
    narrow = snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-export', '438px ready export download button is visible and fits',
        '#settings-kb-export-download', '#settings-kb-export-details',
        "section.open && !target.disabled && target.scrollWidth<=target.clientWidth+1",
        verify=True)
    report['stage'] = 'KB export second ready and layout do not download another archive'
    base.require(_asset_pages(ui) == pages and new_downloads() == {downloaded}
                 and not list(downloads.glob('*.part')), 'KB export sent extra asset requests or downloaded again')
    report['checks'].append(report['stage'])
    report['kb_export'] = {
        'scope': 'workspace',
        'format': first_ready.get('format'),
        'counts': first_ready.get('counts'),
        'archive_bytes': archive_bytes,
        'sha256_verified': True,
        'server_file_0600': True,
        'paged_bytes_match_server': True,
        'asset_calls': len(pages),
        'asset_page_bytes': page_bytes,
        'multi_page': len(pages) > 1,
        'trusted_download_click': True,
        'second_export_asset_calls': 0,
        'proposal_statuses': sorted(statuses),
        'active_candidate_evidence_relations': True,
        'cancel_confirmation_rpc_calls': 0,
        'cancel_confirmation_new_zip': False,
        'native_confirmation_cancelled': 1,
        'native_confirmation_accepted': 2,
        'confirmed_export_rpc_calls': 2,
        'second_export_id_distinct': True,
        'second_operation_id_distinct': True,
        'second_state': second_ready.get('state'),
        'not_full_backup': True,
        'automatic_upload': False,
        'narrow_viewport_css_px': narrow,
    }
