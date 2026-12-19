use super::*;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn fixture() -> (tempfile::TempDir, WorkspaceSettings, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let first = root.path().join("first");
    let second = root.path().join("second");
    for path in [&data, &first, &second] {
        std::fs::create_dir(path).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let owner = WorkspaceSettings::new(&data, &first);
    (root, owner, first, second)
}

#[test]
fn overlay_is_private_atomic_cas_guarded_and_resettable() {
    let (_root, owner, first, second) = fixture();
    assert!(owner.load().unwrap().is_none());
    assert_eq!(owner.view().2, 0);
    assert_eq!(owner.startup().0, first);

    let saved = owner.save(second.to_str().unwrap(), None).unwrap();
    assert_eq!(saved.version, SETTINGS_VERSION);
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.workspace_dir, second.to_str().unwrap());
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(owner.path()).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 1);
    }
    let loaded = owner.load().unwrap().unwrap();
    assert_eq!(loaded.workspace_dir, second.to_str().unwrap());
    assert_eq!(owner.startup().0, second);
    assert_eq!(owner.startup().1, WorkspaceSource::Settings);

    assert!(matches!(
        owner.save(first.to_str().unwrap(), Some(0)).err().unwrap(),
        SaveError::Conflict(1)
    ));
    let third = owner.save(first.to_str().unwrap(), Some(1)).unwrap();
    assert_eq!(third.revision, 2);
    let (effective, source, revision, warnings) = owner.view();
    assert_eq!(effective, first.to_str().unwrap());
    assert_eq!(source, WorkspaceSource::Settings);
    assert_eq!(revision, 2);
    assert!(warnings.is_empty());

    owner.reset(Some(2)).unwrap();
    assert!(!owner.path().exists());
    assert!(owner.load().unwrap().is_none());
    owner.reset(None).unwrap();
    assert_eq!(owner.view().1, WorkspaceSource::Config);
}

#[test]
fn invalid_overlay_falls_back_with_static_warnings_and_can_be_repaired() {
    let (_root, owner, first, second) = fixture();
    std::fs::write(owner.path(), b"not json").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective, first);
    assert_eq!(source, WorkspaceSource::Config);
    assert_eq!(warning.as_deref(), Some("workspace_settings_file_invalid"));
    assert_eq!(owner.view().0, first.to_string_lossy().into_owned());
    assert_eq!(owner.view().2, 0);
    // CAS 0 is the view revision for a corrupt file and is an explicit repair
    // path; it never touches user workspace content.
    owner.save(second.to_str().unwrap(), Some(0)).unwrap();
    assert_eq!(owner.startup().0, second);
    std::fs::write(owner.path(), b"corrupt-again").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    owner.reset(Some(0)).unwrap();
    assert!(!owner.path().exists());

    // A structurally valid overlay whose directory disappeared falls back but
    // keeps its revision so a CAS save can repair it.
    let saved = owner.save(second.to_str().unwrap(), None).unwrap();
    std::fs::remove_dir(&second).unwrap();
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective, first);
    assert_eq!(source, WorkspaceSource::Config);
    assert_eq!(warning.as_deref(), Some("workspace_settings_path_invalid"));
    let (_, source, revision, warnings) = owner.view();
    assert_eq!(source, WorkspaceSource::Config);
    assert_eq!(revision, saved.revision);
    assert_eq!(warnings, vec!["workspace_settings_path_invalid"]);
    owner
        .save(first.to_str().unwrap(), Some(saved.revision))
        .unwrap();
    assert_eq!(owner.startup().0, first);
}

