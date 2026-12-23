//! Pure-Rust, display-agnostic structural inspection for Office documents
//! (`.xlsx`, `.xls`, `.ods`, `.docx`, `.pptx`).
//!
//! Security & framing boundaries:
//! - Operates strictly on bounded byte slices supplied by `WorkspaceBackend`
//!   (local confined files or chunked remote SSH reads), never touching the host
//!   filesystem directly.
//! - Enforces hard limits on input bytes, ZIP entry counts, inflated XML bytes,
//!   row/column/block/slide counts, and embedded images so responses stay safely
//!   below `wire::MAX_FRAME_BYTES` (1 MiB) and cannot trigger ZIP bombs or XXE.
//! - Emits only typed structured JSON (never raw HTML); WebUI renders via safe
//!   DOM `textContent` / Blob URLs.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use calamine::{
    BorderStyle, Data, DataRef, Dimensions, ExcelDateTime, FillPattern, HorizontalAlignment, Ods,
    Reader, Style, VerticalAlignment, Xls, XlsOptions, Xlsx, open_workbook_from_rs,
};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};
use zip::ZipArchive;

/// Maximum input document size accepted for in-page structural preview (16 MiB).
pub const MAX_OFFICE_INSPECT_BYTES: usize = 16 * 1024 * 1024;

const MAX_ZIP_ENTRIES: usize = 2048;
const MAX_XML_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOTAL_INFLATED_BYTES: usize = 32 * 1024 * 1024;

/// Hard serialized JSON limit for any `inspect_document` payload (700 KiB),
/// leaving >320 KiB headroom for outer JSON-RPC & workbench envelopes under
/// `wire::MAX_FRAME_BYTES` (1 MiB).
const MAX_DOCUMENT_JSON_BYTES: usize = 700 * 1024;
const MAX_ELEMENT_TEXT_BYTES: usize = 32 * 1024;
const MAX_IMAGE_REFS_PER_CONTAINER: usize = 32;

const MAX_SHEET_ROWS: usize = 500;
const MAX_SHEET_COLS: usize = 64;
const MAX_SHEET_TEXT_BYTES: usize = 260 * 1024;
const MAX_SHEET_STYLES: usize = 256;
const MAX_SHEET_MERGES: usize = 512;
const MAX_SPREADSHEET_DENSE_CELLS: usize = 500_000;
const MAX_SHEET_NAME_BYTES: usize = 256;
const MAX_SHEETS_LIST_BYTES: usize = 32 * 1024;

const MAX_DOCX_BLOCKS: usize = 1200;
const MAX_TABLE_ROWS: usize = 200;
const MAX_TABLE_COLS: usize = 32;
const MAX_TEXT_TOTAL_BYTES: usize = 240 * 1024;

const MAX_PPTX_SLIDES: usize = 80;
const MAX_SLIDE_PARAGRAPHS: usize = 200;

// Keep raw embedded image bytes <= 300 KiB (~400 KiB Base64) so text + images
// stay comfortably below MAX_DOCUMENT_JSON_BYTES (700 KiB).
const MAX_EMBEDDED_IMAGES: usize = 12;
const MAX_EMBEDDED_IMAGE_BYTES: usize = 256 * 1024;
const MAX_EMBEDDED_IMAGE_TOTAL_BYTES: usize = 300 * 1024;

#[derive(Debug)]
pub struct OfficeInspectError {
    pub code: &'static str,
    pub message: String,
}

impl OfficeInspectError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub fn is_supported_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "xlsx" | "xls" | "ods" | "docx" | "pptx"
    )
}

pub fn inspect_document(
    ext: &str,
    bytes: &[u8],
    sheet: Option<&str>,
) -> Result<Value, OfficeInspectError> {
    let format = ext.to_ascii_lowercase();
    if !is_supported_extension(&format) {
        return Err(OfficeInspectError::new(
            "unsupported_document_format",
            format!("unsupported Office document format: {format}"),
        ));
    }
    if bytes.is_empty() {
        return Err(OfficeInspectError::new(
            "empty_document",
            "document file is empty",
        ));
    }
    if bytes.len() > MAX_OFFICE_INSPECT_BYTES {
        return Err(OfficeInspectError::new(
            "document_too_large",
            format!(
                "document exceeds {} MiB preview limit",
                MAX_OFFICE_INSPECT_BYTES / (1024 * 1024)
            ),
        ));
    }
    match format.as_str() {
        "xlsx" | "xls" | "ods" => inspect_spreadsheet(&format, bytes, sheet),
        "docx" => inspect_docx(bytes),
        "pptx" => inspect_pptx(bytes),
        _ => Err(OfficeInspectError::new(
            "unsupported_document_format",
            format!("unsupported Office document format: {format}"),
        )),
    }
}

fn push_capped_str(dst: &mut String, src: &str, max_bytes: usize) {
    if dst.len() >= max_bytes || src.is_empty() {
        return;
    }
    let avail = max_bytes - dst.len();
    if src.len() <= avail {
        dst.push_str(src);
    } else {
        let mut cut = avail;
        while cut > 0 && !src.is_char_boundary(cut) {
            cut -= 1;
        }
        dst.push_str(&src[..cut]);
    }
}

fn push_capped_char(dst: &mut String, ch: char, max_bytes: usize) {
    if dst.len().saturating_add(ch.len_utf8()) <= max_bytes {
        dst.push(ch);
    }
}

fn verify_zip_inflated_bounds(bytes: &[u8]) -> Result<(), OfficeInspectError> {
    let mut archive = open_zip_checked(bytes)?;
    let mut total_inflated = 0usize;
    let mut scratch = [0u8; 16 * 1024];
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|_| {
            OfficeInspectError::new("invalid_document", "unable to read archive entry")
        })?;
        let mut entry_bytes = 0usize;
        loop {
            let n = entry.read(&mut scratch).map_err(|_| {
                OfficeInspectError::new("invalid_document", "unable to decompress archive entry")
            })?;
            if n == 0 {
                break;
            }
            entry_bytes = entry_bytes.saturating_add(n);
            total_inflated = total_inflated.saturating_add(n);
            if entry_bytes > MAX_XML_ENTRY_BYTES || total_inflated > MAX_TOTAL_INFLATED_BYTES {
                return Err(OfficeInspectError::new(
                    "document_limit_exceeded",
                    "decompressed document exceeds preview limit",
                ));
            }
        }
    }
    Ok(())
}

fn verify_ods_repeat_bounds(bytes: &[u8]) -> Result<(), OfficeInspectError> {
    let mut archive = open_zip_checked(bytes)?;
    let mut total_inflated = 0usize;
    let Some(content_xml) = read_zip_entry_bounded(
        &mut archive,
        "content.xml",
        MAX_XML_ENTRY_BYTES,
        &mut total_inflated,
    )?
    else {
        return Ok(());
    };
    let mut reader = XmlReader::from_reader(content_xml.as_slice());
    let mut buf = Vec::new();
    let mut cur_row_repeat: usize = 1;
    let mut cur_row_cols: usize = 0;
    let mut cur_row_has_data = false;
    let mut pending_empty_rows: usize = 0;
    let mut max_cols: usize = 1;
    let mut expanded_cells: usize = 0;
    let mut in_cell = false;
    let mut cur_cell_repeat: usize = 1;
    let mut cur_cell_has_data = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                "table" => {
                    pending_empty_rows = 0;
                    max_cols = 1;
                    expanded_cells = 0;
                }
                "table-row" => {
                    cur_row_repeat = 1;
                    cur_row_cols = 0;
                    cur_row_has_data = false;
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == "number-rows-repeated"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            && let Ok(n) = v.trim().parse::<usize>()
                        {
                            cur_row_repeat = n.max(1);
                        }
                    }
                }
                "table-cell" | "covered-table-cell" => {
                    in_cell = true;
                    cur_cell_repeat = 1;
                    cur_cell_has_data = false;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref());
                        if key == "number-columns-repeated"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            && let Ok(n) = v.trim().parse::<usize>()
                        {
                            cur_cell_repeat = n.max(1);
                        } else if matches!(key, "value" | "value-type" | "formula") {
                            cur_cell_has_data = true;
                        }
                    }
                }
                "p" if in_cell => cur_cell_has_data = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                "table-cell" | "covered-table-cell" => {
                    let mut repeat = 1usize;
                    let mut has_data = false;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref());
                        if key == "number-columns-repeated"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            && let Ok(n) = v.trim().parse::<usize>()
                        {
                            repeat = n.max(1);
                        } else if matches!(key, "value" | "value-type" | "formula") {
                            has_data = true;
                        }
                    }
                    if has_data {
                        cur_row_cols = cur_row_cols.saturating_add(repeat);
                        cur_row_has_data = true;
                        if cur_row_cols > MAX_SPREADSHEET_DENSE_CELLS {
                            return Err(OfficeInspectError::new(
                                "document_limit_exceeded",
                                "ODS spreadsheet exceeds cell preview limit",
                            ));
                        }
                    } else {
                        cur_row_cols = cur_row_cols.saturating_add(repeat);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                "table-cell" | "covered-table-cell" if in_cell => {
                    in_cell = false;
                    cur_row_cols = cur_row_cols.saturating_add(cur_cell_repeat);
                    if cur_cell_has_data {
                        cur_row_has_data = true;
                        if cur_row_cols > MAX_SPREADSHEET_DENSE_CELLS {
                            return Err(OfficeInspectError::new(
                                "document_limit_exceeded",
                                "ODS spreadsheet exceeds cell preview limit",
                            ));
                        }
                    }
                }
                "table-row" => {
                    if cur_row_has_data {
                        max_cols = max_cols.max(cur_row_cols.max(1));
                        let total_rows_added = pending_empty_rows.saturating_add(cur_row_repeat);
                        expanded_cells = expanded_cells
                            .saturating_add(total_rows_added.saturating_mul(max_cols));
                        pending_empty_rows = 0;
                        if expanded_cells > MAX_SPREADSHEET_DENSE_CELLS {
                            return Err(OfficeInspectError::new(
                                "document_limit_exceeded",
                                "ODS spreadsheet exceeds cell preview limit",
                            ));
                        }
                    } else {
                        pending_empty_rows = pending_empty_rows.saturating_add(cur_row_repeat);
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(())
}

fn enforce_json_frame_budget(
    doc: &mut Value,
    items_key: &str,
    truncated_key: &str,
    warning_msg: &str,
) {
    let Ok(encoded) = serde_json::to_vec(doc) else {
        return;
    };
    if encoded.len() <= MAX_DOCUMENT_JSON_BYTES {
        return;
    }
    let mut trimmed = false;
    // For presentations, drop embedded images from trailing slides first so
    // text/tables on early slides survive rather than popping the whole slide.
    if items_key == "slides" {
        loop {
            if serde_json::to_vec(doc)
                .map(|v| v.len())
                .unwrap_or(usize::MAX)
                <= MAX_DOCUMENT_JSON_BYTES
            {
                break;
            }
            let dropped_img = doc
                .get_mut("slides")
                .and_then(Value::as_array_mut)
                .is_some_and(|slides| {
                    for slide in slides.iter_mut().rev() {
                        if let Some(imgs) = slide.get_mut("images").and_then(Value::as_array_mut)
                            && imgs.pop().is_some()
                        {
                            return true;
                        }
                    }
                    false
                });
            if !dropped_img {
                break;
            }
            trimmed = true;
        }
    }
    loop {
        if serde_json::to_vec(doc)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            <= MAX_DOCUMENT_JSON_BYTES
        {
            break;
        }
        let popped = doc
            .get_mut(items_key)
            .and_then(Value::as_array_mut)
            .is_some_and(|arr| arr.pop().is_some());
        if !popped {
            break;
        }
        trimmed = true;
    }
    if trimmed {
        if let Some(obj) = doc.as_object_mut() {
            obj.insert(truncated_key.into(), json!(true));
            if let Some(warnings) = obj.get_mut("warnings").and_then(Value::as_array_mut)
                && !warnings.iter().any(|w| w.as_str() == Some(warning_msg))
            {
                warnings.push(json!(warning_msg));
            }
        }
        // If adding the truncation warning pushed over the cap by a few bytes,
        // pop one more item so serialized size stays strictly <= MAX_DOCUMENT_JSON_BYTES.
        while serde_json::to_vec(doc)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            > MAX_DOCUMENT_JSON_BYTES
        {
            let popped = doc
                .get_mut(items_key)
                .and_then(Value::as_array_mut)
                .is_some_and(|arr| arr.pop().is_some());
            if !popped {
                break;
            }
        }
        if items_key == "rows"
            && let Some(row_count) = doc.get("rows").and_then(Value::as_array).map(Vec::len)
            && let Some(obj) = doc.as_object_mut()
        {
            let mut max_rendered_cols = obj
                .get("rows")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|r| r.as_array().map(Vec::len))
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            if let Some(merges) = obj.get_mut("merges").and_then(Value::as_array_mut) {
                merges.retain_mut(|entry| {
                    let Some(arr) = entry.as_array_mut() else {
                        return false;
                    };
                    let (Some(r1), Some(c1), Some(r2), Some(c2)) = (
                        arr.first().and_then(Value::as_u64),
                        arr.get(1).and_then(Value::as_u64),
                        arr.get(2).and_then(Value::as_u64),
                        arr.get(3).and_then(Value::as_u64),
                    ) else {
                        return false;
                    };
                    if row_count == 0 || (r1 as usize) >= row_count {
                        return false;
                    }
                    let clipped_r2 = (r2 as usize).min(row_count - 1) as u64;
                    arr[2] = json!(clipped_r2);
                    if r1 == clipped_r2 && c1 == c2 {
                        return false;
                    }
                    max_rendered_cols = max_rendered_cols.max((c2 as usize) + 1);
                    true
                });
            }
            if let Some(heights) = obj.get_mut("row_heights").and_then(Value::as_array_mut) {
                heights.retain(|entry| {
                    entry
                        .as_array()
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_u64)
                        .is_some_and(|r| (r as usize) < row_count)
                });
            }
            if let Some(fr) = obj.get("freeze_rows").and_then(Value::as_u64) {
                let clamped = (fr as usize).min(row_count.saturating_sub(1));
                if clamped == 0 {
                    obj.remove("freeze_rows");
                } else {
                    obj.insert("freeze_rows".into(), json!(clamped));
                }
            }
            if let Some(fc) = obj.get("freeze_cols").and_then(Value::as_u64) {
                let clamped = (fc as usize).min(max_rendered_cols.saturating_sub(1));
                if clamped == 0 {
                    obj.remove("freeze_cols");
                } else {
                    obj.insert("freeze_cols".into(), json!(clamped));
                }
            }
        }
    }
}

