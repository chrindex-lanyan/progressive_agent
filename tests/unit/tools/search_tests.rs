use super::*;

fn write_text(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn result_names(outcome: &ToolOutcome, key: &str) -> Vec<String> {
    outcome.result[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value["path"].as_str().unwrap().to_owned())
        .collect()
}

fn fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn glob_is_recursive_typed_ordered_and_paginated() {
    let (d, host) = fixture();
    write_text(d.path(), "top.rs", "root");
    write_text(d.path(), "src/a.rs", "a");
    write_text(d.path(), "src/nested/b.rs", "b");
    write_text(d.path(), "src/note.txt", "n");
    write_text(d.path(), ".hidden.rs", "hidden");

    let all = execute(&host, "file.glob", json!({"pattern":"**/*.rs"})).await;
    assert_eq!(all.status, "completed");
    assert_eq!(all.effect, "none");
    assert_eq!(
        result_names(&all, "entries"),
        vec!["src/a.rs", "src/nested/b.rs", "top.rs"]
    );
    assert_eq!(all.result["ordering"], "path");
    assert_eq!(all.result["snapshot"], false);
    assert_eq!(all.result["truncated"], false);
    assert_eq!(all.result["kind"], "file");

    let root_only = execute(&host, "file.glob", json!({"pattern":"*.rs"})).await;
    assert_eq!(result_names(&root_only, "entries"), vec!["top.rs"]);
    let one_level = execute(&host, "file.glob", json!({"pattern":"src/*.rs"})).await;
    assert_eq!(result_names(&one_level, "entries"), vec!["src/a.rs"]);
    let single = execute(&host, "file.glob", json!({"pattern":"src/?.rs"})).await;
    assert_eq!(result_names(&single, "entries"), vec!["src/a.rs"]);
    let none = execute(&host, "file.glob", json!({"pattern":"**/*.xyz"})).await;
    assert_eq!(none.status, "completed");
    assert!(none.result["entries"].as_array().unwrap().is_empty());
    assert_eq!(none.result["has_more"], false);
    assert_eq!(none.result["truncated"], false);

    let directories = execute(
        &host,
        "file.glob",
        json!({"pattern":"**","kind":"directory"}),
    )
    .await;
    assert_eq!(
        result_names(&directories, "entries"),
        vec!["src", "src/nested"]
    );

    let first = execute(&host, "file.glob", json!({"pattern":"**/*.rs","limit":1})).await;
    assert_eq!(result_names(&first, "entries"), vec!["src/a.rs"]);
    assert_eq!(first.result["has_more"], true);
    assert_eq!(first.result["next_offset"], 1);
    let second = execute(
        &host,
        "file.glob",
        json!({"pattern":"**/*.rs","offset":1,"limit":1}),
    )
    .await;
    assert_eq!(result_names(&second, "entries"), vec!["src/nested/b.rs"]);
    assert_eq!(second.result["next_offset"], 2);
    let last = execute(
        &host,
        "file.glob",
        json!({"pattern":"**/*.rs","offset":2,"limit":1}),
    )
    .await;
    assert_eq!(result_names(&last, "entries"), vec!["top.rs"]);
    assert_eq!(last.result["has_more"], false);
    assert_eq!(last.result["next_offset"], Value::Null);
    for name in result_names(&all, "entries") {
        assert!(!name.starts_with('/'), "absolute result path leaked");
    }
}

#[tokio::test]
async fn search_reports_lines_bytes_context_and_unicode_crlf() {
    let (d, host) = fixture();
    write_text(
        d.path(),
        "src/a.rs",
        "alpha\r\nneedle first\r\nneedle second\r\ncafé needle\r\n",
    );

    let first = execute(
        &host,
        "file.search",
        json!({"query":"needle","glob":"**/*.rs","context_lines":1,"limit":1}),
    )
    .await;
    assert_eq!(first.status, "completed");
    assert_eq!(first.result["snapshot"], false);
    let matches = first.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], "src/a.rs");
    assert_eq!(matches[0]["line"], 2);
    assert_eq!(matches[0]["byte_offset"], 7);
    assert_eq!(matches[0]["byte_length"], 6);
    assert_eq!(matches[0]["text"], "needle first");
    assert!(!matches[0]["text"].as_str().unwrap().contains('\r'));
    assert_eq!(matches[0]["before"][0]["line"], 1);
    assert_eq!(matches[0]["before"][0]["text"], "alpha");
    assert_eq!(
        matches[0]["before"][0].as_object().unwrap().len(),
        3,
        "context entries are line/text/text_truncated"
    );
    assert_eq!(matches[0]["before"][0]["text_truncated"], false);
    assert_eq!(matches[0]["after"][0]["line"], 3);
    assert_eq!(matches[0]["after"][0]["text"], "needle second");
    assert_eq!(matches[0]["after"][0]["text_truncated"], false);
    assert_eq!(first.result["has_more"], true);
    assert_eq!(first.result["next_offset"], 1);

    let second = execute(
        &host,
        "file.search",
        json!({"query":"needle","glob":"**/*.rs","context_lines":1,"offset":1,"limit":1}),
    )
    .await;
    let matches = second.result["matches"].as_array().unwrap();
    assert_eq!(matches[0]["line"], 3);
    assert_eq!(matches[0]["byte_offset"], 21);
    assert_eq!(matches[0]["after"][0]["text"], "café needle");
    assert_eq!(second.result["has_more"], true);

    let last = execute(
        &host,
        "file.search",
        json!({"query":"needle","glob":"**/*.rs","offset":2,"limit":1}),
    )
    .await;
    let matches = last.result["matches"].as_array().unwrap();
    assert_eq!(matches[0]["line"], 4);
    assert_eq!(matches[0]["byte_offset"], 42);
    assert_eq!(last.result["has_more"], false);
    assert_eq!(last.result["next_offset"], Value::Null);

    let unicode = execute(&host, "file.search", json!({"query":"café"})).await;
    let matches = unicode.result["matches"].as_array().unwrap();
    assert_eq!(matches[0]["line"], 4);
    assert_eq!(matches[0]["byte_offset"], 36);
    assert_eq!(matches[0]["byte_length"], 5);

    let case_sensitive = execute(&host, "file.search", json!({"query":"Needle"})).await;
    assert_eq!(case_sensitive.status, "completed");
    assert!(
        case_sensitive.result["matches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(case_sensitive.result["has_more"], false);

    let missing = execute(
        &host,
        "file.search",
        json!({"query":"absent","context_lines":0}),
    )
    .await;
    assert_eq!(missing.status, "completed");
    assert!(missing.result["matches"].as_array().unwrap().is_empty());
    assert_eq!(missing.result["truncated"], false);
}

#[tokio::test]
async fn search_omits_hidden_sensitive_protected_links_hardlinks_and_special_files() {
    let (d, mut host) = fixture();
    let outside = tempfile::tempdir().unwrap();
    write_text(outside.path(), "secret.txt", "needle outside");
    write_text(d.path(), "normal.txt", "needle\n");
    write_text(d.path(), ".env", "needle FAKE\n");
    write_text(d.path(), ".hidden/visible.txt", "needle hidden directory\n");
    write_text(d.path(), "src/.hidden.rs", "needle hidden\n");
    write_text(d.path(), "src/secret.key", "needle key\n");
    write_text(d.path(), ".git/hooks/x.rs", "needle git\n");
    write_text(d.path(), "protected/match.txt", "needle protected\n");
    write_text(d.path(), "src/hard.txt", "needle hard\n");
    fs::hard_link(
        d.path().join("src/hard.txt"),
        d.path().join("hard-alias.txt"),
    )
    .unwrap();
    fs::write(d.path().join("binary"), [255u8, 254, 0, 159]).unwrap();
    fifo(&d.path().join("pipe"));
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        d.path().join("outside.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), d.path().join("outside-dir")).unwrap();
    host.protect(&d.path().join("protected")).unwrap();

    let glob = execute(&host, "file.glob", json!({"pattern":"**/*"})).await;
    assert_eq!(glob.status, "completed");
    let names = result_names(&glob, "entries");
    assert_eq!(names, vec!["binary", "normal.txt"]);
    for forbidden in [
        ".env",
        ".hidden.rs",
        "secret.key",
        "x.rs",
        "match.txt",
        "hard-alias.txt",
        "pipe",
        "outside.txt",
        "outside-dir/secret.txt",
    ] {
        assert!(
            !names.iter().any(|name| name == forbidden),
            "forbidden path leaked: {forbidden}"
        );
    }
    let payload = serde_json::to_string(&glob.result).unwrap();
    assert!(!payload.contains("FAKE"));
    assert!(!payload.contains("needle"));
    assert!(!payload.contains("outside"));

    let search = execute(&host, "file.search", json!({"query":"needle"})).await;
    assert_eq!(search.status, "completed");
    let matches = search.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], "normal.txt");
    let payload = serde_json::to_string(&search.result).unwrap();
    for forbidden in [
        "FAKE",
        "hidden",
        "protected",
        "outside",
        "secret",
        ".env",
        ".git",
    ] {
        assert!(
            !payload.contains(forbidden),
            "forbidden content/path leaked: {forbidden}"
        );
    }

    for (name, args) in [
        ("file.glob", json!({"pattern":"**/*","path":"protected"})),
        ("file.search", json!({"query":"needle","path":"protected"})),
        ("file.glob", json!({"pattern":"**/*","path":".hidden"})),
        ("file.search", json!({"query":"needle","path":".hidden"})),
    ] {
        assert!(host.prepare(Uuid::new_v4(), name, args).is_err());
    }
    for (name, args) in [
        ("file.glob", json!({"pattern":"**/*","path":".hidden"})),
        ("file.search", json!({"query":"needle","path":".hidden"})),
    ] {
        assert_eq!(
            host.prepare(Uuid::new_v4(), name, args).unwrap_err().code,
            "sensitive_path_denied"
        );
    }
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle","path":".env"})
        )
        .is_err()
    );
    assert_eq!(
        host.prepare(Uuid::new_v4(), "file.glob", json!({"pattern":"../*"}))
            .unwrap_err()
            .code,
        "invalid_glob"
    );
    assert_eq!(
        host.prepare(Uuid::new_v4(), "file.glob", json!({"pattern":"/etc/*"}))
            .unwrap_err()
            .code,
        "invalid_glob"
    );
    assert_eq!(
        host.prepare(Uuid::new_v4(), "file.glob", json!({"pattern":"a**b"}))
            .unwrap_err()
            .code,
        "invalid_glob"
    );
}

