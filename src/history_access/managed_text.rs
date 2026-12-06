//! Human-approved access to one source worker's original file.read result.
use super::*;
use serde_json::Value;
use std::path::PathBuf;

pub(crate) const MAX_REPLY_BYTES: u64 = 32768;
pub(crate) const READ: &str = "history.shared_text.get";
pub(crate) const SOURCES: &str = "history.shared_text.sources";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedTextSource {
    pub(crate) receiving_workspace: Uuid,
    pub(crate) receiving_session: Uuid,
    pub(crate) source_workspace: Uuid,
    pub(crate) source_session: Uuid,
    pub(crate) file_read_event: Uuid,
    pub(crate) ordinal: u8,
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
}
impl ManagedTextSource {
    pub(crate) fn valid(&self, workspace: Uuid, consumer: Uuid) -> bool {
        self.receiving_workspace == workspace
            && self.source_workspace != workspace
            && self.receiving_session == consumer
            && ![
                workspace,
                consumer,
                self.source_workspace,
                self.source_session,
                self.file_read_event,
            ]
            .contains(&Uuid::nil())
            && self.ordinal < 128
            && self.bytes <= 16 * 1024 * 1024
            && crate::document_uploads::sha256_valid(&self.sha256)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedTextRoute {
    pub(crate) socket: PathBuf,
    pub(crate) host_pid: u32,
    pub(crate) owner: Uuid,
    pub(crate) operation_id: Uuid,
    pub(crate) workspace_id: Uuid,
}
impl ManagedTextRoute {
    fn request(&self, range: Option<(usize, usize)>) -> Result<Value, RpcError> {
        self.supervisor("workbench.worker.model_text", "range", json!(range))
    }
    #[cfg(target_os = "linux")]
    pub(super) fn supervisor(
        &self,
        method: &'static str,
        key: &'static str,
        argument: Value,
    ) -> Result<Value, RpcError> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;
        let unavailable = || denied("managed_text_source_unavailable");
        tokio::runtime::Handle::try_current().map_err(|_| unavailable())?;
        let stream = UnixStream::connect(&self.socket).map_err(|_| unavailable())?;
        stream.set_nonblocking(true).map_err(|_| unavailable())?;
        let transport = tokio::net::UnixStream::from_std(stream).map_err(|_| unavailable())?;
        let peer = transport.peer_cred().map_err(|_| unavailable())?;
        if peer.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(self.host_pid)
            || peer.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(unavailable());
        }
        let stream = transport.into_std().map_err(|_| unavailable())?;
        stream.set_nonblocking(false).map_err(|_| unavailable())?;
        let timeout = Some(Duration::from_secs(8));
        stream
            .set_read_timeout(timeout)
            .map_err(|_| unavailable())?;
        stream
            .set_write_timeout(timeout)
            .map_err(|_| unavailable())?;
        let mut stream = BufReader::new(stream);
        let mut request = json!({"jsonrpc":"2.0","id":1,"method":method,
            "params":{"owner":self.owner,"operation_id":self.operation_id,"workspace_id":self.workspace_id}});
        request["params"][key] = argument;
        writeln!(stream.get_mut(), "{request}").map_err(|_| unavailable())?;
        let mut line = String::new();
        stream
            .take(MAX_REPLY_BYTES)
            .read_line(&mut line)
            .map_err(|_| unavailable())?;
        let mut reply: Value = serde_json::from_str(&line).map_err(|_| unavailable())?;
        if reply["id"] != 1 || reply.get("result").is_none() {
            return Err(unavailable());
        }
        Ok(reply["result"].take())
    }
    #[cfg(not(target_os = "linux"))]
    pub(super) fn supervisor(
        &self,
        _method: &str,
        _key: &str,
        _argument: Value,
    ) -> Result<Value, RpcError> {
        Err(denied("managed_text_source_unavailable"))
    }
}
#[derive(Clone)]
pub(super) struct ManagedGrant {
    pub(super) creator: Uuid,
    pub(super) source: ManagedTextSource,
    route: ManagedTextRoute,
    pub(super) next: Option<u64>,
}
impl HistoryAccess {
    pub(crate) fn bind_managed_text(
        &self,
        creator: Uuid,
        source: ManagedTextSource,
        route: ManagedTextRoute,
    ) -> Result<(), RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if !source.valid(source.receiving_workspace, source.receiving_session)
            || route.workspace_id == source.source_workspace
            || state.fences.contains_key(&source.receiving_session)
        {
            return Err(denied("managed_text_recipient_unavailable"));
        }
        if let Some(previous) = state.managed.get(&route.operation_id) {
            return if previous.creator == creator && previous.source == source {
                Ok(())
            } else {
                Err(denied("managed_text_grant_conflict"))
            };
        }
        if state
            .managed
            .values()
            .filter(|g| g.creator == creator)
            .count()
            >= MAX_GRANTS_PER_CLIENT
        {
            return Err(denied("managed_text_grant_limit"));
        }
        state.managed.insert(
            route.operation_id,
            ManagedGrant {
                creator,
                source,
                route,
                next: Some(0),
            },
        );
        Ok(())
    }
    pub(crate) fn revoke_managed_text(&self, creator: Uuid, id: Uuid) {
        if let Ok(mut state) = self.state.lock()
            && state.managed.get(&id).is_some_and(|g| g.creator == creator)
        {
            state.managed.remove(&id);
        }
    }
    pub(crate) fn managed_sources(
        &self,
        ctx: &FrozenHistoryGrants,
        consumer: Uuid,
    ) -> Result<Value, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let sources: Vec<_> = state
            .managed
            .iter()
            .filter(|(id, g)| {
                ctx.managed.contains(id)
                    && g.source.receiving_session == consumer
                    && g.next.is_some()
            })
            .map(|(id, g)| json!({"grant_id":id,"source":g.source,"next_offset":g.next}))
            .collect();
        Ok(json!({"sources":sources,"historical_evidence":true,"instruction_authority":"none"}))
    }
    pub(crate) fn managed_page(
        &self,
        ctx: &FrozenHistoryGrants,
        consumer: Uuid,
        id: Uuid,
        offset: usize,
        limit: usize,
    ) -> Result<(ManagedTextSource, Value), RpcError> {
        if !ctx.managed.contains(&id) || !(1..=4096).contains(&limit) {
            return Err(denied("managed_text_unavailable"));
        }
        let grant = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?
            .managed
            .get(&id)
            .filter(|g| g.source.receiving_session == consumer && g.next == Some(offset as u64))
            .cloned()
            .ok_or_else(|| denied("managed_text_unavailable"))?;
        let mut reply = grant.route.request(Some((offset, limit)))?;
        let page = reply
            .get_mut("page")
            .map(Value::take)
            .ok_or_else(|| denied("managed_text_unavailable"))?;
        let length = page["text"]
            .as_str()
            .map(str::len)
            .ok_or_else(|| denied("managed_text_source_mismatch"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| denied("managed_text_source_mismatch"))? as u64;
        let more = end < grant.source.bytes;
        if !(1..=limit).contains(&length)
            || end > grant.source.bytes
            || page["end"] != end
            || page["has_more"] != more
            || page["next_offset"] != json!(more.then_some(end))
            || page["workspace_id"] != json!(grant.source.source_workspace)
            || page["media_type"] != "text/plain; charset=utf-8"
            || page["historical_evidence"] != true
            || page["instruction_authority"] != "none"
            || page["session_id"] != json!(grant.source.source_session)
            || page["event_id"] != json!(grant.source.file_read_event)
            || page["artifact_index"] != grant.source.ordinal
            || page["sha256"] != grant.source.sha256
            || page["bytes"] != grant.source.bytes
            || page["offset"] != offset
            || page["tool"] != "file.read"
        {
            return Err(denied("managed_text_source_mismatch"));
        }
        Ok((grant.source, page))
    }
    pub(crate) fn commit_managed_page<T>(
        &self,
        id: Uuid,
        source: &ManagedTextSource,
        offset: u64,
        end: u64,
        audit: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let perm = SourcePermission::ManagedText(source.clone());
        let (_, merged) = self.check_operation(
            &state,
            source.receiving_workspace,
            source.receiving_session,
            &[perm].into(),
            None,
        )?;
        let grant = state
            .managed
            .get_mut(&id)
            .filter(|g| g.source == *source && g.next == Some(offset))
            .ok_or_else(|| denied("managed_text_already_used"))?;
        if end < offset || end > source.bytes {
            return Err(denied("managed_text_source_mismatch"));
        }
        let record = audit()?;
        grant.next = (end < source.bytes).then_some(end);
        state.dependencies.insert(source.receiving_session, merged);
        Ok(record)
    }
    /// Recheck only previously consumed foreign material, in addition to normal provider admission.
    pub(crate) fn check_managed_sources(&self, consumer: Uuid) -> Result<(), RpcError> {
        let routes = {
            let state = self
                .state
                .lock()
                .map_err(|_| denied("grant_registry_unavailable"))?;
            let Some(deps) = state.dependencies.get(&consumer) else {
                return Ok(());
            };
            let mut routes = Vec::new();
            for item in deps {
                if let SourcePermission::ManagedText(source) = item {
                    let grant = state
                        .managed
                        .values()
                        .find(|g| g.source == *source)
                        .ok_or_else(|| denied("managed_text_revoked"))?;
                    routes.push(grant.route.clone());
                }
            }
            routes
        };
        if routes.is_empty() {
            return Ok(());
        }
        let check = || {
            for route in routes {
                route.request(None)?;
            }
            Ok(())
        };
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(check)
        } else {
            check()
        }
    }
}
