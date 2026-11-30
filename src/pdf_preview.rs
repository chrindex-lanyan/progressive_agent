//! Operator-only PDF preview admission and request-scoped state.
use crate::{
    history_access::HistoryAccess,
    storage::Storage,
    wire::{self, RpcError},
    workspace_gate::WorkspaceLease,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    future::Future,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod converter;
mod renderer;
use converter::{Converter, OfficeFormat};
use renderer::Renderer;

pub(crate) const PREVIEW: &str = "session.artifact.preview";
pub(crate) const OFFICE_PREVIEW: &str = "session.artifact.office_preview";
pub(crate) const INPUT_PREVIEW: &str = "session.input.documents.preview";
pub(crate) const CANCEL: &str = "session.artifact.preview.cancel";
pub(crate) const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PNG_BYTES: usize = 512 * 1024;
const MAX_PAGE: u32 = 1000;
const MAX_ACTIVE: usize = 2;
const MAX_EARLY_CANCELLATIONS: usize = 64;
const MAX_EARLY_CANCELLATIONS_PER_CLIENT: usize = 4;
const PDF_TIME_LIMIT: Duration = Duration::from_secs(10);
const OFFICE_TIME_LIMIT: Duration = Duration::from_secs(32);
const EARLY_CANCEL_TTL: Duration = Duration::from_secs(10);
const SOURCE_TIME_LIMIT: Duration = Duration::from_secs(2);
const SOURCE_LOCK_RETRY: Duration = Duration::from_millis(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    Pdf,
    Office,
}

impl PreviewKind {
    fn time_limit(self) -> Duration {
        match self {
            Self::Pdf => PDF_TIME_LIMIT,
            Self::Office => OFFICE_TIME_LIMIT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceFormat {
    Pdf,
    Docx,
    Xlsx,
    Pptx,
}

impl SourceFormat {
    pub(crate) fn from_metadata(kind: PreviewKind, format: &str, media_type: &str) -> Option<Self> {
        match (kind, format, media_type) {
            (PreviewKind::Pdf, "pdf", "application/pdf") => Some(Self::Pdf),
            (
                PreviewKind::Office,
                "docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ) => Some(Self::Docx),
            (
                PreviewKind::Office,
                "xlsx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ) => Some(Self::Xlsx),
            (
                PreviewKind::Office,
                "pptx",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ) => Some(Self::Pptx),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct OfficeConverter(Converter);

impl OfficeConverter {
    pub(crate) fn from_environment(workspace: &Path, data_dir: &Path) -> Option<Self> {
        Converter::from_environment(workspace, data_dir).map(Self)
    }
}

pub(crate) fn office_unavailable() -> RpcError {
    error(
        wire::NOT_READY,
        "office_preview_converter_unavailable",
        "Office preview is unavailable",
    )
}

#[cfg(test)]
pub(crate) fn available() -> bool {
    Renderer::available()
}

pub(crate) async fn available_async() -> bool {
    Renderer::available_async().await
}

pub(crate) fn is_method(method: &str) -> bool {
    matches!(method, PREVIEW | OFFICE_PREVIEW | INPUT_PREVIEW | CANCEL)
}

fn error(code: i64, reason: &'static str, message: &'static str) -> RpcError {
    RpcError::new(code, message).with_data(json!({"code":reason}))
}

pub(crate) fn unavailable() -> RpcError {
    error(
        wire::NOT_READY,
        "pdf_preview_renderer_unavailable",
        "PDF preview is unavailable",
    )
}

pub(crate) fn source_unavailable() -> RpcError {
    error(
        wire::NOT_FOUND,
        "pdf_preview_source_unavailable",
        "PDF preview source is unavailable",
    )
}

pub(crate) fn cancelled() -> RpcError {
    error(
        wire::NOT_READY,
        "pdf_preview_cancelled",
        "PDF preview was cancelled",
    )
}

fn timed_out() -> RpcError {
    error(
        wire::NOT_READY,
        "pdf_preview_timeout",
        "PDF preview timed out",
    )
}

fn busy() -> RpcError {
    error(wire::BUSY, "pdf_preview_busy", "PDF preview is busy")
}

fn worker_failed() -> RpcError {
    error(
        wire::NOT_READY,
        "pdf_preview_renderer_failed",
        "PDF preview failed",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewArgs {
    pub(crate) preview_id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) event_id: Uuid,
    pub(crate) artifact_index: usize,
    pub(crate) expected_sha256: String,
    pub(crate) page: u32,
}

impl PreviewArgs {
    pub(crate) fn request(self, kind: PreviewKind) -> Result<PreviewRequest, RpcError> {
        let request = PreviewRequest {
            preview_id: self.preview_id,
            session_id: self.session_id,
            expected_sha256: self.expected_sha256,
            page: self.page,
            source: PreviewSource::Artifact {
                event_id: self.event_id,
                artifact_index: self.artifact_index,
                kind,
            },
        };
        request.validate()?;
        Ok(request)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputDocumentPreviewArgs {
    preview_id: Uuid,
    session_id: Uuid,
    document_id: Uuid,
    expected_sha256: String,
    page: u32,
}

impl InputDocumentPreviewArgs {
    pub(crate) fn request(self) -> Result<PreviewRequest, RpcError> {
        let request = PreviewRequest {
            preview_id: self.preview_id,
            session_id: self.session_id,
            expected_sha256: self.expected_sha256,
            page: self.page,
            source: PreviewSource::InputDocument {
                document_id: self.document_id,
            },
        };
        request.validate()?;
        Ok(request)
    }
}

#[derive(Clone, Copy)]
enum PreviewSource {
    Artifact {
        event_id: Uuid,
        artifact_index: usize,
        kind: PreviewKind,
    },
    InputDocument {
        document_id: Uuid,
    },
}

pub(crate) struct PreviewRequest {
    pub(crate) preview_id: Uuid,
    pub(crate) session_id: Uuid,
    expected_sha256: String,
    page: u32,
    source: PreviewSource,
}

impl PreviewRequest {
    fn validate(&self) -> Result<(), RpcError> {
        let invalid_source = match self.source {
            PreviewSource::Artifact {
                event_id,
                artifact_index,
                ..
            } => event_id.is_nil() || artifact_index >= 128,
            PreviewSource::InputDocument { document_id } => document_id.is_nil(),
        };
        if self.preview_id.is_nil()
            || self.session_id.is_nil()
            || invalid_source
            || !crate::document_uploads::sha256_valid(&self.expected_sha256)
            || !(1..=MAX_PAGE).contains(&self.page)
        {
            return Err(RpcError::invalid_params(
                "invalid document preview binding or page",
            ));
        }
        Ok(())
    }

    pub(crate) fn wait_budget(&self, office_ready: bool) -> Duration {
        match self.source {
            PreviewSource::Artifact { kind, .. } => kind.time_limit(),
            PreviewSource::InputDocument { .. } if office_ready => OFFICE_TIME_LIMIT,
            PreviewSource::InputDocument { .. } => PDF_TIME_LIMIT,
        }
    }

    fn read_source(
        &self,
        store: &Storage,
        check: &dyn Fn() -> Result<(), RpcError>,
    ) -> Result<(SourceFormat, Vec<u8>), RpcError> {
        match self.source {
            PreviewSource::Artifact {
                event_id,
                artifact_index,
                kind,
            } => {
                let args = PreviewArgs {
                    preview_id: self.preview_id,
                    session_id: self.session_id,
                    event_id,
                    artifact_index,
                    expected_sha256: self.expected_sha256.clone(),
                    page: self.page,
                };
                store.read_preview_source(&args, kind, check)
            }
            PreviewSource::InputDocument { document_id } => {
                use crate::document_uploads::DocumentFormat;
                let (format, bytes) = store.read_input_document_preview_source(
                    self.session_id,
                    document_id,
                    &self.expected_sha256,
                    check,
                )?;
                let format = match format {
                    DocumentFormat::Pdf => SourceFormat::Pdf,
                    DocumentFormat::Docx => SourceFormat::Docx,
                    DocumentFormat::Xlsx => SourceFormat::Xlsx,
                    DocumentFormat::Pptx => SourceFormat::Pptx,
                };
                Ok((format, bytes))
            }
        }
    }
}

pub(crate) fn input_preview_capabilities(office_ready: bool) -> Value {
    if office_ready {
        json!({"version":1,"formats":["pdf","docx","xlsx","pptx"]})
    } else {
        json!({"version":1,"formats":["pdf"]})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelArgs {
    pub(crate) preview_id: Uuid,
}

pub(crate) struct Ticket {
    client: Uuid,
    id: Uuid,
    session: Uuid,
    cancel: CancellationToken,
    released: CancellationToken,
    admitted_at: Instant,
    source_deadline: Instant,
    cancel_wait_deadline: Instant,
}

impl Ticket {
    fn check(&self, deadline: Instant) -> Result<(), RpcError> {
        check_deadline(&self.cancel, deadline.min(self.cancel_wait_deadline))
    }
}

fn check_deadline(cancel: &CancellationToken, deadline: Instant) -> Result<(), RpcError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    Ok(())
}

pub(crate) enum Cancellation {
    Foreign,
    Recorded,
    Active(Arc<Ticket>),
}

impl Cancellation {
    pub(crate) async fn wait(self) -> Result<bool, RpcError> {
        match self {
            Self::Foreign => Ok(false),
            Self::Recorded => Ok(true),
            Self::Active(ticket) => {
                if ticket.released.is_cancelled() {
                    return Ok(true);
                }
                tokio::time::timeout_at(
                    tokio::time::Instant::from_std(ticket.cancel_wait_deadline),
                    ticket.released.cancelled(),
                )
                .await
                .map_err(|_| timed_out())?;
                Ok(true)
            }
        }
    }
}

/// Locked by HistoryAccess together with the session lifecycle fences.
/// Cancelled tickets count against capacity until their workers have exited.
#[derive(Default)]
pub(crate) struct Registry {
    active: BTreeMap<Uuid, Arc<Ticket>>,
    early_cancel: BTreeMap<(Uuid, Uuid), Instant>,
}

impl Registry {
    fn prune(&mut self, now: Instant) {
        self.early_cancel.retain(|_, expiry| *expiry > now);
    }

    pub(crate) fn start(
        &mut self,
        client: Uuid,
        id: Uuid,
        session: Uuid,
        wait_budget: std::time::Duration,
    ) -> Result<Arc<Ticket>, RpcError> {
        let now = Instant::now();
        self.prune(now);
        if self.early_cancel.contains_key(&(client, id)) {
            return Err(cancelled());
        }
        if self.active.len() >= MAX_ACTIVE
            || self.active.contains_key(&client)
            || self.active.values().any(|ticket| ticket.id == id)
        {
            return Err(busy());
        }
        let ticket = Arc::new(Ticket {
            client,
            id,
            session,
            cancel: CancellationToken::new(),
            released: CancellationToken::new(),
            admitted_at: now,
            source_deadline: now + SOURCE_TIME_LIMIT,
            cancel_wait_deadline: now + wait_budget,
        });
        self.active.insert(client, ticket.clone());
        Ok(ticket)
    }

    pub(crate) fn cancel(&mut self, client: Uuid, id: Uuid) -> Result<Cancellation, RpcError> {
        if let Some(ticket) = self.active.values().find(|ticket| ticket.id == id) {
            if ticket.client != client {
                return Ok(Cancellation::Foreign);
            }
            ticket.cancel.cancel();
            return Ok(Cancellation::Active(ticket.clone()));
        }
        // Separate HTTP requests can reach Core in either order.
        let now = Instant::now();
        self.prune(now);
        let key = (client, id);
        if self.early_cancel.contains_key(&key) {
            return Ok(Cancellation::Recorded);
        }
        if self.early_cancel.len() >= MAX_EARLY_CANCELLATIONS
            || self
                .early_cancel
                .keys()
                .filter(|(owner, _)| *owner == client)
                .count()
                >= MAX_EARLY_CANCELLATIONS_PER_CLIENT
        {
            return Err(busy());
        }
        self.early_cancel.insert(key, now + EARLY_CANCEL_TTL);
        Ok(Cancellation::Recorded)
    }

    pub(crate) fn clear_client(&mut self, client: Uuid) {
        if let Some(ticket) = self.active.get(&client) {
            ticket.cancel.cancel();
        }
        self.early_cancel.retain(|(owner, _), _| *owner != client);
    }

    pub(crate) fn clear(&mut self) {
        for ticket in self.active.values() {
            ticket.cancel.cancel();
        }
        self.early_cancel.clear();
    }

    pub(crate) fn cancel_session(&mut self, session: Uuid) {
        for ticket in self
            .active
            .values()
            .filter(|ticket| ticket.session == session)
        {
            ticket.cancel.cancel();
        }
    }

    fn owns(&self, ticket: &Arc<Ticket>) -> bool {
        self.active
            .get(&ticket.client)
            .is_some_and(|active| Arc::ptr_eq(active, ticket))
    }

    pub(crate) fn check(
        &self,
        ticket: &Arc<Ticket>,
        response_deadline: Instant,
    ) -> Result<(), RpcError> {
        if !self.owns(ticket) {
            return Err(cancelled());
        }
        ticket.check(response_deadline)
    }

    pub(crate) fn release(&mut self, ticket: &Arc<Ticket>) {
        if self.owns(ticket) {
            self.active.remove(&ticket.client);
            ticket.released.cancel();
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
}

pub(crate) struct Lease {
    owner: Arc<HistoryAccess>,
    ticket: Arc<Ticket>,
    response_deadline: Instant,
}

impl Lease {
    pub(crate) fn new(owner: Arc<HistoryAccess>, ticket: Arc<Ticket>) -> Self {
        let response_deadline = ticket.cancel_wait_deadline;
        Self {
            owner,
            ticket,
            response_deadline,
        }
    }

    fn with_response_deadline(mut self, format: SourceFormat) -> Self {
        let budget = if format == SourceFormat::Pdf {
            PDF_TIME_LIMIT
        } else {
            OFFICE_TIME_LIMIT
        };
        self.response_deadline = self.response_deadline.min(self.ticket.admitted_at + budget);
        self
    }

    pub(crate) fn finish(self) -> Result<(), RpcError> {
        self.owner
            .finish_pdf_preview(&self.ticket, self.response_deadline)
    }

    #[cfg(test)]
    pub(crate) fn check_result(&self) -> Result<(), RpcError> {
        self.owner
            .check_pdf_preview(&self.ticket, self.response_deadline)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.owner.release_pdf_preview(&self.ticket);
    }
}

async fn supervise<T: Send + 'static>(
    cancel: CancellationToken,
    work: impl Future<Output = Result<T, RpcError>> + Send + 'static,
) -> Result<T, RpcError> {
    // Dropping the RPC future signals cancellation but leaves ownership of
    // the lease with the supervisor until its renderer has exited.
    let cancel_on_drop = cancel.drop_guard();
    let result = tokio::spawn(work).await.map_err(|_| worker_failed())?;
    let _ = cancel_on_drop.disarm();
    result
}

pub(crate) async fn render(
    storage: Arc<Mutex<Storage>>,
    args: PreviewRequest,
    lease: Lease,
    converter: Option<OfficeConverter>,
) -> Result<(Lease, WorkspaceLease, Value), RpcError> {
    supervise(
        lease.ticket.cancel.clone(),
        render_owned(storage, args, lease, converter),
    )
    .await
}

fn lock_source<T>(
    storage: &Mutex<T>,
    deadline: Instant,
    check: impl Fn() -> Result<(), RpcError>,
) -> Result<MutexGuard<'_, T>, RpcError> {
    loop {
        check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        match storage.try_lock() {
            Ok(store) => return Ok(store),
            Err(TryLockError::Poisoned(_)) => {
                return Err(RpcError::new(wire::STORAGE_ERROR, "storage is unavailable"));
            }
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(remaining.min(SOURCE_LOCK_RETRY));
            }
        }
    }
}

async fn render_owned(
    storage: Arc<Mutex<Storage>>,
    args: PreviewRequest,
    lease: Lease,
    converter: Option<OfficeConverter>,
) -> Result<(Lease, WorkspaceLease, Value), RpcError> {
    let ticket = lease.ticket.clone();
    // The queue, Store lock and verified source read share one sub-budget.
    let source_deadline = ticket.source_deadline;
    let reader_args = PreviewRequest {
        expected_sha256: args.expected_sha256.clone(),
        ..args
    };
    let mut read = tokio::task::spawn_blocking(move || {
        // The worker retains the lease if the caller times out while queued.
        let check = || check_deadline(&lease.ticket.cancel, source_deadline);
        let store = lock_source(&storage, source_deadline, check)?;
        check()?;
        let workspace = store.workspace_gate().execute()?;
        let (format, bytes) = reader_args.read_source(&store, &check)?;
        Ok::<_, RpcError>((lease, workspace, format, bytes))
    });
    let (lease, workspace, format, source) = tokio::select! {
        biased;
        _ = ticket.cancel.cancelled() => {
            read.abort();
            return Err(cancelled());
        }
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(source_deadline)) => {
            read.abort();
            return Err(timed_out());
        }
        result = &mut read => result.map_err(|_| worker_failed())??,
    };
    let lease = lease.with_response_deadline(format);
    let response_deadline = lease.response_deadline;
    ticket.check(response_deadline)?;
    let (source, render_digest, (lease, workspace)) = match format {
        SourceFormat::Pdf => (source, args.expected_sha256.clone(), (lease, workspace)),
        office => {
            let converter = converter.ok_or_else(office_unavailable)?;
            let format = match office {
                SourceFormat::Docx => OfficeFormat::Docx,
                SourceFormat::Xlsx => OfficeFormat::Xlsx,
                SourceFormat::Pptx => OfficeFormat::Pptx,
                SourceFormat::Pdf => unreachable!("PDF source handled above"),
            };
            let (converted, leases) = converter
                .0
                .convert(
                    format,
                    source,
                    args.expected_sha256.clone(),
                    ticket.cancel.clone(),
                    response_deadline,
                    (lease, workspace),
                )
                .await?;
            if converted.source_sha256 != args.expected_sha256 {
                return Err(source_unavailable());
            }
            (converted.pdf_bytes, converted.pdf_sha256, leases)
        }
    };
    let image = Renderer::render(
        source,
        render_digest,
        args.page,
        ticket.cancel.clone(),
        response_deadline,
    )
    .await?;
    if image.bytes == 0
        || image.bytes > MAX_PNG_BYTES
        || image.data_base64.len() != image.bytes.div_ceil(3) * 4
        || image.page != args.page
        || image.pages < args.page
        || image.pages > MAX_PAGE
    {
        return Err(worker_failed());
    }
    ticket.check(response_deadline)?;
    let mut result = json!({
        "preview_id": args.preview_id, "session_id": args.session_id,
        "source_sha256": args.expected_sha256,
        "page": image.page, "pages": image.pages, "mime": "image/png",
        "width": image.width, "height": image.height, "bytes": image.bytes,
        "sha256": image.sha256, "data_base64": image.data_base64,
    });
    match args.source {
        PreviewSource::Artifact {
            event_id,
            artifact_index,
            ..
        } => {
            result["event_id"] = json!(event_id);
            result["artifact_index"] = json!(artifact_index);
        }
        PreviewSource::InputDocument { document_id } => result["document_id"] = json!(document_id),
    }
    Ok((lease, workspace, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> PreviewRequest {
        PreviewArgs {
            preview_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            event_id: Uuid::new_v4(),
            artifact_index: 0,
            expected_sha256: "a".repeat(64),
            page: 1,
        }
        .request(PreviewKind::Pdf)
        .unwrap()
    }

    fn input_args() -> PreviewRequest {
        InputDocumentPreviewArgs {
            preview_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            document_id: Uuid::new_v4(),
            expected_sha256: "a".repeat(64),
            page: 1,
        }
        .request()
        .unwrap()
    }

    fn start(
        registry: &mut Registry,
        client: Uuid,
        request: &PreviewRequest,
        office_ready: bool,
    ) -> Result<Arc<Ticket>, RpcError> {
        registry.start(
            client,
            request.preview_id,
            request.session_id,
            request.wait_budget(office_ready),
        )
    }

    #[test]
    fn preview_source_lock_waits_for_release_and_observes_cancellation() {
        use std::{cell::Cell, sync::mpsc, thread};

        for cancel_while_waiting in [false, true] {
            let store = Arc::new(Mutex::new(7));
            let held = store.lock().unwrap();
            let cancel = CancellationToken::new();
            let (attempted, waiting) = mpsc::sync_channel(1);
            let worker = thread::spawn({
                let store = store.clone();
                let cancel = cancel.clone();
                move || {
                    let attempts = Cell::new(0);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    lock_source(&store, deadline, || {
                        attempts.set(attempts.get() + 1);
                        if attempts.get() == 2 {
                            attempted.send(()).unwrap();
                        }
                        check_deadline(&cancel, deadline)
                    })
                    .map(|value| *value)
                }
            });
            waiting.recv_timeout(Duration::from_secs(3)).unwrap();
            if cancel_while_waiting {
                cancel.cancel();
                let error = worker.join().unwrap().unwrap_err();
                assert_eq!(error.data.unwrap()["code"], "pdf_preview_cancelled");
                drop(held);
            } else {
                drop(held);
                assert_eq!(worker.join().unwrap().unwrap(), 7);
            }
        }
    }

    #[test]
    fn preview_source_lock_distinguishes_deadline_from_storage_poison() {
        let store = Mutex::new(());
        let held = store.lock().unwrap();
        let error = lock_source(
            &store,
            Instant::now() + Duration::from_millis(12),
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "pdf_preview_timeout");
        drop(held);
        let poisoned = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _held = store.lock().unwrap();
                    panic!("test poisons the storage mutex");
                })
                .join()
        });
        assert!(poisoned.is_err());
        assert_eq!(
            lock_source(&store, Instant::now() + Duration::from_secs(1), || Ok(()))
                .unwrap_err()
                .code,
            wire::STORAGE_ERROR
        );
    }

    #[test]
    fn preview_arguments_are_closed_and_bounded() {
        let request = args();
        assert!(request.validate().is_ok());
        let PreviewSource::Artifact { event_id, .. } = request.source else {
            unreachable!()
        };
        let good = json!({
            "preview_id":request.preview_id,"session_id":request.session_id,"event_id":event_id,
            "artifact_index":0,"expected_sha256":request.expected_sha256,"page":1
        });
        for (key, value) in [
            ("unknown", json!(true)),
            ("page", json!(1001)),
            ("page", json!(0)),
            ("event_id", json!(Uuid::nil())),
            ("expected_sha256", json!("A".repeat(64))),
            ("artifact_index", json!(128)),
            ("session_id", Value::Null),
        ] {
            let mut invalid = good.clone();
            invalid[key] = value;
            assert!(
                serde_json::from_value::<PreviewArgs>(invalid)
                    .and_then(|args| args
                        .request(PreviewKind::Pdf)
                        .map_err(serde::de::Error::custom))
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn preview_registry_retains_capacity_through_reap_and_binds_cancel_to_owner() {
        let (client, other, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut registry = Registry::default();
        let request = input_args();
        let ticket = start(&mut registry, client, &request, true).unwrap();
        assert!(start(&mut registry, client, &args(), false).is_err());
        let other_ticket = start(&mut registry, other, &args(), false).unwrap();
        assert_eq!(
            ticket.cancel_wait_deadline - ticket.source_deadline,
            Duration::from_secs(30)
        );
        assert_eq!(
            other_ticket.cancel_wait_deadline - other_ticket.source_deadline,
            Duration::from_secs(8)
        );
        assert!(matches!(
            registry.cancel(other, request.preview_id).unwrap(),
            Cancellation::Foreign
        ));
        assert!(registry.check(&ticket, ticket.cancel_wait_deadline).is_ok());
        let Cancellation::Active(pending) = registry.cancel(client, request.preview_id).unwrap()
        else {
            panic!("active cancel must wait for release");
        };
        let wait = Cancellation::Active(pending).wait();
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert!(
            registry
                .check(&ticket, ticket.cancel_wait_deadline)
                .is_err()
        );
        assert!(start(&mut registry, third, &args(), false).is_err());
        registry.release(&ticket);
        assert!(wait.await.unwrap());
        let third_ticket = start(&mut registry, third, &args(), false).unwrap();
        registry.release(&other_ticket);
        registry.release(&third_ticket);
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn dropped_preview_rpc_keeps_lease_until_worker_finishes() {
        let history = Arc::new(HistoryAccess::default());
        let client = Uuid::new_v4();
        let lease = history.begin_preview(client, &input_args(), true).unwrap();
        let cancel = lease.ticket.cancel.clone();
        let entered = CancellationToken::new();
        let reaping = CancellationToken::new();
        let reaped = CancellationToken::new();

        let caller = tokio::spawn(supervise(cancel.clone(), {
            let entered = entered.clone();
            let reaping = reaping.clone();
            let reaped = reaped.clone();
            async move {
                let _lease = lease;
                entered.cancel();
                cancel.cancelled().await;
                reaping.cancel();
                reaped.cancelled().await;
                Ok(())
            }
        }));
        entered.cancelled().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        reaping.cancelled().await;
        assert!(history.begin_preview(client, &args(), false).is_err());
        assert!(!history.pdf_previews_empty());
        reaped.cancel();
        assert!(history.drain_pdf_previews(Duration::from_secs(1)).await);
        assert!(history.begin_preview(client, &args(), false).is_ok());
    }

    #[test]
    fn preview_early_cancel_is_bounded_and_removed_on_client_close() {
        let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
        let mut registry = Registry::default();
        let request = args();
        assert!(matches!(
            registry.cancel(client, request.preview_id).unwrap(),
            Cancellation::Recorded
        ));
        assert!(start(&mut registry, client, &request, false).is_err());
        assert!(start(&mut registry, other, &request, false).is_ok());
        for _ in 1..MAX_EARLY_CANCELLATIONS_PER_CLIENT {
            assert!(matches!(
                registry.cancel(client, Uuid::new_v4()).unwrap(),
                Cancellation::Recorded
            ));
        }
        assert!(registry.cancel(client, Uuid::new_v4()).is_err());
        registry.clear_client(client);
        assert!(registry.early_cancel.is_empty());
        let expired = args();
        registry
            .early_cancel
            .insert((client, expired.preview_id), Instant::now());
        assert!(start(&mut registry, client, &expired, false).is_ok());
    }

    #[test]
    fn preview_session_fence_cancels_existing_tickets_and_blocks_new_ones() {
        let history = Arc::new(HistoryAccess::default());
        let client = Uuid::new_v4();
        let request = args();
        let existing = history.begin_preview(client, &request, false).unwrap();
        let fence = history.fence(request.session_id).unwrap();
        assert!(existing.check_result().is_err());
        assert!(
            history
                .begin_preview(Uuid::new_v4(), &request, false)
                .is_err()
        );
        drop(fence);
        assert!(existing.check_result().is_err());
        drop(existing);
        let fresh = history.begin_preview(client, &request, false).unwrap();
        assert!(fresh.check_result().is_ok());
        history.clear_client(client);
        assert!(fresh.check_result().is_err());
        assert!(!history.pdf_previews_empty());
        drop(fresh);
        assert!(history.pdf_previews_empty());
    }

    #[test]
    fn input_pdf_reply_rechecks_original_admission_deadline_under_registry_lock() {
        let history = Arc::new(HistoryAccess::default());
        let client = Uuid::new_v4();
        let request = input_args();
        let mut lease = history
            .begin_preview(client, &request, true)
            .unwrap()
            .with_response_deadline(SourceFormat::Pdf);
        let admission = lease.ticket.admitted_at;
        assert_eq!(lease.ticket.source_deadline, admission + SOURCE_TIME_LIMIT);
        assert_eq!(
            lease.ticket.cancel_wait_deadline,
            admission + OFFICE_TIME_LIMIT
        );
        assert_eq!(lease.response_deadline, admission + PDF_TIME_LIMIT);
        assert!(lease.check_result().is_ok());

        // Model the final response check after the local PDF budget expired,
        // while the immutable cancel wait ceiling remains in the future.
        lease.response_deadline = Instant::now();
        assert!(lease.ticket.cancel_wait_deadline > lease.response_deadline);
        let error = lease.finish().unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "pdf_preview_timeout");
        assert!(history.pdf_previews_empty());
    }

    #[test]
    fn input_preview_args_are_closed_and_capability_format_order_is_stable() {
        let good = json!({"preview_id":Uuid::new_v4(),"session_id":Uuid::new_v4(),
            "document_id":Uuid::new_v4(),"expected_sha256":"a".repeat(64),"page":1});
        let parse = |value| {
            serde_json::from_value::<InputDocumentPreviewArgs>(value)
                .and_then(|args| args.request().map_err(serde::de::Error::custom))
        };
        assert!(parse(good.clone()).is_ok());
        for (key, value) in [
            ("path", json!("original.pdf")),
            ("event_id", json!(Uuid::new_v4())),
            ("artifact_index", json!(0)),
            ("format", json!("pdf")),
            ("document_id", json!(Uuid::nil())),
            ("page", json!(0)),
            ("page", json!(1001)),
            ("expected_sha256", Value::Null),
        ] {
            let mut invalid = good.clone();
            invalid[key] = value;
            assert!(parse(invalid).is_err(), "{key}");
        }
        assert_eq!(
            input_preview_capabilities(false),
            json!({"version":1,"formats":["pdf"]})
        );
        assert_eq!(
            input_preview_capabilities(true),
            json!({"version":1,"formats":["pdf","docx","xlsx","pptx"]})
        );
    }
}