#[tokio::test]
async fn glob_and_search_cancel_before_any_enumeration_or_content() {
    let (d, host) = fixture();
    write_text(d.path(), "src/a.rs", "needle\n");
    for (name, args) in [
        ("file.glob", json!({"pattern":"**/*"})),
        ("file.search", json!({"query":"needle"})),
    ] {
        let counter = Arc::new(AtomicUsize::new(0));
        let prepared = host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
        let outcome = host
            .execute(prepared, CancellationToken::new(), counted(&counter, true))
            .await;
        assert_eq!(outcome.result["code"], "admission_rejected");
        assert_eq!(outcome.effect, "none");
        assert_eq!(host.list_read_count(), 0);
        assert_eq!(host.content_read_count(), 0);

        let prepared = host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
        let token = CancellationToken::new();
        token.cancel();
        let outcome = host
            .execute(prepared, token, counted(&counter, false))
            .await;
        assert_eq!(outcome.status, "cancelled");
        assert_eq!(outcome.effect, "none");
        assert_eq!(host.list_read_count(), 0);
        assert_eq!(host.content_read_count(), 0);
    }
}

#[tokio::test]
async fn cancellation_after_admission_stops_glob_and_search_without_effect() {
    let (d, host) = fixture();
    write_text(d.path(), "src/a.rs", "needle\n");
    for (name, args) in [
        ("file.glob", json!({"pattern":"**/*"})),
        ("file.search", json!({"query":"needle"})),
    ] {
        let token = CancellationToken::new();
        let cancelled = token.clone();
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let outcome = host
            .execute(
                prepared,
                token,
                Box::new(move || {
                    cancelled.cancel();
                    Ok(())
                }),
            )
            .await;
        assert_eq!(outcome.status, "cancelled");
        assert_eq!(outcome.effect, "none");
    }
}