#[test]
fn path_validation_rejects_unsafe_or_non_directory_values() {
    let (_root, owner, first, second) = fixture();
    let root = first.parent().unwrap();
    let file = root.join("not-a-dir");
    std::fs::write(&file, b"x").unwrap();
    let data_child = owner.path().parent().unwrap().join("child");
    std::fs::create_dir(&data_child).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&data_child, std::fs::Permissions::from_mode(0o700)).unwrap();
    #[cfg(windows)]
    let (fs_root, long) = (r"C:\", format!(r"C:\{}", "x".repeat(MAX_PATH_BYTES)));
    #[cfg(not(windows))]
    let (fs_root, long) = ("/", format!("/{}", "x".repeat(MAX_PATH_BYTES)));
    for (value, expected) in [
        ("", PathError::Empty),
        ("relative/path", PathError::NotAbsolute),
        ("/tmp/\0bad", PathError::Control),
        (long.as_str(), PathError::TooLong),
        (file.to_str().unwrap(), PathError::NotDirectory),
        (root.join("missing").to_str().unwrap(), PathError::NotFound),
        (fs_root, PathError::Root),
        (data_child.to_str().unwrap(), PathError::DataDirOverlap),
        (
            owner.path().parent().unwrap().to_str().unwrap(),
            PathError::DataDirOverlap,
        ),
    ] {
        let error = owner.save(value, None).err().unwrap();
        assert!(
            matches!(error, SaveError::Invalid(actual) if actual == expected),
            "unexpected result for {value:?}: {error:?}"
        );
    }
    owner.save(second.to_str().unwrap(), None).unwrap();
}

#[cfg(unix)]
#[test]
fn symlink_selection_stores_canonical_target_and_changed_identity_falls_back() {
    let (_root, owner, first, second) = fixture();
    let link = second.parent().unwrap().join("link");
    std::os::unix::fs::symlink(&second, &link).unwrap();
    let saved = owner.save(link.to_str().unwrap(), None).unwrap();
    assert_eq!(saved.workspace_dir, second.to_str().unwrap());
    assert_eq!(owner.startup().0, second);

    // Replace the stored canonical directory identity with a symlink. Startup
    // must reject the changed identity instead of silently following it.
    std::fs::remove_dir(&second).unwrap();
    std::os::unix::fs::symlink(&first, &second).unwrap();
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective, owner.base());
    assert_eq!(source, WorkspaceSource::Config);
    assert_eq!(warning.as_deref(), Some("workspace_settings_path_invalid"));
}

#[cfg(unix)]
#[test]
fn insecure_or_corrupt_files_are_left_for_reset() {
    let (_root, owner, first, second) = fixture();
    owner.save(second.to_str().unwrap(), None).unwrap();
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(owner.load().err().unwrap().kind(), "insecure");
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective, first);
    assert_eq!(source, WorkspaceSource::Config);
    assert_eq!(warning.as_deref(), Some("workspace_settings_file_insecure"));
    owner.reset(None).unwrap();
    assert!(!owner.path().exists());
}

#[test]
fn concurrent_cas_saves_have_exactly_one_winner() {
    let (_root, owner, first, second) = fixture();
    owner.save(second.to_str().unwrap(), None).unwrap();
    assert!(matches!(
        owner.save(first.to_str().unwrap(), None),
        Err(SaveError::Conflict(1))
    ));
    assert!(matches!(owner.reset(None), Err(ResetError::Conflict(1))));

    let threads: Vec<_> = (0..16)
        .map(|index| {
            let owner = owner.clone();
            let selected = if index % 2 == 0 { &first } else { &second };
            let path = selected.to_str().unwrap().to_owned();
            std::thread::spawn(move || owner.save(&path, Some(1)))
        })
        .collect();
    let mut winners = 0;
    let mut conflicts = 0;
    for thread in threads {
        match thread.join().unwrap() {
            Ok(file) => {
                winners += 1;
                assert_eq!(file.revision, 2);
            }
            Err(SaveError::Conflict(2)) => conflicts += 1,
            Err(error) => panic!("unexpected concurrent save error: {error:?}"),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 15);
    assert_eq!(owner.load().unwrap().unwrap().revision, 2);
}
