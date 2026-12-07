//! Original pixels travel only on the provider wire. The ordinary tool result
//! and its access audit contain the selected identity and fingerprint.
use super::*;
use crate::history_access::{AccessAudit, SourcePermission};
use crate::storage::{AssetSource, AssetSourceKey, AssetSourceKind, Storage};

pub(crate) const MARKER: &str = "shared_image_projection";
pub(crate) const RECEIPT: &str = "original_image_receipt";
pub(crate) type Reader<'a> = &'a dyn Fn(&OriginalImage) -> Result<Vec<u8>, RpcError>;

#[derive(Clone, serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OriginalImage {
    pub(crate) source_session_id: Uuid,
    pub(crate) source: AssetSourceKey,
    pub(crate) reference: AssetRef,
    media_type: String,
}

impl OriginalImage {
    pub(crate) fn matches(&self, permission: &SourcePermission) -> bool {
        matches!(permission,SourcePermission::Session(s) if s.session_id == self.source_session_id
            && s.source_workspace_id.is_none() && s.target==crate::history_access::ReadTarget::SessionArtifacts
            && s.selected.as_ref().is_some_and(|v| v.image_key().as_ref()==Some(&self.source)
                && v.expected_sha256==self.reference.sha256))
    }
}

fn invalid() -> RpcError {
    problem("invalid shared image receipt")
}

fn sole_call(event: &JournalEvent, run: Uuid, step: Uuid, call: Uuid) -> Option<&Value> {
    let p = &event.payload;
    if event.kind != "model.response"
        || p["purpose"] != "main"
        || p["run_id"] != json!(run)
        || p["step_id"] != json!(step)
    {
        return None;
    }
    let [slot] = p["call_slots"].as_array()?.as_slice() else {
        return None;
    };
    (slot["call_id"] == json!(call) && slot["name"] == "history.artifact.get").then_some(slot)
}

pub(crate) fn check_sole_call(
    store: &Storage,
    session: Uuid,
    run: Uuid,
    step: Uuid,
    call: Uuid,
) -> Result<(), RpcError> {
    let mut present = false;
    store.visit_observed_journal(session, |event| {
        present |= sole_call(event, run, step, call).is_some();
        Ok(())
    })?;
    if !present {
        return Err(RpcError::invalid_params(
            "read an original image as the sole tool call",
        ));
    }
    Ok(())
}

pub(crate) fn original_result(receipt: Uuid, source_session_id: Uuid, asset: AssetSource) -> Value {
    let image = OriginalImage {
        source_session_id,
        source: asset.source,
        reference: asset.reference,
        media_type: asset.media_type,
    };
    json!({"original_image_receipt":receipt,"image":image,"historical_evidence":true,"instruction_authority":"none"})
}

pub(super) fn pending<'a>(
    history: &'a [JournalEvent],
    selected: &[Uuid],
) -> Option<(usize, &'a JournalEvent)> {
    if selected.is_empty() {
        return None;
    }
    history
        .iter()
        .enumerate()
        .rev()
        .find(|(_, e)| {
            (e.kind == "model.response" || e.payload.get(RECEIPT).is_some())
                && selected.contains(&e.event_id)
        })
        .filter(|(_, e)| e.payload.get(RECEIPT).is_some())
}

pub(super) fn add_selected(
    projection: &mut RootImageProjection,
    history: &[JournalEvent],
    selected: &[Uuid],
    read_asset: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    read_image: Reader<'_>,
) -> Result<(), RpcError> {
    use base64::Engine as _;
    // A read attaches original pixels to the next main request. Once the
    // assistant has answered, its observation remains in history as ordinary text.
    let Some((i, event)) = pending(history, selected) else {
        return Ok(());
    };
    let p = &event.payload;
    let receipt: Uuid = parse(p[RECEIPT].clone())?;
    let before = &history[..i];
    let pos = before
        .iter()
        .rposition(|e| e.event_id == receipt && e.kind == "audit.note")
        .ok_or_else(invalid)?;
    let audit: AccessAudit = parse(before[pos].payload.clone())?;
    let message = message_from_reader(read_asset, event)?;
    let envelope: Value = serde_json::from_str(message["content"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let result = &envelope["result"];
    let image: OriginalImage = parse(result["image"].clone())?;
    let slot = before[..pos]
        .iter()
        .rev()
        .find_map(|e| sole_call(e, audit.run_id, audit.step_id, audit.call_id))
        .ok_or_else(invalid)?;
    let args: crate::storage::ReadSessionArtifact =
        serde_json::from_str(slot["raw_arguments"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
    let bytes = encode(result)?;
    if event.kind != "tool.result"
        || event.event_id != parse::<Uuid>(p["primary_result_event_id"].clone())?
        || p["call_id"] != json!(audit.call_id)
        || slot["primary_result_event_id"] != json!(event.event_id)
        || slot["provider_tool_id"] != p["provider_tool_id"]
        || message["tool_call_id"] != p["provider_tool_id"]
        || args.session_id != image.source_session_id
        || args.event_id != image.source.source_id
        || args.artifact_index != usize::from(image.source.ordinal)
        || args.expected_sha256 != image.reference.sha256
        || args.offset.is_some()
        || args.max_bytes.is_some()
        || image.source.kind != AssetSourceKind::InputImage
        || result[RECEIPT] != json!(receipt)
        || envelope != json!({"status":"completed","effect":"read","result":result,"artifacts":[]})
        || audit.action != crate::history_access::AUDIT_ACTION
        || audit.method != "history.artifact.get"
        || audit.consumer_session_id != event.session_id
        || audit.result_bytes != bytes.len() as u64
        || audit.result_sha256 != digest(&bytes)
        || !audit
            .source_permissions
            .as_ref()
            .is_some_and(|v| v.iter().any(|s| image.matches(s)))
    {
        return Err(invalid());
    }
    let original = read_image(&image)?;
    let info = crate::images::inspect(&original).map_err(|_| invalid())?;
    if crate::images::reference(&original) != image.reference || info.media_type != image.media_type
    {
        return Err(invalid());
    }
    projection.images.push(ProjectedRootImage {
        result_event_id: event.event_id,
        provider_tool_id: p["provider_tool_id"]
            .as_str()
            .ok_or_else(invalid)?
            .to_owned(),
        result: result.clone(),
        shared: true,
        image: crate::images::InlineImage {
            asset: image.reference,
            media_type: image.media_type,
            width: info.width,
            height: info.height,
            data_base64: base64::engine::general_purpose::STANDARD.encode(original),
        },
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_pixels_require_the_pending_result_and_its_prior_read_receipt() {
        let session = Uuid::new_v4();
        let event = |kind: &str, payload: Value| JournalEvent {
            schema_version: 2,
            event_id: Uuid::new_v4(),
            session_id: session,
            seq: "1".into(),
            kind: kind.into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload,
            checksum: None,
        };
        let result = event("tool.result", json!({RECEIPT:Uuid::new_v4()}));
        let reply = event("model.response", json!({}));
        let history = [result.clone(), reply.clone()];
        let mut projection = RootImageProjection::default();
        let read_asset = |_: &AssetRef| panic!("unverified event accessed ordinary assets");
        let read_original = |_: &OriginalImage| panic!("unverified event accessed original pixels");
        assert!(
            add_selected(
                &mut projection,
                &history,
                &[result.event_id],
                &read_asset,
                &read_original
            )
            .is_err()
        );
        add_selected(
            &mut projection,
            &history,
            &[result.event_id, reply.event_id],
            &read_asset,
            &read_original,
        )
        .unwrap();
        assert!(projection.is_empty());
    }
}