#[tokio::test]
async fn search_read_rejects_a_file_replaced_after_enumeration() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let target = d.path().join("doc.txt");
    let replacement = d.path().join("doc.swap");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        fs::write(&replacement, "needle-new").unwrap();
        fs::rename(&replacement, &target).unwrap();
    });
    host.set_search_interleave_hook(hook);
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(outcome.effect, "none");
    assert_eq!(host.content_read_count(), 0);
    let payload = serde_json::to_string(&outcome.result).unwrap();
    assert!(!payload.contains("needle-old"));
    assert!(!payload.contains("needle-new"));
    assert_eq!(
        fs::read_to_string(d.path().join("doc.txt")).unwrap(),
        "needle-new"
    );
}

#[tokio::test]
async fn search_without_a_replacement_reads_the_enumerated_file() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    host.set_search_interleave_hook(hook);
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.effect, "none");
    let matches = outcome.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], "doc.txt");
    assert_eq!(matches[0]["text"], "needle-old");
}

#[test]
fn schemas_and_help_publish_exactly_fourteen_tools_and_validate_ranges() {
    let (_d, host) = fixture();
    let definitions = host.definitions();
    assert_eq!(definitions.len(), 11);
    let names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "get_system_time",
            "file.read",
            "file.write",
            "file.list",
            "file.glob",
            "file.search",
            "file.edit",
            "command.execute",
            "job.start",
            "job.read",
            "help"
        ]
    );
    let help = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "help")
        .unwrap();
    assert_eq!(
        help["function"]["parameters"]["properties"]["names"]["maxItems"],
        11
    );
    let mut invalid = Vec::new();
    for (name, args) in [
        ("file.glob", json!({"pattern":""})),
        ("file.glob", json!({"pattern":"**","limit":0})),
        ("file.glob", json!({"pattern":"**","limit":257})),
        ("file.glob", json!({"pattern":"**","offset":10001})),
        ("file.glob", json!({"pattern":"**","kind":"other"})),
        ("file.glob", json!({"pattern":"**","extra":true})),
        ("file.search", json!({"query":""})),
        ("file.search", json!({"query":"a\nb"})),
        ("file.search", json!({"query":"a\rb"})),
        ("file.search", json!({"query":"a\0b"})),
        ("file.search", json!({"query":"x","context_lines":4})),
        ("file.search", json!({"query":"x","limit":101})),
        ("file.search", json!({"query":"x","glob":"a**b"})),
    ] {
        invalid.push(host.prepare(Uuid::new_v4(), name, args));
    }
    for prepared in invalid {
        assert!(prepared.is_err());
    }
    assert_eq!(host.list_read_count(), 0);
    assert_eq!(host.content_read_count(), 0);
}

