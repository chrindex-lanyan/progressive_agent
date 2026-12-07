"""Verify the observed bounded archive stream without keeping its payload."""

from typing import Any

import browser_smoke as base


def archive_calls(ui: Any, *methods: str, cursor: int = 0) -> list[dict[str, Any]]:
    return ui.js("""const [cursor,methods]=arguments;
        return window.smokeObservations.rpc.slice(cursor).flatMap((call,index)=>
          methods.includes(call.method)?[{...call,rpc_index:cursor+index}]:[]);""", cursor, list(methods))


def verify_asset_pages(pages: list[dict[str, Any]], cursor: int, binding: dict[str, str],
                       reference: dict[str, Any], label: str) -> list[int]:
    base.require(bool(pages), label + ' download has no asset request')
    archive_bytes = reference['bytes']
    offset, last_index = 0, cursor - 1
    lengths = []
    for page in pages:
        index, params, result = page.get('rpc_index'), page.get('params'), page.get('result')
        base.require(type(index) is int and index > last_index,
                     label + ' asset request preceded its download boundary or was out of order')
        base.require(page.get('http') == 200 and not (page.get('error') or page.get('transportError'))
                     and isinstance(params, dict) and isinstance(result, dict)
                     and all(params.get(key) == value for key, value in binding.items())
                     and params.get('reference') == reference,
                     label + ' asset request lacks a successful receipt for the confirmed archive')
        size, limit, end = result.get('decoded_bytes'), params.get('limit'), result.get('next_offset')
        base.require(type(limit) is int and 1 <= limit <= 65_536
                     and type(size) is int and 0 < size <= limit
                     and type(params.get('offset')) is int and params['offset'] == offset
                     and type(result.get('bytes')) is int and result['bytes'] == archive_bytes
                     and type(end) is int and end == offset + size and end <= archive_bytes
                     and result.get('eof') is (end == archive_bytes),
                     label + ' asset pages are not a contiguous bounded download with final EOF')
        lengths.append(size)
        offset, last_index = end, index
    base.require(offset == archive_bytes, label + ' asset pages do not cover the archive')
    return lengths
