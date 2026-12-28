//! One-shot session titles from the main model or a local fallback.
use super::*;
use crate::storage::{TITLE_EVENT, TITLE_MAX_CHARS, normalize_automatic_title};

pub(super) const NAME: &str = "set_session_title";
/// Fire one out-of-context automatic title request when a long unnamed run reaches this step.
pub(super) const STEP_TITLE_TRIGGER: u32 = 12;
const TITLE_INFER_TIMEOUT: Duration = Duration::from_secs(15);
const TITLE_INFER_SYSTEM: &str = "Generate a concise conversation title (at most 24 characters) in the same language as the user's message. Summarize the topic without personal data or secrets. Output ONLY the plain title text with no quotes, markdown, or prefix.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetSessionTitle {
    pub(crate) session_id: Uuid,
    pub(crate) operation_id: Uuid,
    pub(crate) expected_title: String,
    pub(crate) title: String,
}

impl RuntimeService {
    // Only the authenticated operator RPC calls this method. It neither starts
    // model work nor changes model-visible history or runtime configuration.
    pub(crate) async fn set_session_title(
        &self,
        request: SetSessionTitle,
    ) -> Result<Value, RpcError> {
        let SetSessionTitle {
            session_id,
            operation_id,
            expected_title,
            title,
        } = request;
        let (event, replayed) = self
            .db(move |store| {
                store.rename_session_title(session_id, operation_id, &expected_title, &title, now())
            })
            .await?;
        if !replayed {
            self.emit(
                "session.event",
                json!({"session_id":session_id,"event":event}),
            );
        }
        Ok(json!({"session_id":session_id,"title":event.payload["title"],"replayed":replayed}))
    }
}

fn title_from_body(body: &str) -> Option<String> {
    let mut title = String::new();
    let mut chars = 0;
    let mut separator = false;
    for ch in body.chars() {
        if ch.is_whitespace() {
            separator = chars != 0;
            continue;
        }
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            continue;
        }
        let width = 1 + usize::from(separator);
        if chars + width > TITLE_MAX_CHARS {
            break;
        }
        if separator {
            title.push(' ');
        }
        title.push(ch);
        chars += width;
        separator = false;
    }
    normalize_automatic_title(&title)
}

fn clean_inferred_title(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    // Strip leading <think>...</think> blocks if a model emits inline reasoning.
    while let Some(rest) = text.strip_prefix("<think>") {
        let (_, after) = rest.split_once("</think>")?;
        text = after.trim();
    }
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut candidate = line.trim_start_matches(['#', '-', '*', ' ']).trim();
    for prefix in ["标题：", "标题:", "Title:", "TITLE:", "title:"] {
        if let Some(rest) = candidate.strip_prefix(prefix) {
            candidate = rest.trim();
            break;
        }
    }
    let candidate = candidate
        .trim_matches(|ch| matches!(ch, '"' | '\'' | '`' | '“' | '”' | '「' | '」' | '《' | '》'))
        .trim_end_matches(['。', '.', '！', '!'])
        .trim();
    let bounded: String = candidate.chars().take(TITLE_MAX_CHARS).collect();
    normalize_automatic_title(&bounded)
}

fn title_infer_lock(runtime: &RuntimeService, session: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut coord = runtime.lock();
    Arc::clone(&coord.sessions.entry(session).or_default().title_infer_lock)
}

async fn infer_out_of_context(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    mut model: ActiveModel,
) -> Option<String> {
    if !runtime.available() {
        return None;
    }
    let (user_text, assistant_text) = runtime
        .db(move |store| store.title_context_for_run(session, run))
        .await
        .ok()??;
    let mut excerpt = format!("User message:\n{user_text}");
    if let Some(reply) = assistant_text {
        excerpt.push_str("\n\nAssistant reply:\n");
        excerpt.push_str(&reply);
    }
    model.config = crate::compaction::l2_summary_provider_config(&model.config);
    model.config.max_output_tokens = model.config.max_output_tokens.min(128);
    model.client = Arc::new(
        model
            .client
            .with_generation_config(model.config.clone())
            .ok()?,
    );
    let messages = vec![
        json!({"role": "system", "content": TITLE_INFER_SYSTEM}),
        json!({"role": "user", "content": excerpt}),
    ];
    let body = chat::build_request(&model.config, &messages, &[]).ok()?;
    let cancel = runtime.token(session, run).ok()?.child_token();
    let request_id = Uuid::new_v4();
    runtime
        .admit_budget(session, run, request_id, "title", &model, &body)
        .await
        .ok()?;
    // The provider may negotiate a plugin before reaching its send boundary.
    // Check this run again there, including a stop still being persisted.
    let sent = AtomicBool::new(false);
    let admission = || {
        if !runtime.available()
            || !runtime.lock().sessions.get(&session).is_some_and(|s| {
                s.allows_auxiliary_send()
                    && !s.control_pending
                    && s.owner
                        .as_ref()
                        .is_some_and(|owner| owner.run == run && !owner.cancel.is_cancelled())
            })
        {
            return Err(chat::ProviderError::admission_refused());
        }
        sent.store(true, Ordering::Relaxed);
        Ok(())
    };
    let result = tokio::time::timeout(
        TITLE_INFER_TIMEOUT,
        model.client.complete_for(
            chat::CompletionMode::StandaloneText,
            Some(session),
            body,
            cancel,
            None,
            Some(&admission),
        ),
    )
    .await;
    let (status, usage) = match &result {
        Ok(Ok(completion)) => ("completed", completion.usage.clone()),
        _ if !sent.load(Ordering::Relaxed) => ("not_sent", None),
        Ok(Err(error)) => (
            "failed",
            error.partial().and_then(|p| p.get("usage")).cloned(),
        ),
        Err(_) => ("failed", None),
    };
    runtime
        .settle_budget(session, request_id, status, usage)
        .await
        .ok()?;
    let completion = result.ok()?.ok()?;
    let content = completion.message["content"].as_str()?;
    clean_inferred_title(content)
}