fn cap_sheet_names(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    for name in raw.into_iter().take(256) {
        let mut capped = String::new();
        push_capped_str(&mut capped, &name, MAX_SHEET_NAME_BYTES);
        let cost = capped.len().saturating_add(4);
        if total_bytes.saturating_add(cost) > MAX_SHEETS_LIST_BYTES {
            break;
        }
        total_bytes = total_bytes.saturating_add(cost);
        out.push(capped);
    }
    out
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize)]
struct CompactCellStyle {
    #[serde(skip_serializing_if = "is_false")]
    b: bool,
    #[serde(skip_serializing_if = "is_false")]
    i: bool,
    #[serde(skip_serializing_if = "is_false")]
    u: bool,
    #[serde(skip_serializing_if = "is_false")]
    st: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    h: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    v: Option<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    w: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fs: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bd: Option<String>,
}

impl CompactCellStyle {
    fn is_empty(&self) -> bool {
        !self.b
            && !self.i
            && !self.u
            && !self.st
            && self.fg.is_none()
            && self.bg.is_none()
            && self.h.is_none()
            && self.v.is_none()
            && !self.w
            && self.fs.is_none()
            && self.bd.is_none()
    }
}

fn border_code(style: BorderStyle) -> char {
    match style {
        BorderStyle::None => '0',
        BorderStyle::Medium
        | BorderStyle::Thick
        | BorderStyle::Double
        | BorderStyle::MediumDashed
        | BorderStyle::MediumDashDot
        | BorderStyle::MediumDashDotDot => '2',
        _ => '1',
    }
}

fn compact_style_from_calamine(style: &Style) -> CompactCellStyle {
    let mut out = CompactCellStyle::default();
    if let Some(fill) = &style.fill
        && fill.pattern == FillPattern::Solid
        && let Some(color) = fill.foreground_color
        && (color.alpha > 0 || !color.is_black())
        && !color.is_white()
    {
        out.bg = Some(color.to_string());
    }
    if let Some(font) = &style.font {
        out.b = font.is_bold();
        out.i = font.is_italic();
        out.u = font.has_underline();
        out.st = font.has_strikethrough();
        if let Some(color) = font.color
            && (color.alpha > 0 || !color.is_black())
            && !(color.is_black() && out.bg.is_none())
        {
            out.fg = Some(color.to_string());
        }
        if let Some(pt) = font.size
            && pt.is_finite()
            && pt > 0.0
            && !(10.5..=11.5).contains(&pt)
        {
            let px = (pt * 1.333).round().clamp(10.0, 24.0) as u16;
            out.fs = Some(px);
        }
    }
    if let Some(align) = &style.alignment {
        out.h = match align.horizontal {
            HorizontalAlignment::Left => Some("left"),
            HorizontalAlignment::Center | HorizontalAlignment::CenterContinuous => Some("center"),
            HorizontalAlignment::Right => Some("right"),
            HorizontalAlignment::Justify | HorizontalAlignment::Distributed => Some("justify"),
            _ => None,
        };
        out.v = match align.vertical {
            VerticalAlignment::Top => Some("top"),
            VerticalAlignment::Center => Some("middle"),
            VerticalAlignment::Bottom => Some("bottom"),
            _ => None,
        };
        out.w = align.wrap_text;
    }
    if let Some(borders) = &style.borders {
        let mask = [
            border_code(borders.top.style),
            border_code(borders.right.style),
            border_code(borders.bottom.style),
            border_code(borders.left.style),
        ];
        if mask.iter().any(|&c| c != '0') {
            out.bd = Some(mask.into_iter().collect());
        }
    }
    out
}

#[derive(Default)]
struct SpreadsheetLayout {
    merges: Vec<[usize; 4]>,
    col_widths: Vec<u16>,
    row_heights: Vec<[u16; 2]>,
    freeze_rows: usize,
    freeze_cols: usize,
    styles: Vec<CompactCellStyle>,
}

#[derive(Default)]
struct SheetCellData {
    val: String,
    formula: Option<String>,
    style_idx: Option<usize>,
    is_numeric: bool,
}

fn clip_merges_to_window(
    raw: &[Dimensions],
    start_row: u32,
    start_col: u32,
    max_rows: usize,
    max_cols: usize,
) -> Vec<[usize; 4]> {
    if max_rows == 0 || max_cols == 0 {
        return Vec::new();
    }
    let end_row_limit = start_row.saturating_add((max_rows - 1) as u32);
    let end_col_limit = start_col.saturating_add((max_cols - 1) as u32);
    let mut out: Vec<[usize; 4]> = Vec::new();
    for dim in raw {
        if out.len() >= MAX_SHEET_MERGES {
            break;
        }
        let (sr, sc) = (dim.start.0.min(dim.end.0), dim.start.1.min(dim.end.1));
        let (er, ec) = (dim.start.0.max(dim.end.0), dim.start.1.max(dim.end.1));
        if er < start_row || sr > end_row_limit || ec < start_col || sc > end_col_limit {
            continue;
        }
        let r1 = sr.saturating_sub(start_row) as usize;
        let c1 = sc.saturating_sub(start_col) as usize;
        let r2 = er.min(end_row_limit).saturating_sub(start_row) as usize;
        let c2 = ec.min(end_col_limit).saturating_sub(start_col) as usize;
        if r1 == r2 && c1 == c2 {
            continue;
        }
        if out
            .iter()
            .any(|&[mr1, mc1, mr2, mc2]| r1 <= mr2 && r2 >= mr1 && c1 <= mc2 && c2 >= mc1)
        {
            continue;
        }
        out.push([r1, c1, r2, c2]);
    }
    out
}

fn parse_a1_cell_ref(cell: &str) -> Option<(u32, u32)> {
    let bytes = cell.trim().as_bytes();
    let mut i = 0usize;
    let mut col: u32 = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        let d = (bytes[i].to_ascii_uppercase() - b'A') as u32 + 1;
        col = col.checked_mul(26)?.checked_add(d)?;
        i += 1;
    }
    if col == 0 || i >= bytes.len() {
        return None;
    }
    let row: u32 = std::str::from_utf8(&bytes[i..]).ok()?.parse().ok()?;
    if row == 0 {
        return None;
    }
    Some((row - 1, col - 1))
}

fn read_zip_entry_bounded_ci(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    max_entry_bytes: usize,
    total_inflated: &mut usize,
) -> Result<Option<Vec<u8>>, OfficeInspectError> {
    if let Some(found) = read_zip_entry_bounded(archive, name, max_entry_bytes, total_inflated)? {
        return Ok(Some(found));
    }
    let matched = archive
        .file_names()
        .flatten()
        .find(|cand| cand.eq_ignore_ascii_case(name))
        .map(|cand| cand.into_owned());
    match matched {
        Some(real_name) => {
            read_zip_entry_bounded(archive, &real_name, max_entry_bytes, total_inflated)
        }
        None => Ok(None),
    }
}

struct XlsxXmlLayout {
    col_widths: Vec<u16>,
    row_heights: Vec<[u16; 2]>,
    freeze_rows: usize,
    freeze_cols: usize,
}

fn resolve_xlsx_sheet_path(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    active_sheet: &str,
    total_inflated: &mut usize,
) -> Option<String> {
    let wb_path =
        read_zip_entry_bounded_ci(archive, "_rels/.rels", MAX_XML_ENTRY_BYTES, total_inflated)
            .ok()
            .flatten()
            .and_then(|b| {
                parse_rels(&b, "")
                    .into_values()
                    .find(|(_, ty)| {
                        ty.ends_with("/officeDocument") || ty.ends_with("/strict/officeDocument")
                    })
                    .map(|(path, _)| path)
            })
            .unwrap_or_else(|| "xl/workbook.xml".to_owned());

    let wb_xml = read_zip_entry_bounded_ci(archive, &wb_path, MAX_XML_ENTRY_BYTES, total_inflated)
        .ok()
        .flatten()?;
    let (wb_dir, wb_file) = match wb_path.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => ("", wb_path.as_str()),
    };
    let rels_path = if wb_dir.is_empty() {
        format!("_rels/{wb_file}.rels")
    } else {
        format!("{wb_dir}/_rels/{wb_file}.rels")
    };
    let wb_rels =
        read_zip_entry_bounded_ci(archive, &rels_path, MAX_XML_ENTRY_BYTES, total_inflated)
            .ok()
            .flatten()
            .map(|b| parse_rels(&b, wb_dir))
            .unwrap_or_default();

    let mut reader = XmlReader::from_reader(wb_xml.as_slice());
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) if local_name(e.name().as_ref()) == "sheet" => {
                let mut name = None;
                let mut rid = None;
                for attr in e.attributes().flatten() {
                    let key = local_name(attr.key.as_ref());
                    let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    if key == "name" {
                        name = Some(val.into_owned());
                    } else if key == "id" && attr.key.as_ref().contains(':') {
                        rid = Some(val.into_owned());
                    }
                }
                if name.as_deref() == Some(active_sheet)
                    && let Some(rid) = rid
                    && let Some((path, _)) = wb_rels.get(&rid)
                {
                    return Some(path.clone());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

fn parse_xlsx_sheet_layout(
    bytes: &[u8],
    active_sheet: &str,
    start_row: u32,
    start_col: u32,
    max_rows: usize,
    max_cols: usize,
) -> XlsxXmlLayout {
    let mut layout = XlsxXmlLayout {
        col_widths: vec![0; max_cols],
        row_heights: Vec::new(),
        freeze_rows: 0,
        freeze_cols: 0,
    };
    if max_rows == 0 || max_cols == 0 {
        return layout;
    }
    let Ok(mut archive) = open_zip_checked(bytes) else {
        return layout;
    };
    let mut total_inflated = 0usize;
    let Some(sheet_path) = resolve_xlsx_sheet_path(&mut archive, active_sheet, &mut total_inflated)
    else {
        return layout;
    };
    let Ok(Some(xml)) = read_zip_entry_bounded_ci(
        &mut archive,
        &sheet_path,
        MAX_XML_ENTRY_BYTES,
        &mut total_inflated,
    ) else {
        return layout;
    };

    let end_row = start_row.saturating_add(max_rows as u32);
    let end_col = start_col.saturating_add(max_cols as u32);
    let mut row_heights_buf = vec![0u16; max_rows];
    let mut reader = XmlReader::from_reader(xml.as_slice());
    let mut buf = Vec::new();
    let mut in_sheet_data = false;
    let mut next_row: u32 = 1;
    let mut view_top_row: u32 = 0;
    let mut view_left_col: u32 = 0;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if local_name(e.name().as_ref()) == "sheetData" => {
                in_sheet_data = true;
            }
            Ok(Event::Start(e) | Event::Empty(e)) => match local_name(e.name().as_ref()) {
                "sheetView" => {
                    view_top_row = 0;
                    view_left_col = 0;
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == "topLeftCell"
                            && let Ok(val) =
                                attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            && let Some((tr, tc)) = parse_a1_cell_ref(&val)
                        {
                            view_top_row = tr;
                            view_left_col = tc;
                        }
                    }
                }
                "pane" => {
                    let mut x_split: u32 = 0;
                    let mut y_split: u32 = 0;
                    let mut frozen = false;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref());
                        let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        else {
                            continue;
                        };
                        match key {
                            "xSplit" => {
                                if let Ok(v) = val.trim().parse::<f64>()
                                    && v.is_finite()
                                    && v >= 0.0
                                {
                                    x_split = v.round() as u32;
                                }
                            }
                            "ySplit" => {
                                if let Ok(v) = val.trim().parse::<f64>()
                                    && v.is_finite()
                                    && v >= 0.0
                                {
                                    y_split = v.round() as u32;
                                }
                            }
                            "state" if matches!(val.as_ref(), "frozen" | "frozenSplit") => {
                                frozen = true;
                            }
                            _ => {}
                        }
                    }
                    if frozen {
                        let abs_freeze_row = if y_split > 0 {
                            view_top_row.saturating_add(y_split)
                        } else {
                            0
                        };
                        let abs_freeze_col = if x_split > 0 {
                            view_left_col.saturating_add(x_split)
                        } else {
                            0
                        };
                        layout.freeze_rows = (abs_freeze_row.saturating_sub(start_row) as usize)
                            .min(max_rows.saturating_sub(1))
                            .min(16);
                        layout.freeze_cols = (abs_freeze_col.saturating_sub(start_col) as usize)
                            .min(max_cols.saturating_sub(1))
                            .min(8);
                    }
                }
                "col" => {
                    let mut min_c: Option<u32> = None;
                    let mut max_c: Option<u32> = None;
                    let mut width: Option<f64> = None;
                    let mut hidden = false;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref());
                        let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        else {
                            continue;
                        };
                        match key {
                            "min" => min_c = val.trim().parse::<u32>().ok(),
                            "max" => max_c = val.trim().parse::<u32>().ok(),
                            "width" => width = val.trim().parse::<f64>().ok(),
                            "hidden" if matches!(val.as_ref(), "1" | "true") => hidden = true,
                            _ => {}
                        }
                    }
                    if !hidden
                        && let (Some(c_min), Some(c_max), Some(w)) = (min_c, max_c, width)
                        && c_min >= 1
                        && c_max >= c_min
                        && w.is_finite()
                        && w > 0.0
                    {
                        let lo = (c_min - 1).max(start_col);
                        let hi = (c_max - 1).min(end_col.saturating_sub(1));
                        if lo <= hi {
                            let px = (w * 7.5 + 12.0).round().clamp(40.0, 420.0) as u16;
                            for abs_c in lo..=hi {
                                let rel = (abs_c - start_col) as usize;
                                if rel < layout.col_widths.len() {
                                    layout.col_widths[rel] = px;
                                }
                            }
                        }
                    }
                }
                "row" if in_sheet_data => {
                    let mut row_num: Option<u32> = None;
                    let mut ht: Option<f64> = None;
                    let mut hidden = false;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref());
                        let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        else {
                            continue;
                        };
                        match key {
                            "r" => row_num = val.trim().parse::<u32>().ok(),
                            "ht" => ht = val.trim().parse::<f64>().ok(),
                            "hidden" if matches!(val.as_ref(), "1" | "true") => hidden = true,
                            _ => {}
                        }
                    }
                    let r1 = row_num.unwrap_or(next_row);
                    next_row = r1.saturating_add(1);
                    if !hidden
                        && let Some(pt) = ht
                        && r1 >= 1
                        && pt.is_finite()
                        && pt > 0.0
                    {
                        let abs_r = r1 - 1;
                        if abs_r >= start_row && abs_r < end_row {
                            let px = (pt * 1.333).round().clamp(20.0, 240.0) as u16;
                            row_heights_buf[(abs_r - start_row) as usize] =
                                if px >= 23 { px } else { 0 };
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) if local_name(e.name().as_ref()) == "sheetData" => break,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    layout.row_heights = row_heights_buf
        .into_iter()
        .enumerate()
        .filter_map(|(r, px)| (px > 0).then_some([r as u16, px]))
        .collect();
    if layout.col_widths.iter().all(|&w| w == 0) {
        layout.col_widths.clear();
    }
    layout
}