#[tokio::test]
async fn bounded_pagination_and_output_truncation_are_explicit() {
    let (d, host) = fixture();
    let mut body = String::new();
    for _ in 0..101 {
        body.push_str("needle\n");
    }
    write_text(d.path(), "matches.txt", &body);
    let first = execute(
        &host,
        "file.search",
        json!({"query":"needle","limit":100,"context_lines":0}),
    )
    .await;
    assert_eq!(first.result["matches"].as_array().unwrap().len(), 100);
    assert_eq!(first.result["has_more"], true);
    assert_eq!(first.result["next_offset"], 100);
    let second = execute(
        &host,
        "file.search",
        json!({"query":"needle","offset":100,"limit":100,"context_lines":0}),
    )
    .await;
    assert_eq!(second.result["matches"].as_array().unwrap().len(), 1);
    assert_eq!(second.result["has_more"], false);
    assert_eq!(second.result["next_offset"], Value::Null);

    let files = tempfile::tempdir().unwrap();
    for index in 0..300 {
        write_text(files.path(), &format!("f{index:03}.txt"), "x");
    }
    let glob_host = ToolHost::new(files.path(), settings()).unwrap();
    let first = execute(
        &glob_host,
        "file.glob",
        json!({"pattern":"*.txt","limit":256}),
    )
    .await;
    assert_eq!(first.result["entries"].as_array().unwrap().len(), 256);
    assert_eq!(first.result["has_more"], true);
    assert_eq!(first.result["next_offset"], 256);
    let rest = execute(
        &glob_host,
        "file.glob",
        json!({"pattern":"*.txt","offset":256,"limit":256}),
    )
    .await;
    assert_eq!(rest.result["entries"].as_array().unwrap().len(), 44);
    assert_eq!(rest.result["has_more"], false);

    let tiny = tempfile::tempdir().unwrap();
    for index in 0..30 {
        write_text(
            tiny.path(),
            &format!("{index:02}-{}.txt", "x".repeat(80)),
            "x",
        );
    }
    let mut tight = settings();
    tight.max_output_bytes = 512;
    tight.preview_bytes = 1;
    let tight_host = ToolHost::new(tiny.path(), tight).unwrap();
    let trimmed = execute(
        &tight_host,
        "file.glob",
        json!({"pattern":"*.txt","limit":30}),
    )
    .await;
    assert_eq!(trimmed.status, "completed");
    assert_eq!(trimmed.result["truncated"], true);
    let first_len = trimmed.result["entries"].as_array().unwrap().len();
    assert!(first_len > 0 && first_len < 30);
    assert_eq!(trimmed.result["has_more"], true);
    assert_eq!(trimmed.result["next_offset"], first_len);
    let mut seen = result_names(&trimmed, "entries");
    let mut offset = trimmed.result["next_offset"].as_u64().unwrap() as usize;
    loop {
        let page = execute(
            &tight_host,
            "file.glob",
            json!({"pattern":"*.txt","offset":offset,"limit":30}),
        )
        .await;
        assert_eq!(page.status, "completed");
        let names = result_names(&page, "entries");
        assert!(!names.is_empty());
        seen.extend(names);
        if page.result["has_more"] == false {
            assert_eq!(page.result["next_offset"], Value::Null);
            break;
        }
        let next = page.result["next_offset"].as_u64().unwrap() as usize;
        assert!(next > offset, "output-cap pagination must advance");
        offset = next;
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen.len(),
        30,
        "output-cap pages lost or duplicated entries"
    );

    let search_dir = tempfile::tempdir().unwrap();
    let body = (0..20)
        .map(|index| format!("{index:02} needle {}\n", "x".repeat(80)))
        .collect::<String>();
    write_text(search_dir.path(), "cap.txt", &body);
    let mut search_settings = settings();
    search_settings.max_output_bytes = 1024;
    search_settings.preview_bytes = 1;
    let search_host = ToolHost::new(search_dir.path(), search_settings).unwrap();
    let first = execute(
        &search_host,
        "file.search",
        json!({"query":"needle","context_lines":1,"limit":20}),
    )
    .await;
    assert_eq!(first.status, "completed");
    assert_eq!(first.result["truncated"], true);
    assert_eq!(first.result["has_more"], true);
    let first_len = first.result["matches"].as_array().unwrap().len();
    assert!(first_len > 0 && first_len < 20);
    assert_eq!(first.result["next_offset"], first_len);
    let mut lines = first.result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    let mut offset = first.result["next_offset"].as_u64().unwrap() as usize;
    loop {
        let page = execute(
            &search_host,
            "file.search",
            json!({"query":"needle","context_lines":1,"offset":offset,"limit":20}),
        )
        .await;
        assert_eq!(page.status, "completed");
        let matches = page.result["matches"].as_array().unwrap();
        assert!(!matches.is_empty());
        lines.extend(matches.iter().map(|item| item["line"].as_u64().unwrap()));
        if page.result["has_more"] == false {
            assert_eq!(page.result["next_offset"], Value::Null);
            break;
        }
        let next = page.result["next_offset"].as_u64().unwrap() as usize;
        assert!(next > offset, "search output-cap pagination must advance");
        offset = next;
    }
    lines.sort_unstable();
    lines.dedup();
    assert_eq!(lines, (1..=20).collect::<Vec<_>>());
}

