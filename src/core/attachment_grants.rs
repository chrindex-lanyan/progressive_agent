//! Operator-only reads of a single consumed user document in another session.
//! This module never inserts a document into a model request or authorizes a blob.
use super::*;
use crate::journal::{AppendOutcome, EventDraft};
use base64::Engine;

pub(super) const CAPABILITY: &str = "session.document_grant";
pub(super) const CREATE: &str = "session.document_grant.create";
pub(super) const LIST: &str = "session.document_grant.list";
pub(super) const REVOKE: &str = "session.document_grant.revoke";
pub(super) const READ: &str = "session.document_grant.read";
const AUDIT: &str = "session.document_grant.access";
const CHANGED: &str = "session.document_grant.changed";
const PAGE_BYTES: usize = 49_152;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    source_session_id: Uuid,
    consumer_session_id: Uuid,
    document_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    session_id: Uuid,
    grant_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    session_id: Uuid,
    grant_id: Uuid,
    download_id: Option<Uuid>,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn unavailable() -> RpcError {
    RpcError::new(
        wire::NOT_FOUND,
        "authorized document download is unavailable",
    )
}

fn client_binding(client: Uuid, download: Uuid) -> String {
    // Do not persist a raw live client reference in a journal or bundle.
    let mut evidence = [0; 32];
    evidence[..16].copy_from_slice(client.as_bytes());
    evidence[16..].copy_from_slice(download.as_bytes());
    crate::compaction::digest(&evidence)
}

fn check_client(
    clients: &ClientRegistry,
    stopping: &AtomicBool,
    client: Uuid,
) -> Result<(), RpcError> {
    if stopping.load(Ordering::Acquire) {
        return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
    }
    if clients.owner_of(client).is_none() {
        return Err(RpcError::new(
            wire::CLIENT_CLOSED,
            "operator client is closed",
        ));
    }
    Ok(())
}

fn notify(events: &broadcast::Sender<Value>, grant: &crate::storage::AttachmentGrant) {
    for session in [grant.source_session_id, grant.consumer_session_id] {
        let _ = events.send(wire::notification(CHANGED, json!({"session_id":session})));
    }
}

