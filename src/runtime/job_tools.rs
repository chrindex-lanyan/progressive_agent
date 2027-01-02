//! Session job receipts, recovery and read-only access. Only JobService executes jobs.
use super::*;

use crate::tools::JobReadArgs;

fn interrupted(code: &str) -> ToolOutcome {
    ToolOutcome {
        status: "interrupted".into(),
        effect: "none".into(),
        result: json!({"code":code,"format_error":false}),
        artifacts: Vec::new(),
    }
}

/// Borrow only bounded display facts from the original receipt. Never copy
/// the process request, logs or inspection into a clipped transcript row.
pub(super) fn clipped_receipt(message: &Value) -> Option<Value> {
    #[derive(Deserialize)]
    struct Receipt<'a> {
        #[serde(borrow)]
        result: Payload<'a>,
    }
    #[derive(Deserialize)]
    struct Payload<'a> {
        code: Option<&'a str>,
        #[serde(borrow)]
        job: Option<Job<'a>>,
        // Legacy SSH job.read returned a flat remote process state.
        state: Option<&'a str>,
        reason: Option<&'a str>,
        exit_code: Option<i32>,
        signal: Option<i32>,
    }
    #[derive(Deserialize)]
    struct Job<'a> {
        #[serde(alias = "state")]
        status: &'a str,
        reason: Option<&'a str>,
        effect: Option<&'a str>,
        output_truncated: Option<bool>,
        #[serde(borrow)]
        result: Option<Outcome<'a>>,
    }
    #[derive(Deserialize)]
    struct Outcome<'a> {
        business_success: Option<bool>,
        code: Option<&'a str>,
        exit_code: Option<i32>,
        signal: Option<i32>,
        reaped: Option<bool>,
        scripts: Option<Vec<ScriptExit>>,
    }
    #[derive(Deserialize)]
    struct ScriptExit {
        business_success: Option<bool>,
        exit_code: Option<i32>,
        signal: Option<i32>,
    }
    fn tag(value: Option<&str>) -> Option<&str> {
        value.filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    }
    let receipt: Receipt<'_> = serde_json::from_str(message["content"].as_str()?).ok()?;
    let payload = receipt.result;
    if let Some(job) = payload.job {
        let result = job.result.map(|r| {
            let last = r
                .scripts
                .as_ref()
                .and_then(|rows| rows.last())
                .filter(|row| {
                    crate::jobs::reports_last_exit(job.status, row.business_success == Some(true))
                });
            json!({
                "business_success":r.business_success,"code":tag(r.code),
                "exit_code":r.exit_code.or_else(|| last.and_then(|row| row.exit_code)),
                "signal":r.signal.or_else(|| last.and_then(|row| row.signal)),
                "reaped":r.reaped
            })
        });
        Some(json!({"code":tag(payload.code),"job":{
            "status":tag(Some(job.status))?,"effect":tag(job.effect),"reason":tag(job.reason),
            "output_truncated":job.output_truncated,"result":result
        }}))
    } else {
        Some(
            json!({"state":tag(payload.state)?,"reason":tag(payload.reason),"exit_code":payload.exit_code,"signal":payload.signal}),
        )
    }
}

fn accepted(job: crate::storage::BackgroundJob) -> ToolOutcome {
    // Recovery may find a terminal job whose original acceptance receipt was lost.
    let hint = if crate::jobs::terminal(&job) {
        "Job ended. Check job.status, job.effect and business_success. Use job_read for logs if needed. Do not rerun."
    } else {
        crate::jobs::JOB_ACCEPTED_HINT
    };
    ToolOutcome {
        status: "completed".into(),
        effect: "confirmed".into(),
        result: json!({"code":"job_accepted","job":job,
            "hint":hint}),
        artifacts: Vec::new(),
    }
}

pub(super) fn start_result(
    result: Result<crate::storage::BackgroundJob, RpcError>,
) -> Result<ToolOutcome, RpcError> {
    match result {
        Ok(job) => Ok(accepted(job)),
        Err(error) if error.code == STORAGE_ERROR => Err(error),
        Err(error) => Ok(ToolOutcome {
            status: "failed".into(),
            effect: "none".into(),
            result: json!({"code":"job_start_rejected","reason":error.message}),
            artifacts: Vec::new(),
        }),
    }
}

