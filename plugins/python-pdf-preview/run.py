#!/usr/bin/env python3
"""One Poppler/Cairo raster request over private stdio JSON-RPC."""
import base64
import contextlib
import hashlib
import io
import json
import math
import os
import re
import sys

LIMITS = {
    'input_bytes': 8 * 1024 * 1024,
    'pages': 1000,
    'max_edge': 1600,
    'pixels': 1_500_000,
    'png_bytes': 512 * 1024,
}
REQUEST_FRAME = 4096
REPLY_FRAME = (LIMITS['png_bytes'] + 2) // 3 * 4 + 4096


class Refused(Exception):
    pass


def resource_limits():
    if not sys.platform.startswith('linux'):
        raise Refused('unsupported_platform')
    import resource
    for kind, cap in (
        (resource.RLIMIT_CPU, 4),
        (resource.RLIMIT_AS, 512 * 1024 * 1024),
        (resource.RLIMIT_NOFILE, 32),
        (resource.RLIMIT_FSIZE, 0),
        (resource.RLIMIT_CORE, 0),
    ):
        _, hard = resource.getrlimit(kind)
        bound = cap if hard == resource.RLIM_INFINITY else min(cap, hard)
        resource.setrlimit(kind, (bound, bound))


def load_renderer():
    try:
        import cairo
        import gi
        gi.require_foreign('cairo')
        gi.require_version('Poppler', '0.18')
        from gi.repository import GLib, Poppler
        version = Poppler.get_version()
        if not isinstance(version, str) or not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version) or len(version) > 64:
            raise ValueError
        return cairo, GLib, Poppler, version
    except Exception:
        raise Refused('renderer_unavailable') from None


def closed(value, fields, code):
    if not isinstance(value, dict) or set(value) != set(fields):
        raise Refused(code)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Refused('invalid_request')
        result[key] = value
    return result


def reject_constant(_):
    raise Refused('invalid_request')


def read_request(stream, ordinal):
    raw = stream.readline(REQUEST_FRAME + 1)
    if not raw:
        return None
    if len(raw) > REQUEST_FRAME:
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


def parse_source(params, stream):
    closed(params, ('bytes', 'sha256', 'page'), 'invalid_params')
    length, digest, page = params['bytes'], params['sha256'], params['page']
    if (type(length) is not int or length <= 0 or not isinstance(digest, str)
            or not re.fullmatch('[0-9a-f]{64}', digest)
            or type(page) is not int or not 1 <= page <= LIMITS['pages']):
        raise Refused('invalid_params')
    if length > LIMITS['input_bytes']:
        raise Refused('input_limit')
    source = stream.read(length)
    if len(source) != length or stream.read(1):
        raise Refused('source_length_mismatch')
    if hashlib.sha256(source).hexdigest() != digest:
        raise Refused('source_mismatch')
    if not source.startswith(b'%PDF-'):
        raise Refused('invalid_pdf')
    return source, digest, page


def raster_geometry(width, height):
    if not (math.isfinite(width) and math.isfinite(height) and width > 0 and height > 0):
        raise Refused('invalid_page_geometry')
    # At most two pixels per PDF point, with one uniform scale for both axes.
    # Floor each dimension to stay inside the raster budgets.
    scale = min(2.0, LIMITS['max_edge'] / width, LIMITS['max_edge'] / height)
    area = (width * scale) * (height * scale)
    if area > LIMITS['pixels']:
        scale *= math.sqrt(LIMITS['pixels'] / area)
    pixels_w, pixels_h = max(1, math.floor(width * scale)), max(1, math.floor(height * scale))
    if max(pixels_w, pixels_h) > LIMITS['max_edge'] or pixels_w * pixels_h > LIMITS['pixels']:
        raise Refused('invalid_page_geometry')
    return scale, pixels_w, pixels_h


class PngBuffer(io.BytesIO):
    exceeded = False

    def write(self, data):
        if self.tell() + len(data) > LIMITS['png_bytes']:
            self.exceeded = True
            raise Refused('png_output_limit')
        return super().write(data)


def render(params, stream, renderer):
    source, digest, ordinal = parse_source(params, stream)
    cairo, glib, poppler, _ = renderer
    try:
        document = poppler.Document.new_from_bytes(glib.Bytes.new(source), None)
    except glib.Error:
        raise Refused('invalid_pdf') from None
    if document is None:
        raise Refused('invalid_pdf')
    pages = document.get_n_pages()
    if not 1 <= pages <= LIMITS['pages']:
        raise Refused('page_limit')
    if ordinal > pages:
        raise Refused('page_out_of_range')
    page = document.get_page(ordinal - 1)
    scale, width, height = raster_geometry(*page.get_size())
    surface = cairo.ImageSurface(cairo.FORMAT_RGB24, width, height)
    ctx = cairo.Context(surface)
    ctx.set_source_rgb(1, 1, 1)
    ctx.paint()
    ctx.scale(scale, scale)
    page.render(ctx)
    with PngBuffer() as png:
        try:
            surface.write_to_png(png)
        except Exception:
            if png.exceeded:
                raise Refused('png_output_limit') from None
            raise
        data = png.getvalue()
    return {'source_sha256': digest, 'page': ordinal, 'pages': pages, 'width': width, 'height': height,
            'sha256': hashlib.sha256(data).hexdigest(), 'bytes': len(data),
            'data': base64.b64encode(data).decode('ascii')}


def send(stream, message):
    data = json.dumps(message, ensure_ascii=True, allow_nan=False, separators=(',', ':')).encode('ascii') + b'\n'
    if len(data) > REPLY_FRAME:
        return False
    stream.write(data)
    stream.flush()
    return True


def main():
    # Move native library stdout off the JSON channel as well as Python prints.
    with os.fdopen(os.dup(sys.stdout.fileno()), 'wb') as protocol:
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        with contextlib.redirect_stdout(sys.stderr):
            serve(protocol)


def serve(protocol):
    renderer = None
    for ordinal in (1, 2):
        request_id = None
        try:
            request = read_request(sys.stdin.buffer, ordinal)
            if request is None:
                return
            request_id = ordinal
            if ordinal == 1:
                if request['method'] != 'initialize':
                    raise Refused('initialize_required')
                params = request['params']
                closed(params, ('protocol_version',), 'invalid_params')
                if type(params['protocol_version']) is not int or params['protocol_version'] != 1:
                    raise Refused('unsupported_protocol')
                resource_limits()
                renderer = load_renderer()
                result = {'protocol_version': 1, 'name': 'pdf-preview', 'renderer': 'poppler-glib',
                          'renderer_version': renderer[3], 'limits': LIMITS, 'os_sandbox': False}
            else:
                if request['method'] != 'pdf.render':
                    raise Refused('unsupported_operation')
                result = render(request['params'], sys.stdin.buffer, renderer)
            if not send(protocol, {'jsonrpc': '2.0', 'id': request_id, 'result': result}):
                raise Refused('frame_limit')
        except Refused as error:
            send_error(protocol, request_id, str(error))
            return
        except Exception:
            send_error(protocol, request_id, 'renderer_failed')
            return


def send_error(protocol, request_id, code):
    send(protocol, {'jsonrpc': '2.0', 'id': request_id,
                    'error': {'code': -32000, 'message': 'PDF preview refused', 'data': {'code': code}}})


if __name__ == '__main__':
    main()
