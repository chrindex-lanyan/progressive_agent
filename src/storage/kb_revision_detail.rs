//! Bounded access to the changes actually saved with a retained revision.
use super::*;
use crate::kb::{RevisionContentArgs, RevisionFingerprint, RevisionGetArgs};
use sha2::{Digest, Sha256};

const MAX_RECORD_BYTES: u64 = 16 * 1024 * 1024;
const INLINE_BYTES: usize = 64 * 1024;
const MAX_FRAGMENT_BYTES: u64 = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const REVIEW_LIMIT: usize = 10;

struct SavedRevision {
    metadata: Value,
    raw: String,
    fingerprint: RevisionFingerprint,
}

fn invalid_record(scope: KbScope) -> RpcError {
    conflict(
        scope,
        "revision_id",
        "kb_revision_content_invalid",
        "saved revision content is invalid",
    )
}

fn saved_revision(
    conn: &Connection,
    scope: KbScope,
    scope_id: &str,
    item_id: Uuid,
    revision_id: Uuid,
) -> KbResult<SavedRevision> {
    if item_id.is_nil() || revision_id.is_nil() {
        return Err(invalid(
            scope,
            "revision_id",
            "kb_revision_id_invalid",
            "item and revision ids must not be nil",
        ));
    }
    let found: Option<(Value,u64)> = conn.query_row(
        "SELECT r.id,r.item_id,r.seq,r.change_summary,r.confidence_before,r.confidence_after,r.actor,r.created_at,
                length(CAST(r.changed_json AS BLOB))
         FROM kb_revisions r JOIN kb_items i ON i.id=r.item_id AND i.scope_id=r.scope_id
         WHERE r.scope_id=?1 AND r.item_id=?2 AND r.id=?3",
        params![scope_id,item_id.to_string(),revision_id.to_string()], |row| Ok((
            json!({"id":uuid_column(row,0)?,"item_id":uuid_column(row,1)?,"seq":row.get::<_,u64>(2)?,
                "change_summary":row.get::<_,String>(3)?,"confidence_before":row.get::<_,f64>(4)?,
                "confidence_after":row.get::<_,f64>(5)?,"actor":row.get::<_,String>(6)?,"created_at":row.get::<_,String>(7)?}),
            row.get(8)?
        )),
    ).optional().map_err(storage_error)?;
    let (metadata, bytes) = found.ok_or_else(|| {
        not_found(
            scope,
            "revision_id",
            "kb_revision_not_found",
            "retained revision not found",
        )
    })?;
    if bytes > MAX_RECORD_BYTES {
        return Err(conflict(
            scope,
            "revision_id",
            "kb_revision_content_too_large",
            "saved revision exceeds the 16 MiB read limit",
        ));
    }
    let raw: Vec<u8> = conn.query_row(
        "SELECT CAST(changed_json AS BLOB) FROM kb_revisions WHERE scope_id=?1 AND item_id=?2 AND id=?3",
        params![scope_id,item_id.to_string(),revision_id.to_string()],|row|row.get(0),
    ).map_err(storage_error)?;
    if raw.len() as u64 != bytes {
        return Err(invalid_record(scope));
    }
    let fingerprint = RevisionFingerprint {
        sha256: format!("{:x}", Sha256::digest(&raw)),
        bytes,
    };
    let raw = String::from_utf8(raw).map_err(|_| invalid_record(scope))?;
    // Validate syntax without allocating an AST for a large saved record.
    if !raw.trim_start().starts_with('{')
        || serde_json::from_str::<serde::de::IgnoredAny>(&raw).is_err()
    {
        return Err(invalid_record(scope));
    }
    Ok(SavedRevision {
        metadata,
        raw,
        fingerprint,
    })
}

fn bounded_detail_response(scope: KbScope, value: Value) -> KbResult<Value> {
    if serde_json::to_vec(&value).map_err(storage_error)?.len() > MAX_RESPONSE_BYTES {
        return Err(conflict(
            scope,
            "revision_id",
            "kb_revision_response_too_large",
            "revision response exceeds its byte budget",
        ));
    }
    Ok(value)
}

fn review_excerpt(value: &str) -> (String, bool) {
    let end = value
        .char_indices()
        .nth(256)
        .map(|(at, _)| at)
        .unwrap_or(value.len());
    (value[..end].to_owned(), end < value.len())
}