impl Core {
    pub(super) async fn document_grant_rpc(
        &self,
        method: &str,
        params: Value,
        subject: &str,
        operator: bool,
    ) -> Result<Value, RpcError> {
        if !operator || self.runtime.get().is_none() {
            return Err(RpcError::new(
                wire::NOT_READY,
                "document grants require an operator ingress",
            ));
        }
        let client = Uuid::parse_str(subject)
            .map_err(|_| RpcError::new(wire::CLIENT_CLOSED, "operator client is closed"))?;
        let method = method.to_owned();
        let clients = self.clients.clone();
        let stopping = self.stopping.clone();
        let storage = self.storage.clone();
        let history = self.history_access.clone();
        let events = self.events.clone();
        // Capture before the blocking pool or store can queue this request.
        // An archive-and-restore is not new consent for an old request.
        let generation = history.prepare_generation()?;
        tokio::task::spawn_blocking(move || {
            let store = storage.lock().map_err(|_| internal())?;
            {
                let registry = clients.lock().map_err(|_| internal())?;
                check_client(&registry, &stopping, client)?;
            }
            match method.as_str() {
                CREATE => {
                    let args: Create = object(params)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    let check = || {
                        check_client(&registry, &stopping, client)?;
                        history.check_document_grant_generation(generation, &[args.source_session_id, args.consumer_session_id])
                    };
                    let grant = store.create_document_grant(args.source_session_id, args.consumer_session_id,
                        args.document_id, client, &check)?;
                    notify(&events, &grant);
                    Ok(json!({"grant":grant}))
                }
                LIST => {
                    let args: SessionId = object(params)?;
                    let grants = store.list_document_grants(args.session_id)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    history.check_document_grant_generation(generation, &[args.session_id])?;
                    Ok(json!({"grants":grants}))
                }
                REVOKE => {
                    let args: Revoke = object(params)?;
                    let matching = store.list_document_grants(args.session_id)?.into_iter()
                        .find(|grant| grant.grant_id == args.grant_id);
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    let revoked = store.revoke_document_grant(args.session_id, args.grant_id)?;
                    if revoked && let Some(grant) = matching { notify(&events, &grant); }
                    Ok(json!({"revoked":revoked}))
                }
                READ => {
                    let args: Read = object(params)?;
                    let offset = args.offset.unwrap_or(0);
                    let limit = args.limit.unwrap_or(PAGE_BYTES);
                    if !(1..=PAGE_BYTES).contains(&limit)
                        || (offset == 0) != args.download_id.is_none()
                        || args.download_id.is_some_and(|id| id.is_nil())
                    {
                        return Err(RpcError::invalid_params("invalid grant download page"));
                    }
                    let check = |sessions: &[Uuid]| {
                        if stopping.load(Ordering::Acquire) { return Err(unavailable()); }
                        history.check_document_grant_generation(generation, sessions)
                    };
                    let receipt = |store: &Storage| {
                        args.download_id.map(|id| {
                            store.checked_committed_event_in(args.session_id, id)?
                                .filter(|event| {
                                    event.kind == AUDIT && event.payload["grant_id"] == json!(args.grant_id)
                                        && event.payload["operator_client_binding"] == client_binding(client, id)
                                })
                                .ok_or_else(unavailable)
                        }).transpose()
                    };
                    let started = receipt(&store)?;
                    let prepared = store.prepare_document_grant_read(
                        args.session_id, args.grant_id, &|| check(&[args.session_id]),
                    )?;
                    let grant = prepared.grant();
                    let match_receipt = |started: Option<crate::journal::JournalEvent>| {
                        if started.is_some_and(|event| {
                            event.payload["source_session_id"] != json!(grant.source_session_id)
                                || event.payload["document_id"] != json!(grant.document_id)
                                || event.payload["document_sha256"] != grant.reference.sha256
                                || event.payload["document_bytes"] != grant.reference.bytes
                        }) {
                            return Err(unavailable());
                        }
                        Ok(())
                    };
                    match_receipt(started)?;
                    let sessions = [grant.source_session_id, args.session_id];
                    let assets = store.workspace_assets();
                    drop(store);

                    let page = (|| {
                        check(&sessions)?;
                        prepared.verify_source(&|reference| assets.read(reference))?;
                        assets.committed_document_page(&grant.reference, offset as u64, limit, &|| check(&sessions))
                    })();

                    // The unlocked read is provisional. A revoke or lifecycle
                    // transition can win before these bytes are delivered.
                    let mut store = storage.lock().map_err(|_| internal())?;
                    check(&sessions)?;
                    store.recheck_document_grant_read(&prepared)?;
                    match_receipt(receipt(&store)?)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    check(&sessions)?;
                    let (page, bytes) = page?;
                    let download = if let Some(id) = args.download_id { id } else {
                        // Audit once per download, not once per packet. Never store a
                        // blob or register a new input/asset reference in the consumer.
                        let event_id = Uuid::new_v4();
                        match store.append(EventDraft {
                            event_id, session_id:args.session_id, kind:AUDIT.into(),
                            created_at:chrono::Utc::now().to_rfc3339(), payload:json!({
                                "version":1, "grant_id":args.grant_id, "operator_client_binding":client_binding(client,event_id),
                                "source_session_id":grant.source_session_id, "document_id":grant.document_id,
                                "document_sha256":grant.reference.sha256, "document_bytes":grant.reference.bytes,
                            }),
                        }) {
                            AppendOutcome::Committed(_) => event_id,
                            AppendOutcome::RejectedBeforeWrite(error) | AppendOutcome::Indeterminate {error,..} => return Err(error)
                        }
                    };
                    history.check_document_grant_generation(generation, &sessions)?;
                    let end = offset as u64 + page.len() as u64;
                    drop(registry);
                    drop(store);
                    Ok(json!({"download_id":download,"data_base64":base64::engine::general_purpose::STANDARD.encode(page),
                        "next_offset":end,"eof":end==bytes,"bytes":bytes}))
                }
                _ => Err(internal()),
            }
        }).await.map_err(|_| internal())?
    }
}