struct SpreadsheetBounds {
    start_row: u32,
    start_col: u32,
    total_rows: usize,
    total_cols: usize,
}

fn build_spreadsheet_doc(
    format: &str,
    sheets: Vec<String>,
    active_sheet: String,
    bounds: SpreadsheetBounds,
    layout: SpreadsheetLayout,
    get_cell: impl Fn(usize, usize) -> SheetCellData,
) -> Value {
    let SpreadsheetBounds {
        start_row,
        start_col,
        total_rows,
        total_cols,
    } = bounds;
    let max_rows = total_rows.min(MAX_SHEET_ROWS);
    let max_cols = total_cols.min(MAX_SHEET_COLS);
    let mut truncated_rows = total_rows > MAX_SHEET_ROWS;
    let truncated_cols = total_cols > MAX_SHEET_COLS;
    let mut warnings: Vec<String> = Vec::new();
    let mut text_bytes: usize = sheets.iter().map(|s| s.len().saturating_add(4)).sum();
    let mut rows_out: Vec<Value> = Vec::with_capacity(max_rows);

    let mut row_merge_reach = vec![0usize; max_rows];
    for &[r1, _, r2, c2] in &layout.merges {
        for reach in row_merge_reach
            .iter_mut()
            .take(r2.min(max_rows.saturating_sub(1)) + 1)
            .skip(r1.min(max_rows))
        {
            *reach = (*reach).max(c2 + 1);
        }
    }

    for r in 0..max_rows {
        let mut row_cells: Vec<Value> = Vec::with_capacity(max_cols);
        let mut last_non_empty = row_merge_reach.get(r).copied().unwrap_or(0).min(max_cols);
        let mut budget_hit = false;
        for c in 0..max_cols {
            let mut entry = get_cell(r, c);
            if entry.val.len() > MAX_ELEMENT_TEXT_BYTES {
                let mut capped = String::new();
                push_capped_str(&mut capped, &entry.val, MAX_ELEMENT_TEXT_BYTES);
                entry.val = capped;
            }
            let formula = entry
                .formula
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    let raw = if s.starts_with('=') {
                        s.to_owned()
                    } else {
                        format!("={s}")
                    };
                    if raw.len() > MAX_ELEMENT_TEXT_BYTES {
                        let mut capped = String::new();
                        push_capped_str(&mut capped, &raw, MAX_ELEMENT_TEXT_BYTES);
                        capped
                    } else {
                        raw
                    }
                });
            // Charge generous JSON framing + escaping headroom per cell.
            let cell_bytes = entry
                .val
                .len()
                .saturating_mul(2)
                .saturating_add(formula.as_ref().map_or(0, |f| f.len().saturating_mul(2)))
                .saturating_add(28);
            if text_bytes.saturating_add(cell_bytes) > MAX_SHEET_TEXT_BYTES {
                truncated_rows = true;
                budget_hit = true;
                break;
            }
            text_bytes = text_bytes.saturating_add(cell_bytes);
            if !entry.val.is_empty() || formula.is_some() || entry.style_idx.is_some() {
                last_non_empty = last_non_empty.max(c + 1);
            }
            let mut obj = serde_json::Map::new();
            obj.insert("v".into(), Value::String(entry.val));
            if let Some(f) = formula {
                obj.insert("f".into(), Value::String(f));
            }
            if let Some(s) = entry.style_idx {
                obj.insert("s".into(), json!(s));
            }
            if entry.is_numeric {
                obj.insert("t".into(), Value::String("n".into()));
            }
            row_cells.push(Value::Object(obj));
        }
        if budget_hit {
            warnings.push("工作表数据量较大，已按预览字节上限截断后续行。".into());
            break;
        }
        row_cells.truncate(last_non_empty);
        rows_out.push(Value::Array(row_cells));
    }

    if truncated_rows && warnings.is_empty() {
        warnings.push(format!(
            "工作表共 {total_rows} 行，预览仅显示前 {MAX_SHEET_ROWS} 行。"
        ));
    }
    if truncated_cols {
        warnings.push(format!(
            "工作表共 {total_cols} 列，预览仅显示前 {MAX_SHEET_COLS} 列。"
        ));
    }

    let rendered_rows = rows_out.len();
    let merges: Vec<[usize; 4]> = layout
        .merges
        .into_iter()
        .filter_map(|[r1, c1, r2, c2]| {
            if rendered_rows == 0 || r1 >= rendered_rows {
                return None;
            }
            let r2 = r2.min(rendered_rows - 1);
            (!(r1 == r2 && c1 == c2)).then_some([r1, c1, r2, c2])
        })
        .collect();
    let rendered_cols = rows_out
        .iter()
        .filter_map(|r| r.as_array().map(Vec::len))
        .max()
        .unwrap_or(0)
        .max(merges.iter().map(|m| m[3] + 1).max().unwrap_or(0));
    let row_heights: Vec<[u16; 2]> = layout
        .row_heights
        .into_iter()
        .filter(|[r, _]| (*r as usize) < rendered_rows)
        .collect();
    let freeze_rows = layout.freeze_rows.min(rendered_rows.saturating_sub(1));
    let freeze_cols = layout.freeze_cols.min(rendered_cols.saturating_sub(1));

    let mut doc = json!({
        "format": format,
        "kind": "spreadsheet",
        "sheets": sheets,
        "active_sheet": active_sheet,
        "start_row": start_row,
        "start_col": start_col,
        "total_rows": total_rows,
        "total_cols": total_cols,
        "truncated_rows": truncated_rows,
        "truncated_cols": truncated_cols,
        "rows": rows_out,
        "warnings": warnings,
    });
    if let Some(obj) = doc.as_object_mut() {
        if !merges.is_empty() {
            obj.insert("merges".into(), json!(merges));
        }
        if !layout.col_widths.is_empty() {
            obj.insert("col_widths".into(), json!(layout.col_widths));
        }
        if !row_heights.is_empty() {
            obj.insert("row_heights".into(), json!(row_heights));
        }
        if freeze_rows > 0 {
            obj.insert("freeze_rows".into(), json!(freeze_rows));
        }
        if freeze_cols > 0 {
            obj.insert("freeze_cols".into(), json!(freeze_cols));
        }
        if !layout.styles.is_empty() {
            obj.insert("styles".into(), json!(layout.styles));
        }
    }
    enforce_json_frame_budget(
        &mut doc,
        "rows",
        "truncated_rows",
        "工作表数据量较大，已按预览字节上限截断后续行。",
    );
    doc
}

fn select_active_sheet(
    sheets: &[String],
    requested_sheet: Option<&str>,
) -> Result<String, OfficeInspectError> {
    match requested_sheet {
        Some(name) if !name.is_empty() => {
            if !sheets.iter().any(|s| s == name) {
                return Err(OfficeInspectError::new(
                    "invalid_sheet",
                    format!("sheet not found: {name}"),
                ));
            }
            Ok(name.to_owned())
        }
        _ => Ok(sheets[0].clone()),
    }
}

fn empty_spreadsheet_doc(format: &str) -> Value {
    json!({
        "format": format,
        "kind": "spreadsheet",
        "sheets": [],
        "active_sheet": Value::Null,
        "total_rows": 0,
        "total_cols": 0,
        "truncated_rows": false,
        "truncated_cols": false,
        "rows": [],
        "warnings": ["工作簿不含可读取的工作表。"],
    })
}

#[derive(Clone)]
enum RawCellValue {
    Empty,
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    DateTime(ExcelDateTime),
}

impl RawCellValue {
    fn from_ref(cell: &DataRef<'_>) -> Self {
        match cell {
            DataRef::Empty => Self::Empty,
            DataRef::String(s) => Self::Text(s.clone()),
            DataRef::SharedString(s) => Self::Text((*s).to_owned()),
            DataRef::Int(n) => Self::Int(*n),
            DataRef::Float(f) => Self::Float(*f),
            DataRef::Bool(b) => Self::Bool(*b),
            DataRef::DateTime(dt) => Self::DateTime(*dt),
            DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => Self::Text(s.clone()),
            DataRef::Error(e) => Self::Text(format!("#{e:?}")),
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty) || matches!(self, Self::Text(s) if s.is_empty())
    }

    fn is_numeric(&self) -> bool {
        matches!(self, Self::Int(_) | Self::Float(_))
    }

    fn format_display(&self, fmt_code: Option<&str>) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Text(s) => s.clone(),
            Self::Int(n) => format_number_with_format(*n as f64, fmt_code),
            Self::Float(f) => format_number_with_format(*f, fmt_code),
            Self::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
            Self::DateTime(dt) => format_excel_datetime(dt),
        }
    }
}

