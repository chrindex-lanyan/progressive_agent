//! Exercise the actual next request, not the operator transcript.
use super::*;

fn batch(count: usize) -> (u16, Value) {
    let ids: Vec<_> = (0..count).map(|n| format!("file-{n}")).collect();
    calls(
        &ids.iter()
            .map(|id| (id.as_str(), "file.read", json!({"path":id})))
            .collect::<Vec<_>>(),
    )
}

fn seed_batch(f: &Fixture, count: usize) {
    for i in 0..count {
        let path = format!("file-{i}");
        std::fs::write(
            f.workspace.join(&path),
            format!("{}middle-{i}{}", "a".repeat(9000), "b".repeat(9000)),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn soft_pressure_delivers_the_whole_new_batch_and_compacts_older_results() {
    let f = fixture(
        vec![
            calls(&[("before", "file.read", json!({"path":"old"}))]),
            text("first"),
            batch(10),
            text("done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            compaction: crate::compaction::CompactionSettings {
                soft_trigger_pct: Some(25),
                l2_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    seed_batch(&f, 10);
    std::fs::write(f.workspace.join("old"), "old".repeat(6000)).unwrap();
    for _ in 0..2 {
        submit(&f).await;
        done(&f).await;
    }
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let messages = requests[3]["messages"].as_array().unwrap();
        let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(results.len(), 11);
        assert!(
            results[0]["content"]
                .as_str()
                .unwrap()
                .starts_with(crate::compaction::TRUNCATION_PREFIX)
        );
        for (index, message) in results[1..].iter().enumerate() {
            assert!(
                message["content"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("middle-{index}"))
            );
        }
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn two_batches_fit_by_compacting_only_the_first_without_a_summary_roundtrip() {
    let f = fixture(
        vec![batch(10), batch(6), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(75_000),
            compaction: crate::compaction::CompactionSettings {
                l1_preview_bytes: 2048,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    seed_batch(&f, 10);
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let pages = |index: usize| {
            requests[index]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "tool")
                .map(|m| m["content"].as_str().unwrap().contains("middle-"))
                .collect::<Vec<_>>()
        };
        assert_eq!(pages(1), vec![true; 10]);
        assert_eq!(pages(2), [vec![false; 10], vec![true; 6]].concat());
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn large_tool_group_does_not_summarize_its_own_prompt_before_delivery() {
    let f = fixture(
        vec![batch(63), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(50_000),
            compaction: crate::compaction::CompactionSettings {
                soft_trigger_pct: Some(25),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for n in 0..63 {
        std::fs::write(f.workspace.join(format!("file-{n}")), "short evidence").unwrap();
    }
    let prompt = "review the selected files ".repeat(560);
    f.runtime
        .submit(f.session, Uuid::new_v4(), prompt.clone())
        .await
        .unwrap();
    // A follow-up may already be queued when the owner starts. Both messages
    // prompted this tool group and must survive its first delivery together.
    f.runtime
        .submit(f.session, Uuid::new_v4(), "Include all files.".into())
        .await
        .unwrap();
    f.runtime.activate();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap();
    let main: Vec<_> = requests.iter().map(|r| r["tools"].is_array()).collect();
    assert_eq!(main, [true, true]);
    for request in requests.iter() {
        let inputs: Vec<_> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert!(inputs.iter().any(|s| s.contains(&prompt)));
        assert!(inputs.iter().any(|s| s.contains("Include all files.")));
    }
    let messages = requests[1]["messages"].as_array().unwrap();
    assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 63);
}

#[tokio::test]
async fn overflow_retry_keeps_all_queued_inputs_until_the_first_tool_delivery() {
    let mut read = batch(4);
    read.1["__mock_usage"] =
        json!({"prompt_tokens":60_000, "completion_tokens":10, "total_tokens":60_010});
    let f = fixture(
        vec![
            l2_fallback::structured_overflow_400(),
            l2_reply("older history"),
            read,
            text("done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                soft_trigger_pct: Some(25),
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("old ".repeat(5000)),
        )
        .await
        .unwrap();
    seed_batch(&f, 4);
    let prompts = [
        "review selected files ".repeat(480),
        "check tests ".repeat(200),
    ];
    for prompt in &prompts {
        f.runtime
            .submit(f.session, Uuid::new_v4(), prompt.clone())
            .await
            .unwrap();
    }
    f.runtime.activate();
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        let main: Vec<_> = requests.iter().map(|r| r["tools"].is_array()).collect();
        assert_eq!(main, [true, false, true, true]);
        let delivered = requests[3]["messages"].to_string();
        assert!(delivered.contains("middle-3"));
        for prompt in prompts {
            assert!(delivered.contains(&prompt));
        }
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn oversized_batch_needs_only_one_summary_of_older_history() {
    let f = fixture(
        vec![
            calls(&[("small", "file.list", json!({"path":"."}))]),
            batch(10),
            l2_reply("old"),
            text("done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(45_000),
            ..Default::default()
        },
    )
    .await;
    seed_batch(&f, 10);
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("z".repeat(68_000)),
        )
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        let main: Vec<_> = requests.iter().map(|r| r["tools"].is_array()).collect();
        assert_eq!(main, [true, true, false, true]);
        assert_eq!(
            requests[3]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "tool")
                .count(),
            10
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn successful_summary_is_not_requested_twice_when_pageable_results_still_do_not_fit() {
    for reject_full in [false, true] {
        retry_with_pageable_results(reject_full).await;
    }
}

async fn retry_with_pageable_results(reject_full: bool) {
    let summary = text(
        &json!({
            "goal":"keep current task", "constraints":vec!["x".repeat(960); 10],
            "completed":[], "open":[], "risks":[], "next":[]
        })
        .to_string(),
    );
    let mut replies = vec![
        calls(&[("small", "file.list", json!({"path":"."}))]),
        batch(2),
    ];
    if reject_full {
        replies.push(super::l2_fallback::structured_overflow_400());
    }
    replies.extend([summary, text("done")]);
    let (f, ()) = fixture_profile_seeded_with_output(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(30_000),
            model_retry_limit: 1,
            compaction: crate::compaction::CompactionSettings {
                soft_trigger_pct: Some(72),
                l1_preview_bytes: 17_000,
                l1_min_result_bytes: 17_000,
                ..Default::default()
            },
            ..Default::default()
        },
        Profile::OpenAi,
        4096,
        None,
        |_| (),
    )
    .await;
    for i in 0..2 {
        std::fs::write(f.workspace.join(format!("file-{i}")), "a".repeat(32_500)).unwrap();
    }
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("z".repeat(47_000)),
        )
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        let main: Vec<_> = requests.iter().map(|r| r["tools"].is_array()).collect();
        if reject_full {
            assert_eq!(main, [true, true, false, false, true]);
            assert_ne!(requests[2], requests[3]);
        } else {
            assert_eq!(main, [true, true, false, true]);
        }
        assert!(
            requests.last().unwrap()["messages"]
                .to_string()
                .contains("context_event_get")
        );
    }
    let history = events(&f).await;
    let applied: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "context.summary" && e.payload["status"] == "ok")
        .collect();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].payload["reused"], false);
    assert_eq!(applied[0].payload["excerpted"] == true, reject_full);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn single_file_larger_than_send_limit_keeps_the_pair_and_a_readable_marker() {
    let f = fixture(
        vec![batch(1), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(20_000),
            compaction: crate::compaction::CompactionSettings {
                l2_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join("file-0"), "a".repeat(61_000)).unwrap();
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let messages = requests[1]["messages"].as_array().unwrap();
        let result = messages.last().unwrap();
        assert_eq!(result["role"], "tool");
        assert_eq!(
            result["tool_call_id"],
            messages[messages.len() - 2]["tool_calls"][0]["id"]
        );
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .contains("context_event_get")
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn over_limit_batch_can_still_compact_and_advertises_direct_reads() {
    let f = fixture(
        vec![batch(10), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(45_000),
            compaction: crate::compaction::CompactionSettings {
                l2_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    seed_batch(&f, 10);
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let messages = requests[1]["messages"].as_array().unwrap();
        assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 10);
        assert!(
            messages.iter().any(|m| m["content"]
                .as_str()
                .is_some_and(|s| s.starts_with(crate::compaction::TRUNCATION_PREFIX)
                    && s.contains("context_event_get")
                    && s.contains("call_id=")))
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn model_job_pages_preserve_raw_evidence_and_replay_after_reopen() {
    let id = Uuid::new_v4();
    let mut f = fixture(
        vec![
            calls(&[("first", "job.read", json!({"job_id":id,"limit":32}))]),
            calls(&[("end", "job.read", json!({"job_id":id,"after_seq":9}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    f.runtime.install_jobs(jobs.clone());
    let session = f.session;
    f.runtime
        .db(move |store| {
            let request = json!({"name":"job.start","args":["private-fixture-command"]});
            store.create_background_job(id, session, request)?;
            store.mark_background_running(id)?;
            for n in 0..9 {
                let data = format!("{n:04}{}", "a".repeat(8188));
                store.append_background_output(id, "stdout", n * 8192, data.as_bytes())?;
            }
            let result = json!({
                "business_success": false,
                "scripts": [{"exit_code":7, "reaped":true, "stdout":{"preview":"old-preview"}}]
            });
            store.finish_background_job_inner(
                id,
                "completed",
                "confirmed",
                Some("nonzero_exit"),
                result,
                false,
                false,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    let (first, last) = {
        let requests = f.mock.requests.lock().unwrap();
        let messages = requests.last().unwrap()["messages"].as_array().unwrap();
        let content = |call: &str| {
            let raw = messages.iter().find(|m| m["tool_call_id"] == call).unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(
                !raw.contains("private-fixture-command")
                    && !raw.contains("data_base64")
                    && !raw.contains("old-preview")
            );
            serde_json::from_str::<Value>(raw).unwrap()
        };
        (content("first"), content("end"))
    };
    assert_eq!(
        first["result"]["output"]["chunks"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    assert_eq!(first["result"]["output"]["next_seq"], 9);
    assert_eq!(last["result"]["output"]["chunks"], json!([]));
    assert_eq!(last["result"]["business_success"], false);
    assert_eq!(
        last["result"]["job"]["result"]["scripts"][0]["exit_code"],
        7
    );
    assert!(jobs.drain(Duration::from_secs(3)).await);
    drop(jobs);
    let temp = std::mem::replace(&mut f._temp, tempfile::tempdir().unwrap());
    let workspace = f.workspace.clone();
    drop(f);
    let store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let read = |reference: &AssetRef| store.read_asset(reference);
    let history = store.events(session, 0, 1000).unwrap();
    let original = history.iter().find(|e| e.kind == "tool.result").unwrap();
    assert!(original.payload["model_content_asset"].is_object());
    let raw = message_from(&store, original).unwrap();
    let text = raw["content"].as_str().unwrap();
    assert!(
        text.contains("private-fixture-command")
            && text.contains("data_base64")
            && text.contains("old-preview")
    );
    assert_eq!(
        crate::projection::replay_events(session, &history, &read).unwrap()["replayable"],
        true
    );
}
