//! Lightweight offline orphan asset garbage collector.
//!
//! Acquires the exclusive Core instance lock offline, collects every 64-hex SHA-256
//! digest referenced by SQLite rows or session transcripts, and reports (or unlinks
//! when `apply` is true) unreferenced files under `data_dir/assets/<workspace_id>/`.
use super::*;
use std::collections::BTreeSet;

const MAX_GC_FILES: usize = 50_000;

fn extract_hex64(bytes: &[u8], out: &mut BTreeSet<String>) {
    let mut run = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let hex = b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if hex {
            run += 1;
            if run == 64 {
                let start = i + 1 - 64;
                let before_hex = start > 0 && (bytes[start - 1].is_ascii_hexdigit());
                let after_hex = i + 1 < bytes.len() && (bytes[i + 1].is_ascii_hexdigit());
                if !before_hex
                    && !after_hex
                    && let Ok(text) = std::str::from_utf8(&bytes[start..=i])
                {
                    out.insert(text.to_owned());
                }
            }
        } else {
            run = 0;
        }
    }
}

fn collect_db_references(db: &Connection, out: &mut BTreeSet<String>) -> Result<()> {
    let tables: Vec<String> = {
        let mut stmt = db.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for table in tables {
        let safe = table.replace('"', "\"\"");
        let mut stmt = db.prepare(&format!("SELECT * FROM \"{safe}\""))?;
        let cols = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for col in 0..cols {
                match row.get_ref(col)? {
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => extract_hex64(bytes, out),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn collect_transcript_references(data_dir: &Path, out: &mut BTreeSet<String>) -> Result<()> {
    let sessions_dir = data_dir.join("sessions");
    if !sessions_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&sessions_dir)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let bytes = fs::read(&path)?;
        extract_hex64(&bytes, out);
    }
    Ok(())
}

pub(super) fn run(data_dir: &Path, apply: bool) -> Result<Value> {
    let storage = workspace_offline::open_for_relocation(data_dir)?;
    let canonical = storage.data_dir.clone();
    let mut referenced = BTreeSet::new();
    collect_db_references(&storage.db, &mut referenced)?;
    collect_transcript_references(&canonical, &mut referenced)?;

    let assets_root = canonical.join("assets");
    let mut scanned = 0usize;
    let mut orphans = Vec::new();
    let mut orphan_bytes = 0u64;
    if assets_root.exists() {
        for ws_entry in fs::read_dir(&assets_root)? {
            let ws_path = ws_entry?.path();
            let ws_meta = fs::symlink_metadata(&ws_path)?;
            if ws_meta.file_type().is_symlink() || !ws_meta.is_dir() {
                continue;
            }
            for obj_entry in fs::read_dir(&ws_path)? {
                let obj_path = obj_entry?.path();
                let obj_meta = fs::symlink_metadata(&obj_path)?;
                if obj_meta.file_type().is_symlink() || !obj_meta.is_file() {
                    continue;
                }
                scanned += 1;
                ensure!(scanned <= MAX_GC_FILES, "asset count exceeds GC bound");
                let Some(name) = obj_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.len() != 64
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    continue;
                }
                if !referenced.contains(name) {
                    let size = obj_meta.len();
                    orphan_bytes = orphan_bytes.saturating_add(size);
                    if apply {
                        fs::remove_file(&obj_path)?;
                    }
                    orphans.push(json!({
                        "sha256": name,
                        "bytes": size,
                        "deleted": apply,
                    }));
                }
            }
        }
    }
    Ok(json!({
        "mode": if apply { "apply" } else { "dry_run" },
        "scanned_assets": scanned,
        "referenced_digests": referenced.len(),
        "orphan_count": orphans.len(),
        "orphan_bytes": orphan_bytes,
        "orphans": orphans,
    }))
}