impl Storage {
    pub(crate) fn kb_revision_get(&self, args: RevisionGetArgs) -> KbResult<Value> {
        self.check_healthy()?;
        let scope = args.scope;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let record = saved_revision(&tx, scope, &scope_id, args.item_id, args.revision_id)?;
        let seq = record.metadata["seq"].as_u64().ok_or_else(internal)?;
        // A no-op approval may reference a revision it did not cause. These
        // are applied-version references, not reconstructed causal links.
        let total:u64=tx.query_row(
            "SELECT COUNT(*) FROM kb_change_proposals WHERE scope_id=?1 AND target_item_id=?2 AND status='approved' AND applied_revision=?3",
            params![scope_id,args.item_id.to_string(),seq],|row|row.get(0),
        ).map_err(storage_error)?;
        let reviews = {
            let mut statement=tx.prepare(
                "SELECT id,base_revision,applied_revision,reviewed_by,reviewed_at,reason,review_note
                 FROM kb_change_proposals WHERE scope_id=?1 AND target_item_id=?2 AND status='approved' AND applied_revision=?3
                 ORDER BY reviewed_at DESC,id DESC LIMIT ?4"
            ).map_err(storage_error)?;
            statement.query_map(params![scope_id,args.item_id.to_string(),seq,REVIEW_LIMIT as i64],|row| {
                let reason:String=row.get(5)?;
                let note:Option<String>=row.get(6)?;
                let (reason,reason_truncated)=review_excerpt(&reason);
                let (note,note_truncated)=note.map(|text|{let (part,truncated)=review_excerpt(&text);(Some(part),truncated)}).unwrap_or((None,false));
                Ok(json!({
                "proposal_id":uuid_column(row,0)?,"base_revision":row.get::<_,Option<u64>>(1)?,
                "applied_revision":row.get::<_,u64>(2)?,"reviewed_by":row.get::<_,Option<String>>(3)?,
                "reviewed_at":row.get::<_,Option<String>>(4)?,"reason_excerpt":reason,
                "review_note_excerpt":note,"reason_truncated":reason_truncated,"review_note_truncated":note_truncated
            }))}).map_err(storage_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?
        };
        let inline = if record.raw.len() <= INLINE_BYTES {
            let value: Value =
                serde_json::from_str(&record.raw).map_err(|_| invalid_record(scope))?;
            if value.as_object().is_some_and(|object| object.len() <= 128) {
                Some(value)
            } else {
                None
            }
        } else {
            None
        };
        let state = if inline.is_some() { "inline" } else { "paged" };
        let response = json!({"scope":scope.as_str(),"item_id":args.item_id,"revision":record.metadata,
            "coverage":"recorded_changes","changes":{"state":state,"value":inline,"fingerprint":record.fingerprint},
            "reviews":{"relationship":"applied_version_reference","total":total,"limit":REVIEW_LIMIT,
                "truncated":total>reviews.len() as u64,"entries":reviews}});
        tx.commit().map_err(storage_error)?;
        bounded_detail_response(scope, response)
    }

    pub(crate) fn kb_revision_content(&self, args: RevisionContentArgs) -> KbResult<Value> {
        self.check_healthy()?;
        let scope = args.scope;
        if !(4..=MAX_FRAGMENT_BYTES).contains(&args.limit)
            || args.fingerprint.bytes > MAX_RECORD_BYTES
            || args.fingerprint.sha256.len() != 64
            || !args
                .fingerprint
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid(
                scope,
                "fingerprint",
                "kb_revision_content_args_invalid",
                "invalid revision fingerprint or fragment limit",
            ));
        }
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let record = saved_revision(&tx, scope, &scope_id, args.item_id, args.revision_id)?;
        if record.fingerprint != args.fingerprint {
            return Err(conflict(
                scope,
                "fingerprint",
                "kb_revision_content_changed",
                "saved revision fingerprint changed",
            ));
        }
        if args.offset > record.raw.len() as u64 {
            return Err(invalid(
                scope,
                "offset",
                "kb_revision_content_offset_invalid",
                "fragment offset is outside the record",
            ));
        }
        let offset = args.offset as usize;
        if !record.raw.is_char_boundary(offset) {
            return Err(invalid(
                scope,
                "offset",
                "kb_revision_content_offset_invalid",
                "fragment offset must be a UTF-8 boundary within the record",
            ));
        }
        let mut end = offset
            .saturating_add(args.limit as usize)
            .min(record.raw.len());
        while !record.raw.is_char_boundary(end) {
            end -= 1;
        }
        let response = json!({"scope":scope.as_str(),"item_id":args.item_id,"revision_id":args.revision_id,
            "coverage":"recorded_changes","format":"stored_json_text","fingerprint":record.fingerprint,
            "offset":offset,"limit":args.limit,"next_offset":end,"eof":end==record.raw.len(),
            "text":&record.raw[offset..end]});
        tx.commit().map_err(storage_error)?;
        bounded_detail_response(scope, response)
    }
}
