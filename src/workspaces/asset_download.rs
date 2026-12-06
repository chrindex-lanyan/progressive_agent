//! One explicitly selected asset, one receiving session and one authenticated Workbench login.
use super::*;
use crate::storage::{WorkbenchAsset, WorkbenchSource};
use serde::Serialize;
#[path = "asset_model.rs"]
mod model;

const PAGE_BYTES: usize = 49_152;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    operation_id: Uuid,
    confirmed: bool,
    source_workspace_id: Uuid,
    source_session_id: Uuid,
    consumer_workspace_id: Uuid,
    consumer_session_id: Uuid,
    source: WorkbenchSource,
    expected_sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    workspace_id: Uuid,
    session_id: Uuid,
    #[serde(default)]
    with_download_status: bool,
    #[serde(default)]
    include_model: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    workspace_id: Uuid,
    session_id: Uuid,
    grant_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    workspace_id: Uuid,
    session_id: Uuid,
    grant_id: Uuid,
    download_id: Option<Uuid>,
    offset: Option<u64>,
    limit: Option<usize>,
}
#[derive(Clone, Serialize)]
struct Grant {
    grant_id: Uuid,
    source_workspace_id: Uuid,
    source_session_id: Uuid,
    consumer_workspace_id: Uuid,
    consumer_session_id: Uuid,
    #[serde(flatten)]
    asset: WorkbenchAsset,
    created_at: String,
    lifetime: &'static str,
}
impl Grant {
    fn participant(&self, workspace: Uuid, session: Uuid) -> bool {
        (workspace, session) == (self.source_workspace_id, self.source_session_id)
            || (workspace, session) == (self.consumer_workspace_id, self.consumer_session_id)
    }
    fn matches(&self, r: &Create) -> bool {
        self.source_workspace_id == r.source_workspace_id
            && self.consumer_workspace_id == r.consumer_workspace_id
            && self.source_session_id == r.source_session_id
            && self.consumer_session_id == r.consumer_session_id
            && self.asset.source == r.source
            && self.asset.reference.sha256 == r.expected_sha256
    }
}
#[derive(Clone)]
pub(super) struct Endpoint {
    pub(super) worker: Uuid,
    pub(super) stamp: Value,
}
#[derive(Clone)]
pub(super) struct Entry {
    grant: Grant,
    source: Endpoint,
    consumer: Endpoint,
    download: Uuid,
    evidence: Uuid,
    file_read_seq: Option<String>,
    last_page: Option<(u64, u64, usize)>,
    revoked: bool,
}
impl Entry {
    fn allows_page(&self, offset: u64, limit: usize, download: Option<Uuid>) -> bool {
        if self.revoked
            || (offset == 0) != (download.is_none())
            || download.is_some_and(|id| id != self.download)
        {
            return false;
        }
        match self.last_page {
            None => offset == 0,
            Some((last, next, last_limit)) => {
                // A lost continuation may repeat its last page. A completed transfer may not start over.
                (offset == last
                    && limit == last_limit
                    && (offset != 0 || next < self.grant.asset.reference.bytes))
                    || (offset == next && next < self.grant.asset.reference.bytes)
            }
        }
    }
}
fn missing() -> RpcError {
    RpcError::new(wire::NOT_FOUND, "workspace asset grant unavailable")
}
pub(super) fn stamp(result: &Value) -> Result<Value, RpcError> {
    result
        .get("participant")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(offline)
}
impl Host {
    pub(super) async fn asset_worker(
        &self,
        client: &Client,
        workspace: Uuid,
        expected: Option<Uuid>,
    ) -> Result<(Arc<Worker>, Arc<WorkerClient>), RpcError> {
        if client.closed.is_cancelled() || self.stop.is_cancelled() {
            return Err(offline());
        }
        let worker = self.ready_worker(workspace, expected.is_none()).await?;
        if expected.is_some_and(|id| id != worker.instance_id) {
            return Err(missing());
        }
        let bound = client.connect(worker.clone()).await?;
        Ok((worker, bound))
    }
    async fn check_asset_participants(
        &self,
        client: &Client,
        entry: &Entry,
    ) -> Result<(Value, Value), RpcError> {
        let grant = &entry.grant;
        let check = |workspace, session, endpoint: Endpoint| async move {
            let (worker, bound) = self
                .asset_worker(client, workspace, Some(endpoint.worker))
                .await?;
            let reply = worker
                .asset_download(
                    &bound,
                    session,
                    Some(&endpoint.stamp),
                    json!({"type":"check"}),
                )
                .await?;
            stamp(&reply)
        };
        tokio::try_join!(
            check(
                grant.source_workspace_id,
                grant.source_session_id,
                entry.source.clone()
            ),
            check(
                grant.consumer_workspace_id,
                grant.consumer_session_id,
                entry.consumer.clone()
            )
        )
    }
    fn live_asset(client: &Client, id: Uuid) -> Result<Entry, RpcError> {
        client
            .asset_downloads
            .lock()
            .unwrap()
            .get(&id)
            .filter(|e| !e.revoked)
            .cloned()
            .ok_or_else(missing)
    }
    async fn create_cross_asset(
        &self,
        client: &Client,
        args: Create,
        model: bool,
    ) -> Result<Value, RpcError> {
        let lifetime = if model {
            "model_read_once"
        } else {
            "login_once"
        };
        if !args.confirmed
            || args.operation_id.is_nil()
            || args.source_workspace_id == args.consumer_workspace_id
        {
            return Err(RpcError::invalid_params(
                "confirm one selected asset and two distinct workspaces",
            ));
        }
        let previous = client
            .asset_downloads
            .lock()
            .unwrap()
            .get(&args.operation_id)
            .cloned();
        if let Some(existing) = previous {
            if !existing.revoked
                && existing.grant.lifetime == lifetime
                && existing.grant.matches(&args)
            {
                self.check_asset_participants(client, &existing).await?;
                if model {
                    self.bind_model_recipient(client, &existing).await?;
                }
                return Ok(json!({"grant":existing.grant}));
            }
            return Err(RpcError::new(
                wire::CONFLICT,
                "workspace asset operation is no longer available",
            ));
        }
        let ((sw, sc), (cw, cc)) = tokio::try_join!(
            self.asset_worker(client, args.source_workspace_id, None),
            self.asset_worker(client, args.consumer_workspace_id, None)
        )?;
        let (source, consumer) = tokio::try_join!(
            sw.asset_download(
                &sc,
                args.source_session_id,
                None,
                json!({"type":"source","source":args.source,"expected_sha256":args.expected_sha256,"model_text":model})
            ),
            cw.asset_download(&cc, args.consumer_session_id, None, json!({"type":"check"}))
        )?;
        let asset: WorkbenchAsset =
            serde_json::from_value(source["asset"].clone()).map_err(|_| offline())?;
        if asset.source != args.source || asset.reference.sha256 != args.expected_sha256 {
            return Err(missing());
        }
        let file_read_seq = if model {
            Some(
                source["file_read_seq"]
                    .as_str()
                    .ok_or_else(missing)?
                    .to_owned(),
            )
        } else {
            None
        };
        let entry = Entry {
            file_read_seq,
            evidence: serde_json::from_value(source["evidence_id"].clone())
                .map_err(|_| offline())?,
            source: Endpoint {
                worker: sw.instance_id,
                stamp: stamp(&source)?,
            },
            consumer: Endpoint {
                worker: cw.instance_id,
                stamp: stamp(&consumer)?,
            },
            grant: Grant {
                grant_id: args.operation_id,
                source_workspace_id: args.source_workspace_id,
                source_session_id: args.source_session_id,
                consumer_workspace_id: args.consumer_workspace_id,
                consumer_session_id: args.consumer_session_id,
                asset,
                created_at: chrono::Utc::now().to_rfc3339(),
                lifetime,
            },
            download: Uuid::new_v4(),
            last_page: None,
            revoked: false,
        };
        self.check_asset_participants(client, &entry).await?;
        let current = {
            let mut grants = client.asset_downloads.lock().unwrap();
            // Keep recognizable operation tombstones until logout, as for the existing per-login cross-workspace confirmations.
            if grants.len() >= 128 && !grants.contains_key(&args.operation_id) {
                return Err(RpcError::new(
                    wire::CAPACITY_FULL,
                    "workspace asset confirmation limit reached",
                ));
            }
            let current = grants.entry(args.operation_id).or_insert(entry);
            if current.revoked
                || current.grant.lifetime != lifetime
                || !current.grant.matches(&args)
            {
                return Err(missing());
            }
            current.clone()
        };
        if model && let Err(error) = self.bind_model_recipient(client, &current).await {
            if let Some(entry) = client
                .asset_downloads
                .lock()
                .unwrap()
                .get_mut(&args.operation_id)
            {
                entry.revoked = true;
            }
            return Err(error);
        }
        Ok(json!({"grant":current.grant}))
    }
    async fn read_cross_asset(&self, client: &Client, args: Read) -> Result<Value, RpcError> {
        let e = Self::live_asset(client, args.grant_id)?;
        let g = &e.grant;
        let offset = args.offset.unwrap_or(0);
        let limit = args.limit.unwrap_or(PAGE_BYTES);
        if e.file_read_seq.is_some()
            || (args.workspace_id, args.session_id)
                != (g.consumer_workspace_id, g.consumer_session_id)
            || !(1..=PAGE_BYTES).contains(&limit)
            || !e.allows_page(offset, limit, args.download_id)
        {
            return Err(missing());
        }
        let ((sw, sc), (cw, cc)) = tokio::try_join!(
            self.asset_worker(client, g.source_workspace_id, Some(e.source.worker)),
            self.asset_worker(client, g.consumer_workspace_id, Some(e.consumer.worker))
        )?;
        let (_, mut page) = tokio::try_join!(
            cw.asset_download(
                &cc,
                g.consumer_session_id,
                Some(&e.consumer.stamp),
                json!({"type":"check"})
            ),
            sw.asset_download(
                &sc,
                g.source_session_id,
                Some(&e.source.stamp),
                json!({"type":"page","asset":g.asset,"evidence_id":e.evidence,"offset":offset,"limit":limit})
            )
        )?;
        let source = stamp(&page)?;
        page.as_object_mut()
            .ok_or_else(offline)?
            .remove("participant");
        let next = page["next_offset"].as_u64().ok_or_else(offline)?;
        let action = if e.last_page.is_none() {
            json!({"type":"audit","grant_id":g.grant_id,"download_id":e.download,"source_workspace_id":g.source_workspace_id,"source_session_id":g.source_session_id,"asset":g.asset})
        } else {
            json!({"type":"check"})
        };
        let receiver = cw
            .asset_download(&cc, g.consumer_session_id, Some(&e.consumer.stamp), action)
            .await?;
        // After the unlocked cross-worker calls, a revoke or competing next page may have won.
        let mut entries = client.asset_downloads.lock().unwrap();
        let current = entries.get_mut(&g.grant_id).ok_or_else(missing)?;
        if client.closed.is_cancelled() || !current.allows_page(offset, limit, args.download_id) {
            return Err(missing());
        }
        current.source.stamp = source;
        current.consumer.stamp = stamp(&receiver)?;
        current.last_page = Some((offset, next, limit));
        page["download_id"] = json!(current.download);
        Ok(page)
    }
    pub(super) async fn asset_download_method(
        &self,
        client: &Client,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match method {
            "create" => self.create_cross_asset(client, parse(params)?, false).await,
            "model_create" => self.create_cross_asset(client, parse(params)?, true).await,
            "read" => self.read_cross_asset(client, parse(params)?).await,
            "revoke" => {
                let args: Revoke = parse(params)?;
                let entry = {
                    let mut entries = client.asset_downloads.lock().unwrap();
                    let Some(entry) = entries.get_mut(&args.grant_id).filter(|e| {
                        !e.revoked && e.grant.participant(args.workspace_id, args.session_id)
                    }) else {
                        return Ok(json!({"revoked":false}));
                    };
                    entry.revoked = true;
                    entry.clone()
                };
                if entry.file_read_seq.is_some() {
                    self.revoke_model_recipient(client, &entry).await;
                }
                Ok(json!({"revoked":true}))
            }
            "list" => {
                let args: List = parse(params)?;
                let mut entries: Vec<_> = client
                    .asset_downloads
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|e| {
                        !e.revoked
                            && (args.include_model || e.file_read_seq.is_none())
                            && e.grant.participant(args.workspace_id, args.session_id)
                    })
                    .cloned()
                    .collect();
                entries.sort_by(|a, b| {
                    a.grant
                        .created_at
                        .cmp(&b.grant.created_at)
                        .then(a.grant.grant_id.cmp(&b.grant.grant_id))
                });
                let mut grants = Vec::new();
                for entry in entries {
                    if self.check_asset_participants(client, &entry).await.is_ok()
                        && let Ok(current) = Self::live_asset(client, entry.grant.grant_id)
                    {
                        let mut grant = json!(current.grant);
                        if args.with_download_status && current.file_read_seq.is_none() {
                            grant["can_start"] = json!(current.allows_page(0, PAGE_BYTES, None));
                        }
                        grants.push(grant);
                    }
                }
                Ok(json!({"grants":grants}))
            }
            _ => Err(RpcError::new(
                -32601,
                "workspace asset grant method not found",
            )),
        }
    }
}