fn inspect_xlsx(bytes: &[u8], requested_sheet: Option<&str>) -> Result<Value, OfficeInspectError> {
    verify_zip_inflated_bounds(bytes)?;
    let mut wb: Xlsx<Cursor<&[u8]>> = open_workbook_from_rs(Cursor::new(bytes)).map_err(|err| {
        OfficeInspectError::new("invalid_document", format!("unable to parse xlsx: {err}"))
    })?;
    let all_sheets = wb.sheet_names().to_vec();
    if all_sheets.is_empty() {
        return Ok(empty_spreadsheet_doc("xlsx"));
    }
    let active_sheet = select_active_sheet(&all_sheets, requested_sheet)?;
    let sheets = cap_sheet_names(all_sheets);

    // Stream cells in one pass without materializing a dense calamine Range so
    // sheets with stray far coordinates (e.g. A1 + XFD1048576) stay O(window).
    let mut reader = wb.worksheet_cells_reader(&active_sheet).map_err(|err| {
        OfficeInspectError::new(
            "invalid_document",
            format!("unable to read sheet {active_sheet}: {err}"),
        )
    })?;
    let mut start_row: Option<u32> = None;
    let mut start_col: Option<u32> = None;
    let mut max_row: u32 = 0;
    let mut max_col: u32 = 0;
    let mut window: BTreeMap<(u32, u32), (RawCellValue, Option<String>)> = BTreeMap::new();
    while let Some(cell) = reader.next_cell_with_formula().map_err(|err| {
        OfficeInspectError::new(
            "invalid_document",
            format!("unable to stream sheet {active_sheet}: {err}"),
        )
    })? {
        let raw = RawCellValue::from_ref(&cell.value);
        let formula = cell.formula.filter(|f| !f.trim().is_empty());
        if raw.is_empty() && formula.is_none() {
            continue;
        }
        let (r, c) = cell.pos;
        let sr = match start_row {
            Some(prev) => prev.min(r),
            None => r,
        };
        start_row = Some(sr);
        let sc = match start_col {
            Some(prev) => prev.min(c),
            None => c,
        };
        start_col = Some(sc);
        max_row = max_row.max(r);
        max_col = max_col.max(c);
        if r >= sr
            && (r - sr) < MAX_SHEET_ROWS as u32
            && c >= sc
            && (c - sc) < MAX_SHEET_COLS as u32
            && window.len() < MAX_SHEET_ROWS * MAX_SHEET_COLS
        {
            window.insert((r, c), (raw, formula));
        }
    }
    drop(reader);

    let raw_merges = wb
        .merge_cells_by_sheet_name(&active_sheet)
        .unwrap_or_default();
    if let (Some(sr), Some(sc)) = (start_row, start_col) {
        let win_r_end = sr.saturating_add(MAX_SHEET_ROWS as u32);
        let win_c_end = sc.saturating_add(MAX_SHEET_COLS as u32);
        for dim in &raw_merges {
            let (mr1, mc1) = (dim.start.0.min(dim.end.0), dim.start.1.min(dim.end.1));
            let (mr2, mc2) = (dim.start.0.max(dim.end.0), dim.start.1.max(dim.end.1));
            if mr1 >= sr && mr1 < win_r_end && mc1 >= sc && mc1 < win_c_end {
                max_row = max_row.max(mr2.min(win_r_end - 1));
                max_col = max_col.max(mc2.min(win_c_end - 1));
            }
        }
    }

    let bounds = match (start_row, start_col) {
        (Some(sr), Some(sc)) => SpreadsheetBounds {
            start_row: sr,
            start_col: sc,
            total_rows: (max_row.saturating_sub(sr) as usize).saturating_add(1),
            total_cols: (max_col.saturating_sub(sc) as usize).saturating_add(1),
        },
        _ => SpreadsheetBounds {
            start_row: 0,
            start_col: 0,
            total_rows: 0,
            total_cols: 0,
        },
    };
    let (sr, sc) = (bounds.start_row, bounds.start_col);
    let max_rows = bounds.total_rows.min(MAX_SHEET_ROWS);
    let max_cols = bounds.total_cols.min(MAX_SHEET_COLS);

    // Second streaming pass over the bounded preview window to capture cell styles
    // and number format codes without dense allocation or per-cell cloning.
    let mut style_palette: Vec<CompactCellStyle> = Vec::new();
    let mut style_dedup: HashMap<CompactCellStyle, usize> = HashMap::new();
    let mut palette_src: Vec<Style> = Vec::new();
    let mut sid_to_compact: HashMap<usize, Option<usize>> = HashMap::new();
    let mut cell_sids: HashMap<(u32, u32), usize> = HashMap::new();
    if max_rows > 0
        && max_cols > 0
        && let Ok(mut style_reader) = wb.worksheet_cells_reader(&active_sheet)
    {
        palette_src = style_reader.styles().to_vec();
        let win_r_end = sr.saturating_add(max_rows as u32);
        let win_c_end = sc.saturating_add(max_cols as u32);
        while let Ok(Some((r, c, sid))) = style_reader.next_style_id() {
            if r < sr || r >= win_r_end || c < sc || c >= win_c_end {
                continue;
            }
            if sid >= palette_src.len() {
                continue;
            }
            let compact_idx = *sid_to_compact.entry(sid).or_insert_with(|| {
                let compact = compact_style_from_calamine(&palette_src[sid]);
                if compact.is_empty() {
                    return None;
                }
                if let Some(&existing) = style_dedup.get(&compact) {
                    Some(existing)
                } else if style_palette.len() < MAX_SHEET_STYLES {
                    let next_idx = style_palette.len();
                    style_dedup.insert(compact.clone(), next_idx);
                    style_palette.push(compact);
                    Some(next_idx)
                } else {
                    None
                }
            });
            let has_fmt = palette_src[sid].number_format.as_ref().is_some_and(|nf| {
                !nf.format_code.is_empty() && !nf.format_code.eq_ignore_ascii_case("general")
            });
            if compact_idx.is_some() || has_fmt {
                cell_sids.insert((r, c), sid);
            }
        }
    }

    let xml_layout = parse_xlsx_sheet_layout(bytes, &active_sheet, sr, sc, max_rows, max_cols);
    let merges = clip_merges_to_window(&raw_merges, sr, sc, max_rows, max_cols);
    let layout = SpreadsheetLayout {
        merges,
        col_widths: xml_layout.col_widths,
        row_heights: xml_layout.row_heights,
        freeze_rows: xml_layout.freeze_rows,
        freeze_cols: xml_layout.freeze_cols,
        styles: style_palette,
    };

    Ok(build_spreadsheet_doc(
        "xlsx",
        sheets,
        active_sheet,
        bounds,
        layout,
        |r, c| {
            let abs = (sr.saturating_add(r as u32), sc.saturating_add(c as u32));
            let sid = cell_sids.get(&abs).copied();
            let style_idx = sid.and_then(|id| sid_to_compact.get(&id).copied().flatten());
            if let Some((raw, formula)) = window.get(&abs) {
                let fmt = sid
                    .and_then(|id| palette_src.get(id))
                    .and_then(|st| st.number_format.as_ref())
                    .map(|nf| nf.format_code.as_str())
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("general"));
                SheetCellData {
                    val: raw.format_display(fmt),
                    formula: formula.clone(),
                    style_idx,
                    is_numeric: raw.is_numeric(),
                }
            } else {
                SheetCellData {
                    val: String::new(),
                    formula: None,
                    style_idx,
                    is_numeric: false,
                }
            }
        },
    ))
}

fn inspect_spreadsheet(
    format: &str,
    bytes: &[u8],
    requested_sheet: Option<&str>,
) -> Result<Value, OfficeInspectError> {
    if format == "xlsx" {
        return inspect_xlsx(bytes, requested_sheet);
    }
    if format == "ods" {
        verify_zip_inflated_bounds(bytes)?;
        verify_ods_repeat_bounds(bytes)?;
        let mut workbook: Ods<Cursor<&[u8]>> =
            open_workbook_from_rs(Cursor::new(bytes)).map_err(|err| {
                OfficeInspectError::new("invalid_document", format!("unable to parse ods: {err}"))
            })?;
        let all_sheets = workbook.sheet_names().to_vec();
        if all_sheets.is_empty() {
            return Ok(empty_spreadsheet_doc(format));
        }
        let active_sheet = select_active_sheet(&all_sheets, requested_sheet)?;
        let sheets = cap_sheet_names(all_sheets);
        let range = workbook.worksheet_range(&active_sheet).map_err(|err| {
            OfficeInspectError::new(
                "invalid_document",
                format!("unable to read sheet {active_sheet}: {err}"),
            )
        })?;
        let formulas = workbook.worksheet_formula(&active_sheet).ok();
        let (start_row, start_col) = range.start().unwrap_or((0, 0));
        let (total_rows, total_cols) = range.get_size();
        return Ok(build_spreadsheet_doc(
            format,
            sheets,
            active_sheet,
            SpreadsheetBounds {
                start_row,
                start_col,
                total_rows,
                total_cols,
            },
            SpreadsheetLayout::default(),
            |r, c| {
                let cell = range.get((r, c));
                let val = cell.map(format_cell_value).unwrap_or_default();
                let is_numeric = matches!(cell, Some(Data::Int(_) | Data::Float(_)));
                let formula = formulas.as_ref().and_then(|f| {
                    f.get_value((
                        start_row.saturating_add(r as u32),
                        start_col.saturating_add(c as u32),
                    ))
                    .cloned()
                });
                SheetCellData {
                    val,
                    formula,
                    style_idx: None,
                    is_numeric,
                }
            },
        ));
    }

    // Legacy `.xls`: cap total allocated cells via XlsOptions::max_cells.
    let mut opts = XlsOptions::default();
    opts.max_cells = MAX_SPREADSHEET_DENSE_CELLS;
    let mut workbook = Xls::new_with_options(Cursor::new(bytes), opts).map_err(|err| {
        let code = if err.to_string().contains("max") || err.to_string().contains("limit") {
            "document_limit_exceeded"
        } else {
            "invalid_document"
        };
        OfficeInspectError::new(code, format!("unable to parse xls: {err}"))
    })?;
    let all_sheets = workbook.sheet_names().to_vec();
    if all_sheets.is_empty() {
        return Ok(empty_spreadsheet_doc(format));
    }
    let active_sheet = select_active_sheet(&all_sheets, requested_sheet)?;
    let sheets = cap_sheet_names(all_sheets);
    let range = workbook.worksheet_range(&active_sheet).map_err(|err| {
        OfficeInspectError::new(
            "invalid_document",
            format!("unable to read sheet {active_sheet}: {err}"),
        )
    })?;
    let formulas = workbook.worksheet_formula(&active_sheet).ok();
    let (start_row, start_col) = range.start().unwrap_or((0, 0));
    let (mut total_rows, mut total_cols) = range.get_size();
    let raw_merges = workbook
        .merge_cells_by_sheet_name(&active_sheet)
        .unwrap_or_default();
    if total_rows > 0 && total_cols > 0 {
        let win_r_end = start_row.saturating_add(MAX_SHEET_ROWS as u32);
        let win_c_end = start_col.saturating_add(MAX_SHEET_COLS as u32);
        for dim in &raw_merges {
            let (mr1, mc1) = (dim.start.0.min(dim.end.0), dim.start.1.min(dim.end.1));
            let (mr2, mc2) = (dim.start.0.max(dim.end.0), dim.start.1.max(dim.end.1));
            if mr1 >= start_row && mr1 < win_r_end && mc1 >= start_col && mc1 < win_c_end {
                let span_r = (mr2.min(win_r_end - 1).saturating_sub(start_row) as usize) + 1;
                let span_c = (mc2.min(win_c_end - 1).saturating_sub(start_col) as usize) + 1;
                total_rows = total_rows.max(span_r);
                total_cols = total_cols.max(span_c);
            }
        }
    }
    let max_rows = total_rows.min(MAX_SHEET_ROWS);
    let max_cols = total_cols.min(MAX_SHEET_COLS);
    let layout = SpreadsheetLayout {
        merges: clip_merges_to_window(&raw_merges, start_row, start_col, max_rows, max_cols),
        ..SpreadsheetLayout::default()
    };
    Ok(build_spreadsheet_doc(
        format,
        sheets,
        active_sheet,
        SpreadsheetBounds {
            start_row,
            start_col,
            total_rows,
            total_cols,
        },
        layout,
        |r, c| {
            let cell = range.get((r, c));
            let val = cell.map(format_cell_value).unwrap_or_default();
            let is_numeric = matches!(cell, Some(Data::Int(_) | Data::Float(_)));
            let formula = formulas.as_ref().and_then(|f| {
                f.get_value((
                    start_row.saturating_add(r as u32),
                    start_col.saturating_add(c as u32),
                ))
                .cloned()
            });
            SheetCellData {
                val,
                formula,
                style_idx: None,
                is_numeric,
            }
        },
    ))
}

fn format_excel_datetime(dt: &ExcelDateTime) -> String {
    let raw = dt.as_f64();
    if !raw.is_finite() {
        return dt.to_string();
    }
    if dt.is_duration() {
        let total_secs = (raw.abs() * 86_400.0).round() as u64;
        let h = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        let s = total_secs % 60;
        let sign = if raw < 0.0 && total_secs > 0 { "-" } else { "" };
        return format!("{sign}{h:02}:{m:02}:{s:02}");
    }
    let (y, m, d, hh, mm, ss, _) = dt.to_ymd_hms_milli();
    if (0.0..1.0).contains(&raw) {
        format!("{hh:02}:{mm:02}:{ss:02}")
    } else if hh == 0 && mm == 0 && ss == 0 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
    }
}

fn format_with_thousands(num_str: &str) -> String {
    let (sign, rest) = match num_str.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", num_str),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, ch) in int_part.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let int_grouped: String = grouped.chars().rev().collect();
    match frac_part {
        Some(f) => format!("{sign}{int_grouped}.{f}"),
        None => format!("{sign}{int_grouped}"),
    }
}

fn normalize_negative_zero(s: String) -> String {
    if let Some(rest) = s.strip_prefix('-')
        && rest.chars().any(|c| c.is_ascii_digit())
        && rest
            .chars()
            .filter(|c| c.is_ascii_digit())
            .all(|c| c == '0')
    {
        return rest.to_owned();
    }
    s
}

