//! Operator approval for a receiving session to read another session through its own worker.
use super::asset_download::{Endpoint, stamp};
use super::*;
use crate::history_access::managed_text::ManagedTextRoute;
use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lifetime {
    Once,
    TenMinutes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approve {
    workspace_id: Uuid,
    session_id: Uuid,
    approval_id: Uuid,
    lifetime: Lifetime,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    workspace_id: Uuid,
    session_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    workspace_id: Uuid,
    session_id: Uuid,
    grant_id: Uuid,
}

#[derive(Deserialize)]
struct Source {
    source_workspace_id: Uuid,
    source_session_id: Uuid,
}

#[derive(Clone, Serialize)]
struct Grant {
    grant_id: Uuid,
    source_workspace_id: Uuid,
    source_session_id: Uuid,
    consumer_workspace_id: Uuid,
    consumer_session_id: Uuid,
    lifetime: Lifetime,
    expires_at: Option<DateTime<Utc>>,
}

impl Grant {
    fn receiver(&self, workspace: Uuid, session: Uuid) -> bool {
        (workspace, session) == (self.consumer_workspace_id, self.consumer_session_id)
    }
    fn active(&self) -> bool {
        self.expires_at.is_none_or(|deadline| Utc::now() < deadline)
    }
}

#[derive(Clone)]
pub(super) struct Entry {
    grant: Grant,
    source: Endpoint,
    consumer: Endpoint,
    decision: Option<Value>,
    finished: bool,
    revoked: bool,
}

impl Entry {
    fn repeat_approval(&self, args: &Approve) -> Result<Value, RpcError> {
        if !self.grant.receiver(args.workspace_id, args.session_id) {
            return Err(missing());
        }
        if !self.grant.active()
            || self.finished
            || self.revoked
            || self.grant.lifetime != args.lifetime
        {
            return Err(RpcError::new(
                wire::CONFLICT,
                "context approval already decided",
            ));
        }
        let mut result = self.decision.clone().ok_or_else(busy)?;
        result["effective"] = json!(false);
        result["already_decided"] = json!(true);
        Ok(result)
    }
}

fn missing() -> RpcError {
    RpcError::new(wire::NOT_FOUND, "workspace context grant unavailable")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelRead {
    owner: Uuid,
    operation_id: Uuid,
    workspace_id: Uuid,
    action: Value,
}

impl Host {
    async fn approve_context(&self, client: &Client, args: Approve) -> Result<Value, RpcError> {
        if let Some(entry) = client.context_grants.lock().unwrap().get(&args.approval_id) {
            return entry.repeat_approval(&args);
        }
        let (receiver, to) = self.asset_worker(client, args.workspace_id, None).await?;
        let pending = receiver
            .asset_download(
                &to,
                args.session_id,
                None,
                json!({"type":"context_approval","approval_id":args.approval_id}),
            )
            .await?;
        let consumer = Endpoint {
            worker: receiver.instance_id,
            stamp: stamp(&pending)?,
        };
        let source: Source = serde_json::from_value(pending).map_err(|_| offline())?;
        if source.source_workspace_id == args.workspace_id {
            return Err(RpcError::invalid_params(
                "select a source in another workspace",
            ));
        }
        let (sender, from) = self
            .asset_worker(client, source.source_workspace_id, None)
            .await?;
        let reply = sender
            .asset_download(
                &from,
                source.source_session_id,
                None,
                json!({"type":"check"}),
            )
            .await?;
        let grant = Grant {
            grant_id: args.approval_id,
            source_workspace_id: source.source_workspace_id,
            source_session_id: source.source_session_id,
            consumer_workspace_id: args.workspace_id,
            consumer_session_id: args.session_id,
            lifetime: args.lifetime,
            expires_at: (args.lifetime == Lifetime::TenMinutes)
                .then(|| Utc::now() + chrono::Duration::minutes(10)),
        };
        let entry = Entry {
            grant: grant.clone(),
            source: Endpoint {
                worker: sender.instance_id,
                stamp: stamp(&reply)?,
            },
            consumer,
            decision: None,
            finished: false,
            revoked: false,
        };
        {
            let mut grants = client.context_grants.lock().unwrap();
            if let Some(prior) = grants.get(&grant.grant_id) {
                return prior.repeat_approval(&args);
            }
            grants.retain(|_, item| {
                item.decision.is_none() || (item.grant.active() && !item.finished && !item.revoked)
            });
            grants.insert(grant.grant_id, entry.clone());
        }
        // Approval may immediately wake the model. Its route must be installed first.
        let route = ManagedTextRoute {
            socket: self.registry.data.join("workspaces.sock"),
            host_pid: std::process::id(),
            owner: client.id,
            operation_id: grant.grant_id,
            workspace_id: args.workspace_id,
        };
        let binding = receiver.asset_download(&to, args.session_id, Some(&entry.consumer.stamp), json!({
            "type":"context_bind","approval_id":grant.grant_id,"source_workspace_id":grant.source_workspace_id,
            "source_session_id":grant.source_session_id,"route":route,"lifetime":grant.lifetime,
            "expires_at":grant.expires_at,"reason":args.reason.as_deref().unwrap_or_default()
        })).await;
        let result = binding.and_then(|mut value| {
            let object = value.as_object_mut().ok_or_else(offline)?;
            if object
                .get("approval")
                .and_then(|approval| approval.get("status"))
                .and_then(Value::as_str)
                != Some("approved")
            {
                return Err(offline());
            }
            object.remove("participant");
            object.insert("grant".into(), json!(grant));
            Ok(value)
        });
        {
            let mut grants = client.context_grants.lock().unwrap();
            let value = match result {
                Ok(value) => value,
                Err(error) => {
                    grants.remove(&grant.grant_id);
                    return Err(error);
                }
            };
            if !client.closed.is_cancelled()
                && let Some(active) = grants.get_mut(&grant.grant_id)
                && !active.revoked
                && active.grant.active()
            {
                active.decision = Some(value.clone());
                return Ok(value);
            }
            grants.remove(&grant.grant_id);
        }
        self.revoke_context_recipient(client, &entry).await;
        Err(missing())
    }

    async fn revoke_context_recipient(&self, client: &Client, entry: &Entry) {
        let grant = &entry.grant;
        if let Ok((receiver, bound)) = self
            .asset_worker(
                client,
                grant.consumer_workspace_id,
                Some(entry.consumer.worker),
            )
            .await
        {
            let _ = receiver
                .asset_download(
                    &bound,
                    grant.consumer_session_id,
                    None,
                    json!({"type":"context_revoke","grant_id":grant.grant_id}),
                )
                .await;
        }
    }

    pub(super) async fn context_grant_method(
        &self,
        client: &Client,
        action: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match action {
            "approve" => self.approve_context(client, parse(params)?).await,
            "list" => {
                let args: Scope = parse(params)?;
                let entries = client.context_grants.lock().unwrap();
                let mut grants: Vec<_> = entries
                    .values()
                    .filter(|entry| {
                        entry.decision.is_some()
                            && !entry.finished
                            && !entry.revoked
                            && entry.grant.active()
                            && entry.grant.receiver(args.workspace_id, args.session_id)
                    })
                    .map(|entry| &entry.grant)
                    .collect();
                grants.sort_unstable_by_key(|grant| grant.grant_id);
                Ok(json!({"grants":grants}))
            }
            "revoke" => {
                let args: Revoke = parse(params)?;
                let entry = {
                    let mut grants = client.context_grants.lock().unwrap();
                    let Some(entry) = grants.get_mut(&args.grant_id).filter(|entry| {
                        !entry.revoked
                            && !entry.finished
                            && entry.grant.active()
                            && entry.grant.receiver(args.workspace_id, args.session_id)
                    }) else {
                        return Ok(json!({"revoked":false}));
                    };
                    entry.revoked = true;
                    entry.clone()
                };
                self.revoke_context_recipient(client, &entry).await;
                Ok(json!({"revoked":true}))
            }
            _ => Err(RpcError::new(-32601, "workbench method not found")),
        }
    }

    pub(super) async fn managed_context_read(
        &self,
        peer_pid: Option<u32>,
        params: Value,
    ) -> Result<Value, RpcError> {
        let request: ModelRead = parse(params)?;
        let action = request.action.get("type").and_then(Value::as_str);
        if !matches!(action, Some("context_open" | "context_page")) {
            return Err(RpcError::invalid_params("invalid context read"));
        }
        let client = self
            .clients
            .lock()
            .unwrap()
            .get(&request.owner)
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(missing)?;
        let entry = client
            .context_grants
            .lock()
            .unwrap()
            .get(&request.operation_id)
            .cloned()
            .ok_or_else(missing)?;
        let grant = &entry.grant;
        if !grant.active()
            || entry.finished
            || entry.revoked
            || client.closed.is_cancelled()
            || request.workspace_id != grant.consumer_workspace_id
        {
            return Err(missing());
        }
        // Never call back into the reading worker. It holds this model's one-use reading/cursor.
        let receiver = self
            .ready_worker(grant.consumer_workspace_id, false)
            .await?;
        if receiver.instance_id != entry.consumer.worker || Some(receiver.pid) != peer_pid {
            return Err(missing());
        }
        let (sender, from) = self
            .asset_worker(
                &client,
                grant.source_workspace_id,
                Some(entry.source.worker),
            )
            .await?;
        let response = sender
            .asset_download(
                &from,
                grant.source_session_id,
                Some(&entry.source.stamp),
                request.action,
            )
            .await?;
        let mut grants = client.context_grants.lock().unwrap();
        let active = grants
            .get_mut(&grant.grant_id)
            .filter(|entry| entry.grant.active() && !entry.finished && !entry.revoked)
            .ok_or_else(missing)?;
        if client.closed.is_cancelled() {
            return Err(missing());
        }
        if grant.lifetime == Lifetime::Once
            && response.pointer("/page/next_cursor") == Some(&Value::Null)
        {
            active.finished = true;
        }
        Ok(response)
    }
}
