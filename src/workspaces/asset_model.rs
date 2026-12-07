//! A worker may retrieve only its receiving session's one explicitly bound file.read result.
use super::*;
use crate::history_access::managed_text::{ManagedTextRoute, ManagedTextSource};
use base64::Engine;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelRead {
    owner: Uuid,
    operation_id: Uuid,
    workspace_id: Uuid,
    range: Option<(usize, usize)>,
}
impl Host {
    pub(super) async fn bind_model_recipient(
        &self,
        client: &Client,
        entry: &Entry,
    ) -> Result<(), RpcError> {
        let g = &entry.grant;
        let WorkbenchSource::Asset(key) = &g.asset.source else {
            return Err(missing());
        };
        if key.kind != crate::storage::AssetSourceKind::ToolArtifact
            || g.asset.media_type != "text/plain; charset=utf-8"
        {
            return Err(missing());
        }
        let (worker, bound) = self
            .asset_worker(client, g.consumer_workspace_id, Some(entry.consumer.worker))
            .await?;
        let source = ManagedTextSource {
            receiving_workspace: worker.core_id,
            receiving_session: g.consumer_session_id,
            source_workspace: g.source_workspace_id,
            source_session: g.source_session_id,
            file_read_event: key.source_id,
            ordinal: key.ordinal,
            sha256: g.asset.reference.sha256.clone(),
            bytes: g.asset.reference.bytes,
        };
        let route = ManagedTextRoute {
            socket: self.registry.data.join("workspaces.sock"),
            host_pid: std::process::id(),
            owner: client.id,
            operation_id: g.grant_id,
            workspace_id: g.consumer_workspace_id,
        };
        worker
            .asset_download(
                &bound,
                g.consumer_session_id,
                Some(&entry.consumer.stamp),
                json!({"type":"model_bind","source":source,"route":route}),
            )
            .await?;
        if Self::live_asset(client, g.grant_id).is_err() || client.closed.is_cancelled() {
            self.revoke_model_recipient(client, entry).await;
            return Err(missing());
        }
        Ok(())
    }
    pub(super) async fn revoke_model_recipient(&self, client: &Client, entry: &Entry) {
        let g = &entry.grant;
        if let Ok((worker, bound)) = self
            .asset_worker(client, g.consumer_workspace_id, Some(entry.consumer.worker))
            .await
        {
            let _ = worker
                .asset_download(
                    &bound,
                    g.consumer_session_id,
                    None,
                    json!({"type":"model_revoke","grant_id":g.grant_id}),
                )
                .await;
        }
    }
    pub(in crate::workspaces) async fn managed_model_page(
        &self,
        peer_pid: Option<u32>,
        params: Value,
    ) -> Result<Value, RpcError> {
        let r: ModelRead = parse(params)?;
        let owner = self
            .clients
            .lock()
            .unwrap()
            .get(&r.owner)
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(missing)?;
        let entry = Self::live_asset(&owner, r.operation_id)?;
        let g = &entry.grant;
        let seq = entry.file_read_seq.as_deref().ok_or_else(missing)?;
        if g.consumer_workspace_id != r.workspace_id || owner.closed.is_cancelled() {
            return Err(missing());
        }
        // The caller is the receiving worker itself. Its admission may be running
        // while its storage is busy; no RPC is sent back to the requesting worker.
        let receiver = self.ready_worker(g.consumer_workspace_id, false).await?;
        if receiver.instance_id != entry.consumer.worker || Some(receiver.pid) != peer_pid {
            return Err(missing());
        }
        let (sender, from) = self
            .asset_worker(&owner, g.source_workspace_id, Some(entry.source.worker))
            .await?;
        let mut action =
            json!({"type":"check_source","asset":g.asset,"evidence_id":entry.evidence});
        if let Some((offset, limit)) = r.range {
            if !(1..=4096).contains(&limit) || offset as u64 >= g.asset.reference.bytes {
                return Err(RpcError::invalid_params("invalid managed text page"));
            }
            action = json!({"type":"page","asset":g.asset,"evidence_id":entry.evidence,"offset":offset,"limit":limit});
        }
        let response = sender
            .asset_download(
                &from,
                g.source_session_id,
                Some(&entry.source.stamp),
                action,
            )
            .await?;
        Self::live_asset(&owner, g.grant_id)?;
        if owner.closed.is_cancelled() {
            return Err(missing());
        }
        let Some((offset, _)) = r.range else {
            return Ok(json!({"active":true}));
        };
        let WorkbenchSource::Asset(key) = &g.asset.source else {
            return Err(missing());
        };
        let data = base64::engine::general_purpose::STANDARD
            .decode(response["data_base64"].as_str().ok_or_else(offline)?)
            .map_err(|_| offline())?;
        let text = match std::str::from_utf8(&data) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
                std::str::from_utf8(&data[..error.valid_up_to()]).map_err(|_| offline())?
            }
            Err(_) => {
                return Err(RpcError::invalid_params(
                    "managed text page splits a UTF-8 character",
                ));
            }
        };
        let end = offset + text.len();
        let bytes = g.asset.reference.bytes;
        if end as u64 > bytes || response["bytes"] != bytes {
            return Err(offline());
        }
        let more = (end as u64) < bytes;
        Ok(
            json!({"page":{"session_id":g.source_session_id,"workspace_id":g.source_workspace_id,"event_id":key.source_id,
            "seq":seq,"tool":"file.read","artifact_index":key.ordinal,"sha256":g.asset.reference.sha256,"bytes":bytes,
            "media_type":g.asset.media_type,"historical_evidence":true,"instruction_authority":"none",
            "text":text,"offset":offset,"end":end,"has_more":more,"next_offset":more.then_some(end)}}),
        )
    }
}