fn detect_currency_symbol(ch: char) -> Option<&'static str> {
    match ch {
        '¥' | '￥' => Some("¥"),
        '$' => Some("$"),
        '€' => Some("€"),
        '£' => Some("£"),
        _ => None,
    }
}

fn format_number_with_format(f: f64, fmt_code: Option<&str>) -> String {
    if !f.is_finite() {
        return f.to_string();
    }
    if let Some(code) = fmt_code {
        // Inspect the primary positive section (before ';'), stripping bracket
        // directives like `[Red]` / `[$¥-804]`, layout skips (`_c`/`*c`),
        // escapes (`\c`), and quoted literals.
        let section = code.split(';').next().unwrap_or(code);
        let mut currency: Option<&'static str> = None;
        let mut stripped = String::with_capacity(section.len());
        let mut in_quotes = false;
        let mut in_brackets = false;
        let mut bracket_buf = String::new();
        let mut escaped = false;
        let mut skip_next = false;
        for ch in section.chars() {
            if skip_next {
                skip_next = false;
                continue;
            }
            if in_quotes {
                if ch == '"' {
                    in_quotes = false;
                } else if currency.is_none() {
                    currency = detect_currency_symbol(ch);
                }
                continue;
            }
            if escaped {
                escaped = false;
                if currency.is_none() {
                    currency = detect_currency_symbol(ch);
                }
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '_' || ch == '*' {
                skip_next = true;
                continue;
            }
            if ch == '"' {
                in_quotes = true;
                continue;
            }
            if ch == '[' {
                in_brackets = true;
                bracket_buf.clear();
                continue;
            }
            if ch == ']' && in_brackets {
                in_brackets = false;
                if let Some(rest) = bracket_buf.strip_prefix('$') {
                    let sym = rest.split('-').next().unwrap_or("");
                    currency = match sym {
                        "¥" | "￥" => Some("¥"),
                        "$" => Some("$"),
                        "€" => Some("€"),
                        "£" => Some("£"),
                        _ => currency,
                    };
                }
                continue;
            }
            if in_brackets {
                bracket_buf.push(ch);
                continue;
            }
            if currency.is_none() {
                currency = detect_currency_symbol(ch);
            }
            stripped.push(ch);
        }

        let is_scientific = stripped.contains("E+")
            || stripped.contains("E-")
            || stripped.contains("e+")
            || stripped.contains("e-");
        if is_scientific {
            let dec = stripped
                .split_once('.')
                .map(|(_, frac)| {
                    frac.chars()
                        .take_while(|c| matches!(c, '0' | '#' | '?'))
                        .count()
                        .min(8)
                })
                .unwrap_or(2);
            return normalize_negative_zero(format!("{f:.dec$E}"));
        }

        let is_percent = stripped.contains('%');
        // Distinguish grouping commas (between digit placeholders) from Excel's
        // trailing scaling commas (immediately after the last digit placeholder).
        let chars: Vec<char> = stripped.chars().collect();
        let last_digit_pos = chars.iter().rposition(|c| matches!(c, '0' | '#' | '?'));
        let mut scale_commas: i32 = 0;
        let mut has_comma = false;
        if let Some(last_d) = last_digit_pos {
            let mut idx = last_d + 1;
            while idx < chars.len() && chars[idx] == ',' {
                scale_commas += 1;
                idx += 1;
            }
            let first_d = chars
                .iter()
                .position(|c| matches!(c, '0' | '#' | '?'))
                .unwrap_or(last_d);
            has_comma = chars[first_d..last_d].contains(&',');
        }

        let decimals = stripped.split_once('.').map(|(_, frac)| {
            frac.chars()
                .take_while(|c| matches!(c, '0' | '#' | '?'))
                .count()
                .min(8)
        });
        if is_percent {
            let scaled = f * 100.0;
            let dec = decimals.unwrap_or(0);
            let s = normalize_negative_zero(format!("{scaled:.dec$}"));
            return format!("{s}%");
        }
        let has_digit_placeholder = last_digit_pos.is_some();
        if has_comma
            || scale_commas > 0
            || decimals.is_some()
            || currency.is_some()
            || has_digit_placeholder
        {
            let scaled = if scale_commas > 0 {
                f / 1000_f64.powi(scale_commas)
            } else {
                f
            };
            let dec = decimals.unwrap_or(0);
            let formatted = normalize_negative_zero(format!("{scaled:.dec$}"));
            let body = if has_comma {
                format_with_thousands(&formatted)
            } else {
                formatted
            };
            if let Some(sym) = currency {
                if let Some(neg) = body.strip_prefix('-') {
                    return format!("-{sym}{neg}");
                }
                return format!("{sym}{body}");
            }
            return body;
        }
    }
    if f.fract() == 0.0 && f.abs() < 1e15 {
        return normalize_negative_zero(format!("{f:.0}"));
    }
    let raw_str = normalize_negative_zero(f.to_string());
    // Trim common IEEE-754 decimal dust (e.g. 0.30000000000000004 -> 0.3)
    // while keeping f * 1e10 strictly below 2^52 so large floats are never corrupted.
    if f.abs() >= 1e-6 && f.abs() < 1e5 {
        let rounded = (f * 1e10).round() / 1e10;
        if (f - rounded).abs() <= 1e-12 * f.abs().max(1.0) {
            let rounded_str = normalize_negative_zero(rounded.to_string());
            if rounded_str.len() < raw_str.len() {
                return rounded_str;
            }
        }
    }
    raw_str
}

fn format_cell_value(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(n) => n.to_string(),
        Data::Float(f) => format_number_with_format(*f, None),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        Data::DateTime(dt) => format_excel_datetime(dt),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#{e:?}"),
    }
}

fn open_zip_checked(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>, OfficeInspectError> {
    let archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| {
        OfficeInspectError::new("invalid_document", "file is not a valid ZIP Office archive")
    })?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(OfficeInspectError::new(
            "document_limit_exceeded",
            "archive contains too many entries",
        ));
    }
    Ok(archive)
}

fn read_zip_entry_bounded(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    max_entry_bytes: usize,
    total_inflated: &mut usize,
) -> Result<Option<Vec<u8>>, OfficeInspectError> {
    if *total_inflated >= MAX_TOTAL_INFLATED_BYTES {
        return Err(OfficeInspectError::new(
            "document_limit_exceeded",
            "decompressed document exceeds preview limit",
        ));
    }
    let mut entry = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(_) => {
            return Err(OfficeInspectError::new(
                "invalid_document",
                format!("unable to open archive entry: {name}"),
            ));
        }
    };
    let remaining = MAX_TOTAL_INFLATED_BYTES.saturating_sub(*total_inflated);
    let effective_max = max_entry_bytes.min(remaining);
    let mut buf = Vec::new();
    let limit = (effective_max as u64).saturating_add(1);
    entry
        .by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|_| {
            OfficeInspectError::new(
                "invalid_document",
                format!("unable to decompress archive entry: {name}"),
            )
        })?;
    // Always charge actual decompressed bytes before returning any limit error
    // so repeated lookups cannot bypass MAX_TOTAL_INFLATED_BYTES.
    *total_inflated = total_inflated.saturating_add(buf.len());
    if *total_inflated > MAX_TOTAL_INFLATED_BYTES {
        return Err(OfficeInspectError::new(
            "document_limit_exceeded",
            "decompressed document exceeds preview limit",
        ));
    }
    if buf.len() > max_entry_bytes {
        return Err(OfficeInspectError::new(
            "document_limit_exceeded",
            format!("archive entry exceeds size limit: {name}"),
        ));
    }
    Ok(Some(buf))
}

