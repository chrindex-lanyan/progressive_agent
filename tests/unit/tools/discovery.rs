use super::*;
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[cfg(unix)]
fn executable(path: &Path) {
    std::fs::write(path, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn path_of(dirs: &[&Path]) -> OsString {
    std::env::join_paths(dirs.iter().map(|dir| dir.to_path_buf())).unwrap()
}

#[cfg(unix)]
#[test]
fn fixed_candidate_order_and_fake_path_are_deterministic() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    executable(&first.path().join("sh"));
    executable(&second.path().join("bash"));
    executable(&first.path().join("python3"));
    let path = path_of(&[first.path(), second.path()]);
    let found = discover_candidates(Some(&path), &["python3", "bash", "sh", "zsh"], false);
    assert_eq!(
        found
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["python3", "bash", "sh"]
    );
    assert_eq!(
        found[1].program,
        std::fs::canonicalize(second.path().join("bash")).unwrap()
    );
    assert!(!found.iter().any(|item| item.name == "zsh"));
}

#[cfg(unix)]
#[test]
fn missing_non_executable_duplicate_and_relative_entries_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bash"), b"not executable").unwrap();
    std::fs::set_permissions(
        dir.path().join("bash"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    executable(&dir.path().join("sh"));
    let path = path_of(&[dir.path()]);
    let found = discover_candidates(Some(&path), &["bash", "python3", "sh", "sh"], false);
    assert_eq!(
        found
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["sh"]
    );
    assert!(discover_candidates(Some(OsStr::new("relative")), &["sh"], false).is_empty());
    assert!(discover_candidates(None, &["sh"], false).is_empty());
}

#[test]
fn windows_candidates_use_exe_suffix_without_shell() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("python3.exe"), b"binary").unwrap();
    std::fs::write(dir.path().join("cmd.exe"), b"binary").unwrap();
    std::fs::write(dir.path().join("sh"), b"binary").unwrap();
    let path = path_of(&[dir.path()]);
    let found = discover_candidates(Some(&path), &["sh", "cmd", "python3"], true);
    assert_eq!(
        found
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["cmd", "python3"]
    );
    assert!(
        found
            .iter()
            .all(|item| item.program.extension().is_some_and(|ext| ext == "exe"))
    );
}

#[cfg(unix)]
#[test]
fn paths_with_spaces_and_symlinks_resolve_to_absolute_programs() {
    let directory = tempfile::tempdir().unwrap();
    let spaced = directory.path().join("bin dir");
    std::fs::create_dir(&spaced).unwrap();
    let real_directory = directory.path().join("real");
    std::fs::create_dir(&real_directory).unwrap();
    executable(&real_directory.join("python-real"));
    std::os::unix::fs::symlink(real_directory.join("python-real"), spaced.join("python3")).unwrap();
    let path = path_of(&[spaced.as_path()]);
    let found = discover_candidates(Some(&path), &["python3"], false);
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].program,
        std::fs::canonicalize(real_directory.join("python-real")).unwrap()
    );
    assert!(found[0].program.is_absolute());
}

#[test]
fn explicit_executors_always_win_and_missing_ones_are_added() {
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "sh".into(),
        ExecutorSpec {
            program: "/custom/sh".into(),
            env_allowlist: vec!["PATH".into()],
        },
    );
    let detected = vec![
        DiscoveredExecutor {
            name: "python3".into(),
            program: "/usr/bin/python3".into(),
        },
        DiscoveredExecutor {
            name: "sh".into(),
            program: "/bin/sh".into(),
        },
    ];
    let sources = merge_discovered(&mut settings, detected);
    assert_eq!(settings.executors["sh"].program, Path::new("/custom/sh"));
    assert_eq!(
        settings.executors["python3"].program,
        Path::new("/usr/bin/python3")
    );
    assert_eq!(settings.executors["python3"].env_allowlist, vec!["PATH"]);
    assert_eq!(sources["sh"], "explicit");
    assert_eq!(sources["python3"], "detected");

    let mut empty = ToolSettings::default();
    let sources = merge_discovered(
        &mut empty,
        vec![DiscoveredExecutor {
            name: "bash".into(),
            program: "/bin/bash".into(),
        }],
    );
    assert_eq!(empty.executors["bash"].program, Path::new("/bin/bash"));
    assert_eq!(sources["bash"], "detected");

    empty.executors.insert(
        "custom".into(),
        ExecutorSpec {
            program: "/opt/custom".into(),
            env_allowlist: Vec::new(),
        },
    );
    let view = executor_view(&empty, &sources);
    assert_eq!(view[0]["name"], "bash");
    assert_eq!(view[0]["source"], "detected");
    assert_eq!(view[1]["name"], "custom");
    assert_eq!(view[1]["source"], "explicit");
}
