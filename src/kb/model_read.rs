//! Bounded projections shared by workspace tools and authorized global reads.
use super::model_new::CATEGORY_PAGE_LIMIT;
use super::*;

pub(super) fn search(store: &Storage, scope: KbScope, params: Value) -> Result<Value, RpcError> {
    reject_model_overrides(&params)?;
    let args: ModelSearchArgs = parse(params)?;
    if args.query.chars().count() > MODEL_QUERY_MAX_CHARS {
        return Err(invalid(
            scope,
            "query",
            "kb_query_too_long",
            "query is too long",
        ));
    }
    if args.limit == 0 || args.limit > MODEL_SEARCH_MAX_LIMIT {
        return Err(invalid(
            scope,
            "limit",
            "kb_limit_invalid",
            "limit must be within 1..=10",
        ));
    }
    if args.offset > MODEL_SEARCH_MAX_OFFSET {
        return Err(invalid(
            scope,
            "offset",
            "kb_offset_invalid",
            "offset is too large",
        ));
    }
    if let Some(category_id) = args.category_id
        && category_id.is_nil()
    {
        return Err(invalid(
            scope,
            "category_id",
            "kb_category_invalid",
            "category id must be a non-nil UUID",
        ));
    }
    if args.tag_ids.len() > MAX_TAGS {
        return Err(invalid(
            scope,
            "tag_ids",
            "kb_tags_too_many",
            "too many tags",
        ));
    }
    let tags = normalize_tag_ids(&args.tag_ids, scope)?;
    let query = args.query.trim();
    let mut page = store.kb_model_search(
        scope,
        query,
        args.category_id,
        &tags,
        usize::try_from(args.offset).unwrap_or(usize::MAX),
        usize::try_from(args.limit).unwrap_or(usize::MAX),
    )?;
    // Keep every hit and its pagination identity. If JSON escaping exceeds the
    // response budget, shorten only summaries and relation samples, recording
    // exact text truncation and relation omissions rather than dropping hits.
    for (text_bytes, relation_limit) in [
        (READ_SUMMARY_BYTES, SEARCH_RELATION_LIMIT),
        (64, 2),
        (32, 1),
        (0, 0),
    ] {
        for hit in &mut page.hits {
            hit.three_elements.shorten(text_bytes);
            hit.relations.items.truncate(relation_limit);
            hit.relations.limit = relation_limit;
            hit.relations.omitted = hit
                .relations
                .total
                .saturating_sub(hit.relations.items.len() as u64);
        }
        let hits = page
            .hits
            .iter()
            .map(|hit| {
                json!({
                    "id": hit.id,
                    "revision": hit.revision,
                    "title": truncate_utf8_bytes(&hit.title, MODEL_SEARCH_TITLE_MAX_BYTES).0,
                    "snippet": truncate_chars(&hit.snippet, MODEL_SEARCH_SNIPPET_MAX_CHARS),
                    "score": hit.score,
                    "category_id": hit.category_id,
                    "confidence": hit.confidence,
                    "updated_at": hit.updated_at,
                    "three_elements": hit.three_elements,
                    "relations": hit.relations,
                })
            })
            .collect::<Vec<_>>();
        let response = json!({"total": page.total, "offset": args.offset, "limit": args.limit,
            "consistency":"read_transaction", "hits": hits});
        if serde_json::to_vec(&response).map_err(|_| internal())?.len() <= 32 * 1024 {
            return Ok(response);
        }
    }
    Err(internal())
}

pub(super) fn item(store: &Storage, scope: KbScope, params: Value) -> Result<Value, RpcError> {
    reject_model_overrides(&params)?;
    let args: ModelItemGetArgs = parse(params)?;
    let id = args
        .id
        .ok_or_else(|| invalid(scope, "id", "kb_item_id_required", "item id is required"))?;
    if id.is_nil() {
        return Err(invalid(
            scope,
            "id",
            "kb_item_id_invalid",
            "item id must be a non-nil UUID",
        ));
    }
    let item = store.kb_model_get_item(scope, id)?;
    model_item_projection(item)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategoryArgs {
    #[serde(default)]
    after: Option<Uuid>,
    #[serde(default = "category_limit")]
    limit: u64,
}

fn category_limit() -> u64 {
    CATEGORY_PAGE_LIMIT
}

pub(super) fn category(store: &Storage, scope: KbScope, params: Value) -> Result<Value, RpcError> {
    reject_model_overrides(&params)?;
    let args: CategoryArgs = parse(params)?;
    if args.limit == 0 || args.limit > CATEGORY_PAGE_LIMIT {
        return Err(invalid(
            scope,
            "limit",
            "kb_limit_invalid",
            "category limit must be between 1 and 20",
        ));
    }
    if args.after.is_some_and(|id| id.is_nil()) {
        return Err(invalid(
            scope,
            "after",
            "kb_cursor_invalid",
            "after must be a non-nil category UUID",
        ));
    }
    store.kb_model_category_page(scope, args.after, args.limit)
}