#[tokio::test]
async fn search_rejects_same_inode_same_size_edit_with_changed_stamp_after_enumeration() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let target = d.path().join("doc.txt");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        fs::write(&target, "needle-new").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&target).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(2))
            .unwrap();
    });
    host.set_search_interleave_hook(hook);
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(outcome.effect, "none");
    assert_eq!(host.content_read_count(), 0);
    let payload = serde_json::to_string(&outcome.result).unwrap();
    assert!(!payload.contains("needle-old"));
    assert!(!payload.contains("needle-new"));
}

#[tokio::test]
async fn search_rejects_post_stamp_mutations() {
    for mutation in [
        "delete",
        "directory",
        "fifo",
        "symlink",
        "hardlink",
        "chmod",
    ] {
        let (d, mut host) = fixture();
        write_text(d.path(), "doc.txt", "needle-old");
        write_text(d.path(), "source.txt", "needle-new");
        let target = d.path().join("doc.txt");
        let source = d.path().join("source.txt");
        let hook_mutation = mutation.to_owned();
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || match hook_mutation.as_str() {
            "delete" => fs::remove_file(&target).unwrap(),
            "directory" => {
                fs::remove_file(&target).unwrap();
                fs::create_dir(&target).unwrap();
            }
            "fifo" => {
                fs::remove_file(&target).unwrap();
                fifo(&target);
            }
            "symlink" => {
                fs::remove_file(&target).unwrap();
                std::os::unix::fs::symlink(&source, &target).unwrap();
            }
            "hardlink" => {
                fs::remove_file(&target).unwrap();
                fs::hard_link(&source, &target).unwrap();
            }
            "chmod" => {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
            }
            other => panic!("unknown mutation {other}"),
        });
        host.set_search_interleave_hook(hook);
        let outcome = execute(
            &host,
            "file.search",
            json!({"query":"needle","context_lines":0}),
        )
        .await;
        assert_eq!(outcome.status, "failed", "mutation {mutation}");
        assert_eq!(outcome.result["code"], "conflict", "mutation {mutation}");
        assert_eq!(outcome.effect, "none");
        assert_eq!(host.content_read_count(), 0);
        let payload = serde_json::to_string(&outcome.result).unwrap();
        assert!(!payload.contains("needle-old"));
        assert!(!payload.contains("needle-new"));
    }
}

