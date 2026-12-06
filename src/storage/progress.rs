//! Artifact revisions live in the append-only journal; SQLite business state is unchanged.
use super::*;
use crate::progress::{self, Generator, Record, Update};
use crate::runtime::RuntimeSettings;

pub(crate) struct MainBoundaryContext {
    pub(crate) progress: Option<progress::Frozen>,
    pub(crate) clock_due: bool,
    pub(crate) checkpoint: Option<progress::Checkpoint>,
}

impl Storage {
    pub fn progress_get(&self, session: Uuid) -> std::result::Result<Value, RpcError> {
        self.get_session(session)?;
        let history = self.verified_journal(session).map_err(storage_error)?;
        let read = |r: &AssetRef| self.read_asset(r);
        let record = progress::latest(&read, &history)?;
        let revision = record.as_ref().map_or(0, |r| r.revision);
        let eligible = progress::sources(&history);
        let (cutoff, digest) = progress::source_state(&eligible)?;
        let failure = progress::last_failure(&history, revision)?;
        let stale = record.as_ref().is_some_and(|r| r.source_digest != digest) || failure.is_some();
        let mut sources = Vec::new();
        let mut remaining = progress::MAX_SOURCE_BYTES;
        for event in eligible.iter().rev().take(16).rev() {
            let preview = progress::source_message(&read, event, &mut remaining)?;
            let omitted = preview.is_none();
            let message = preview.unwrap_or(Value::Null);
            let text = message["content"].as_str().unwrap_or("");
            let mut end = text.len().min(512);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            sources.push(json!({"event_id":event.event_id,"seq":event.seq,"kind":event.kind,"created_at":event.created_at,
                "text":&text[..end],"truncated":omitted||end<text.len(),"preview_unavailable":if omitted {Some("read_budget")} else {None},"call_id":event.payload.get("call_id"),"status":event.payload.get("status"),"effect":event.payload.get("effect")}));
        }
        let status = if failure.is_some() {
            "update_failed"
        } else if record.as_ref().is_some_and(|r| !r.enabled) {
            "disabled"
        } else if stale {
            "stale"
        } else if record.is_some() {
            "current"
        } else {
            "missing"
        };
        Ok(
            json!({"session_id":session,"scope":progress::SCOPE,"revision":revision,"summary":record,"stale":stale,"status":status,
            "source_cutoff":cutoff,"source_digest":digest,"sources":sources,"source_count":eligible.len(),"last_error":failure,"document_schema":progress::document_schema()}),
        )
    }
    pub(crate) fn progress_history(
        &self,
        session: Uuid,
        before_revision: Option<u64>,
        limit: usize,
    ) -> std::result::Result<Value, RpcError> {
        if !(1..=10).contains(&limit)
            || before_revision
                .is_some_and(|cursor| !(1..=progress::MAX_REVISIONS as u64).contains(&cursor))
        {
            return Err(RpcError::invalid_params("invalid progress history page"));
        }
        self.get_session(session)?;
        let history = self.verified_journal(session).map_err(storage_error)?;
        let read = |r: &AssetRef| self.read_asset(r);
        // Journal order is authoritative; numeric revisions are validated by
        // read_record for every row we return. Only one extra row is counted.
        let mut checkpoints = history.iter().rev().filter(|event| {
            event.kind == "progress.updated"
                && before_revision.is_none_or(|cursor| {
                    event.payload["revision"]
                        .as_u64()
                        .is_some_and(|revision| revision < cursor)
                })
        });
        let mut rows = Vec::with_capacity(limit);
        for event in checkpoints.by_ref().take(limit) {
            let mut record = progress::read_record(&read, event, &history)?;
            let author = match record.generated_by {
                Generator::User => "user",
                Generator::Model { .. } => "model",
            };
            let completed_count = record.document.completed_operations.len();
            record.document.completed_operations.clear();
            for entry in record
                .document
                .goals
                .iter_mut()
                .chain(&mut record.document.constraints)
                .chain(&mut record.document.established_facts)
            {
                entry.evidence_refs.clear();
            }
            for blocker in &mut record.document.blockers {
                blocker.evidence_refs.clear();
            }
            rows.push(
                json!({"revision":record.revision,"created_at":record.created_at,
                "enabled":record.enabled,"author":author,"completed_count":completed_count,
                "document":record.document}),
            );
        }
        let next = checkpoints
            .next()
            .and_then(|_| rows.last())
            .and_then(|row| row["revision"].as_u64());
        Ok(
            json!({"session_id":session,"scope":progress::SCOPE,"history":rows,"next_before_revision":next}),
        )
    }

