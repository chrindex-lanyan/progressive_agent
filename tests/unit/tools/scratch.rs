use super::*;
use crate::permission::PermissionMode;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
async fn scratch_survives_failed_commands_and_is_private_to_its_owner() {
    let workspace = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let (exe, flag, write, read) = (
        std::env::var_os("COMSPEC").map(PathBuf::from).unwrap(),
        "/C",
        "cd /D %PA_SCRATCH% && echo probe>probe.txt && exit /b 7",
        "cd /D %PA_SCRATCH% && type probe.txt",
    );
    #[cfg(target_os = "linux")]
    let (exe, flag, write, read) = (
        PathBuf::from("/usr/bin/bash"),
        "-c",
        r#"echo probe > "$PA_SCRATCH/probe.txt"; touch /tmp/private; exit 7"#,
        r#"test ! -e /tmp/private && cat "$PA_SCRATCH/probe.txt""#,
    );
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "test".into(),
        ExecutorSpec {
            program: exe,
            env_allowlist: Vec::new(),
        },
    );
    let host = ToolHost::new(workspace.path(), settings).unwrap();
    #[cfg(target_os = "linux")]
    if !host.local_os_sandbox_available() {
        return;
    }
    let prepare = |scratch: Arc<Scratch>, command: &str| {
        let mut plan = host
            .prepare_with_mode(
                Uuid::new_v4(),
                "command.execute",
                json!({"executor":"test","args":[flag,command]}),
                PermissionMode::WorkspaceWrite,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        plan.bind_scratch(scratch);
        plan
    };
    let run = |plan| host.execute(plan, CancellationToken::new(), Box::new(|| Ok(())));
    let owner = Arc::new(Scratch::default());
    let failed = run(prepare(owner.clone(), write)).await;
    assert_eq!(
        failed.result["scripts"][0]["exit_code"], 7,
        "{:?}",
        failed.result
    );
    assert!(!workspace.path().join("probe.txt").exists());
    let other = run(prepare(Arc::new(Scratch::default()), read)).await;
    assert_eq!(other.result["business_success"], false);
    let path = owner.path().unwrap().to_path_buf();
    let last = prepare(owner, read);
    assert!(path.join("probe.txt").is_file(), "{:?}", failed.result);
    let result = run(last).await;
    assert_eq!(
        result.result["scripts"][0]["stdout"]["preview"]
            .as_str()
            .unwrap()
            .trim(),
        "probe"
    );
    assert!(!path.exists());
}