/// A committed job row proves acceptance even if the tool receipt was lost.
/// Never spawn or infer process success from the durable admission alone.
pub(super) async fn recover_start(
    runtime: &RuntimeService,
    session: Uuid,
    slot: &CallSlot,
) -> Result<ToolOutcome, RpcError> {
    let id = slot.call_id;
    match runtime.db(move |s| s.background_job(session, id)).await {
        Ok(job) if job.request["name"] == slot.name && job.request["call_id"] == json!(id) => {
            let mut outcome = accepted(job);
            if slot.name == "command.execute" {
                outcome.result["promoted_from_foreground"] = json!(true);
                outcome.result["business_success"] = Value::Null;
            }
            Ok(outcome)
        }
        Ok(_) => Err(problem("background job admission does not match tool call")),
        Err(error) if error.code == crate::wire::NOT_FOUND => {
            Ok(synthetic("outcome_unknown", "unknown"))
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn read(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    mut args: Value,
    snapshot: Option<Uuid>,
    remote_permit: Option<(crate::tools::StartFn, Instant)>,
) -> Result<(), RpcError> {
    crate::tools::cap_read_args("job.read", &mut args);
    let parsed = match JobReadArgs::parse(&args) {
        Ok(parsed) => parsed,
        Err(error) => {
            return runtime
                .reject_preparation(session, slot, snapshot, error)
                .await;
        }
    };
    let after_seq = parsed.after_seq.unwrap_or(0);
    let limit = parsed.limit.unwrap_or(8);
    let requested_timeout = parsed.timeout_ms.unwrap_or(0);
    let Some(jobs) = runtime.jobs() else {
        return runtime
            .tool_rejection(session, slot, "background_jobs_unavailable", false)
            .await;
    };
    let (start, queued) = if let Some(admitted) = remote_permit {
        admitted
    } else {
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
        let Some(admitted) = runtime
            .admit_start(session, run, step, slot, plan_hash)
            .await?
        else {
            return Ok(());
        };
        admitted
    };
    if let Err(error) = start() {
        return runtime
            .tool_rejection(session, slot, error.code, false)
            .await;
    }
    let cancel = runtime.token(session, run)?;
    let wait = Duration::from_millis(requested_timeout);
    let started = Instant::now();
    let execute = jobs.read(
        session,
        parsed.job_id,
        after_seq,
        limit,
        wait,
        parsed.inspect_process,
    );
    tokio::pin!(execute);
    let outcome = tokio::select! {
        biased;
        result = &mut execute => match result {
            Ok(value) => ToolOutcome {
                status: "completed".into(), effect: "read".into(), result: value, artifacts: Vec::new(),
            },
            Err(error) if error.code == STORAGE_ERROR => return Err(error),
            Err(error) => ToolOutcome {
                status: "failed".into(), effect: "none".into(),
                result: json!({"code":"job_read_failed","reason":error.message,"rpc_code":error.code}),
                artifacts: Vec::new(),
            }
        },
        _ = cancel.cancelled() => interrupted("cancelled"),
    };
    runtime
        .settle_inner(
            session,
            slot,
            outcome,
            false,
            false,
            Some(super::tool_loop::ToolTiming::finish(queued, started)),
        )
        .await
}

#[cfg(test)]
mod argument_tests {
    use super::*;

    #[test]
    fn clipped_job_receipt_keeps_script_exit_without_logs() {
        for exit in [json!({"exit_code":7}), json!({"signal":15})] {
            let content = json!({"result":{"job":{"status":"completed","result":{
                "business_success":false,"scripts":[{"exit_code":0,"stdout":"private-log"},exit]
            }}}});
            let clipped = clipped_receipt(&json!({"content":content.to_string()})).unwrap();
            let result = &clipped["job"]["result"];
            assert_eq!(result["exit_code"], exit["exit_code"]);
            assert_eq!(result["signal"], exit["signal"]);
            assert!(!clipped.to_string().contains("private-log"));
        }
        let content = json!({"result":{"job":{"status":"failed","result":{
            "business_success":false,"code":"spawn_failed",
            "scripts":[{"exit_code":0,"business_success":true}]
        }}}});
        let clipped = clipped_receipt(&json!({"content":content.to_string()})).unwrap();
        assert!(clipped["job"]["result"]["exit_code"].is_null());
    }

    #[test]
    fn process_inspection_defaults_off_and_requires_a_boolean() {
        let id = Uuid::new_v4();
        let missing: JobReadArgs = serde_json::from_value(json!({"job_id":id})).unwrap();
        assert!(!missing.inspect_process);
        for enabled in [false, true] {
            let args: JobReadArgs =
                serde_json::from_value(json!({"job_id":id,"inspect_process":enabled})).unwrap();
            assert_eq!(args.inspect_process, enabled);
        }
        for value in [Value::Null, json!("true"), json!(0), json!([]), json!({})] {
            assert!(
                serde_json::from_value::<JobReadArgs>(json!({"job_id":id,"inspect_process":value}))
                    .is_err()
            );
        }
    }
}
