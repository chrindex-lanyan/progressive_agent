"""Download and verify the two session evidence archives in the default Firefox journey."""

import hashlib
import json
import zipfile

import browser_smoke as base
from browser_smoke_export_assets import archive_calls, verify_asset_pages


_EXPORT_RPC = ('session.export', 'session.asset')


def _sha256(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def _download_pages(trace, start, receipt):
    builds = [call for call in trace if call['method'] == 'session.export']
    base.require(len(builds) == 1 and builds[0]['rpc_index'] >= start and builds[0]['id'] == receipt['rpc_id'],
                 'session export transfer did not have exactly one build from the trusted click')
    binding = {'session_id': receipt['session_id'], 'export_id': receipt['operation_id']}
    reference = {'bytes': receipt['bytes'], 'sha256': receipt['sha256']}
    return verify_asset_pages([call for call in trace if call['method'] == 'session.asset'],
                              builds[0]['rpc_index'] + 1, binding, reference, 'session export')


def _download(ui, session_id, mode, downloads, core, temp):
    before_options = ui.js('return window.smokeObservations.rpc.length;')
    existing = set(downloads.glob('*.zip'))
    ui.panel('#export-panel')
    ui.click('#export-btn')
    ui.check('export options available', """(([start,mode]) => {
      const rpc=window.smokeObservations.rpc.slice(start), opts=rpc.filter(c=>c.method==='session.export.options');
      return opts.length===1 && opts[0].http===200 && !opts[0].error
        && Array.isArray(opts[0].result?.redaction_modes) && opts[0].result.redaction_modes.includes(mode)
        && !rpc.some(c=>c.method==='session.export') && !document.querySelector('#export-options').hidden
        && [...document.querySelector('#export-mode').options].some(o=>o.value===mode) && !document.querySelector('#export-start-btn').disabled;
    })(""" + json.dumps([before_options, mode]) + ')')
    ui.select('#export-mode', mode)
    base.require(not archive_calls(ui, *_EXPORT_RPC, cursor=before_options)
                 and set(downloads.glob('*.zip')) == existing and not any(downloads.glob('*.part')),
                 'session export built, read or downloaded while opening or choosing options')
    start, _ = ui.click_with_rpc_cursor('#export-start-btn')
    ui.report['stage'] = mode + ' export starts only after the trusted click'
    base.require(all(call['rpc_index'] >= start for call in archive_calls(ui, *_EXPORT_RPC, cursor=before_options)),
                 'session export build or asset request preceded the trusted click')
    receipt = ui.check(mode + ' browser digest verified', """(([start,sid,mode]) => {
      const calls=window.smokeObservations.rpc.slice(start).filter(c=>c.method==='session.export');
      if(calls.length!==1)return false;
      const c=calls[0], p=c.params, r=c.result, a=r?.archive, status=document.querySelector('#export-status');
      if(!Number.isSafeInteger(c.id) || c.http!==200 || c.error || p?.session_id!==sid || p.redaction!==mode || typeof p.operation_id!=='string'
        || !p.operation_id || r?.export_id!==p.operation_id || r.redacted!==(mode==='metadata_only')
        || typeof a?.sha256!=='string' || !/^[0-9a-f]{64}$/.test(a.sha256) || !Number.isSafeInteger(a.bytes) || a.bytes<=0
        || typeof r.filename!=='string' || !r.filename || !status.classList.contains('is-ok')
        || !status.textContent.includes(r.filename+' · sha256 校验通过 · '+a.bytes+' 字节'))return false;
      return {rpc_id:c.id,session_id:sid,operation_id:p.operation_id,filename:r.filename,bytes:a.bytes,sha256:a.sha256};
    })(""" + json.dumps([start, session_id, mode]) + ')')

    def finished_download():
        new = set(downloads.glob('*.zip')) - existing
        base.require(len(new) <= 1, 'session export produced multiple ZIPs')
        if new and not any(downloads.glob('*.part')):
            path = new.pop()
            return path if zipfile.is_zipfile(path) else None

    archive = base.wait_for(mode + ' ZIP downloaded', finished_download)
    base.require(archive.name == receipt['filename'] and archive.stat().st_size == receipt['bytes']
                 and _sha256(archive) == receipt['sha256'], 'downloaded session ZIP differs from export receipt')
    trace = archive_calls(ui, *_EXPORT_RPC, cursor=before_options)
    lengths = _download_pages(trace, start, receipt)
    result = base.verify_archive(core, temp, archive)
    base.require(result.get('verified') is True and result.get('execution_authority') is False
                 and result.get('session_id') == session_id and result.get('bytes') == receipt['bytes']
                 and result.get('redacted') is (mode == 'metadata_only'), 'offline session export identity or authority mismatch')
    base.require(archive_calls(ui, *_EXPORT_RPC, cursor=before_options) == trace
                 and set(downloads.glob('*.zip')) == existing | {archive} and not any(downloads.glob('*.part')),
                 'session export sent extra requests or downloads during offline verification')
    base.require(_sha256(archive) == receipt['sha256'], 'session export ZIP changed during offline verification')
    return archive, result, {**receipt, 'asset_page_bytes': lengths, 'trusted_start': True}


def _record(ui, mode, result, receipt, label):
    ui.report.setdefault('offline', {})[mode] = result
    ui.report.setdefault('session_exports', {})[mode] = receipt
    ui.report['checks'].append(label)


def exercise_full_export(ui, session_id, downloads, core, temp, snapshots):
    archive, result, receipt = _download(ui, session_id, 'full', downloads, core, temp)
    replay = result.get('replay', {})
    rows = replay.get('requests')
    base.require(replay.get('session_id') == session_id and replay.get('replayable') is True
                 and replay.get('network_called') is False and replay.get('tools_called') is False
                 and isinstance(rows, list) and snapshots and all(r.get('matches') is True for r in rows)
                 and [{'event_id': r.get('snapshot_event_id'), 'sha256': r.get('rebuilt_sha256')} for r in rows] == snapshots,
                 'full offline replay mismatch')
    _record(ui, 'full', result, receipt, 'full download and offline three matches')
    return archive, receipt


def exercise_metadata_export(ui, session_id, downloads, core, temp, full_export):
    archive, result, receipt = _download(ui, session_id, 'metadata_only', downloads, core, temp)
    base.assert_metadata_layout(archive, session_id)
    replay = result.get('replay', {})
    base.require(archive.name.endswith('-redacted.zip') and result.get('network_called') is False
                 and result.get('tools_called') is False, 'metadata export identity or side effects')
    base.require(replay.get('replayable') is False and replay.get('redacted') is True and replay.get('requests') == []
                 and replay.get('network_called') is False and replay.get('tools_called') is False
                 and replay.get('execution_authority') is False, 'metadata-only must not replay')
    full, original = full_export
    base.require(receipt['operation_id'] != original['operation_id'], 'metadata export reused full operation')
    base.require(_sha256(full) == original['sha256'], 'metadata export changed full archive')
    _record(ui, 'metadata_only', result, receipt, 'metadata-only decoded layout and offline non-replayability')
