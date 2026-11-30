//! Operator-owned, process-local attachment staging. No asset is published here.
use crate::{
    clients::ClientRegistry,
    document_uploads::{self, DocumentFormat, DocumentUploadSource, LoadedDocument},
    history_access::HistoryAccess,
    images::{self, InputImageSource, LoadedImage},
    tools::ToolHost,
    wire::{self, RpcError},
    workspace_gate::WorkspaceLease,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) const CAPABILITY: &str = "session.input.image_uploads";
pub(crate) const BEGIN: &str = "session.image_upload.begin";
pub(crate) const CHUNK: &str = "session.image_upload.chunk";
pub(crate) const FINISH: &str = "session.image_upload.finish";
pub(crate) const STATUS: &str = "session.image_upload.status";
pub(crate) const CANCEL: &str = "session.image_upload.cancel";
pub(crate) const LIST: &str = "session.image_upload.list";
const CHUNK_BYTES: usize = 48 * 1024;
const TTL: Duration = Duration::from_secs(600);
const MAX_UPLOADS: usize = 32;
const MAX_BYTES: usize = MAX_UPLOADS * images::MAX_IMAGE_BYTES;
const MAX_DECODERS: usize = 2;
const EARLY_CANCEL_TTL: Duration = Duration::from_secs(10);
const MAX_TRACKED: usize = 64;
const MAX_TRACKED_PER_OWNER: usize = 8;

pub(crate) fn limits() -> Value {
    json!({
        "version":1,"formats":["image/png","image/jpeg"],"max_images":images::MAX_IMAGES,
        "max_image_bytes":images::MAX_IMAGE_BYTES,"max_total_bytes":images::MAX_TOTAL_IMAGE_BYTES,
        "chunk_bytes":CHUNK_BYTES,"ttl_seconds":TTL.as_secs()
    })
}

fn error(code: i64, reason: &str, message: &str) -> RpcError {
    RpcError::new(code, message).with_data(json!({"code":reason}))
}

pub(crate) fn unavailable() -> RpcError {
    error(
        wire::NOT_FOUND,
        "image_upload_unavailable",
        "image upload is unavailable",
    )
}

pub(crate) fn submit_rejected(error: RpcError) -> RpcError {
    RpcError::new(error.code, error.message)
        .with_data(json!({"code":"image_upload_submit_rejected"}))
}

fn busy() -> RpcError {
    error(
        wire::BUSY,
        "image_upload_busy",
        "image upload capacity is busy",
    )
}

fn invalid() -> RpcError {
    error(
        -32602,
        "image_upload_invalid",
        "invalid image upload or image bytes",
    )
}

fn offset_conflict(received: usize) -> RpcError {
    RpcError::new(wire::CONFLICT, "image upload offset differs")
        .with_data(json!({"code":"image_upload_offset_conflict","received":received}))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    #[default]
    Image,
    Document,
}
type Key = (Kind, Uuid);