#[tokio::test]
async fn search_cancellation_after_stamp_precedes_file_reopen() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let token = CancellationToken::new();
    let cancelled = token.clone();
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || cancelled.cancel());
    host.set_search_interleave_hook(hook);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle","context_lines":0}),
        )
        .unwrap();
    let outcome = host.execute(prepared, token, Box::new(|| Ok(()))).await;
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "none");
    assert!(
        host.list_read_count() > 0,
        "the forced hook follows the walk"
    );
    assert_eq!(host.content_read_count(), 0);
}

#[tokio::test]
async fn search_rejects_post_stamp_growth_beyond_the_file_limit() {
    let d = tempfile::tempdir().unwrap();
    write_text(d.path(), "doc.txt", "needle-old");
    let mut tool_settings = settings();
    tool_settings.max_file_bytes = 16;
    tool_settings.preview_bytes = 1;
    let mut host = ToolHost::new(d.path(), tool_settings).unwrap();
    let target = d.path().join("doc.txt");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        fs::write(&target, "needle-new-exceeds-limit").unwrap();
    });
    host.set_search_interleave_hook(hook);
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(outcome.effect, "none");
    assert_eq!(host.content_read_count(), 0);
}

#[tokio::test]
async fn search_deadline_after_stamp_precedes_file_reopen() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        std::thread::sleep(Duration::from_millis(50));
    });
    host.set_search_interleave_hook(hook);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle","context_lines":0}),
        )
        .unwrap();
    let outcome = host
        .execute_with_deadline(
            prepared,
            CancellationToken::new(),
            Box::new(|| Ok(())),
            std::time::Instant::now() + Duration::from_millis(10),
        )
        .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.effect, "none");
    assert_eq!(host.content_read_count(), 0);
}

#[tokio::test]
async fn search_deadline_during_snapshot_read_is_timeout_without_result_content() {
    let (d, mut host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        std::thread::sleep(Duration::from_millis(50));
    });
    host.set_search_snapshot_hook(hook);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle","context_lines":0}),
        )
        .unwrap();
    let outcome = host
        .execute_with_deadline(
            prepared,
            CancellationToken::new(),
            Box::new(|| Ok(())),
            std::time::Instant::now() + Duration::from_millis(10),
        )
        .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.effect, "none");
    assert_eq!(
        host.content_read_count(),
        1,
        "the deadline fires after the first content chunk"
    );
    let payload = serde_json::to_string(&outcome.result).unwrap();
    assert!(!payload.contains("needle-old"));
    assert!(outcome.result.get("matches").is_none());
}

