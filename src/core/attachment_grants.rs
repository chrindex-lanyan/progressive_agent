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
pub(super) const ASSETS: &str = "session.asset_grant";
pub(super) const ASSET_CREATE: &str = "session.asset_grant.create";
pub(super) const ASSET_LIST: &str = "session.asset_grant.list";
pub(super) const ASSET_REVOKE: &str = "session.asset_grant.revoke";
pub(super) const ASSET_READ: &str = "session.asset_grant.read";
pub(super) const SOURCES: &str = "session.asset_grant.sources";
const ASSET_AUDIT: &str = "session.asset_grant.access";
const AUDIT: &str = "session.document_grant.access";
const CHANGED: &str = "session.document_grant.changed";
const ASSET_CHANGED: &str = "session.asset_grant.changed";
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
struct CreateAsset {
    source_session_id: Uuid,
    consumer_session_id: Uuid,
    source: crate::storage::AssetSourceKey,
    expected_sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sources {
    session_id: Uuid,
    cursor: Option<String>,
}

enum Download {
    Document(Box<crate::storage::DocumentGrantRead>),
    Asset(crate::storage::AssetGrant),
}
impl Download {
    fn source_session(&self) -> Uuid {
        match self {
            Self::Document(d) => d.grant().source_session_id,
            Self::Asset(a) => a.source_session_id,
        }
    }
    fn reference(&self) -> &crate::journal::AssetRef {
        match self {
            Self::Document(d) => &d.grant().reference,
            Self::Asset(a) => &a.asset.reference,
        }
    }
    fn evidence(&self) -> Value {
        match self {
            Self::Document(d) => {
                let g = d.grant();
                json!({"source_session_id":g.source_session_id,"document_id":g.document_id,"document_sha256":g.reference.sha256,"document_bytes":g.reference.bytes})
            }
            Self::Asset(g) => {
                json!({"source_session_id":g.source_session_id,"source":g.asset.source,"sha256":g.asset.reference.sha256,"bytes":g.asset.reference.bytes})
            }
        }
    }
    fn recheck(&self, store: &Storage) -> Result<(), RpcError> {
        match self {
            Self::Document(d) => store.recheck_document_grant_read(d),
            Self::Asset(g) if store.asset_grant(g.consumer_session_id, g.grant_id)? == *g => Ok(()),
            Self::Asset(_) => Err(unavailable()),
        }
    }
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

fn notify(events: &broadcast::Sender<Value>, source: Uuid, consumer: Uuid, notice: &str) {
    for session in [source, consumer] {
        let _ = events.send(wire::notification(notice, json!({"session_id":session})));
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
                SOURCES => {
                    let args: Sources = object(params)?;
                    let cursor = args.cursor.map(|value| {
                        value.parse::<u64>().ok().filter(|n| *n>0 && n.to_string()==value)
                            .ok_or_else(|| RpcError::invalid_params("invalid asset cursor"))
                    }).transpose()?;
                    let result = store.asset_grant_sources(args.session_id, cursor)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    history.check_document_grant_generation(generation, &[args.session_id])?;
                    Ok(result)
                }
                CREATE | ASSET_CREATE => {
                    let registry = clients.lock().map_err(|_| internal())?;
                    let check = |source, consumer| {
                        check_client(&registry, &stopping, client)?;
                        history.check_document_grant_generation(generation, &[source, consumer])
                    };
                    let (source, consumer, grant, notice) = if method == CREATE {
                        let args: Create = object(params)?;
                        let grant = store.create_document_grant(args.source_session_id, args.consumer_session_id,
                            args.document_id, client, &|| check(args.source_session_id, args.consumer_session_id))?;
                        (grant.source_session_id, grant.consumer_session_id, json!(grant), CHANGED)
                    } else {
                        let args: CreateAsset = object(params)?;
                        let grant = store.create_asset_grant(args.source_session_id, args.consumer_session_id,
                            args.source, &args.expected_sha256, client, &|| check(args.source_session_id, args.consumer_session_id))?;
                        (grant.source_session_id, grant.consumer_session_id, json!(grant), ASSET_CHANGED)
                    };
                    notify(&events, source, consumer, notice);
                    Ok(json!({"grant": grant}))
                }
                LIST | ASSET_LIST => {
                    let args: SessionId = object(params)?;
                    let grants = if method == LIST { json!(store.list_document_grants(args.session_id)?) }
                        else { json!(store.asset_grants(args.session_id)?) };
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    history.check_document_grant_generation(generation, &[args.session_id])?;
                    Ok(json!({"grants":grants}))
                }
                REVOKE | ASSET_REVOKE => {
                    let args: Revoke = object(params)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    let (participants,revoked,notice) = if method == REVOKE {
                        let matching=store.list_document_grants(args.session_id)?.into_iter().find(|g| g.grant_id==args.grant_id)
                            .map(|g| (g.source_session_id,g.consumer_session_id));
                        (matching,store.revoke_document_grant(args.session_id,args.grant_id)?,CHANGED)
                    } else {
                        let matching=store.asset_grants(args.session_id)?.into_iter().find(|g| g.grant_id==args.grant_id)
                            .map(|g| (g.source_session_id,g.consumer_session_id));
                        (matching,store.revoke_asset_grant(args.session_id,args.grant_id)?,ASSET_CHANGED)
                    };
                    if revoked && let Some((source,consumer))=participants { notify(&events,source,consumer,notice); }
                    Ok(json!({"revoked":revoked}))
                }
                READ | ASSET_READ => {
                    let audit=if method==READ{AUDIT}else{ASSET_AUDIT};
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
                                    event.kind == audit && event.payload["grant_id"] == json!(args.grant_id)
                                        && event.payload["operator_client_binding"] == client_binding(client, id)
                                })
                                .ok_or_else(unavailable)
                        }).transpose()
                    };
                    let started = receipt(&store)?;
                    let prepared = if method == READ {
                        let document = store.prepare_document_grant_read(
                            args.session_id, args.grant_id, &|| check(&[args.session_id]),
                        )?;
                        Download::Document(Box::new(document))
                    } else {
                        Download::Asset(store.asset_grant(args.session_id, args.grant_id)?)
                    };
                    let evidence = prepared.evidence();
                    let match_receipt = |started: Option<crate::journal::JournalEvent>| {
                        if let Some(event) = started && let Some(fields) = evidence.as_object()
                            && fields.iter().any(|(key, value)| event.payload.get(key) != Some(value))
                        {
                            return Err(unavailable());
                        }
                        Ok(())
                    };
                    match_receipt(started)?;
                    let sessions = [prepared.source_session(), args.session_id];
                    let assets = store.workspace_assets();
                    drop(store);

                    let page = (|| {
                        check(&sessions)?;
                        if let Download::Document(document) = &prepared {
                            document.verify_source(&|reference| assets.read(reference))?;
                        }
                        assets.committed_document_page(prepared.reference(), offset as u64, limit, &|| check(&sessions))
                    })();

                    // The unlocked read is provisional. A revoke or lifecycle
                    // transition can win before these bytes are delivered.
                    let mut store = storage.lock().map_err(|_| internal())?;
                    check(&sessions)?;
                    prepared.recheck(&store)?;
                    match_receipt(receipt(&store)?)?;
                    let registry = clients.lock().map_err(|_| internal())?;
                    check_client(&registry, &stopping, client)?;
                    check(&sessions)?;
                    let (page, bytes) = page?;
                    let download = if let Some(id) = args.download_id { id } else {
                        // Audit once per download, not once per packet. Never store a
                        // blob or register a new input/asset reference in the consumer.
                        let event_id = Uuid::new_v4();
                        let mut payload = evidence;
                        payload["version"] = json!(1);
                        payload["grant_id"] = json!(args.grant_id);
                        payload["operator_client_binding"] = json!(client_binding(client, event_id));
                        match store.append(EventDraft {
                            event_id,session_id:args.session_id,kind:audit.into(),created_at:chrono::Utc::now().to_rfc3339(),payload,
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