impl Kind {
    fn unavailable(self) -> RpcError {
        match self {
            Self::Image => unavailable(),
            Self::Document => document_uploads::unavailable(),
        }
    }
    fn busy(self) -> RpcError {
        match self {
            Self::Image => busy(),
            Self::Document => error(
                wire::BUSY,
                "document_upload_busy",
                "document upload capacity is busy",
            ),
        }
    }
    fn invalid(self) -> RpcError {
        match self {
            Self::Image => invalid(),
            Self::Document => error(
                -32602,
                "document_upload_invalid",
                "invalid document upload or bytes",
            ),
        }
    }
    fn offset_conflict(self, received: usize) -> RpcError {
        match self {
            Self::Image => offset_conflict(received),
            Self::Document => RpcError::new(wire::CONFLICT, "document upload offset differs")
                .with_data(json!({"code":"document_upload_offset_conflict","received":received})),
        }
    }
    fn limits(self) -> (usize, usize, usize) {
        match self {
            Self::Image => (
                images::MAX_IMAGES,
                images::MAX_TOTAL_IMAGE_BYTES,
                images::MAX_IMAGE_BYTES,
            ),
            Self::Document => (
                document_uploads::MAX_DOCUMENTS,
                document_uploads::MAX_TOTAL_BYTES,
                document_uploads::MAX_BYTES,
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) session_id: Uuid,
    pub(crate) upload_id: Uuid,
    #[serde(skip)]
    kind: Kind,
}

impl Request {
    pub(crate) fn validate(self) -> Result<Self, RpcError> {
        if self.session_id.is_nil() || self.upload_id.is_nil() {
            return Err(self.kind.invalid());
        }
        Ok(self)
    }
    pub(crate) fn document(self) -> Self {
        Self {
            kind: Kind::Document,
            ..self
        }
    }
    fn key(self) -> Key {
        (self.kind, self.upload_id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BeginArgs {
    session_id: Uuid,
    upload_id: Uuid,
    bytes: usize,
    sha256: String,
}
impl BeginArgs {
    pub(crate) fn request(&self) -> Result<Request, RpcError> {
        if !(1..=images::MAX_IMAGE_BYTES).contains(&self.bytes)
            || !document_uploads::sha256_valid(&self.sha256)
        {
            return Err(invalid());
        }
        Request {
            session_id: self.session_id,
            upload_id: self.upload_id,
            kind: Kind::Image,
        }
        .validate()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChunkArgs {
    session_id: Uuid,
    upload_id: Uuid,
    offset: usize,
    data_base64: String,
}
impl ChunkArgs {
    fn decode(self, kind: Kind) -> Result<(Request, usize, Vec<u8>), RpcError> {
        let request = Request {
            session_id: self.session_id,
            upload_id: self.upload_id,
            kind,
        }
        .validate()?;
        if self.data_base64.len() > CHUNK_BYTES.div_ceil(3) * 4 || self.offset > kind.limits().2 {
            return Err(kind.invalid());
        }
        let bytes = STANDARD
            .decode(&self.data_base64)
            .map_err(|_| kind.invalid())?;
        if bytes.is_empty()
            || bytes.len() > CHUNK_BYTES
            || STANDARD.encode(&bytes) != self.data_base64
        {
            return Err(kind.invalid());
        }
        Ok((request, self.offset, bytes))
    }
}

#[derive(Clone)]
enum ReadyUpload {
    Image(LoadedImage),
    Document(LoadedDocument),
}
impl ReadyUpload {
    fn bytes(&self) -> &Arc<Vec<u8>> {
        match self {
            Self::Image(image) => &image.bytes,
            Self::Document(document) => &document.bytes,
        }
    }
}

enum State {
    Receiving(Vec<u8>),
    Validating {
        decode_id: Uuid,
        cancel: CancellationToken,
        discarded: bool,
    },
    Ready(ReadyUpload),
    Submitting {
        operation: Uuid,
        upload: ReadyUpload,
        discarded: bool,
    },
}

struct Entry {
    owner: Uuid,
    session: Uuid,
    bytes: usize,
    sha256: String,
    format: Option<DocumentFormat>,
    expires: Instant,
    cancelled_until: Option<Instant>,
    state: State,
}

impl Entry {
    fn available(&self) -> bool {
        !matches!(
            self.state,
            State::Validating {
                discarded: true,
                ..
            }
        )
    }

    fn status(&self, request: Request, now: Instant) -> Value {
        let (state, received, ready) = match &self.state {
            State::Receiving(bytes) => ("receiving", bytes.len(), None),
            State::Validating { .. } => ("validating", self.bytes, None),
            State::Ready(image) => ("ready", self.bytes, Some(image)),
            State::Submitting { upload, .. } => ("submitting", self.bytes, Some(upload)),
        };
        let mut status = json!({
            "session_id":request.session_id,"upload_id":request.upload_id,"state":state,
            "received":received,"bytes":self.bytes,"sha256":self.sha256,
            "expires_in_ms":self.expires.saturating_duration_since(now).as_millis()
        });
        if let Some(format) = self.format {
            status["format"] = json!(format);
        }
        match ready {
            Some(ReadyUpload::Image(image)) => {
                status["media_type"] = json!(image.info.media_type);
                status["width"] = json!(image.info.width);
                status["height"] = json!(image.info.height);
            }
            Some(ReadyUpload::Document(document)) => {
                status["media_type"] = json!(document.format.media_type());
            }
            None => {}
        }
        status
    }

    // A decoder or a commit still owns its reservation until it settles.
    fn discard(&mut self) -> bool {
        match &mut self.state {
            State::Validating {
                discarded, cancel, ..
            } => {
                *discarded = true;
                cancel.cancel();
                false
            }
            State::Submitting { discarded, .. } => {
                *discarded = true;
                false
            }
            _ => true,
        }
    }
}

struct CancelFence {
    until: Instant,
    known: bool,
}

#[derive(Default)]
pub(crate) struct Registry {
    entries: BTreeMap<Key, Entry>,
    cancel_fences: BTreeMap<(Uuid, Request), CancelFence>,
    submits: BTreeSet<Uuid>,
}

impl Registry {
    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| entry.expires > now || !entry.discard());
        self.cancel_fences.retain(|_, fence| fence.until > now);
    }

    fn get_mut(
        &mut self,
        owner: Uuid,
        request: Request,
        now: Instant,
    ) -> Result<&mut Entry, RpcError> {
        self.prune(now);
        self.entries
            .get_mut(&request.key())
            .filter(|entry| {
                entry.owner == owner && entry.session == request.session_id && entry.available()
            })
            .ok_or_else(|| request.kind.unavailable())
    }

    fn tracks_capacity(&self, owner: Uuid) -> bool {
        let active = self
            .entries
            .values()
            .filter(|entry| entry.owner == owner)
            .count();
        let fenced = self
            .cancel_fences
            .keys()
            .filter(|(client, _)| *client == owner)
            .count();
        self.entries.len() + self.cancel_fences.len() < MAX_TRACKED
            && active + fenced < MAX_TRACKED_PER_OWNER
    }

    fn preflight_begin(
        &mut self,
        owner: Uuid,
        request: Request,
        bytes: usize,
        sha256: &str,
        format: Option<DocumentFormat>,
        now: Instant,
    ) -> Result<Option<Value>, RpcError> {
        self.prune(now);
        if self.cancel_fences.contains_key(&(owner, request))
            || self
                .cancel_fences
                .iter()
                .any(|((_, prior), fence)| fence.known && prior.key() == request.key())
        {
            return Err(request.kind.unavailable());
        }
        if let Some(entry) = self.entries.get(&request.key()) {
            if entry.owner != owner || entry.session != request.session_id || !entry.available() {
                return Err(request.kind.unavailable());
            }
            if entry.bytes != bytes || entry.sha256 != sha256 || entry.format != format {
                return Err(RpcError::new(
                    wire::CONFLICT,
                    "upload id has different parameters",
                ));
            }
            return Ok(Some(entry.status(request, now)));
        }
        let client = self
            .entries
            .iter()
            .filter(|((kind, _), entry)| *kind == request.kind && entry.owner == owner);
        let client_count = client.clone().count();
        let client_bytes = client.map(|(_, entry)| entry.bytes).sum::<usize>();
        let (count_limit, bytes_limit, _) = request.kind.limits();
        let total_bytes = self
            .entries
            .values()
            .map(|entry| entry.bytes)
            .sum::<usize>();
        if client_count >= count_limit
            || client_bytes + bytes > bytes_limit
            || self.entries.len() >= MAX_UPLOADS
            || total_bytes + bytes > MAX_BYTES
            || !self.tracks_capacity(owner)
        {
            return Err(request.kind.busy());
        }
        Ok(None)
    }

    fn begin(
        &mut self,
        owner: Uuid,
        request: Request,
        bytes: usize,
        sha256: String,
        format: Option<DocumentFormat>,
        now: Instant,
    ) -> Result<Value, RpcError> {
        if let Some(status) = self.preflight_begin(owner, request, bytes, &sha256, format, now)? {
            return Ok(status);
        }
        let entry = Entry {
            owner,
            session: request.session_id,
            bytes,
            sha256,
            format,
            expires: now + TTL,
            cancelled_until: None,
            state: State::Receiving(Vec::with_capacity(bytes)),
        };
        let status = entry.status(request, now);
        self.entries.insert(request.key(), entry);
        Ok(status)
    }

    fn chunk(
        &mut self,
        owner: Uuid,
        request: Request,
        offset: usize,
        data: &[u8],
        now: Instant,
    ) -> Result<Value, RpcError> {
        let entry = self.get_mut(owner, request, now)?;
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| request.kind.invalid())?;
        if end > entry.bytes {
            return Err(request.kind.invalid());
        }
        match &mut entry.state {
            State::Receiving(bytes) if offset == bytes.len() => bytes.extend_from_slice(data),
            State::Receiving(bytes) if bytes.get(offset..end) == Some(data) => {}
            State::Receiving(bytes) => return Err(request.kind.offset_conflict(bytes.len())),
            State::Ready(upload) | State::Submitting { upload, .. }
                if upload.bytes().get(offset..end) == Some(data) => {}
            State::Validating { .. } => return Err(request.kind.busy()),
            _ => return Err(request.kind.offset_conflict(entry.bytes)),
        }
        Ok(entry.status(request, now))
    }

    fn decoders_in_use(&self) -> usize {
        // Upload submissions may decode workspace images as well. Their
        // reservations follow the blocking workers through commit.
        self.submits.len()
            + self
                .entries
                .values()
                .filter(|entry| matches!(entry.state, State::Validating { .. }))
                .count()
    }

    fn start_decode(
        &mut self,
        owner: Uuid,
        request: Request,
        now: Instant,
    ) -> Result<Finish, RpcError> {
        self.prune(now);
        let decoders = self.decoders_in_use();
        let entry = self.get_mut(owner, request, now)?;
        let State::Receiving(bytes) = &mut entry.state else {
            return Ok(Finish::Status(entry.status(request, now)));
        };
        if bytes.len() != entry.bytes {
            return Err(request.kind.offset_conflict(bytes.len()));
        }
        if decoders >= MAX_DECODERS {
            return Err(request.kind.busy());
        }
        let data = std::mem::take(bytes);
        let decode_id = Uuid::new_v4();
        let cancel = CancellationToken::new();
        entry.state = State::Validating {
            decode_id,
            cancel: cancel.clone(),
            discarded: false,
        };
        Ok(Finish::Decode(DecodeWork {
            bytes: data,
            digest: entry.sha256.clone(),
            decode_id,
            cancel,
            format: entry.format,
            deadline: (now + Duration::from_secs(20))
                .min(entry.expires)
                .into_std(),
        }))
    }

    fn finish_decode(
        &mut self,
        request: Request,
        decode_id: Uuid,
        outcome: Result<ReadyUpload, RpcError>,
        now: Instant,
    ) -> Result<Value, RpcError> {
        self.prune(now);
        let entry = self
            .entries
            .get_mut(&request.key())
            .ok_or_else(|| request.kind.unavailable())?;
        let State::Validating {
            decode_id: active,
            discarded,
            ..
        } = entry.state
        else {
            return Err(request.kind.unavailable());
        };
        if active != decode_id {
            return Err(request.kind.unavailable());
        }
        if discarded {
            self.retire(request.key(), now);
            return Err(request.kind.unavailable());
        }
        match outcome {
            Ok(image) => {
                entry.state = State::Ready(image);
                Ok(entry.status(request, now))
            }
            Err(error) => {
                self.entries.remove(&request.key());
                Err(error)
            }
        }
    }

    fn retire(&mut self, (kind, upload_id): Key, now: Instant) {
        if let Some(entry) = self.entries.remove(&(kind, upload_id))
            && let Some(until) = entry.cancelled_until.filter(|until| *until > now)
        {
            let request = Request {
                session_id: entry.session,
                upload_id,
                kind,
            };
            self.cancel_fences
                .insert((entry.owner, request), CancelFence { until, known: true });
        }
    }

    fn cancel(&mut self, owner: Uuid, request: Request, now: Instant) -> Result<Value, RpcError> {
        self.prune(now);
        if let Some(entry) = self.entries.get_mut(&request.key()) {
            if entry.owner != owner || entry.session != request.session_id {
                return Ok(json!({"cancelled":false,"state":"unavailable"}));
            }
            if matches!(entry.state, State::Submitting { .. }) {
                return Ok(json!({"cancelled":false,"state":"submitting"}));
            }
            entry.cancelled_until.get_or_insert(now + EARLY_CANCEL_TTL);
            if entry.discard() {
                self.retire(request.key(), now);
            }
            return Ok(json!({"cancelled":true,"state":"cancelled"}));
        }
        let key = (owner, request);
        if !self.cancel_fences.contains_key(&key) {
            if self
                .cancel_fences
                .iter()
                .any(|((_, prior), fence)| fence.known && prior.key() == request.key())
            {
                return Ok(json!({"cancelled":false,"state":"unavailable"}));
            }
            if !self.tracks_capacity(owner) {
                return Err(request.kind.busy());
            }
            self.cancel_fences.insert(
                key,
                CancelFence {
                    until: now + EARLY_CANCEL_TTL,
                    known: false,
                },
            );
        }
        Ok(json!({"cancelled":true,"state":"cancelled"}))
    }

    pub(crate) fn list(&mut self, owner: Uuid, kind: Kind, now: Instant) -> Value {
        self.prune(now);
        let uploads = self
            .entries
            .iter()
            .filter(|((entry_kind, _), entry)| {
                *entry_kind == kind && entry.owner == owner && entry.available()
            })
            .map(|((_, id), entry)| {
                entry.status(
                    Request {
                        session_id: entry.session,
                        upload_id: *id,
                        kind,
                    },
                    now,
                )
            })
            .collect::<Vec<_>>();
        json!({"uploads":uploads})
    }

    fn ready(
        &mut self,
        owner: Uuid,
        request: Request,
        now: Instant,
    ) -> Result<ReadyUpload, RpcError> {
        match &self.get_mut(owner, request, now)?.state {
            State::Ready(upload) => Ok(upload.clone()),
            State::Submitting { .. } => Err(request.kind.busy()),
            _ => Err(request.kind.unavailable()),
        }
    }

    fn claim(
        &mut self,
        owner: Uuid,
        session: Uuid,
        operation: Uuid,
        uploads: &[(Key, ReadyUpload)],
        now: Instant,
    ) -> Result<Vec<Key>, RpcError> {
        let mut ids = Vec::with_capacity(uploads.len());
        for (key, upload) in uploads {
            let (kind, upload_id) = *key;
            let current = self.ready(
                owner,
                Request {
                    session_id: session,
                    upload_id,
                    kind,
                },
                now,
            )?;
            if !Arc::ptr_eq(current.bytes(), upload.bytes()) || ids.contains(key) {
                return Err(kind.unavailable());
            }
            ids.push(*key);
        }
        for id in &ids {
            let entry = self
                .entries
                .get_mut(id)
                .expect("ready upload under registry lock");
            let State::Ready(upload) = &entry.state else {
                unreachable!("validated ready upload");
            };
            entry.state = State::Submitting {
                operation,
                upload: upload.clone(),
                discarded: false,
            };
        }
        Ok(ids)
    }

    fn release_claim(&mut self, ids: &[Key], operation: Uuid, result: ClaimResult, now: Instant) {
        for id in ids {
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            let State::Submitting {
                operation: current,
                upload,
                discarded,
            } = &entry.state
            else {
                continue;
            };
            if *current != operation {
                continue;
            }
            if result != ClaimResult::DefiniteRejected || *discarded || entry.expires <= now {
                self.entries.remove(id);
            } else {
                entry.state = State::Ready(upload.clone());
            }
        }
    }

    pub(crate) fn clear_client(&mut self, owner: Uuid) {
        self.entries.retain(|_, entry| {
            if entry.owner != owner {
                return true;
            }
            entry.cancelled_until = None;
            !entry.discard()
        });
        self.cancel_fences.retain(|(client, _), _| *client != owner);
    }

    pub(crate) fn clear_session(&mut self, session: Uuid) {
        self.entries.retain(|_, entry| {
            if entry.session != session {
                return true;
            }
            entry.cancelled_until = None;
            !entry.discard()
        });
        self.cancel_fences
            .retain(|(_, request), _| request.session_id != session);
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.submits.is_empty()
            && !self.entries.values().any(|entry| {
                matches!(
                    entry.state,
                    State::Validating { .. } | State::Submitting { .. }
                )
            })
    }

    pub(crate) fn clear(&mut self) {
        self.entries.retain(|_, entry| {
            entry.cancelled_until = None;
            !entry.discard()
        });
        self.cancel_fences.clear();
    }
}

enum Finish {
    Status(Value),
    Decode(DecodeWork),
}

struct DecodeWork {
    bytes: Vec<u8>,
    digest: String,
    decode_id: Uuid,
    cancel: CancellationToken,
    format: Option<DocumentFormat>,
    deadline: std::time::Instant,
}

#[derive(Clone)]
pub(crate) struct Owner {
    pub(crate) client: Uuid,
    pub(crate) clients: Arc<Mutex<ClientRegistry>>,
    pub(crate) history: Arc<HistoryAccess>,
    pub(crate) stopping: Arc<AtomicBool>,
}

impl Owner {
    fn with_owner<T>(&self, work: impl FnOnce() -> Result<T, RpcError>) -> Result<T, RpcError> {
        let clients = self.clients.lock().map_err(|_| unavailable())?;
        if clients.owner_of(self.client).is_none() {
            return Err(RpcError::new(
                wire::CLIENT_CLOSED,
                "client reference is closed",
            ));
        }
        if self.stopping.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        work()
    }

    fn with<T>(
        &self,
        session: Uuid,
        work: impl FnOnce(&mut Registry) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_owner(|| self.history.with_image_uploads(session, work))
    }

    pub(crate) fn list(&self) -> Result<Value, RpcError> {
        self.list_kind(Kind::Image)
    }

    pub(crate) fn list_kind(&self, kind: Kind) -> Result<Value, RpcError> {
        self.with_owner(|| self.history.list_uploads(self.client, kind))
    }

    pub(crate) fn begin(
        &self,
        request: Request,
        args: BeginArgs,
        check_new: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        self.begin_bound(request, args.bytes, args.sha256, None, check_new)
    }

    pub(crate) fn begin_document(
        &self,
        args: document_uploads::BeginArgs,
        max_bytes: usize,
        check_new: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let request = Request {
            session_id: args.session_id,
            upload_id: args.upload_id,
            kind: Kind::Document,
        }
        .validate()?;
        if !(1..=max_bytes).contains(&args.bytes) || !document_uploads::sha256_valid(&args.sha256) {
            return Err(Kind::Document.invalid());
        }
        self.begin_bound(
            request,
            args.bytes,
            args.sha256,
            Some(args.format),
            check_new,
        )
    }

    fn begin_bound(
        &self,
        request: Request,
        bytes: usize,
        digest: String,
        format: Option<DocumentFormat>,
        check_new: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        if let Some(status) = self.with(request.session_id, |registry| {
            registry.preflight_begin(self.client, request, bytes, &digest, format, Instant::now())
        })? {
            return Ok(status);
        }
        // Core keeps Store across this durable uniqueness check and final admission.
        check_new()?;
        self.with(request.session_id, |registry| {
            registry.begin(self.client, request, bytes, digest, format, Instant::now())
        })
    }

    pub(crate) fn status(&self, request: Request) -> Result<Value, RpcError> {
        self.with(request.session_id, |registry| {
            let now = Instant::now();
            Ok(registry
                .get_mut(self.client, request, now)?
                .status(request, now))
        })
    }

    pub(crate) fn chunk(&self, args: ChunkArgs) -> Result<Value, RpcError> {
        self.chunk_kind(args, Kind::Image)
    }

    pub(crate) fn chunk_kind(&self, args: ChunkArgs, kind: Kind) -> Result<Value, RpcError> {
        let (request, offset, data) = args.decode(kind)?;
        self.with(request.session_id, |registry| {
            registry.chunk(self.client, request, offset, &data, Instant::now())
        })
    }

    pub(crate) fn cancel(&self, request: Request) -> Result<Value, RpcError> {
        self.with(request.session_id, |registry| {
            registry.cancel(self.client, request, Instant::now())
        })
    }

    fn complete_decode(
        &self,
        request: Request,
        lease: &mut DecodeLease,
        outcome: Result<ReadyUpload, RpcError>,
    ) -> Result<Value, RpcError> {
        let result = self.with(request.session_id, |registry| {
            registry.finish_decode(request, lease.decode_id, outcome, Instant::now())
        });
        if result.is_ok() {
            lease.complete();
        }
        result
    }

    fn decode_lease(&self, request: Request, decode_id: Uuid) -> DecodeLease {
        DecodeLease {
            history: self.history.clone(),
            request,
            decode_id,
            completed: false,
        }
    }

    pub(crate) async fn finish(&self, request: Request) -> Result<Value, RpcError> {
        let work = self.with(request.session_id, |registry| {
            registry.start_decode(self.client, request, Instant::now())
        })?;
        let work = match work {
            Finish::Status(status) => return Ok(status),
            Finish::Decode(work) => work,
        };
        let owner = self.clone();
        let mut lease = self.decode_lease(request, work.decode_id);
        tokio::task::spawn_blocking(move || {
            let outcome = (|| {
                if images::reference(&work.bytes).sha256 != work.digest {
                    return Err(invalid());
                }
                let info = images::inspect(&work.bytes).map_err(|_| invalid())?;
                Ok(ReadyUpload::Image(LoadedImage {
                    source: InputImageSource::upload(request.upload_id),
                    bytes: Arc::new(work.bytes),
                    info,
                }))
            })();
            owner.complete_decode(request, &mut lease, outcome)
        })
        .await
        .map_err(|_| unavailable())?
    }

    pub(crate) async fn finish_document(
        &self,
        request: Request,
        tools: Arc<ToolHost>,
        workspace: WorkspaceLease,
    ) -> Result<Value, RpcError> {
        let work = self.with(request.session_id, |registry| {
            registry.start_decode(self.client, request, Instant::now())
        })?;
        let work = match work {
            Finish::Status(status) => return Ok(status),
            Finish::Decode(work) => work,
        };
        let owner = self.clone();
        let mut lease = self.decode_lease(request, work.decode_id);
        let _caller = work.cancel.clone().drop_guard();
        tokio::spawn(async move {
            let _workspace = workspace;
            let format = work.format.ok_or_else(|| Kind::Document.invalid())?;
            let validation = tools
                .validate_uploaded_document(
                    format,
                    &work.bytes,
                    &work.digest,
                    &work.cancel,
                    work.deadline,
                )
                .await;
            let outcome = if work.cancel.is_cancelled() {
                Err(error(
                    wire::NOT_READY,
                    "document_upload_cancelled",
                    "document upload validation cancelled",
                ))
            } else {
                validation
                    .map_err(|problem| match problem.code {
                        "cancelled" => error(
                            wire::NOT_READY,
                            "document_upload_cancelled",
                            "document upload validation cancelled",
                        ),
                        "timeout" => error(
                            wire::NOT_READY,
                            "document_upload_timeout",
                            "document upload validation timed out",
                        ),
                        "document_plugin_unavailable"
                        | "document_sandbox_unavailable"
                        | "document_python_unsupported"
                        | "document_dependency_unavailable"
                        | "document_python_changed" => error(
                            wire::NOT_READY,
                            "document_upload_validator_unavailable",
                            "document upload validator is unavailable",
                        ),
                        _ => Kind::Document.invalid(),
                    })
                    .map(|()| {
                        ReadyUpload::Document(LoadedDocument {
                            upload_id: request.upload_id,
                            format,
                            bytes: Arc::new(work.bytes),
                            sha256: work.digest,
                        })
                    })
            };
            owner.complete_decode(request, &mut lease, outcome)
        })
        .await
        .map_err(|_| Kind::Document.unavailable())?
    }

    pub(crate) fn reserve_submit(
        &self,
        session: Uuid,
        operation: Uuid,
    ) -> Result<SubmitLease, RpcError> {
        self.with(session, |registry| {
            if registry.decoders_in_use() >= MAX_DECODERS || !registry.submits.insert(operation) {
                return Err(busy());
            }
            Ok(SubmitLease {
                history: self.history.clone(),
                operation,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_claim<T>(
        &self,
        session: Uuid,
        operation: Uuid,
        sources: Vec<InputImageSource>,
        paths: Vec<Option<LoadedImage>>,
        documents: Vec<DocumentUploadSource>,
        prepare: impl FnOnce(&[LoadedImage], &[LoadedDocument]) -> Result<T, RpcError>,
    ) -> Result<(T, Vec<LoadedImage>, Vec<LoadedDocument>, Claim), RpcError> {
        if sources.len() != paths.len() {
            return Err(RpcError::new(-32603, "upload source preparation mismatch"));
        }
        self.with(session, |registry| {
            let now = Instant::now();
            let mut uploads = Vec::new();
            let mut images = Vec::with_capacity(sources.len());
            for (source, path) in sources.into_iter().zip(paths) {
                let image = match source {
                    InputImageSource::Workspace(_) => path
                        .ok_or_else(|| RpcError::new(-32603, "workspace image was not prepared"))?,
                    InputImageSource::Upload(source) => {
                        let request = Request {
                            session_id: session,
                            upload_id: source.upload_id,
                            kind: Kind::Image,
                        };
                        let upload = registry.ready(self.client, request, now)?;
                        let ReadyUpload::Image(image) = &upload else {
                            return Err(unavailable());
                        };
                        let image = image.clone();
                        uploads.push((request.key(), upload));
                        image
                    }
                };
                images.push(image);
            }
            let mut loaded_documents = Vec::with_capacity(documents.len());
            for source in documents {
                let request = Request {
                    session_id: session,
                    upload_id: source.upload_id,
                    kind: Kind::Document,
                };
                let upload = registry.ready(self.client, request, now)?;
                let ReadyUpload::Document(document) = &upload else {
                    return Err(document_uploads::unavailable());
                };
                loaded_documents.push(document.clone());
                uploads.push((request.key(), upload));
            }
            let prepared = prepare(&images, &loaded_documents)?;
            let ids = registry.claim(self.client, session, operation, &uploads, Instant::now())?;
            Ok((
                prepared,
                images,
                loaded_documents,
                Claim {
                    history: self.history.clone(),
                    ids,
                    operation,
                    result: ClaimResult::Indeterminate,
                },
            ))
        })
    }
}

pub(crate) struct SubmitLease {
    history: Arc<HistoryAccess>,
    operation: Uuid,
}
impl Drop for SubmitLease {
    fn drop(&mut self) {
        self.history.update_image_uploads(|registry| {
            registry.submits.remove(&self.operation);
        });
    }
}

struct DecodeLease {
    history: Arc<HistoryAccess>,
    request: Request,
    decode_id: Uuid,
    completed: bool,
}
impl DecodeLease {
    fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for DecodeLease {
    fn drop(&mut self) {
        if !self.completed {
            self.history.update_image_uploads(|registry| {
                if registry.entries.get(&self.request.key())
                    .is_some_and(|entry| matches!(entry.state, State::Validating { decode_id, .. } if decode_id == self.decode_id))
                {
                    registry.retire(self.request.key(), Instant::now());
                }
            });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimResult {
    Committed,
    DefiniteRejected,
    Indeterminate,
}

pub(crate) struct Claim {
    history: Arc<HistoryAccess>,
    ids: Vec<Key>,
    operation: Uuid,
    result: ClaimResult,
}
impl Claim {
    pub(crate) fn settle(&mut self, result: ClaimResult) {
        self.result = result;
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        self.history.update_image_uploads(|registry| {
            registry.release_claim(&self.ids, self.operation, self.result, Instant::now());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(session_id: Uuid) -> Request {
        Request {
            session_id,
            upload_id: Uuid::new_v4(),
            kind: Kind::Image,
        }
    }

    fn begin(request: Request, bytes: &[u8]) -> BeginArgs {
        BeginArgs {
            session_id: request.session_id,
            upload_id: request.upload_id,
            bytes: bytes.len(),
            sha256: images::reference(bytes).sha256,
        }
    }

    fn registry_begin(
        registry: &mut Registry,
        owner: Uuid,
        request: Request,
        args: BeginArgs,
        now: Instant,
    ) -> Result<Value, RpcError> {
        registry.begin(owner, request, args.bytes, args.sha256, None, now)
    }

    #[tokio::test(start_paused = true)]
    async fn image_upload_shutdown_waits_for_validation_and_submission_leases() {
        let mut clients = ClientRegistry::new(1);
        let client = clients.open(Uuid::new_v4(), "drain").unwrap();
        let history = Arc::new(HistoryAccess::default());
        let owner = Owner {
            client,
            clients: Arc::new(Mutex::new(clients)),
            history: history.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let session = Uuid::new_v4();
        let ready = request(session);
        let validating = request(session);
        let operation = Uuid::new_v4();
        let bytes = images::tests::png_bytes(2, 3, false);
        for request in [ready, validating] {
            owner
                .begin(request, begin(request, &bytes), || Ok(()))
                .unwrap();
            history
                .with_image_uploads(session, |registry| {
                    registry.chunk(client, request, 0, &bytes, Instant::now())
                })
                .unwrap();
        }
        owner.finish(ready).await.unwrap();
        let Finish::Decode(DecodeWork { decode_id, .. }) = history
            .with_image_uploads(session, |registry| {
                registry.start_decode(client, validating, Instant::now())
            })
            .unwrap()
        else {
            panic!("validator admitted");
        };
        let decoder = DecodeLease {
            history: history.clone(),
            request: validating,
            decode_id,
            completed: false,
        };
        let reservation = owner.reserve_submit(session, operation).unwrap();
        let (_, loaded, _, claim) = owner
            .prepare_claim(
                session,
                operation,
                vec![InputImageSource::upload(ready.upload_id)],
                vec![None],
                Vec::new(),
                |_, _| Ok(()),
            )
            .unwrap();
        drop(loaded);

        owner.stopping.store(true, Ordering::Release);
        history.clear();
        assert!(!history.drain_image_uploads(Duration::from_millis(1)).await);

        let draining = history.drain_image_uploads(Duration::from_secs(1));
        tokio::pin!(draining);
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(decoder);
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(reservation);
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(claim);
        assert!(draining.await);
    }

    #[test]
    fn image_upload_resume_list_and_expiry_are_owner_bound() {
        let mut registry = Registry::default();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let now = Instant::now();
        let first = request(Uuid::new_v4());
        let second = request(Uuid::new_v4());
        for request in [first, second] {
            let state = registry_begin(
                &mut registry,
                owner,
                request,
                begin(request, b"abcdef"),
                now,
            )
            .unwrap();
            assert_eq!(state["state"], "receiving");
            assert_eq!(state["expires_in_ms"], 600_000);
        }
        let later = now + Duration::from_secs(2);
        let row = registry.chunk(owner, first, 0, b"abc", later).unwrap();
        assert_eq!(row["received"], 3);
        assert_eq!(row["expires_in_ms"], 598_000);
        assert_eq!(registry.chunk(owner, first, 0, b"abc", later).unwrap(), row);
        let conflict = registry.chunk(owner, first, 0, b"xxx", later).unwrap_err();
        assert_eq!(conflict.data.unwrap()["received"], 3);
        assert!(registry.chunk(other, first, 3, b"def", later).is_err());
        assert_eq!(
            registry.list(other, Kind::Image, later)["uploads"],
            json!([])
        );
        let list = registry.list(owner, Kind::Image, later);
        let uploads = list["uploads"].as_array().unwrap();
        assert_eq!(uploads.len(), 2);
        assert!(uploads[0]["upload_id"].as_str() < uploads[1]["upload_id"].as_str());
        assert!(uploads.iter().all(|row| row.get("data_base64").is_none()));
        registry.clear_session(first.session_id);
        assert_eq!(
            registry.list(owner, Kind::Image, later)["uploads"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            registry.list(owner, Kind::Image, now + TTL)["uploads"],
            json!([])
        );
    }

    #[test]
    fn image_upload_rejects_noncanonical_chunks_and_bounds_reservations() {
        let mut registry = Registry::default();
        let session = Uuid::new_v4();
        let now = Instant::now();
        for index in 0..MAX_UPLOADS {
            let owner = Uuid::from_u128((index / images::MAX_IMAGES + 1) as u128);
            let request = request(session);
            assert!(
                registry_begin(&mut registry, owner, request, begin(request, b"a"), now).is_ok()
            );
        }
        let extra = request(session);
        assert!(
            registry_begin(
                &mut registry,
                Uuid::new_v4(),
                extra,
                begin(extra, b"a"),
                now
            )
            .is_err()
        );
        registry.clear_client(Uuid::from_u128(1));
        let first_full_owner = Uuid::from_u128(2);
        assert!(
            registry_begin(
                &mut registry,
                first_full_owner,
                extra,
                begin(extra, b"a"),
                now
            )
            .is_err()
        );
        let mut oversized = begin(extra, b"a");
        oversized.bytes = images::MAX_IMAGE_BYTES + 1;
        assert!(oversized.request().is_err());
        for base64 in ["YQ", "YQ==\n", "Yf==", ""] {
            let chunk = ChunkArgs {
                session_id: session,
                upload_id: extra.upload_id,
                offset: 0,
                data_base64: base64.into(),
            };
            assert!(chunk.decode(Kind::Image).is_err());
        }
    }

    #[test]
    fn known_image_upload_cancel_keeps_its_fence_when_tracking_is_full() {
        let mut registry = Registry::default();
        let session = Uuid::new_v4();
        let now = Instant::now();
        let owner = Uuid::from_u128(1);
        let target = request(session);
        registry_begin(&mut registry, owner, target, begin(target, b"x"), now).unwrap();
        for index in 1..MAX_UPLOADS {
            let client = Uuid::from_u128((index / images::MAX_IMAGES + 1) as u128);
            let upload = request(session);
            registry_begin(&mut registry, client, upload, begin(upload, b"x"), now).unwrap();
        }
        for index in 0..(MAX_TRACKED - MAX_UPLOADS) {
            let client = Uuid::from_u128((index / 4 + 1) as u128);
            registry.cancel(client, request(session), now).unwrap();
        }
        assert_eq!(
            registry.entries.len() + registry.cancel_fences.len(),
            MAX_TRACKED
        );
        assert!(
            registry
                .cancel(Uuid::new_v4(), request(session), now)
                .is_err()
        );
        assert_eq!(
            registry.cancel(owner, target, now).unwrap()["cancelled"],
            true
        );
        assert_eq!(
            registry.entries.len() + registry.cancel_fences.len(),
            MAX_TRACKED
        );
        let near_end = now + EARLY_CANCEL_TTL - Duration::from_millis(1);
        assert_eq!(
            registry.cancel(owner, target, near_end).unwrap()["cancelled"],
            true
        );
        assert!(
            registry_begin(&mut registry, owner, target, begin(target, b"x"), near_end).is_err()
        );
        assert!(
            registry_begin(
                &mut registry,
                Uuid::new_v4(),
                target,
                begin(target, b"x"),
                near_end
            )
            .is_err()
        );
        assert!(
            registry_begin(
                &mut registry,
                owner,
                target,
                begin(target, b"x"),
                now + EARLY_CANCEL_TTL
            )
            .is_ok()
        );
    }

    #[test]
    fn image_upload_duplicate_begin_does_not_run_the_durable_scan() {
        let mut clients = ClientRegistry::new(1);
        let client = clients.open(Uuid::new_v4(), "preflight").unwrap();
        let owner = Owner {
            client,
            clients: Arc::new(Mutex::new(clients)),
            history: Arc::new(HistoryAccess::default()),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let target = request(Uuid::new_v4());
        let first = owner.begin(target, begin(target, b"x"), || Ok(())).unwrap();
        let duplicate = owner
            .begin(target, begin(target, b"x"), || panic!("unexpected scan"))
            .unwrap();
        assert_eq!(duplicate["upload_id"], first["upload_id"]);
        let different_scope = Request {
            session_id: Uuid::new_v4(),
            ..target
        };
        assert!(
            owner
                .begin(different_scope, begin(different_scope, b"x"), || panic!(
                    "unexpected scan"
                ))
                .is_err()
        );
        owner.cancel(target).unwrap();
        assert!(
            owner
                .begin(target, begin(target, b"x"), || panic!("unexpected scan"))
                .is_err()
        );
    }

    #[test]
    fn image_upload_early_cancel_and_decoder_limit_hold_until_cleanup() {
        let mut registry = Registry::default();
        let owner = Uuid::new_v4();
        let now = Instant::now();
        let session = Uuid::new_v4();
        let early = request(session);
        assert_eq!(
            registry.cancel(owner, early, now).unwrap()["cancelled"],
            true
        );
        assert!(registry_begin(&mut registry, owner, early, begin(early, b"a"), now).is_err());
        let requests = [request(session), request(session), request(session)];
        for request in requests {
            registry_begin(&mut registry, owner, request, begin(request, b"a"), now).unwrap();
            registry.chunk(owner, request, 0, b"a", now).unwrap();
        }
        let Finish::Decode(DecodeWork {
            decode_id: lease, ..
        }) = registry.start_decode(owner, requests[0], now).unwrap()
        else {
            panic!("first decoder admitted");
        };
        assert!(matches!(
            registry.start_decode(owner, requests[1], now).unwrap(),
            Finish::Decode(..)
        ));
        assert!(registry.start_decode(owner, requests[2], now).is_err());
        assert_eq!(
            registry.cancel(owner, requests[0], now).unwrap()["cancelled"],
            true
        );
        assert!(
            registry_begin(
                &mut registry,
                owner,
                requests[0],
                begin(requests[0], b"a"),
                now
            )
            .is_err()
        );
        assert!(registry.start_decode(owner, requests[2], now).is_err());
        assert!(
            registry
                .finish_decode(requests[0], lease, Err(invalid()), now)
                .is_err()
        );
        assert!(matches!(
            registry.start_decode(owner, requests[2], now).unwrap(),
            Finish::Decode(..)
        ));
    }

    #[test]
    fn image_upload_cancel_after_batch_claim_cannot_revoke_the_commit() {
        let mut registry = Registry::default();
        let owner = Uuid::new_v4();
        let now = Instant::now();
        let request = request(Uuid::new_v4());
        let operation = Uuid::new_v4();
        let bytes = crate::images::tests::png_bytes(2, 3, false);
        registry_begin(&mut registry, owner, request, begin(request, &bytes), now).unwrap();
        registry.chunk(owner, request, 0, &bytes, now).unwrap();
        let Finish::Decode(DecodeWork {
            decode_id: decode, ..
        }) = registry.start_decode(owner, request, now).unwrap()
        else {
            panic!("decoder admitted");
        };
        let image = LoadedImage {
            source: InputImageSource::upload(request.upload_id),
            info: images::inspect(&bytes).unwrap(),
            bytes: Arc::new(bytes),
        };
        registry
            .finish_decode(request, decode, Ok(ReadyUpload::Image(image.clone())), now)
            .unwrap();
        let ids = registry
            .claim(
                owner,
                request.session_id,
                operation,
                &[(request.key(), ReadyUpload::Image(image))],
                now,
            )
            .unwrap();
        let cancelled = registry.cancel(owner, request, now).unwrap();
        assert_eq!(cancelled, json!({"cancelled":false,"state":"submitting"}));
        registry.clear_session(request.session_id);
        assert!(registry.entries.contains_key(&request.key()));
        registry.release_claim(&ids, operation, ClaimResult::Committed, now);
        assert!(registry.entries.is_empty());
    }

    #[test]
    fn typed_upload_ids_share_bytes_and_decoders_without_sharing_drafts() {
        let mut registry = Registry::default();
        let client = Uuid::new_v4();
        let now = Instant::now();
        let image = request(Uuid::new_v4());
        let document = image.document();
        let format = Some(DocumentFormat::Pdf);
        let max = document_uploads::MAX_BYTES;
        let digest = "a".repeat(64);
        registry
            .begin(client, document, max, digest.clone(), format, now)
            .unwrap();
        registry_begin(&mut registry, client, image, begin(image, b"x"), now).unwrap();
        assert_eq!(
            registry.list(client, Kind::Document, now)["uploads"][0]["format"],
            "pdf"
        );
        assert!(
            registry.list(client, Kind::Image, now)["uploads"][0]
                .get("format")
                .is_none()
        );
        for owner in [client, Uuid::new_v4()] {
            let req = request(image.session_id).document();
            registry
                .begin(owner, req, max, digest.clone(), format, now)
                .unwrap();
        }
        assert!(
            registry
                .begin(
                    Uuid::new_v4(),
                    request(image.session_id).document(),
                    max,
                    digest,
                    format,
                    now
                )
                .is_err()
        );

        registry.cancel(client, document, now).unwrap();
        registry.chunk(client, image, 0, b"x", now).unwrap();
        let other = request(image.session_id).document();
        registry
            .begin(client, other, 1, "b".repeat(64), format, now)
            .unwrap();
        registry.chunk(client, other, 0, b"y", now).unwrap();
        assert!(matches!(
            registry.start_decode(client, image, now).unwrap(),
            Finish::Decode(_)
        ));
        let Finish::Decode(doc_work) = registry.start_decode(client, other, now).unwrap() else {
            panic!("document not admitted");
        };
        assert_eq!(registry.decoders_in_use(), 2);
        registry.cancel(client, other, now).unwrap();
        assert!(doc_work.cancel.is_cancelled());
        assert_eq!(
            registry.decoders_in_use(),
            2,
            "cancel cannot release a worker that is still running"
        );
        assert!(
            registry
                .finish_decode(
                    other,
                    doc_work.decode_id,
                    Err(Kind::Document.invalid()),
                    now
                )
                .is_err()
        );
        assert_eq!(registry.decoders_in_use(), 1);
    }

    #[test]
    fn mixed_batch_claim_is_atomic_and_indeterminate_never_restores_drafts() {
        let mut registry = Registry::default();
        let client = Uuid::new_v4();
        let session = Uuid::new_v4();
        let now = Instant::now();
        let image = request(session);
        let document = image.document();
        let raw = images::tests::png_bytes(2, 3, false);
        registry_begin(&mut registry, client, image, begin(image, &raw), now).unwrap();
        registry
            .begin(
                client,
                document,
                1,
                "a".repeat(64),
                Some(DocumentFormat::Pdf),
                now,
            )
            .unwrap();
        let loaded = [
            (
                image,
                raw.clone(),
                ReadyUpload::Image(LoadedImage {
                    source: InputImageSource::upload(image.upload_id),
                    info: images::inspect(&raw).unwrap(),
                    bytes: Arc::new(raw),
                }),
            ),
            (
                document,
                vec![1],
                ReadyUpload::Document(LoadedDocument {
                    upload_id: document.upload_id,
                    format: DocumentFormat::Pdf,
                    bytes: Arc::new(vec![1]),
                    sha256: "a".repeat(64),
                }),
            ),
        ];
        for (request, bytes, upload) in &loaded {
            registry.chunk(client, *request, 0, bytes, now).unwrap();
            let Finish::Decode(work) = registry.start_decode(client, *request, now).unwrap() else {
                panic!("not admitted");
            };
            registry
                .finish_decode(*request, work.decode_id, Ok(upload.clone()), now)
                .unwrap();
        }
        let mut uploads = loaded
            .iter()
            .map(|(request, _, upload)| (request.key(), upload.clone()))
            .collect::<Vec<_>>();
        let operation = Uuid::new_v4();
        let prior = uploads[1].0;
        uploads[1].0 = (Kind::Document, Uuid::new_v4());
        assert!(
            registry
                .claim(client, session, operation, &uploads, now)
                .is_err()
        );
        assert!(registry.ready(client, image, now).is_ok());
        assert!(registry.ready(client, document, now).is_ok());
        uploads[1].0 = prior;
        let ids = registry
            .claim(client, session, operation, &uploads, now)
            .unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(
            registry.cancel(client, image, now).unwrap()["state"],
            "submitting"
        );
        assert_eq!(
            registry.cancel(client, document, now).unwrap()["state"],
            "submitting"
        );
        registry.release_claim(&ids, operation, ClaimResult::DefiniteRejected, now);
        assert!(registry.ready(client, image, now).is_ok());
        assert!(registry.ready(client, document, now).is_ok());
        let ids = registry
            .claim(client, session, operation, &uploads, now)
            .unwrap();
        registry.release_claim(&ids, operation, ClaimResult::Indeterminate, now);
        assert!(registry.entries.is_empty());
    }
}
