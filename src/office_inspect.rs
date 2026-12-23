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
use calamine::{Data, DataRef, Ods, Reader, Xls, XlsOptions, Xlsx, open_workbook_from_rs};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;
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
    get_cell: impl Fn(usize, usize) -> (String, Option<String>),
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

    for r in 0..max_rows {
        let mut row_cells: Vec<Value> = Vec::with_capacity(max_cols);
        let mut last_non_empty = 0usize;
        let mut budget_hit = false;
        for c in 0..max_cols {
            let (mut val, formula) = get_cell(r, c);
            if val.len() > MAX_ELEMENT_TEXT_BYTES {
                let mut capped = String::new();
                push_capped_str(&mut capped, &val, MAX_ELEMENT_TEXT_BYTES);
                val = capped;
            }
            let formula = formula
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
            let cell_bytes = val
                .len()
                .saturating_mul(2)
                .saturating_add(formula.as_ref().map_or(0, |f| f.len().saturating_mul(2)))
                .saturating_add(24);
            if text_bytes.saturating_add(cell_bytes) > MAX_SHEET_TEXT_BYTES {
                truncated_rows = true;
                budget_hit = true;
                break;
            }
            text_bytes = text_bytes.saturating_add(cell_bytes);
            if !val.is_empty() || formula.is_some() {
                last_non_empty = c + 1;
            }
            let cell = if let Some(f) = formula {
                json!({"v": val, "f": f})
            } else if val.is_empty() {
                json!({"v": ""})
            } else {
                json!({"v": val})
            };
            row_cells.push(cell);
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
    let mut window: BTreeMap<(u32, u32), (String, Option<String>)> = BTreeMap::new();
    while let Some(cell) = reader.next_cell_with_formula().map_err(|err| {
        OfficeInspectError::new(
            "invalid_document",
            format!("unable to stream sheet {active_sheet}: {err}"),
        )
    })? {
        let val = format_cell_value_ref(&cell.value);
        let formula = cell.formula.filter(|f| !f.trim().is_empty());
        if val.is_empty() && formula.is_none() {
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
            window.insert((r, c), (val, formula));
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
    Ok(build_spreadsheet_doc(
        "xlsx",
        sheets,
        active_sheet,
        bounds,
        |r, c| {
            let abs = (sr.saturating_add(r as u32), sc.saturating_add(c as u32));
            window.get(&abs).cloned().unwrap_or_default()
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
            |r, c| {
                let val = range.get((r, c)).map(format_cell_value).unwrap_or_default();
                let formula = formulas.as_ref().and_then(|f| {
                    f.get_value((
                        start_row.saturating_add(r as u32),
                        start_col.saturating_add(c as u32),
                    ))
                    .cloned()
                });
                (val, formula)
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
    let (total_rows, total_cols) = range.get_size();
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
        |r, c| {
            let val = range.get((r, c)).map(format_cell_value).unwrap_or_default();
            let formula = formulas.as_ref().and_then(|f| {
                f.get_value((
                    start_row.saturating_add(r as u32),
                    start_col.saturating_add(c as u32),
                ))
                .cloned()
            });
            (val, formula)
        },
    ))
}

fn format_cell_value_ref(cell: &DataRef<'_>) -> String {
    match cell {
        DataRef::Empty => String::new(),
        DataRef::String(s) => s.clone(),
        DataRef::SharedString(s) => (*s).to_owned(),
        DataRef::Int(n) => n.to_string(),
        DataRef::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{:.0}", f)
            } else {
                f.to_string()
            }
        }
        DataRef::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        DataRef::DateTime(dt) => dt.to_string(),
        DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => s.clone(),
        DataRef::Error(e) => format!("#{e:?}"),
    }
}

fn format_cell_value(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(n) => n.to_string(),
        Data::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{:.0}", f)
            } else {
                f.to_string()
            }
        }
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        Data::DateTime(dt) => dt.to_string(),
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
    let raw = if let Some(stripped) = target.strip_prefix('/') {
        stripped.to_owned()
    } else if base_dir.is_empty() {
        target.to_owned()
    } else {
        format!("{base_dir}/{target}")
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
}
