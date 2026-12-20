use super::*;
use crate::workspace_settings::WorkspaceSettings;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn setup() -> (
    tempfile::TempDir,
    Arc<Core>,
    WorkspaceSettings,
    PathBuf,
    PathBuf,
) {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("data")).unwrap();
    fs::create_dir(root.path().join("first")).unwrap();
    fs::create_dir(root.path().join("second")).unwrap();
    #[cfg(unix)]
    for name in ["data", "first", "second"] {
        std::fs::set_permissions(
            root.path().join(name),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let first = crate::platform::canonicalize_normalized(&root.path().join("first")).unwrap();
    let second = crate::platform::canonicalize_normalized(&root.path().join("second")).unwrap();
    let store = Storage::open(&root.path().join("data"), &first).unwrap();
    let core = Core::new(store, 1);
    let owner = WorkspaceSettings::new(root.path().join("data"), &first);
    core.configure_workspace_settings(owner.clone(), first.to_string_lossy().into_owned())
        .unwrap();
    (root, core, owner, first, second)
}

#[tokio::test]
async fn workspace_settings_are_restart_only_and_cas_guarded() {
    let (_root, core, _owner, first, second) = setup();
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for capability in [
        "workspace.settings.get",
        "workspace.settings.save",
        "workspace.settings.reset",
    ] {
        assert!(capabilities.contains(&capability), "missing {capability}");
    }

    let get = core
        .business("workspace.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(get["source"], "config");
    assert_eq!(get["revision"], 0);
    assert_eq!(get["restart_required"], true);
    assert_eq!(
        get["effective"]["workspace_dir"],
        first.to_string_lossy().into_owned()
    );
    assert_eq!(
        get["current"]["workspace_dir"],
        first.to_string_lossy().into_owned()
    );
    assert_eq!(get["apply"]["workspace"], "restart_required");
    assert_eq!(get["limits"]["must_exist"], true);

    let saved = core
        .business(
            "workspace.settings.save",
            json!({"workspace_dir": second.to_string_lossy(), "expected_revision": 0}),
        )
        .await
        .unwrap();
    assert_eq!(saved["source"], "settings");
    assert_eq!(saved["revision"], 1);
    assert_eq!(
        saved["effective"]["workspace_dir"],
        second.to_string_lossy().into_owned()
    );
    assert_eq!(
        saved["current"]["workspace_dir"],
        first.to_string_lossy().into_owned()
    );
    assert_eq!(saved["restart_required"], true);

    let stale = core
        .business(
            "workspace.settings.save",
            json!({"workspace_dir": first.to_string_lossy(), "expected_revision": 0}),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code, wire::CONFLICT);
    assert_eq!(
        stale.data.as_ref().unwrap()["code"],
        "workspace_settings_revision_mismatch"
    );
    assert_eq!(stale.data.as_ref().unwrap()["current_revision"], 1);

    let invalid = core
        .business(
            "workspace.settings.save",
            json!({"workspace_dir": "relative/path", "expected_revision": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.code, -32602);
    assert_eq!(invalid.data.as_ref().unwrap()["section"], "workspace");
    assert_eq!(invalid.data.as_ref().unwrap()["field"], "workspace_dir");
    assert_eq!(
        invalid.data.as_ref().unwrap()["code"],
        "absolute_path_required"
    );

    let reset = core
        .business("workspace.settings.reset", json!({"expected_revision": 1}))
        .await
        .unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision"], 0);
    assert_eq!(
        reset["effective"]["workspace_dir"],
        first.to_string_lossy().into_owned()
    );
    assert_eq!(
        reset["current"]["workspace_dir"],
        first.to_string_lossy().into_owned()
    );
    let again = core
        .business("workspace.settings.reset", json!({}))
        .await
        .unwrap();
    assert_eq!(again["source"], "config");
}

#[tokio::test]
async fn workspace_capability_is_absent_before_wiring() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    fs::create_dir(&data).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(store, 1);
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!capabilities.contains(&"workspace.settings.get"));
    assert_eq!(
        core.business("workspace.settings.get", json!({}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
}