#[tokio::test]
async fn expired_deadline_stops_glob_and_search_before_enumeration() {
    let (d, host) = fixture();
    write_text(d.path(), "doc.txt", "needle-old");
    for (name, args) in [
        ("file.glob", json!({"pattern":"**/*"})),
        ("file.search", json!({"query":"needle"})),
    ] {
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let outcome = host
            .execute_with_deadline(
                prepared,
                CancellationToken::new(),
                Box::new(|| Ok(())),
                std::time::Instant::now() - Duration::from_secs(1),
            )
            .await;
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.result["code"], "timeout");
        assert_eq!(outcome.effect, "none");
        assert_eq!(host.list_read_count(), 0);
        assert_eq!(host.content_read_count(), 0);
    }
}

#[tokio::test]
async fn search_defines_text_cr_only_first_match_and_line_truncation() {
    let (d, host) = fixture();
    write_text(
        d.path(),
        "valid.bin",
        "validneedle
",
    );
    write_text(
        d.path(),
        "nul.bin",
        "needle hidden
",
    );
    write_text(
        d.path(),
        "cr.txt",
        &format!("first{}needle second{}", char::from(13), char::from(13)),
    );
    write_text(
        d.path(),
        "repeated.txt",
        "needle then needle
",
    );
    write_text(d.path(), "long.txt", &format!("{}needle", "x".repeat(1100)));
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.result["snapshot"], false);
    let matches = outcome.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 4, "NUL-containing input is omitted");
    assert_eq!(matches[0]["path"], "cr.txt");
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["byte_offset"], 6);
    assert_eq!(
        matches[0]["text"],
        format!("first{}needle second", char::from(13))
    );
    assert_eq!(matches[1]["path"], "long.txt");
    assert_eq!(matches[1]["byte_offset"], 1100);
    assert_eq!(matches[1]["text_truncated"], true);
    assert_eq!(matches[1]["text"].as_str().unwrap().len(), 1024);
    assert_eq!(matches[2]["path"], "repeated.txt");
    assert_eq!(matches[2]["byte_offset"], 0);
    assert_eq!(matches[3]["path"], "valid.bin");
    assert_eq!(matches[3]["text"], "validneedle");
}

#[tokio::test]
async fn search_match_cap_is_explicitly_conservative() {
    let (d, host) = fixture();
    write_text(
        d.path(),
        "many.txt",
        &"needle
"
        .repeat(10_000),
    );
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","offset":9999,"limit":100,"context_lines":0}),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    let matches = outcome.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["line"], 10_000);
    assert_eq!(outcome.result["truncated"], true);
    assert_eq!(outcome.result["has_more"], false);
    assert_eq!(outcome.result["next_offset"], Value::Null);
}

#[tokio::test]
async fn search_marks_truncated_before_and_after_context() {
    let (d, host) = fixture();
    write_text(
        d.path(),
        "context.txt",
        &format!("{}\nneedle\n{}\n", "x".repeat(1100), "y".repeat(1100)),
    );
    let outcome = execute(
        &host,
        "file.search",
        json!({"query":"needle","context_lines":1}),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    let matches = outcome.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["text_truncated"], false);
    assert_eq!(
        matches[0]["before"][0]["text"].as_str().unwrap().len(),
        1024
    );
    assert_eq!(matches[0]["before"][0]["text_truncated"], true);
    assert_eq!(matches[0]["after"][0]["text"].as_str().unwrap().len(), 1024);
    assert_eq!(matches[0]["after"][0]["text_truncated"], true);
}