async fn commit_automatic_title(runtime: &RuntimeService, session: Uuid, title: String) -> bool {
    // The same automatic append checks eligibility again under the storage
    // lock. A manual rename or set_session_title call that won the race must
    // never be overwritten.
    match runtime
        .append(session, TITLE_EVENT, json!({"title": title}))
        .await
    {
        Ok(_) => true,
        Err(error) if error.code == CONFLICT => true,
        Err(error) => {
            log::warn!(
                "automatic title was not written for session {session}: {}",
                error.message
            );
            false
        }
    }
}

pub(super) fn spawn_mid_run_inference(
    runtime: Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    model: ActiveModel,
) {
    tokio::spawn(async move {
        if !runtime.available() {
            return;
        }
        // Hold the per-session lock across BOTH inference and commit so
        // overlapping triggers skip immediately while run-end awaits our commit.
        let Ok(_guard) = title_infer_lock(&runtime, session).try_lock_owned() else {
            return;
        };
        let pending = runtime
            .db(move |store| store.automatic_title_pending(session))
            .await
            .unwrap_or(false);
        if !pending {
            return;
        }
        // Mid-run inference skips local fallback on transient provider failure
        // so run completion still gets a clean chance to infer a better title.
        if let Some(title) = infer_out_of_context(&runtime, session, run, model).await
            && runtime.available()
        {
            commit_automatic_title(&runtime, session, title).await;
        }
    });
}

pub(super) async fn finish_automatic(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    model: Option<ActiveModel>,
) {
    if !runtime.available() {
        return;
    }
    // Wait for any in-flight mid-run inference to commit (or cancel promptly
    // on shutdown) before re-checking pending status, so finish_local never
    // clobbers a mid-run AI title that is about to succeed.
    let lock = title_infer_lock(runtime, session);
    let _guard = tokio::select! { biased;
        _ = runtime.shutdown_token.cancelled() => return,
        guard = lock.lock_owned() => guard,
    };
    if !runtime.available() {
        return;
    }
    let pending = runtime
        .db(move |store| store.automatic_title_pending(session))
        .await
        .unwrap_or(false);
    if !pending {
        return;
    }
    if let Some(model) = model
        && let Some(title) = infer_out_of_context(runtime, session, run, model).await
        && runtime.available()
        && commit_automatic_title(runtime, session, title).await
    {
        return;
    }
    if runtime.available() {
        finish_local(runtime, session, run).await;
    }
}

pub(super) async fn finish_local(runtime: &RuntimeService, session: Uuid, run: Uuid) {
    let Ok(Some(title)) = runtime
        .db(move |store| store.local_title_for_run(session, run, title_from_body))
        .await
    else {
        return;
    };
    commit_automatic_title(runtime, session, title).await;
}

pub(super) fn definition() -> Value {
    json!({"type":"function","function":{"name":NAME,
        "description":"Name this unnamed conversation. On your first turn as soon as the user's topic is clear, call this once (may run in parallel with initial read tools) with a concise title (<=24 chars) in the user's language. Summarize the topic without personal data or secrets, and do not mention the title in your reply. If already set, do not retry.",
        "parameters":{"type":"object","additionalProperties":false,"required":["title"],
            "properties":{"title":{"type":"string","minLength":1,"maxLength":TITLE_MAX_CHARS}}}}})
}

fn main_snapshot(event: &JournalEvent) -> bool {
    event.kind == "request.snapshot" && event.payload["purpose"] == "main"
}

fn offered(event: &JournalEvent) -> bool {
    main_snapshot(event) && event.payload["tool_name_mapping"][NAME] == NAME
}

