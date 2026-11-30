//! Model-side read-only access to existing session background jobs.
//! No process is started, signalled or re-executed by this module.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    job_id: Uuid,
    #[serde(default, deserialize_with = "present")]
    after_seq: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    inspect_process: bool,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn interrupted(code: &str) -> ToolOutcome {
    ToolOutcome {
        status: "interrupted".into(),
        effect: "none".into(),
        result: json!({"code":code,"format_error":false}),
        artifacts: Vec::new(),
    }
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let parsed: ReadArgs = match serde_json::from_value(args.clone()) {
        Ok(parsed) => parsed,
        Err(_) => {
            return runtime
                .tool_rejection(session, slot, "invalid_arguments", true)
                .await;
        }
    };
    let after_seq = parsed.after_seq.unwrap_or(0);
    let limit = parsed.limit.unwrap_or(8);
    let requested_timeout = parsed.timeout_ms.unwrap_or(0);
    if parsed.job_id.is_nil() || limit == 0 || limit > 32 || requested_timeout > 30_000 {
        return runtime
            .tool_rejection(session, slot, "invalid_range", true)
            .await;
    }
    let Some(jobs) = runtime.jobs() else {
        return runtime
            .tool_rejection(session, slot, "background_jobs_unavailable", false)
            .await;
    };
    let plan_hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&json!({"name":slot.name,"arguments":args}))
                .map_err(|_| problem("job read plan encoding"))?,
        )
    );
    let plan = json!({
        "call_id":slot.call_id,"name":slot.name,"arguments":args,"risk":"allow",
        "risk_reasons":["session background job read; no process execution"],
        "summary":"Read an existing session background job without re-execution","plan_hash":plan_hash,
    });
    runtime
        .append(
            session,
            "tool.intent",
            json!({"run_id":run,"step_id":step.id,
        "call_id":slot.call_id,"plan":plan,"plan_hash":plan_hash}),
        )
        .await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step.id,
        "call_id":slot.call_id,"generation":runtime.generation,"plan_hash":plan_hash,
        "meaning":"read existing job evidence; never a process start"}),
        )
        .await?;
    runtime.wait_control(session, run, step.id).await?;
    {
        let mut coordinator = runtime.lock();
        coordinator
            .sessions
            .get_mut(&session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap()
            .permits
            .insert(slot.call_id, plan_hash.clone());
    }
    let start = runtime.tool_start(session, run, step.id, slot.call_id, plan_hash, false);
    if let Err(error) = start() {
        return runtime
            .tool_rejection(session, slot, error.code, false)
            .await;
    }
    let cancel = runtime.token(session, run)?;
    let remaining = runtime.remaining(session, run)?;
    let timeout = requested_timeout.min(remaining.as_millis().min(u128::from(u64::MAX)) as u64);
    let execute = jobs.read(
        session,
        parsed.job_id,
        after_seq,
        limit,
        Duration::from_millis(timeout),
        parsed.inspect_process,
    );
    tokio::pin!(execute);
    let result = tokio::select! {
        biased;
        result = &mut execute => result,
        _ = cancel.cancelled() => {
            return runtime.settle(session, slot, interrupted("cancelled"), false, false).await;
        }
        _ = tokio::time::sleep(remaining) => {
            runtime.flag(session, ControlFlag::BudgetExhausted).await?;
            return runtime.settle(session, slot, interrupted("timeout"), false, false).await;
        }
    };
    match result {
        Ok(value) => {
            runtime.settle(session, slot, ToolOutcome {
                status: "completed".into(), effect: "read".into(), result: value, artifacts: Vec::new(),
            }, false, false).await
        }
        Err(error) if error.code == STORAGE_ERROR => Err(error),
        Err(error) => {
            runtime.settle(session, slot, ToolOutcome {
                status: "failed".into(), effect: "none".into(),
                result: json!({"code":"job_read_failed","reason":error.message,"rpc_code":error.code}),
                artifacts: Vec::new(),
            }, false, false).await
        }
    }
}

#[cfg(test)]
mod argument_tests {
    use super::*;

    #[test]
    fn process_inspection_defaults_off_and_requires_a_boolean() {
        let id = Uuid::new_v4();
        let missing: ReadArgs = serde_json::from_value(json!({"job_id":id})).unwrap();
        assert!(!missing.inspect_process);
        for enabled in [false, true] {
            let args: ReadArgs =
                serde_json::from_value(json!({"job_id":id,"inspect_process":enabled})).unwrap();
            assert_eq!(args.inspect_process, enabled);
        }
        for value in [Value::Null, json!("true"), json!(0), json!([]), json!({})] {
            assert!(
                serde_json::from_value::<ReadArgs>(json!({"job_id":id,"inspect_process":value}))
                    .is_err()
            );
        }
    }
}
