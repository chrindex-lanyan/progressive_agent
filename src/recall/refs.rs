//! Short links identify a receipt in this run. Resolve them to the ordinary
//! frozen view and cursor before reading or checking any historical evidence.
use super::{Previous, RpcError, Uuid, Value, fail};

fn key(call: Uuid) -> String {
    format!("{:012x}", call.as_u128() & 0xffff_ffff_ffff)
}

pub(crate) fn event_ref(call: Uuid, seq: &str) -> String {
    format!("e.{}.{seq}", key(call))
}

pub(crate) fn page_ref(call: Uuid) -> String {
    format!("p.{}", key(call))
}

fn receipt<'a, 'h>(id: &str, prior: &'a [Previous<'h>]) -> Option<&'a Previous<'h>> {
    let mut matching = prior.iter().filter(|p| key(p.call) == id);
    let found = matching.next()?;
    matching.next().is_none().then_some(found)
}

pub(super) fn page<'a, 'h>(
    args: &Value,
    prior: &'a [Previous<'h>],
) -> Result<Option<&'a Previous<'h>>, RpcError> {
    // Long cursors are base64url, so a dot unambiguously marks a short link.
    let Some(id) = args["cursor"].as_str().and_then(|s| s.strip_prefix("p.")) else {
        return Ok(None);
    };
    if args.as_object().is_none_or(|fields| fields.len() != 1) {
        return Err(RpcError::invalid_params(
            "use only cursor to continue a search",
        ));
    }
    receipt(id, prior)
        .filter(|p| p.result["next_cursor"].is_string())
        .map(Some)
        .ok_or_else(|| fail("recall_cursor_invalid"))
}

pub(super) fn expand(name: &str, args: &mut Value, prior: &[Previous]) -> Result<(), RpcError> {
    if name == "context.search" {
        if let Some(page) = page(args, prior)? {
            *args = page.args.clone();
            args["view_ref"] = page.result["view_ref"].clone();
            args["cursor"] = page.result["next_cursor"].clone();
        }
    } else if name == "context.event.get"
        && let Some(fields) = args.as_object_mut()
        && let Some(reference) = fields.remove("ref")
    {
        if fields
            .keys()
            .any(|k| !matches!(k.as_str(), "offset" | "max_bytes"))
        {
            return Err(RpcError::invalid_params(
                "use ref with only offset or max_bytes",
            ));
        }
        let invalid = || fail("recall_ref_invalid");
        let (id, seq) = reference
            .as_str()
            .and_then(|s| s.strip_prefix("e."))
            .and_then(|s| s.split_once('.'))
            .ok_or_else(invalid)?;
        let page = receipt(id, prior).ok_or_else(invalid)?;
        let source = page.result["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(page.result.get("source"))
            .find(|s| s["seq"] == seq)
            .ok_or_else(invalid)?;
        fields.insert("event_id".into(), source["event_id"].clone());
        fields.insert("view_ref".into(), page.result["view_ref"].clone());
    }
    Ok(())
}
