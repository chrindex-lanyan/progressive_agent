"""Explicit workspace KB export and download in the default isolated browser journey."""

import hashlib
import json
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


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

    export_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.export').length;")
    ui.js("window.__smokeKbExportConfirm=window.confirm;window.confirm=()=>false;return true;")
    ui.click('#settings-kb-export-start')
    base.wait_for('KB export confirmation cancelled', lambda: ui.js(
        "return (document.querySelector('#settings-kb-export-status')?.textContent||'').includes('已取消导出');"))
    ui.check('KB export cancelled confirmation sends zero RPC',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.export').length===" + str(export_calls_before))
    ui.js("window.confirm=()=>true;return true;")

    existing = set(downloads.glob('*.zip'))
    ui.click('#settings-kb-export-start')
    base.wait_for('KB export start response', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.export'&&(x.result||x.error));"))
    first_start = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export'&&(x.result||x.error));")
    base.require(isinstance(first_start, dict) and isinstance(first_start.get('result'), dict),
                 'KB export start failed')
    first_result = first_start['result']
    first_export_id = first_result.get('export_id')
    first_operation_id = first_result.get('operation_id')
    base.require(isinstance(first_export_id, str) and isinstance(first_operation_id, str),
                 'KB export identity missing')
    base.require(first_start.get('params', {}).get('confirm') is True
                 and first_start.get('params', {}).get('scope') == 'workspace'
                 and first_start.get('params', {}).get('operation_id') == first_operation_id,
                 'KB export start params mismatch')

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
    server_archive = workspace / '.state' / 'exports' / (first_export_id + '.zip')
    base.require(server_archive.is_file(), 'KB export server artifact missing')
    base.require(server_archive.stat().st_mode & 0o777 == 0o600,
                 'KB export server artifact is not 0600')

    ui.click('#settings-kb-export-download')
    downloaded = base.wait_for('KB export ZIP downloaded', lambda: next(
        (p for p in downloads.glob('*.zip') if p not in existing and base.zipfile.is_zipfile(p)
         and not list(downloads.glob('*.part'))), None))
    base.require(hashlib.sha256(downloaded.read_bytes()).hexdigest() == archive_sha256,
                 'KB export browser digest mismatch')
    base.require(downloaded.read_bytes() == server_archive.read_bytes(),
                 'KB export paged browser bytes differ from server artifact')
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

    ui.check('KB export ready offers an explicit new export', """(() => {
          const b=document.querySelector('#settings-kb-export-start');
          return !!b&&!b.disabled&&b.textContent.includes('开始新导出');
        })()""")
    ui.click('#settings-kb-export-start')
    base.wait_for('KB export second start response', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.export'&&x.result).length>=2;"))
    second_start = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export'&&x.result);")
    second_result = second_start['result']
    second_export_id = second_result.get('export_id')
    base.require(isinstance(second_export_id, str) and second_export_id != first_export_id
                 and second_result.get('operation_id') != first_operation_id,
                 'KB export second operation was not distinct')
    second_ready = wait_kb_export_ready(second_export_id)
    asset_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.export.asset'&&x.result).length;")
    report['kb_export'] = {
        'scope': 'workspace',
        'format': first_ready.get('format'),
        'counts': first_ready.get('counts'),
        'archive_bytes': archive_bytes,
        'sha256_verified': True,
        'server_file_0600': True,
        'paged_bytes_match_server': True,
        'asset_calls': asset_calls,
        'multi_page': asset_calls > 1,
        'proposal_statuses': sorted(statuses),
        'active_candidate_evidence_relations': True,
        'cancel_confirmation_rpc_calls': 0,
        'second_export_id_distinct': True,
        'second_operation_id_distinct': True,
        'second_state': second_ready.get('state'),
        'not_full_backup': True,
        'automatic_upload': False,
    }
    ui.snapshot(output, 'desktop-dialog-kb-export', 1440, 1000)
    report['kb_export']['narrow_viewport_css_px'] = snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-export', '438px ready export download button is visible and fits',
        '#settings-kb-export-download', '#settings-kb-export-details',
        "section.open && !target.disabled && target.scrollWidth<=target.clientWidth+1",
        verify=True)
