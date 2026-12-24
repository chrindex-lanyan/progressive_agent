//! The native Windows and Linux hosts must paginate the same result units as SSH.
#![cfg(any(windows, all(target_os = "linux", not(target_env = "uclibc"))))]

use progressive_agent::tools::{ToolHost, ToolSettings};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn page(host: &ToolHost, output: &str, offset: usize, next: Option<usize>) -> Value {
    let plan = host
        .prepare(
            Uuid::new_v4(),
            "file.search",
            json!({"query": "hit", "output": output, "offset": offset, "limit": 2}),
        )
        .unwrap();
    let result = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(result.status, "completed", "{}", result.result);
    let page = result.result;
    assert_eq!(page["has_more"], next.is_some());
    assert_eq!(page["next_offset"], json!(next));
    assert_eq!(page["truncated"], false);
    page
}

#[tokio::test]
async fn glob_pages_filter_by_kind_before_counting_paths() {
    let dir = tempfile::tempdir().unwrap();
    for path in ["a.txt", "b.txt"] {
        std::fs::write(dir.path().join(path), "").unwrap();
    }
    for path in ["z", "y"] {
        std::fs::create_dir(dir.path().join(path)).unwrap();
    }
    let host = ToolHost::new(dir.path(), ToolSettings::default()).unwrap();
    for (offset, name) in ["y", "z"].iter().enumerate() {
        let plan = host
            .prepare(
                Uuid::new_v4(),
                "file.glob",
                json!({
                    "pattern":"*", "kind":"directory", "offset":offset,"limit":1
                }),
            )
            .unwrap();
        let result = host
            .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
            .await
            .result;
        assert_eq!(result["entries"][0]["path"], *name);
        assert_eq!(result["entries"][0]["kind"], "directory");
        assert_eq!(result["has_more"], offset == 0);
        assert_eq!(result["truncated"], false);
    }
}

#[tokio::test]
async fn search_pages_count_lines_or_files_even_when_one_file_dominates() {
    let dir = tempfile::tempdir().unwrap();
    for (path, line, count) in [
        ("c.txt", "hit\n", 3),
        ("a.txt", "hit hit\n", 250),
        ("b.txt", "hit\n", 5),
    ] {
        std::fs::write(dir.path().join(path), line.repeat(count)).unwrap();
    }
    let host = ToolHost::new(dir.path(), ToolSettings::default()).unwrap();
    let first = page(&host, "files", 0, Some(2)).await;
    assert_eq!(first["files"], json!(["a.txt", "b.txt"]));
    assert_eq!(
        page(&host, "files", 2, None).await["files"],
        json!(["c.txt"])
    );

    let counts = page(&host, "count", 0, Some(2)).await;
    assert_eq!(
        counts["files"],
        json!([{"path":"a.txt","count":250},{"path":"b.txt","count":5}])
    );
    let last = page(&host, "count", 2, None).await;
    assert_eq!(last["files"], json!([{"path":"c.txt","count":3}]));
    assert_eq!(counts["total_matches"], 258);
    assert_eq!(last["total_matches"], 258);

    let lines = page(&host, "matches", 249, Some(251)).await;
    let hits = &lines["matches"];
    assert_eq!(hits[0]["path"], "a.txt");
    assert_eq!(hits[0]["line"], 250);
    assert_eq!(hits[1]["path"], "b.txt");
    assert_eq!(hits[1]["line"], 1);
}