fn normalize_zip_rel(base_dir: &str, target: &str) -> Option<String> {
    if target.is_empty()
        || target.contains("://")
        || target.starts_with("mailto:")
        || target.contains('\0')
    {
        return None;
    }
    let normalized_target = target.replace('\\', "/");
    let raw = if let Some(stripped) = normalized_target.strip_prefix('/') {
        stripped.to_owned()
    } else if base_dir.is_empty() {
        normalized_target
    } else {
        format!("{base_dir}/{normalized_target}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn append_general_ref_capped(
    dst: &mut String,
    r: &quick_xml::events::BytesRef<'_>,
    max_bytes: usize,
) {
    match r.as_ref() {
        "amp" => push_capped_char(dst, '&', max_bytes),
        "lt" => push_capped_char(dst, '<', max_bytes),
        "gt" => push_capped_char(dst, '>', max_bytes),
        "quot" => push_capped_char(dst, '"', max_bytes),
        "apos" => push_capped_char(dst, '\'', max_bytes),
        _ => {
            if let Ok(Some(ch)) = r.resolve_char_ref() {
                push_capped_char(dst, ch, max_bytes);
            }
        }
    }
}

fn parse_rels(xml: &[u8], base_dir: &str) -> HashMap<String, (String, String)> {
    let mut rels = HashMap::new();
    let mut reader = XmlReader::from_reader(xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e))
                if local_name(e.name().as_ref()) == "Relationship" =>
            {
                let mut id = None;
                let mut target = None;
                let mut rel_type = String::new();
                let mut external = false;
                for attr in e.attributes().flatten() {
                    let key = local_name(attr.key.as_ref());
                    let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    match key {
                        "Id" => id = Some(val.into_owned()),
                        "Target" => target = Some(val.into_owned()),
                        "Type" => rel_type = val.into_owned(),
                        "TargetMode" if val.eq_ignore_ascii_case("external") => external = true,
                        _ => {}
                    }
                }
                if !external
                    && let (Some(id), Some(target)) = (id, target)
                    && let Some(resolved) = normalize_zip_rel(base_dir, &target)
                {
                    rels.insert(id, (resolved, rel_type));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    rels
}

struct ImageBudgetState {
    count: usize,
    total_bytes: usize,
    skipped: usize,
    rejected: HashSet<String>,
}

impl ImageBudgetState {
    fn new() -> Self {
        Self {
            count: 0,
            total_bytes: 0,
            skipped: 0,
            rejected: HashSet::new(),
        }
    }

    fn load_embedded(
        &mut self,
        archive: &mut ZipArchive<Cursor<&[u8]>>,
        zip_path: &str,
        total_inflated: &mut usize,
    ) -> Result<Option<Value>, OfficeInspectError> {
        if self.count >= MAX_EMBEDDED_IMAGES || self.rejected.contains(zip_path) {
            self.skipped += 1;
            return Ok(None);
        }
        let bytes = match read_zip_entry_bounded(
            archive,
            zip_path,
            MAX_EMBEDDED_IMAGE_BYTES,
            total_inflated,
        ) {
            Ok(Some(b)) => b,
            Ok(None) => {
                self.rejected.insert(zip_path.to_owned());
                self.skipped += 1;
                return Ok(None);
            }
            Err(err) => {
                if *total_inflated > MAX_TOTAL_INFLATED_BYTES {
                    return Err(err);
                }
                self.rejected.insert(zip_path.to_owned());
                self.skipped += 1;
                return Ok(None);
            }
        };
        if self.total_bytes.saturating_add(bytes.len()) > MAX_EMBEDDED_IMAGE_TOTAL_BYTES {
            self.skipped += 1;
            return Ok(None);
        }
        let Ok(info) = crate::images::inspect(&bytes) else {
            self.rejected.insert(zip_path.to_owned());
            self.skipped += 1;
            return Ok(None);
        };
        self.count += 1;
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        Ok(Some(json!({
            "type": "image",
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "data_base64": BASE64.encode(&bytes),
        })))
    }
}

fn docx_heading_level(style_val: &str) -> Option<u8> {
    let trimmed = style_val.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("heading") {
        let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u8>()
            && (1..=6).contains(&n)
        {
            return Some(n);
        }
    }
    if lower == "title" {
        return Some(1);
    }
    if lower == "subtitle" {
        return Some(2);
    }
    // Localized Word documents sometimes store heading style IDs as "1".."6".
    if trimmed.len() == 1
        && let Ok(n) = trimmed.parse::<u8>()
        && (1..=6).contains(&n)
    {
        return Some(n);
    }
    None
}

fn inspect_docx(bytes: &[u8]) -> Result<Value, OfficeInspectError> {
    let mut archive = open_zip_checked(bytes)?;
    let mut total_inflated = 0usize;
    let doc_xml = read_zip_entry_bounded(
        &mut archive,
        "word/document.xml",
        MAX_XML_ENTRY_BYTES,
        &mut total_inflated,
    )?
    .ok_or_else(|| OfficeInspectError::new("invalid_document", "DOCX missing word/document.xml"))?;
    let rels = read_zip_entry_bounded(
        &mut archive,
        "word/_rels/document.xml.rels",
        MAX_XML_ENTRY_BYTES,
        &mut total_inflated,
    )?
    .map(|b| parse_rels(&b, "word"))
    .unwrap_or_default();

    enum ParsedBlock {
        Heading { level: u8, text: String },
        Paragraph { text: String, list: bool },
        Table { rows: Vec<Vec<String>> },
        ImageRel { rel_id: String },
    }

    let mut parsed: Vec<ParsedBlock> = Vec::new();
    let mut truncated = false;
    let mut text_bytes = 0usize;

    let mut reader = XmlReader::from_reader(doc_xml.as_slice());
    let mut buf = Vec::new();
    let mut in_body = false;
    let mut p_depth = 0usize;
    let mut in_t = false;
    let mut in_tbl_depth = 0usize;
    let mut in_tr = false;
    let mut in_tc = false;
    let mut p_text = String::new();
    let mut p_heading: Option<u8> = None;
    let mut p_list = false;
    let mut p_images: Vec<String> = Vec::new();
    let mut cur_table: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();

    loop {
        if parsed.len() >= MAX_DOCX_BLOCKS || text_bytes >= MAX_TEXT_TOTAL_BYTES {
            truncated = true;
            // Flush any partially accumulated table rows so a large table does
            // not disappear completely when truncated mid-table.
            if !cur_row.is_empty() && cur_table.len() < MAX_TABLE_ROWS {
                cur_table.push(std::mem::take(&mut cur_row));
            }
            if !cur_table.is_empty() {
                parsed.push(ParsedBlock::Table {
                    rows: std::mem::take(&mut cur_table),
                });
            }
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "body" => in_body = true,
                    "tbl" if in_body => {
                        if in_tbl_depth == 0 {
                            cur_table.clear();
                        }
                        in_tbl_depth += 1;
                    }
                    "tr" if in_tbl_depth == 1 => {
                        in_tr = true;
                        cur_row.clear();
                    }
                    "tc" if in_tbl_depth == 1 && in_tr => {
                        in_tc = true;
                        cur_cell.clear();
                    }
                    "p" if in_body && in_tbl_depth == 0 => {
                        if p_depth == 0 {
                            p_text.clear();
                            p_heading = None;
                            p_list = false;
                            p_images.clear();
                        } else if !p_text.is_empty() && !p_text.ends_with('\n') {
                            push_capped_char(&mut p_text, '\n', MAX_ELEMENT_TEXT_BYTES);
                        }
                        p_depth += 1;
                    }
                    "p" if in_tc && !cur_cell.is_empty() && !cur_cell.ends_with('\n') => {
                        push_capped_char(&mut cur_cell, '\n', MAX_ELEMENT_TEXT_BYTES);
                    }
                    "pStyle" if p_depth == 1 => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "val"
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                p_heading = docx_heading_level(&v);
                            }
                        }
                    }
                    "numPr" if p_depth == 1 => {
                        p_list = true;
                    }
                    "t" if p_depth > 0 || in_tc => {
                        in_t = true;
                    }
                    "blip" | "imagedata" if p_depth > 0 => {
                        for attr in e.attributes().flatten() {
                            let key = local_name(attr.key.as_ref());
                            if matches!(key, "embed" | "id")
                                && p_images.len() < MAX_IMAGE_REFS_PER_CONTAINER
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                p_images.push(v.into_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "pStyle" if p_depth == 1 => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "val"
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                p_heading = docx_heading_level(&v);
                            }
                        }
                    }
                    "numPr" if p_depth == 1 => {
                        p_list = true;
                    }
                    "br" | "cr" => {
                        if in_tc {
                            push_capped_char(&mut cur_cell, '\n', MAX_ELEMENT_TEXT_BYTES);
                        } else if p_depth > 0 {
                            push_capped_char(&mut p_text, '\n', MAX_ELEMENT_TEXT_BYTES);
                        }
                    }
                    "tab" => {
                        if in_tc {
                            push_capped_char(&mut cur_cell, '\t', MAX_ELEMENT_TEXT_BYTES);
                        } else if p_depth > 0 {
                            push_capped_char(&mut p_text, '\t', MAX_ELEMENT_TEXT_BYTES);
                        }
                    }
                    "blip" | "imagedata" if p_depth > 0 => {
                        for attr in e.attributes().flatten() {
                            let key = local_name(attr.key.as_ref());
                            if matches!(key, "embed" | "id")
                                && p_images.len() < MAX_IMAGE_REFS_PER_CONTAINER
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                p_images.push(v.into_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_t => {
                let text = e.as_ref();
                if in_tc {
                    push_capped_str(&mut cur_cell, text, MAX_ELEMENT_TEXT_BYTES);
                } else if p_depth > 0 {
                    push_capped_str(&mut p_text, text, MAX_ELEMENT_TEXT_BYTES);
                }
            }
            Ok(Event::GeneralRef(r)) if in_t => {
                if in_tc {
                    append_general_ref_capped(&mut cur_cell, &r, MAX_ELEMENT_TEXT_BYTES);
                } else if p_depth > 0 {
                    append_general_ref_capped(&mut p_text, &r, MAX_ELEMENT_TEXT_BYTES);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "body" => in_body = false,
                    "t" => in_t = false,
                    "p" if p_depth > 0 && in_tbl_depth == 0 => {
                        p_depth -= 1;
                        if p_depth == 0 {
                            let trimmed = p_text.trim();
                            if !trimmed.is_empty() {
                                text_bytes =
                                    text_bytes.saturating_add(trimmed.len().saturating_add(32));
                                if let Some(level) = p_heading {
                                    parsed.push(ParsedBlock::Heading {
                                        level,
                                        text: trimmed.to_owned(),
                                    });
                                } else {
                                    parsed.push(ParsedBlock::Paragraph {
                                        text: trimmed.to_owned(),
                                        list: p_list,
                                    });
                                }
                            }
                            for rel_id in p_images.drain(..) {
                                if parsed.len() >= MAX_DOCX_BLOCKS {
                                    truncated = true;
                                    break;
                                }
                                parsed.push(ParsedBlock::ImageRel { rel_id });
                            }
                        } else if !p_text.is_empty() && !p_text.ends_with('\n') {
                            push_capped_char(&mut p_text, '\n', MAX_ELEMENT_TEXT_BYTES);
                        }
                    }
                    "tc" if in_tbl_depth == 1 && in_tc => {
                        in_tc = false;
                        if cur_row.len() < MAX_TABLE_COLS {
                            let trimmed = cur_cell.trim().to_owned();
                            text_bytes =
                                text_bytes.saturating_add(trimmed.len().saturating_add(16));
                            cur_row.push(trimmed);
                        }
                    }
                    "tr" if in_tbl_depth == 1 && in_tr => {
                        in_tr = false;
                        if cur_table.len() < MAX_TABLE_ROWS && !cur_row.is_empty() {
                            text_bytes = text_bytes.saturating_add(8);
                            cur_table.push(std::mem::take(&mut cur_row));
                        }
                    }
                    "tbl" if in_tbl_depth > 0 => {
                        in_tbl_depth -= 1;
                        if in_tbl_depth == 0 && !cur_table.is_empty() {
                            parsed.push(ParsedBlock::Table {
                                rows: std::mem::take(&mut cur_table),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                return Err(OfficeInspectError::new(
                    "invalid_document",
                    "malformed XML in word/document.xml",
                ));
            }
            _ => {}
        }
        buf.clear();
    }

    let mut img_budget = ImageBudgetState::new();
    let mut blocks_out: Vec<Value> = Vec::with_capacity(parsed.len());
    for block in parsed {
        match block {
            ParsedBlock::Heading { level, text } => {
                blocks_out.push(json!({"type": "heading", "level": level, "text": text}));
            }
            ParsedBlock::Paragraph { text, list } => {
                if list {
                    blocks_out.push(json!({"type": "paragraph", "text": text, "list": true}));
                } else {
                    blocks_out.push(json!({"type": "paragraph", "text": text}));
                }
            }
            ParsedBlock::Table { rows } => {
                blocks_out.push(json!({"type": "table", "rows": rows}));
            }
            ParsedBlock::ImageRel { rel_id } => {
                if let Some((zip_path, _)) = rels.get(&rel_id)
                    && let Some(img_block) =
                        img_budget.load_embedded(&mut archive, zip_path, &mut total_inflated)?
                {
                    blocks_out.push(img_block);
                }
            }
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    if truncated {
        warnings.push("文档篇幅较长，已按只读预览上限截断后续内容。".into());
    }
    if img_budget.skipped > 0 {
        warnings.push(format!(
            "有 {} 张内嵌图片超出体积/数量上限或格式不受支持，未在预览中展开。",
            img_budget.skipped
        ));
    }

    let mut doc = json!({
        "format": "docx",
        "kind": "word",
        "blocks": blocks_out,
        "truncated": truncated,
        "warnings": warnings,
    });
    enforce_json_frame_budget(
        &mut doc,
        "blocks",
        "truncated",
        "文档篇幅较长，已按只读预览上限截断后续内容。",
    );
    Ok(doc)
}

fn discover_pptx_slides(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    total_inflated: &mut usize,
) -> Result<Vec<String>, OfficeInspectError> {
    let pres_xml = read_zip_entry_bounded(
        archive,
        "ppt/presentation.xml",
        MAX_XML_ENTRY_BYTES,
        total_inflated,
    )?;
    let pres_rels = read_zip_entry_bounded(
        archive,
        "ppt/_rels/presentation.xml.rels",
        MAX_XML_ENTRY_BYTES,
        total_inflated,
    )?
    .map(|b| parse_rels(&b, "ppt"))
    .unwrap_or_default();

    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(xml) = pres_xml {
        let mut reader = XmlReader::from_reader(xml.as_slice());
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e) | Event::Empty(e))
                    if local_name(e.name().as_ref()) == "sldId" =>
                {
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == "id"
                            && attr.key.as_ref().contains(':')
                            && let Ok(rid) =
                                attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            && let Some((path, _)) = pres_rels.get(rid.as_ref())
                            && seen.insert(path.clone())
                        {
                            ordered.push(path.clone());
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    if !ordered.is_empty() {
        return Ok(ordered);
    }

    // Fallback: enumerate `ppt/slides/slideN.xml` numerically.
    let mut fallback: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        let Ok(file) = archive.by_index(i) else {
            continue;
        };
        let Ok(name) = file.name() else {
            continue;
        };
        let name = name.into_owned();
        if let Some(rest) = name.strip_prefix("ppt/slides/slide")
            && let Some(num_str) = rest.strip_suffix(".xml")
            && let Ok(num) = num_str.parse::<u32>()
        {
            fallback.push((num, name));
        }
    }
    fallback.sort_by_key(|(num, _)| *num);
    Ok(fallback.into_iter().map(|(_, name)| name).collect())
}

struct ParsedSlideXml {
    title: Option<String>,
    paragraphs: Vec<String>,
    tables: Vec<Vec<Vec<String>>>,
    image_rels: Vec<String>,
}

fn parse_pptx_slide_xml(xml: &[u8]) -> Result<ParsedSlideXml, OfficeInspectError> {
    let mut reader = XmlReader::from_reader(xml);
    let mut buf = Vec::new();
    let mut title: Option<String> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut tables: Vec<Vec<Vec<String>>> = Vec::new();
    let mut image_rels: Vec<String> = Vec::new();

    let mut in_sp = false;
    let mut sp_is_title = false;
    let mut in_tbl_depth = 0usize;
    let mut in_tr = false;
    let mut in_tc = false;
    let mut in_p = false;
    let mut in_t = false;
    let mut cur_p = String::new();
    let mut cur_table: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();
    let mut slide_bytes = 0usize;

    loop {
        if slide_bytes >= MAX_TEXT_TOTAL_BYTES {
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "sp" if in_tbl_depth == 0 => {
                        in_sp = true;
                        sp_is_title = false;
                    }
                    "ph" if in_sp => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "type"
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                && matches!(v.as_ref(), "title" | "ctrTitle")
                            {
                                sp_is_title = true;
                            }
                        }
                    }
                    "tbl" => {
                        if in_tbl_depth == 0 {
                            cur_table.clear();
                        }
                        in_tbl_depth += 1;
                    }
                    "tr" if in_tbl_depth == 1 => {
                        in_tr = true;
                        cur_row.clear();
                    }
                    "tc" if in_tbl_depth == 1 && in_tr => {
                        in_tc = true;
                        cur_cell.clear();
                    }
                    "p" if in_tc && !cur_cell.is_empty() && !cur_cell.ends_with('\n') => {
                        push_capped_char(&mut cur_cell, '\n', MAX_ELEMENT_TEXT_BYTES);
                    }
                    "p" if in_tbl_depth == 0 => {
                        in_p = true;
                        cur_p.clear();
                    }
                    "t" if in_p || in_tc => {
                        in_t = true;
                    }
                    "blip" => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "embed"
                                && image_rels.len() < MAX_IMAGE_REFS_PER_CONTAINER
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                image_rels.push(v.into_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "ph" if in_sp => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "type"
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                && matches!(v.as_ref(), "title" | "ctrTitle")
                            {
                                sp_is_title = true;
                            }
                        }
                    }
                    "br" => {
                        if in_tc {
                            push_capped_char(&mut cur_cell, '\n', MAX_ELEMENT_TEXT_BYTES);
                        } else if in_p {
                            push_capped_char(&mut cur_p, '\n', MAX_ELEMENT_TEXT_BYTES);
                        }
                    }
                    "blip" => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "embed"
                                && image_rels.len() < MAX_IMAGE_REFS_PER_CONTAINER
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            {
                                image_rels.push(v.into_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_t => {
                let text = e.as_ref();
                if in_tc {
                    push_capped_str(&mut cur_cell, text, MAX_ELEMENT_TEXT_BYTES);
                } else if in_p {
                    push_capped_str(&mut cur_p, text, MAX_ELEMENT_TEXT_BYTES);
                }
            }
            Ok(Event::GeneralRef(r)) if in_t => {
                if in_tc {
                    append_general_ref_capped(&mut cur_cell, &r, MAX_ELEMENT_TEXT_BYTES);
                } else if in_p {
                    append_general_ref_capped(&mut cur_p, &r, MAX_ELEMENT_TEXT_BYTES);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "sp" if in_tbl_depth == 0 => {
                        in_sp = false;
                        sp_is_title = false;
                    }
                    "t" => in_t = false,
                    "p" if in_p && in_tbl_depth == 0 => {
                        in_p = false;
                        let trimmed = cur_p.trim();
                        if !trimmed.is_empty() {
                            slide_bytes =
                                slide_bytes.saturating_add(trimmed.len().saturating_add(16));
                            if sp_is_title && title.is_none() {
                                title = Some(trimmed.to_owned());
                            } else if paragraphs.len() < MAX_SLIDE_PARAGRAPHS {
                                paragraphs.push(trimmed.to_owned());
                            }
                        }
                    }
                    "tc" if in_tbl_depth == 1 && in_tc => {
                        in_tc = false;
                        if cur_row.len() < MAX_TABLE_COLS {
                            let trimmed = cur_cell.trim().to_owned();
                            slide_bytes =
                                slide_bytes.saturating_add(trimmed.len().saturating_add(16));
                            cur_row.push(trimmed);
                        }
                    }
                    "tr" if in_tbl_depth == 1 && in_tr => {
                        in_tr = false;
                        if cur_table.len() < MAX_TABLE_ROWS && !cur_row.is_empty() {
                            cur_table.push(std::mem::take(&mut cur_row));
                        }
                    }
                    "tbl" if in_tbl_depth > 0 => {
                        in_tbl_depth -= 1;
                        if in_tbl_depth == 0 && !cur_table.is_empty() {
                            tables.push(std::mem::take(&mut cur_table));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                return Err(OfficeInspectError::new(
                    "invalid_document",
                    "malformed XML in PPTX slide",
                ));
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(ParsedSlideXml {
        title,
        paragraphs,
        tables,
        image_rels,
    })
}

fn parse_pptx_notes_xml(xml: &[u8]) -> String {
    let mut reader = XmlReader::from_reader(xml);
    let mut buf = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    let mut cur = String::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut in_slidenum = false;

    loop {
        if total_bytes >= MAX_ELEMENT_TEXT_BYTES {
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "fld" => {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "type"
                                && let Ok(v) =
                                    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                && v.as_ref() == "slidenum"
                            {
                                in_slidenum = true;
                            }
                        }
                    }
                    "p" => {
                        in_p = true;
                        cur.clear();
                    }
                    "t" if in_p && !in_slidenum => in_t = true,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_t => {
                push_capped_str(&mut cur, e.as_ref(), MAX_ELEMENT_TEXT_BYTES);
            }
            Ok(Event::GeneralRef(r)) if in_t => {
                append_general_ref_capped(&mut cur, &r, MAX_ELEMENT_TEXT_BYTES);
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let tag = local_name(name.as_ref());
                match tag {
                    "fld" => in_slidenum = false,
                    "t" => in_t = false,
                    "p" if in_p => {
                        in_p = false;
                        let trimmed = cur.trim();
                        if !trimmed.is_empty() {
                            total_bytes =
                                total_bytes.saturating_add(trimmed.len().saturating_add(1));
                            lines.push(trimmed.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    lines.join("\n")
}

fn inspect_pptx(bytes: &[u8]) -> Result<Value, OfficeInspectError> {
    let mut archive = open_zip_checked(bytes)?;
    let mut total_inflated = 0usize;
    let slide_paths = discover_pptx_slides(&mut archive, &mut total_inflated)?;
    if slide_paths.is_empty() {
        return Err(OfficeInspectError::new(
            "invalid_document",
            "PPTX contains no readable slides",
        ));
    }

    let total_slides = slide_paths.len();
    let mut truncated = total_slides > MAX_PPTX_SLIDES;
    let mut text_bytes = 0usize;
    let mut img_budget = ImageBudgetState::new();
    let mut slides_out: Vec<Value> = Vec::new();

    for (idx, slide_path) in slide_paths.iter().take(MAX_PPTX_SLIDES).enumerate() {
        if text_bytes >= MAX_TEXT_TOTAL_BYTES {
            truncated = true;
            break;
        }
        let Some(slide_xml) = read_zip_entry_bounded(
            &mut archive,
            slide_path,
            MAX_XML_ENTRY_BYTES,
            &mut total_inflated,
        )?
        else {
            continue;
        };
        let ParsedSlideXml {
            title,
            paragraphs,
            tables,
            image_rels,
        } = parse_pptx_slide_xml(&slide_xml)?;
        let (base_dir, file_name) = match slide_path.rsplit_once('/') {
            Some((dir, name)) => (dir, name),
            None => ("", slide_path.as_str()),
        };
        let rels_path = if base_dir.is_empty() {
            format!("_rels/{file_name}.rels")
        } else {
            format!("{base_dir}/_rels/{file_name}.rels")
        };
        let slide_rels = read_zip_entry_bounded(
            &mut archive,
            &rels_path,
            MAX_XML_ENTRY_BYTES,
            &mut total_inflated,
        )?
        .map(|b| parse_rels(&b, base_dir))
        .unwrap_or_default();

        let mut images = Vec::new();
        for rid in image_rels {
            if let Some((zip_path, _)) = slide_rels.get(&rid)
                && let Some(img) =
                    img_budget.load_embedded(&mut archive, zip_path, &mut total_inflated)?
            {
                images.push(img);
            }
        }

        let notes = slide_rels
            .values()
            .find(|(_, rel_type)| rel_type.ends_with("/notesSlide"))
            .and_then(|(notes_path, _)| {
                read_zip_entry_bounded(
                    &mut archive,
                    notes_path,
                    MAX_XML_ENTRY_BYTES,
                    &mut total_inflated,
                )
                .ok()
                .flatten()
            })
            .map(|xml| parse_pptx_notes_xml(&xml))
            .filter(|s| !s.is_empty());

        let tables_bytes: usize = tables
            .iter()
            .flat_map(|t| t.iter())
            .flat_map(|r| r.iter())
            .map(|cell| cell.len().saturating_add(16))
            .sum();
        text_bytes = text_bytes
            .saturating_add(title.as_ref().map_or(0, |s| s.len().saturating_add(16)))
            .saturating_add(
                paragraphs
                    .iter()
                    .map(|p| p.len().saturating_add(16))
                    .sum::<usize>(),
            )
            .saturating_add(tables_bytes)
            .saturating_add(notes.as_ref().map_or(0, |s| s.len().saturating_add(16)))
            .saturating_add(64);

        slides_out.push(json!({
            "index": idx + 1,
            "title": title,
            "paragraphs": paragraphs,
            "tables": tables,
            "images": images,
            "notes": notes,
        }));
    }

    let mut warnings: Vec<String> = Vec::new();
    if truncated {
        warnings.push(format!(
            "演示文稿共 {total_slides} 页，已按预览上限截断后续页面。"
        ));
    }
    if img_budget.skipped > 0 {
        warnings.push(format!(
            "有 {} 张内嵌图片超出体积/数量上限或格式不受支持，未在预览中展开。",
            img_budget.skipped
        ));
    }

    let mut doc = json!({
        "format": "pptx",
        "kind": "presentation",
        "slide_count": total_slides,
        "slides": slides_out,
        "truncated": truncated,
        "warnings": warnings,
    });
    enforce_json_frame_budget(
        &mut doc,
        "slides",
        "truncated",
        "演示文稿内容较多，已按预览字节上限截断后续页面。",
    );
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            for (name, data) in entries {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn tiny_png() -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[255; 16]).unwrap();
        }
        out
    }

    #[test]
    fn docx_extracts_headings_paragraphs_tables_and_embedded_png() {
        let png = tiny_png();
        let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Architecture Plan</w:t></w:r></w:p>
    <w:p><w:pPr><w:numPr/></w:pPr><w:r><w:t>Keep core minimal &amp; safe</w:t></w:r></w:p>
    <w:tbl>
      <w:tr><w:tc><w:p><w:r><w:t>Module</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Owner</w:t></w:r></w:p></w:tc></w:tr>
      <w:tr><w:tc><w:p><w:r><w:t>office_inspect</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Core</w:t></w:r></w:p></w:tc></w:tr>
    </w:tbl>
    <w:p><w:r><w:drawing><a:blip r:embed="rIdImg1"/></w:drawing></w:r></w:p>
  </w:body>
</w:document>"#;
        let rels_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/chart.png"/>
</Relationships>"#;
        let bytes = build_zip(&[
            ("word/document.xml", doc_xml),
            ("word/_rels/document.xml.rels", rels_xml),
            ("word/media/chart.png", &png),
        ]);

        let result = inspect_document("docx", &bytes, None).unwrap();
        assert_eq!(result["kind"], "word");
        let blocks = result["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0]["type"], "heading");
        assert_eq!(blocks[0]["level"], 1);
        assert_eq!(blocks[0]["text"], "Architecture Plan");
        assert_eq!(blocks[1]["type"], "paragraph");
        assert_eq!(blocks[1]["list"], true);
        assert_eq!(blocks[1]["text"], "Keep core minimal & safe");
        assert_eq!(blocks[2]["type"], "table");
        assert_eq!(blocks[2]["rows"][1][0], "office_inspect");
        assert_eq!(blocks[3]["type"], "image");
        assert_eq!(blocks[3]["media_type"], "image/png");
        assert_eq!(blocks[3]["width"], 2);
    }

    #[test]
    fn pptx_preserves_deck_order_titles_tables_and_notes() {
        let pres_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rIdS2"/>
    <p:sldId id="257" r:id="rIdS1"/>
  </p:sldIdLst>
</p:presentation>"#;
        let pres_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdS1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rIdS2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
</Relationships>"#;
        let slide2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Cover Slide</a:t></a:r></a:p></p:txBody></p:sp>
    <p:sp><p:txBody><a:p><a:r><a:t>Subtitle point</a:t></a:r></a:p></p:txBody></p:sp>
  </p:spTree></p:cSld>
</p:sld>"#;
        let slide1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Second Slide</a:t></a:r></a:p></p:txBody></p:sp>
  </p:spTree></p:cSld>
</p:sld>"#;
        let slide1_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdN1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
</Relationships>"#;
        let notes1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
         xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody>
    <a:p><a:r><a:t>Mention Q4 latency drop.</a:t></a:r></a:p>
    <a:p><a:fld type="slidenum"><a:t>2</a:t></a:fld></a:p>
  </p:txBody></p:sp></p:spTree></p:cSld>
</p:notes>"#;
        let bytes = build_zip(&[
            ("ppt/presentation.xml", pres_xml),
            ("ppt/_rels/presentation.xml.rels", pres_rels),
            ("ppt/slides/slide1.xml", slide1),
            ("ppt/slides/_rels/slide1.xml.rels", slide1_rels),
            ("ppt/slides/slide2.xml", slide2),
            ("ppt/notesSlides/notesSlide1.xml", notes1),
        ]);

        let result = inspect_document("pptx", &bytes, None).unwrap();
        assert_eq!(result["kind"], "presentation");
        assert_eq!(result["slide_count"], 2);
        let slides = result["slides"].as_array().unwrap();
        assert_eq!(slides[0]["title"], "Cover Slide");
        assert_eq!(slides[0]["paragraphs"][0], "Subtitle point");
        assert_eq!(slides[1]["title"], "Second Slide");
        assert_eq!(slides[1]["notes"], "Mention Q4 latency drop.");
    }

    #[test]
    fn xlsx_extracts_sheets_values_and_formulas_and_rejects_invalid_sheet() {
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#;
        let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Summary" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;
        let shared = br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
  <si><t>Item</t></si>
  <si><t>Total</t></si>
</sst>"#;
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
    <row r="2"><c r="A2"><v>10</v></c><c r="B2"><f>A2*2</f><v>20</v></c></row>
  </sheetData>
</worksheet>"#;
        let bytes = build_zip(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_rels),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet1),
        ]);

        let result = inspect_document("xlsx", &bytes, None).unwrap();
        assert_eq!(result["kind"], "spreadsheet");
        assert_eq!(result["sheets"], json!(["Summary"]));
        assert_eq!(result["active_sheet"], "Summary");
        assert_eq!(result["rows"][0][0]["v"], "Item");
        assert_eq!(result["rows"][1][0]["v"], "10");
        assert_eq!(result["rows"][1][1]["v"], "20");
        assert_eq!(result["rows"][1][1]["f"], "=A2*2");

        let bad_sheet = inspect_document("xlsx", &bytes, Some("Missing")).unwrap_err();
        assert_eq!(bad_sheet.code, "invalid_sheet");
    }

    #[test]
    fn rejects_unsupported_empty_and_corrupt_documents() {
        assert_eq!(
            inspect_document("exe", b"data", None).unwrap_err().code,
            "unsupported_document_format"
        );
        assert_eq!(
            inspect_document("docx", b"", None).unwrap_err().code,
            "empty_document"
        );
        assert_eq!(
            inspect_document("docx", b"not a zip file", None)
                .unwrap_err()
                .code,
            "invalid_document"
        );
    }

    #[test]
    fn xlsx_zip_bomb_exceeding_inflated_budget_is_rejected() {
        // 9 MiB of zeros compresses to ~9 KiB in DEFLATE, well below the 16 MiB
        // input limit, but must be rejected before calamine inflates it.
        let huge = vec![b' '; MAX_XML_ENTRY_BYTES + 1024];
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(&huge).unwrap();
            zip.finish().unwrap();
        }
        let err = inspect_document("xlsx", cursor.get_ref(), None).unwrap_err();
        assert_eq!(err.code, "document_limit_exceeded");
    }

    #[test]
    fn docx_nested_textbox_preserves_outer_text_and_caps_repeated_blips_and_frame_bytes() {
        let oversized_img = vec![0u8; MAX_EMBEDDED_IMAGE_BYTES + 1024];
        let mut blips = String::new();
        for _ in 0..500 {
            blips.push_str(r#"<a:blip r:embed="rIdBig"/>"#);
        }
        let doc_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <w:body>
    <w:p>
      <w:r><w:t>Before box</w:t></w:r>
      <w:drawing><w:txbxContent><w:p><w:r><w:t>Inside box</w:t></w:r></w:p></w:txbxContent></w:drawing>
      <w:r><w:t>After box</w:t></w:r>
      {blips}
    </w:p>
  </w:body>
</w:document>"#
        );
        let rels_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdBig" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/big.png"/>
</Relationships>"#;
        let bytes = build_zip(&[
            ("word/document.xml", doc_xml.as_bytes()),
            ("word/_rels/document.xml.rels", rels_xml),
            ("word/media/big.png", &oversized_img),
        ]);

        let result = inspect_document("docx", &bytes, None).unwrap();
        let blocks = result["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        let text = blocks[0]["text"].as_str().unwrap();
        assert!(text.contains("Before box"), "text={text}");
        assert!(text.contains("Inside box"), "text={text}");
        assert!(text.contains("After box"), "text={text}");

        // Huge quote-heavy DOCX must never exceed MAX_DOCUMENT_JSON_BYTES.
        let mut huge_doc = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
        );
        let quotes = "&quot;".repeat(4000);
        for _ in 0..80 {
            huge_doc.push_str("<w:p><w:r><w:t>");
            huge_doc.push_str(&quotes);
            huge_doc.push_str("</w:t></w:r></w:p>");
        }
        huge_doc.push_str("</w:body></w:document>");
        let big_bytes = build_zip(&[("word/document.xml", huge_doc.as_bytes())]);
        let big_res = inspect_document("docx", &big_bytes, None).unwrap();
        let serialized = serde_json::to_vec(&big_res).unwrap();
        assert!(
            serialized.len() <= MAX_DOCUMENT_JSON_BYTES,
            "serialized len {} > {}",
            serialized.len(),
            MAX_DOCUMENT_JSON_BYTES
        );
        assert_eq!(big_res["truncated"], true);
    }

    #[test]
    fn sparse_xlsx_far_coordinates_stream_without_dense_oom_and_docx_flushes_truncated_table() {
        // 1. XLSX with cells at A1 and XFD1048576 (16384 x 1048576 span) must stream
        // cleanly without allocating a dense calamine Range.
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
        let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Sparse" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1"><v>42</v></c></row>
    <row r="1048576"><c r="XFD1048576"><v>99</v></c></row>
  </sheetData>
</worksheet>"#;
        let bytes = build_zip(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_rels),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/worksheets/sheet1.xml", sheet1),
        ]);
        let res = inspect_document("xlsx", &bytes, None).unwrap();
        assert_eq!(res["total_rows"], 1_048_576);
        assert_eq!(res["total_cols"], 16_384);
        assert_eq!(res["truncated_rows"], true);
        assert_eq!(res["truncated_cols"], true);
        assert_eq!(res["rows"][0][0]["v"], "42");

        // 2. DOCX truncated mid-table flushes already-accumulated table rows.
        let mut table_doc = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl>"#,
        );
        let cell_payload = "x".repeat(4000);
        for i in 0..80 {
            table_doc.push_str("<w:tr><w:tc><w:p><w:r><w:t>");
            table_doc.push_str(&format!("row-{i}-{cell_payload}"));
            table_doc.push_str("</w:t></w:r></w:p></w:tc></w:tr>");
        }
        table_doc.push_str("</w:tbl></w:body></w:document>");
        let table_bytes = build_zip(&[("word/document.xml", table_doc.as_bytes())]);
        let table_res = inspect_document("docx", &table_bytes, None).unwrap();
        assert_eq!(table_res["truncated"], true);
        let blocks = table_res["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "table");
        assert!(!blocks[0]["rows"].as_array().unwrap().is_empty());
    }

    #[test]
    fn xlsx_extracts_merges_column_widths_row_heights_frozen_panes_styles_and_number_formats() {
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#;
        let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Report" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;
        let shared = br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
  <si><t>Quarterly Summary</t></si>
  <si><t>Line 1&#10;Line 2</t></si>
</sst>"#;
        let styles = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="2">
    <numFmt numFmtId="164" formatCode="0.0%"/>
    <numFmt numFmtId="165" formatCode="&quot;¥&quot;#,##0.00"/>
  </numFmts>
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="14"/><color rgb="FFFFFFFF"/><name val="Calibri"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FF1F4E79"/></patternFill></fill>
  </fills>
  <borders count="2">
    <border/>
    <border><left style="thin"/><right style="thin"/><top style="medium"/><bottom style="thin"/></border>
  </borders>
  <cellXfs count="5">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
    <xf numFmtId="0" fontId="1" fillId="2" borderId="1" applyFont="1" applyFill="1" applyBorder="1" applyAlignment="1">
      <alignment horizontal="center" vertical="center" wrapText="1"/>
    </xf>
    <xf numFmtId="164" fontId="0" fillId="0" borderId="0" applyNumberFormat="1"/>
    <xf numFmtId="165" fontId="0" fillId="0" borderId="0" applyNumberFormat="1"/>
    <xf numFmtId="14" fontId="0" fillId="0" borderId="0" applyNumberFormat="1"/>
  </cellXfs>
</styleSheet>"#.as_bytes();
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews>
    <sheetView tabSelected="1" workbookViewId="0">
      <pane xSplit="1" ySplit="1" topLeftCell="B2" activePane="bottomRight" state="frozen"/>
    </sheetView>
  </sheetViews>
  <cols>
    <col min="1" max="1" width="24" customWidth="1"/>
    <col min="2" max="3" width="16" customWidth="1"/>
  </cols>
  <sheetData>
    <row r="1" ht="30" customHeight="1">
      <c r="A1" t="s" s="1"><v>0</v></c>
    </row>
    <row r="2">
      <c r="A2" t="s" s="1"><v>1</v></c>
      <c r="B2" s="2"><v>0.125</v></c>
      <c r="C2" s="3"><v>12345.6</v></c>
    </row>
    <row r="3">
      <c r="B3" s="4"><v>45678</v></c>
    </row>
  </sheetData>
  <mergeCells count="2">
    <mergeCell ref="A1:C1"/>
    <mergeCell ref="A2:A3"/>
  </mergeCells>
</worksheet>"#;
        let bytes = build_zip(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_rels),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/styles.xml", styles),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet1),
        ]);

        let res = inspect_document("xlsx", &bytes, None).unwrap();
        assert_eq!(res["merges"], json!([[0, 0, 0, 2], [1, 0, 2, 0]]));
        assert_eq!(res["freeze_rows"], 1);
        assert_eq!(res["freeze_cols"], 1);
        assert_eq!(res["col_widths"], json!([192, 132, 132]));
        assert_eq!(res["row_heights"], json!([[0, 40]]));

        let styles_arr = res["styles"].as_array().unwrap();
        assert!(!styles_arr.is_empty());
        let header_sid = res["rows"][0][0]["s"].as_u64().unwrap() as usize;
        let header_style = &styles_arr[header_sid];
        assert_eq!(header_style["b"], true);
        assert_eq!(header_style["bg"], "#1F4E79");
        assert_eq!(header_style["fg"], "#FFFFFF");
        assert_eq!(header_style["h"], "center");
        assert_eq!(header_style["v"], "middle");
        assert_eq!(header_style["w"], true);
        assert_eq!(header_style["bd"], "2111");

        assert_eq!(res["rows"][1][1]["v"], "12.5%");
        assert_eq!(res["rows"][1][1]["t"], "n");
        assert_eq!(res["rows"][1][2]["v"], "¥12,345.60");
        assert_eq!(res["rows"][2][1]["v"], "2025-01-21");
    }

    #[test]
    fn number_date_formatting_styles_and_nonzero_offset_edge_cases() {
        // Scientific notation, trailing scaling commas, integer format, negative zero, and large clean floats.
        assert_eq!(
            format_number_with_format(1.23e-9, Some("0.00E+00")),
            "1.23E-9"
        );
        assert_eq!(
            format_number_with_format(1_500_000.0, Some("$#,##0.0,,")),
            "$1.5"
        );
        assert_eq!(
            format_number_with_format(1_500_000.0, Some("0.0,")),
            "1500.0"
        );
        assert_eq!(format_number_with_format(12.67, Some("0")), "13");
        assert_eq!(format_number_with_format(-0.00001, Some("0.0%")), "0.0%");
        assert_eq!(
            format_number_with_format(1_000_000_000.1, None),
            "1000000000.1"
        );
        assert_eq!(format_number_with_format(0.1 + 0.2, None), "0.3");
        assert_eq!(format_number_with_format(12.34, Some("0.00_%")), "12.34");
        assert_eq!(
            format_number_with_format(42.5, Some("\\$#,##0.00")),
            "$42.50"
        );

        // Midnight time-only serial (0.0) and tiny negative duration (-1e-7).
        assert_eq!(
            format_excel_datetime(&ExcelDateTime::new(
                0.0,
                calamine::ExcelDateTimeType::DateTime,
                false,
            )),
            "00:00:00"
        );
        assert_eq!(
            format_excel_datetime(&ExcelDateTime::new(
                -1e-7,
                calamine::ExcelDateTimeType::TimeDelta,
                false,
            )),
            "00:00:00"
        );

        // Non-zero origin (C4 = row 3, col 2), duplicate <row> height dedup, auto fgColor not black, 00RRGGBB preserved.
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;
        let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Offset" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let styles = br#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><sz val="11"/><color rgb="00123456"/><name val="Calibri"/></font>
  </fonts>
  <fills count="4">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor auto="1"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="00FFF2CC"/></patternFill></fill>
  </fills>
  <borders count="1"><border/></borders>
  <cellXfs count="3">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
    <xf numFmtId="0" fontId="0" fillId="2" borderId="0" applyFill="1"/>
    <xf numFmtId="0" fontId="1" fillId="3" borderId="0" applyFont="1" applyFill="1"/>
  </cellXfs>
</styleSheet>"#;
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews>
    <sheetView tabSelected="1" workbookViewId="0" topLeftCell="C4">
      <pane xSplit="1" ySplit="1" state="frozen"/>
    </sheetView>
  </sheetViews>
  <cols><col min="3" max="4" width="18" customWidth="1"/></cols>
  <sheetData>
    <row r="4" ht="28"><c r="C4" t="inlineStr" s="1"><is><t>AutoFill</t></is></c></row>
    <row r="4" ht="36"/>
    <row r="5"><c r="C5" t="inlineStr" s="2"><is><t>OpenPyXL</t></is></c><c r="D5"><v>7</v></c></row>
  </sheetData>
  <mergeCells count="1"><mergeCell ref="C4:D4"/></mergeCells>
</worksheet>"#;
        let bytes = build_zip(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_rels),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/styles.xml", styles),
            ("xl/worksheets/sheet1.xml", sheet1),
        ]);
        let res = inspect_document("xlsx", &bytes, None).unwrap();
        assert_eq!(res["start_row"], 3);
        assert_eq!(res["start_col"], 2);
        assert_eq!(res["merges"], json!([[0, 0, 0, 1]]));
        assert_eq!(res["freeze_rows"], 1);
        assert_eq!(res["freeze_cols"], 1);
        // Duplicate <row r="4"> must deduplicate to a single entry (latest height 36pt -> 48px).
        assert_eq!(res["row_heights"], json!([[0, 48]]));
        // Cell C4 had <fgColor auto="1"/> + <bgColor indexed="64"/> -> must NOT paint black #000000.
        assert!(res["rows"][0][0].get("s").is_none());
        // Cell C5 had 00FFF2CC fill + 00123456 font (alpha=0 from openpyxl) -> both preserved!
        let sid = res["rows"][1][0]["s"].as_u64().unwrap() as usize;
        assert_eq!(res["styles"][sid]["bg"], "#FFF2CC");
        assert_eq!(res["styles"][sid]["fg"], "#123456");
    }
}