    #[cfg(test)]
    pub(crate) fn progress_frozen(
        &self,
        session: Uuid,
        at: String,
    ) -> std::result::Result<Option<progress::Frozen>, RpcError> {
        self.get_session(session)?;
        let history = self.verified_journal(session).map_err(storage_error)?;
        progress::freeze(&|r| self.read_asset(r), &history, at)
    }
    pub(crate) fn main_boundary_progress_and_clock(
        &self,
        session: Uuid,
        at: String,
        preserve_progress: bool,
        sampled_at: &str,
        settings: &RuntimeSettings,
        checkpoint_boundary: Option<progress::CheckpointBoundary>,
    ) -> std::result::Result<MainBoundaryContext, RpcError> {
        // The boundary uses notice bindings and original progress evidence, but never
        // projects a historical L2 request.
        let history = self.main_request_history(session, false)?;
        let delivered = crate::projection::delivered_periodic_notices(&history);
        let last_delivered = |kind: &str| {
            history.iter().rev().find_map(|notice| {
                if notice.kind != kind {
                    return None;
                }
                delivered
                    .get(&notice.event_id)
                    .map(|&response| (notice, response))
            })
        };
        // Before either first notice, its time baseline is the first main
        // snapshot. A new or idle session never creates a request on a timer.
        let first_main_at = history.iter().find_map(|event| {
            (event.kind == "request.snapshot" && event.payload["purpose"] == "main")
                .then(|| event.payload["step_clock"]["utc"].as_str())
                .flatten()
        });
        let clock_baseline = match last_delivered(crate::context::CLOCK_NOTICE_EVENT) {
            Some((notice, _)) => Some(
                notice.payload["injected_at"]
                    .as_str()
                    .ok_or_else(|| RpcError::invalid_params("clock notice timestamp missing"))?,
            ),
            None => first_main_at,
        };
        let clock_due = settings.clock_notice_enabled
            && crate::context::clock_notice_due(
                clock_baseline,
                sampled_at,
                settings.clock_notice_interval_minutes,
            )?;
        let read = |r: &AssetRef| self.read_asset(r);
        let checkpoint = if let Some(boundary) =
            checkpoint_boundary.filter(|_| settings.progress_reminder_enabled)
        {
            progress::checkpoint_due(
                &read,
                &history,
                last_delivered(progress::REMINDER_EVENT),
                first_main_at,
                sampled_at,
                settings.progress_thresholds(),
                boundary,
            )?
        } else {
            None
        };
        let progress = if preserve_progress {
            progress::freeze_continuation(&read, &history, at)?
        } else {
            progress::freeze(&read, &history, at)?
        };
        Ok(MainBoundaryContext {
            progress,
            clock_due,
            checkpoint,
        })
    }

    pub fn progress_save(
        &mut self,
        session: Uuid,
        operation: Uuid,
        update: Update,
        generator: Generator,
    ) -> std::result::Result<Record, RpcError> {
        self.require_active(session)?;
        if operation.is_nil() || update.expected_revision > progress::MAX_REVISIONS as u64 {
            return Err(RpcError::invalid_params(
                "invalid progress operation_id or revision",
            ));
        }
        let history = self.verified_journal(session).map_err(storage_error)?;
        let digest = progress::hash(&progress::encode(&(session, &update, &generator))?);
        if let Some(event) = self.event_status(session, operation)? {
            if event.kind == "progress.updated" && event.payload["operation_digest"] == digest {
                return progress::read_record(&|r| self.read_asset(r), &event, &history);
            }
            return Err(RpcError::new(
                CONFLICT,
                "progress operation_id already used",
            ));
        }
        self.check_new_operation(operation)?;
        if history
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "progress.updated" | "progress.failed"))
            .count()
            >= progress::MAX_REVISIONS
        {
            return Err(RpcError::new(CONFLICT, "progress history quota reached"));
        }
        let old = progress::latest(&|r| self.read_asset(r), &history)?;
        let revision = old.as_ref().map_or(0, |r| r.revision);
        let expected_revision = update.expected_revision;
        let candidate = (|| {
            if revision != update.expected_revision {
                return Err((
                    "revision_conflict",
                    RpcError::new(CONFLICT, "progress revision changed"),
                ));
            }
            progress::validate_document(&update.document, &generator)
                .map_err(|e| ("invalid_document", e))?;
            let sources = progress::sources(&history);
            let (cutoff, current) =
                progress::source_state(&sources).map_err(|e| ("invalid_evidence", e))?;
            if update.source_cutoff != cutoff || update.source_digest != current {
                return Err((
                    "source_changed",
                    RpcError::new(CONFLICT, "progress sources changed; read before saving"),
                ));
            }
            let source_revisions =
                progress::validate_sources(&update.document, &sources, &|r| self.read_asset(r))
                    .map_err(|e| ("invalid_evidence", e))?;
            Ok(Record {
                version: 1,
                summary_id: old.as_ref().map_or(operation, |r| r.summary_id),
                event_id: operation,
                session_id: session,
                scope: progress::SCOPE.into(),
                revision: revision + 1,
                enabled: update.enabled,
                source_cutoff: cutoff,
                source_digest: current,
                source_revisions,
                generated_by: generator,
                created_at: now_timestamp(),
                document: update.document,
            })
        })();
        let record = match candidate {
            Ok(value) => value,
            Err((code, error)) => {
                let at = now_timestamp();
                self.progress_append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session,
                    kind: "progress.failed".into(),
                    created_at: at.clone(),
                    payload: json!(progress::Failure {
                        base_revision: expected_revision,
                        code: code.into(),
                        created_at: at
                    }),
                })?;
                return Err(error);
            }
        };
        let bytes = progress::encode(&record)?;
        if bytes.len() > progress::MAX_RECORD_BYTES {
            return Err(RpcError::invalid_params("progress record exceeds limit"));
        }
        let asset = self.put_asset(&bytes)?;
        self.progress_append(EventDraft {event_id:operation,session_id:session,kind:"progress.updated".into(),created_at:record.created_at.clone(),
            payload:json!({"record_asset":asset,"revision":record.revision,"operation_digest":digest})})?;
        Ok(record)
    }
    fn progress_append(&mut self, draft: EventDraft) -> std::result::Result<(), RpcError> {
        match self.append(draft) {
            AppendOutcome::Committed(_) => Ok(()),
            AppendOutcome::RejectedBeforeWrite(error)
            | AppendOutcome::Indeterminate { error, .. } => Err(error),
        }
    }
}