pub(super) async fn visible_for_prefix(
    runtime: &RuntimeService,
    session: Uuid,
    step: &Step,
) -> Result<bool, RpcError> {
    if !step.model.capabilities.tools {
        return Ok(false);
    }
    let config = step.model.config.clone();
    runtime
        .db(move |store| {
            let pending = store.automatic_title_pending(session)?;
            use crate::providers::continuation;
            if !continuation::enabled(&config) {
                return Ok(pending);
            }
            // Keep the original tool prefix on continuation routes even after the
            // title is set. Runtime admission still forbids a second write.
            let journal = store.observed_journal(session)?;
            Ok(journal
                .into_iter()
                .filter(|event| {
                    main_snapshot(event)
                        && serde_json::from_value::<ProviderConfig>(
                            event.payload["provider_config"].clone(),
                        )
                        .is_ok_and(|prior| {
                            prior.profile == config.profile && continuation::enabled(&prior)
                        })
                })
                .max_by_key(|event| event.seq.parse::<u64>().ok())
                .map_or(pending, |event| offered(&event)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    title: String,
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    snapshot: Option<Uuid>,
    args: Value,
) -> Result<(), RpcError> {
    let Some(snapshot) = snapshot.filter(|_| step.model.capabilities.tools) else {
        return runtime
            .policy_rejection(session, slot, "title_tool_not_in_snapshot")
            .await;
    };
    let step_id = step.id;
    let allowed = runtime
        .db(move |store| {
            let journal = store.observed_journal(session)?;
            Ok(journal
                .into_iter()
                .find(|event| event.event_id == snapshot)
                .is_some_and(|event| {
                    offered(&event)
                        && event.payload["run_id"] == json!(run)
                        && event.payload["step_id"] == json!(step_id)
                }))
        })
        .await?;
    if !allowed {
        return runtime
            .policy_rejection(session, slot, "title_tool_not_in_snapshot")
            .await;
    }
    let Some(title) = serde_json::from_value::<Args>(args)
        .ok()
        .and_then(|args| normalize_automatic_title(&args.title))
    else {
        return runtime
            .tool_rejection(session, slot, "invalid_automatic_title", true)
            .await;
    };

    runtime.wait_control(session, run, step.id).await?;
    let call_id = slot.call_id;
    let args = json!({"title":title});
    let hash = super::plan_tools::plan_hash(NAME, &args);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step_id,"call_id":call_id,
        "plan":{"call_id":call_id,"name":NAME,"arguments":args,"risk":"allow","risk_reasons":["session-local title metadata"],"summary":"Set this session's automatic title","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step_id,"call_id":call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"session-local metadata; no external effect"})).await?;

    let cancel = runtime.token(session, run)?;
    // Local metadata write: a fixed short boundary keeps a stuck store from
    // blocking the step without imposing a turn-wide clock.
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(10))
        .ok_or_else(|| problem("title tool deadline overflow"))?;
    let write = runtime.db(move |store| {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(problem("title tool cancelled or timed out before write"));
        }
        match store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: TITLE_EVENT.into(),
            created_at: now(),
            payload: args,
        }) {
            AppendOutcome::Committed(event) => Ok(event),
            AppendOutcome::RejectedBeforeWrite(error)
            | AppendOutcome::Indeterminate { error, .. } => Err(error),
        }
    });
    let outcome = match super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step_id,
        call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
            timeout: super::plan_tools::PLAN_TOOL_TIMEOUT,
        },
        write,
    )
    .await
    {
        Err(outcome) => outcome,
        Ok(Ok(event)) => {
            runtime.emit("session.event", json!({"session_id":session,"event":event}));
            ToolOutcome {
                status: "completed".into(),
                effect: "write".into(),
                result: json!({"title":event.payload["title"]}),
                artifacts: Vec::new(),
            }
        }
        Ok(Err(error)) => {
            let unknown = error.code == STORAGE_ERROR;
            if unknown {
                runtime.poison();
                return Err(error);
            }
            ToolOutcome {
                status: "failed".into(),
                effect: "none".into(),
                result: json!({"code":"automatic_title_not_set","message":error.message}),
                artifacts: Vec::new(),
            }
        }
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}

#[cfg(test)]
mod clean_tests {
    use super::clean_inferred_title;

    #[test]
    fn clean_inferred_title_strips_noise_and_rejects_placeholder() {
        assert_eq!(
            clean_inferred_title("  \"修复 Cargo 沙箱审批问题。\"\n补充说明").as_deref(),
            Some("修复 Cargo 沙箱审批问题")
        );
        assert_eq!(
            clean_inferred_title("<think>reasoning</think>\n标题：WebUI 自动补全").as_deref(),
            Some("WebUI 自动补全")
        );
        assert_eq!(clean_inferred_title("Untitled"), None);
        assert_eq!(clean_inferred_title("<think>unclosed"), None);
        assert_eq!(clean_inferred_title("   "), None);
    }
}