#[tokio::test]
async fn search_case_mode_and_exclude_globs_are_bounded_and_explicit() {
    let (d, host) = fixture();
    write_text(d.path(), "src/keep.txt", "Café\ncafé\nCAFÉ\nneedle\n");
    write_text(d.path(), "src/other.txt", "needle\n");
    write_text(d.path(), "target/skip.txt", "needle\n");

    let sensitive = execute(&host, "file.search", json!({"query":"CAFÉ"})).await;
    assert_eq!(sensitive.status, "completed");
    assert_eq!(sensitive.result["matches"].as_array().unwrap().len(), 1);

    let insensitive = execute(
        &host,
        "file.search",
        json!({"query":"CAFÉ","case_mode":"insensitive"}),
    )
    .await;
    assert_eq!(insensitive.status, "completed");
    let matches = insensitive.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 3);
    assert_eq!(matches[0]["byte_length"], 5);
    assert_eq!(matches[0]["byte_offset"], 0);

    let excluded = execute(
        &host,
        "file.search",
        json!({"query":"needle","exclude_globs":["target/**"]}),
    )
    .await;
    assert_eq!(excluded.status, "completed");
    assert_eq!(
        result_names(&excluded, "matches"),
        vec!["src/keep.txt", "src/other.txt"]
    );

    let invalid = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle","exclude_globs":["../outside"]}),
        )
        .unwrap_err();
    assert_eq!(invalid.code, "invalid_exclude_glob");
    assert_eq!(invalid.format_error, true);
}

#[tokio::test]
async fn search_files_and_count_modes_page_matching_files() {
    let (d, host) = fixture();
    write_text(d.path(), "a.txt", "needle\nneedle\n");
    write_text(d.path(), "b.txt", "needle\n");
    write_text(d.path(), "empty.txt", "nothing\n");

    let files = execute(
        &host,
        "file.search",
        json!({"query":"needle","output":"files"}),
    )
    .await;
    assert_eq!(files.status, "completed");
    assert_eq!(files.result["files"], json!(["a.txt", "b.txt"]));
    assert_eq!(files.result["has_more"], false);
    assert_eq!(files.result["ordering"], "path");

    let first = execute(
        &host,
        "file.search",
        json!({"query":"needle","output":"files","limit":1}),
    )
    .await;
    assert_eq!(first.result["files"], json!(["a.txt"]));
    assert_eq!(first.result["has_more"], true);
    assert_eq!(first.result["next_offset"], 1);
    let second = execute(
        &host,
        "file.search",
        json!({"query":"needle","output":"files","offset":1,"limit":1}),
    )
    .await;
    assert_eq!(second.result["files"], json!(["b.txt"]));
    assert_eq!(second.result["has_more"], false);

    let count = execute(
        &host,
        "file.search",
        json!({"query":"needle","output":"count"}),
    )
    .await;
    assert_eq!(count.status, "completed");
    assert_eq!(count.result["total_matches"], 3);
    assert_eq!(
        count.result["files"],
        json!([{"path":"a.txt","count":2},{"path":"b.txt","count":1}])
    );
}

#[tokio::test]
async fn search_regex_mode_compiles_once_and_rejects_invalid_patterns_before_admission() {
    let (d, host) = fixture();
    write_text(
        d.path(),
        "src/regex.txt",
        "needle first\nneedle second\nother needle\n",
    );

    let found = execute(
        &host,
        "file.search",
        json!({"query":"needle (first|second)","mode":"regex"}),
    )
    .await;
    assert_eq!(found.status, "completed");
    let matches = found.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["byte_length"], 12);
    assert_eq!(matches[1]["line"], 2);

    let insensitive = execute(
        &host,
        "file.search",
        json!({"query":"NEEDLE (FIRST|SECOND)","mode":"regex","case_mode":"insensitive"}),
    )
    .await;
    assert_eq!(insensitive.result["matches"].as_array().unwrap().len(), 2);

    let invalid = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"(", "mode":"regex"}),
        )
        .unwrap_err();
    assert_eq!(invalid.code, "invalid_regex");
    assert_eq!(invalid.format_error, true);

    let large_literal = execute(
        &host,
        "file.search",
        json!({"query":"*".repeat(1024), "mode":"literal", "case_mode":"insensitive"}),
    )
    .await;
    assert_eq!(large_literal.status, "completed");

    let too_many_excludes = (0..=MAX_SEARCH_EXCLUDES)
        .map(|n| format!("part-{n}/**"))
        .collect::<Vec<_>>();
    let invalid_excludes = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query":"needle", "exclude_globs": too_many_excludes}),
        )
        .unwrap_err();
    assert_eq!(invalid_excludes.code, "invalid_exclude_glob");
}
