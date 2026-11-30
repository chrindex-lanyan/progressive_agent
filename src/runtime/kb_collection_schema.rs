//! Main-session only: member definitions continue to use the scalar schema.
use super::*;

pub(super) fn schema() -> Value {
    // Keep row shapes explicit; shared byte/count/UUID rules are stated once.
    // Core validates these bounds before any transaction, including non-schema callers.
    let id = json!({"type":"string"});
    let ids = json!({"type":"array","items":id});
    let note = json!({"type":"string"});
    let evidence = json!({"type":"object","additionalProperties":false,"required":["kind","locator","excerpt"],
        "properties":{"id":id,"kind":{"type":"string","enum":["file","url","session","tool_output","manual"]},
        "locator":{"type":"string"},"excerpt":note,
        "captured_at":{"type":"string","format":"date-time"}}});
    let relation = json!({"type":"object","additionalProperties":false,
        "required":["to_item_id","relation_type","direction","process_note","structure_note","confidence","evidence_ids"],
        "properties":{"id":id,"to_item_id":id,
        "relation_type":{"type":"string","enum":["causal","composition","dependency","association","evolution"]},
        "direction":{"type":"string","enum":["forward","reverse","bidirectional"]},
        "process_note":note,"structure_note":note,"confidence":{"type":"number","minimum":0,"maximum":1},"evidence_ids":ids}});
    let endpoints = json!({"type":"array","items":{"type":"object","additionalProperties":false,
        "required":["item_id","revision"],"properties":{"item_id":id,"revision":{"type":"integer","minimum":1}}}});
    json!({"type":"object","additionalProperties":false,"minProperties":1,
    "description":"1..16 changes; UUID IDs. Full-row upsert: owned id updates, omitted id adds; remove lists owned IDs. Unmentioned rows remain. Revisions cover exactly old+new endpoints of changed relations. Limits: locator2048B, text8192B, links16/row, candidate32KiB. Never copy truncated fields as complete replacements.",
    "properties":{
      "evidence":{"type":"object","additionalProperties":false,"minProperties":1,"properties":{
        "upsert":{"type":"array","items":evidence},"remove":ids}},
      "relations":{"type":"object","additionalProperties":false,"required":["endpoint_revisions"],"properties":{
        "upsert":{"type":"array","items":relation},"remove":ids,"endpoint_revisions":endpoints}}
    }})
}
