//! Lightweight offline orphan asset garbage collector.
//!
//! Acquires the exclusive Core instance lock offline, collects every 64-hex SHA-256
//! digest referenced by SQLite rows, `sessions/<id>/events.jsonl` transcripts, and
//! transitive asset-to-asset links (e.g., `context_plan_asset` -> L1 `replacement_asset`),
//! and reports (or unlinks when `apply` is true) unreferenced files under
//! `data_dir/assets/<workspace_id>/`.
use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_GC_FILES: usize = 50_000;
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const SCAN_OVERLAP_BYTES: usize = 63;

fn extract_hex64(bytes: &[u8], out: &mut BTreeSet<String>) {
    let mut run = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let hex = b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if hex {
            run += 1;
            if run == 64 {
                let start = i + 1 - 64;
                let before_hex = start > 0 && bytes[start - 1].is_ascii_hexdigit();
                let after_hex = i + 1 < bytes.len() && bytes[i + 1].is_ascii_hexdigit();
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

/// Stream a file in bounded 64 KiB chunks with a 63-byte overlap so large transcripts
/// never spike memory and no 64-hex digest split across a chunk boundary is missed.
fn scan_file_hex64(path: &Path, out: &mut BTreeSet<String>) -> Result<()> {
    let mut file = fs::File::open(path)?;
    let mut buf = vec![0u8; SCAN_OVERLAP_BYTES + SCAN_CHUNK_BYTES];
    let mut carry = 0usize;
    loop {
        let read = file.read(&mut buf[carry..])?;
        if read == 0 {
            break;
        }
        let total = carry + read;
        extract_hex64(&buf[..total], out);
        carry = total.min(SCAN_OVERLAP_BYTES);
        buf.copy_within(total - carry..total, 0);
    }
    Ok(())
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
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let journal = path.join("events.jsonl");
            if let Ok(jmeta) = fs::symlink_metadata(&journal)
                && !jmeta.file_type().is_symlink()
                && jmeta.is_file()
            {
                scan_file_hex64(&journal, out)?;
            }
        } else if meta.is_file() {
            scan_file_hex64(&path, out)?;
        }
    }
    Ok(())
}

fn expand_transitive_references(
    by_digest: &BTreeMap<String, Vec<(PathBuf, u64)>>,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    let mut worklist: VecDeque<String> = referenced.iter().cloned().collect();
    let mut scanned_digests = BTreeSet::new();
    while let Some(digest) = worklist.pop_front() {
        if !scanned_digests.insert(digest.clone()) {
            continue;
        }
        let Some(paths) = by_digest.get(&digest) else {
            continue;
        };
        let mut discovered = BTreeSet::new();
        for (path, _) in paths {
            scan_file_hex64(path, &mut discovered)?;
        }
        for next in discovered {
            if referenced.insert(next.clone()) {
                worklist.push_back(next);
            }
        }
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
    let mut by_digest: BTreeMap<String, Vec<(PathBuf, u64)>> = BTreeMap::new();
    let mut non_digest_orphans: Vec<(PathBuf, u64)> = Vec::new();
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
                if name.len() == 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    by_digest
                        .entry(name.to_owned())
                        .or_default()
                        .push((obj_path, obj_meta.len()));
                } else {
                    non_digest_orphans.push((obj_path, obj_meta.len()));
                }
            }
        }
    }

    expand_transitive_references(&by_digest, &mut referenced)?;

    let mut orphans = non_digest_orphans;
    for (digest, entries) in by_digest {
        if !referenced.contains(&digest) {
            orphans.extend(entries);
        }
    }
    let orphan_bytes: u64 = orphans.iter().map(|(_, len)| *len).sum();

    let mut deleted_files = 0usize;
    let mut deleted_bytes = 0u64;
    if apply {
        for (path, bytes) in &orphans {
            fs::remove_file(path)?;
            deleted_files += 1;
            deleted_bytes = deleted_bytes.saturating_add(*bytes);
        }
    }
    Ok(json!({
        "mode": if apply { "apply" } else { "dry_run" },
        "data_dir": canonical,
        "scanned_files": scanned,
        "referenced_digests": referenced.len(),
        "orphan_files": orphans.len(),
        "orphan_bytes": orphan_bytes,
        "deleted_files": deleted_files,
        "deleted_bytes": deleted_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_gc_preserves_journal_and_transitive_l1_assets_while_pruning_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let ws = dir.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();

        let (live_plan_sha, live_l1_sha, orphan_sha) = {
            let mut store = Storage::open(&data, &ws).unwrap();
            let session = store.create_session(Uuid::new_v4(), "gc test").unwrap();
            let l1_ref = store.put_asset(b"compressed replacement text").unwrap();
            let plan_body = json!({
                "l1": {"transforms": [{"replacement_asset": {"sha256": l1_ref.sha256, "bytes": l1_ref.bytes}}]}
            });
            let plan_ref = store.put_asset(plan_body.to_string().as_bytes()).unwrap();
            let orphan_ref = store.put_asset(b"unreferenced orphan blob").unwrap();
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session.id,
                    kind: "request.snapshot".into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload: json!({"purpose": "main", "context_plan_asset": {"sha256": plan_ref.sha256, "bytes": plan_ref.bytes}}),
                }),
                AppendOutcome::Committed(_)
            ));
            (plan_ref.sha256, l1_ref.sha256, orphan_ref.sha256)
        };

        let dry = run(&data, false).unwrap();
        assert_eq!(dry["mode"], "dry_run");
        assert_eq!(dry["scanned_files"], 3);
        assert_eq!(dry["orphan_files"], 1);
        assert_eq!(dry["deleted_files"], 0);

        let applied = run(&data, true).unwrap();
        assert_eq!(applied["mode"], "apply");
        assert_eq!(applied["orphan_files"], 1);
        assert_eq!(applied["deleted_files"], 1);

        let assets_root = data.join("assets");
        let remaining: BTreeSet<String> = fs::read_dir(&assets_root)
            .unwrap()
            .flat_map(|ws_entry| fs::read_dir(ws_entry.unwrap().path()).unwrap())
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(remaining.contains(&live_plan_sha));
        assert!(remaining.contains(&live_l1_sha));
        assert!(!remaining.contains(&orphan_sha));
    }

    #[test]
    fn scan_file_hex64_finds_digest_across_chunk_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("split.jsonl");
        let digest = "0123456789abcdef".repeat(4);
        let mut content = vec![b' '; SCAN_CHUNK_BYTES - 20];
        content.extend_from_slice(digest.as_bytes());
        content.extend_from_slice(b" tail");
        fs::write(&path, content).unwrap();
        let mut out = BTreeSet::new();
        scan_file_hex64(&path, &mut out).unwrap();
        assert!(out.contains(&digest));
    }
}
