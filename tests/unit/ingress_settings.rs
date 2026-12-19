use super::IngressRevision::{Effective, Rejected};
use super::*;
use crate::config::IngressConfig;
use serde_json::{Value, json};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("data")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        root.path().join("data"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    root
}

fn write_overlay_fixture(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn base() -> IngressConfig {
    IngressConfig::default()
}

fn json_of(value: &IngressConfig) -> Value {
    serde_json::to_value(value).unwrap()
}

#[test]
fn ingress_revision_tokens_are_exact_tagged_and_strict() {
    for (revision, token) in [
        (Effective(0), json!({"effective": "0"})),
        (
            Effective(9_007_199_254_740_993),
            json!({"effective": "9007199254740993"}),
        ),
        (
            Effective(u64::MAX),
            json!({"effective": "18446744073709551615"}),
        ),
        (
            Rejected { rejected: u64::MAX },
            json!({"rejected": "18446744073709551615"}),
        ),
    ] {
        assert_eq!(
            serde_json::from_value::<IngressRevision>(token.clone()).unwrap(),
            revision
        );
        assert_eq!(serde_json::to_value(revision).unwrap(), token);
    }
    assert_eq!(
        serde_json::from_value::<IngressRevision>(json!(u64::MAX)).unwrap(),
        Effective(u64::MAX)
    );

    for invalid in [
        json!(-1),
        json!(1.5),
        json!("1"),
        json!({"effective": 1}),
        json!({"effective": "01"}),
        json!({"effective": "+1"}),
        json!({"effective": "18446744073709551616"}),
        json!({"rejected": "0"}),
        json!({"effective": "1", "rejected": "1"}),
        json!({"rejected": "1", "extra": true}),
    ] {
        assert!(
            serde_json::from_value::<IngressRevision>(invalid.clone()).is_err(),
            "accepted {invalid}"
        );
    }
}

#[test]
fn overlay_is_private_bounded_and_cas_guarded() {
    let root = private_root();
    let owner = IngressSettings::new(root.path().join("data"), base());
    assert!(owner.load().unwrap().is_none());
    assert_eq!(owner.revision().unwrap(), 0);

    let mut next = base();
    next.name = "custom-plugin".into();
    #[cfg(unix)]
    {
        next.command = Some("/opt/plugin/run".into());
        next.cwd = Some("/tmp/plugin-work".into());
    }
    #[cfg(windows)]
    {
        next.command = Some(r"C:\opt\plugin\run.exe".into());
        next.cwd = Some(r"C:\tmp\plugin-work".into());
    }
    next.args = vec!["--mode".into(), "safe".into()];
    next.env_allowlist = vec!["PATH".into(), "PA_DEBUG_UI_TOKEN".into()];
    next.config = json!({"bind":"127.0.0.1","port":9999});
    let saved = owner.save(&next, None).unwrap();
    assert_eq!(saved.version, SETTINGS_VERSION);
    assert_eq!(saved.revision, 1);
    let path = owner.path();
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 1);
    }
    let loaded = owner.load().unwrap().unwrap();
    assert_eq!(json_of(&loaded.ingress), json_of(&next));
    assert_eq!(owner.revision().unwrap(), 1);

    let mut second = next.clone();
    second.name = "second".into();
    assert!(matches!(
        owner.save(&second, Some(Effective(0))).err().unwrap(),
        SaveError::Conflict(Effective(1))
    ));
    assert_eq!(owner.load().unwrap().unwrap().revision, 1);
    assert_eq!(owner.save(&second, Some(Effective(1))).unwrap().revision, 2);

    owner.reset(Some(Effective(2))).unwrap();
    assert!(!path.exists());
    assert!(owner.load().unwrap().is_none());
    owner.reset(None).unwrap();
}

#[test]
fn concurrent_clones_share_one_revision_commit() {
    let root = private_root();
    let owner = IngressSettings::new(root.path().join("data"), base());
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|index| {
                let owner = owner.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    let mut config = base();
                    config.name = format!("plugin-{index}");
                    barrier.wait();
                    owner.save(&config, Some(Effective(0)))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    for result in results.iter().filter(|r| r.is_err()) {
        assert!(matches!(result, Err(SaveError::Conflict(Effective(1)))));
    }
    let saved = owner.load().unwrap().unwrap();
    let winner = results.into_iter().find_map(Result::ok).unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.ingress.name, winner.ingress.name);
}

#[test]
fn concurrent_save_and_reset_have_one_cas_winner() {
    let root = private_root();
    let owner = IngressSettings::new(root.path().join("data"), base());
    owner.save(&base(), Some(Effective(0))).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (save, reset) = std::thread::scope(|scope| {
        let saving = owner.clone();
        let resetting = owner.clone();
        let barrier = &barrier;
        let save = scope.spawn(move || {
            barrier.wait();
            saving.save(&base(), Some(Effective(1)))
        });
        let reset = scope.spawn(move || {
            barrier.wait();
            resetting.reset(Some(Effective(1)))
        });
        (save.join().unwrap(), reset.join().unwrap())
    });
    match (save, reset) {
        (Ok(saved), Err(ResetError::Conflict(Effective(2)))) => {
            assert_eq!(saved.revision, 2);
            assert_eq!(owner.revision().unwrap(), 2);
        }
        (Err(SaveError::Conflict(Effective(0))), Ok(())) => {
            assert_eq!(owner.revision().unwrap(), 0)
        }
        _ => panic!("save/reset must have exactly one winner"),
    }
}

#[test]
fn startup_uses_valid_overlay_and_falls_back_static_on_corruption() {
    let root = private_root();
    let owner = IngressSettings::new(root.path().join("data"), base());
    let (effective, source, warning) = owner.startup();
    assert_eq!(json_of(&effective), json_of(&base()));
    assert_eq!(source, IngressSource::Config);
    assert!(warning.is_none());

    let mut next = base();
    next.name = "overlay".into();
    owner.save(&next, None).unwrap();
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective.name, "overlay");
    assert_eq!(source, IngressSource::Settings);
    assert!(warning.is_none());
    assert_eq!(owner.load().unwrap().unwrap().revision, 1);

    std::fs::write(owner.path(), b"not json").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let (effective, source, warning) = owner.startup();
    assert_eq!(json_of(&effective), json_of(&base()));
    assert_eq!(source, IngressSource::Config);
    assert_eq!(warning.as_deref(), Some("ingress_settings_file_invalid"));
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");

    #[cfg(unix)]
    {
        owner.reset(None).unwrap();
        std::fs::write(owner.path(), b"{}").unwrap();
        std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(owner.load().err().unwrap().kind(), "insecure");
    }
}

#[test]
fn ingress_validation_rejects_paths_arguments_environment_and_bounds() {
    let too_many_args = IngressConfig {
        args: (0..=MAX_ARGS).map(|_| "a".into()).collect(),
        ..base()
    };
    let too_bit_arg = IngressConfig {
        args: vec!["a".repeat(MAX_ARG_BYTES + 1)],
        ..base()
    };
    let too_many_bytes = IngressConfig {
        args: vec!["a".repeat(MAX_ARG_BYTES); MAX_ARGS_BYTES / MAX_ARG_BYTES + 1],
        ..base()
    };
    let mut relative_command = base();
    relative_command.command = Some("relative/plugin".into());
    let mut relative_cwd = base();
    relative_cwd.cwd = Some("relative".into());
    let mut unsafe_env = base();
    unsafe_env.env_allowlist = vec!["LD_PRELOAD".into()];
    let mut invalid_env = base();
    invalid_env.env_allowlist = vec!["BAD-NAME".into()];
    let non_object = IngressConfig {
        config: json!(["not", "an", "object"]),
        ..base()
    };
    let empty_name = IngressConfig {
        name: "  ".into(),
        ..base()
    };
    let zero_timeout = IngressConfig {
        startup_timeout_ms: 0,
        ..base()
    };
    for (config, field) in [
        (too_many_args, "args"),
        (too_bit_arg, "args"),
        (too_many_bytes, "args"),
        (relative_command, "command"),
        (relative_cwd, "cwd"),
        (unsafe_env, "env_allowlist"),
        (invalid_env, "env_allowlist"),
        (non_object, "config"),
        (empty_name, "name"),
        (zero_timeout, "startup_timeout_ms"),
    ] {
        let error = validate_ingress(&config).unwrap_err();
        assert_eq!(error.field(), field);
        assert!(!format!("{error:?}").contains("LD_PRELOAD"));
    }

    // Exactly the documented boundaries remain valid.
    let mut boundary = base();
    boundary.args = vec!["a".repeat(MAX_ARG_BYTES); 1];
    boundary.config = json!({"x":"ok"});
    assert!(validate_ingress(&boundary).is_ok());
}

#[test]
fn toml_transport_survives_legacy_overlays_ui_saves_and_resets() {
    use crate::config::IngressTransport;

    let root = private_root();
    let data = root.path().join("data");
    let owner = IngressSettings::new(
        &data,
        IngressConfig {
            transport: IngressTransport::Loopback,
            ..base()
        },
    );
    let legacy = json!({"version": 1, "revision": 1, "ingress": {"name": "legacy"}});
    write_overlay_fixture(&owner.path(), &serde_json::to_vec(&legacy).unwrap());
    let (effective, source, warning) = owner.startup();
    assert_eq!(effective.name, "legacy");
    assert_eq!(effective.transport, IngressTransport::Loopback);
    assert_eq!(source, IngressSource::Settings);
    assert!(warning.is_none());

    let ui_edit: IngressConfig = serde_json::from_value(json!({"name": "ui-edit"})).unwrap();
    assert_eq!(ui_edit.transport, IngressTransport::Stdio);
    let saved = owner.save(&ui_edit, Some(Effective(1))).unwrap();
    assert_eq!(saved.ingress.transport, IngressTransport::Loopback);
    let persisted: Value = serde_json::from_slice(&fs::read(owner.path()).unwrap()).unwrap();
    assert!(persisted["ingress"].get("transport").is_none());
    assert_eq!(owner.startup().0.transport, IngressTransport::Loopback);

    let other_owner = IngressSettings::new(&data, base());
    let mut attempted_override = persisted;
    attempted_override["ingress"]["transport"] = json!("loopback");
    write_overlay_fixture(
        &owner.path(),
        &serde_json::to_vec(&attempted_override).unwrap(),
    );
    assert_eq!(
        other_owner.load().unwrap().unwrap().ingress.transport,
        IngressTransport::Stdio
    );
    assert_eq!(other_owner.startup().0.transport, IngressTransport::Stdio);

    owner.reset(Some(Effective(2))).unwrap();
    let (effective, source, _) = owner.startup();
    assert_eq!(source, IngressSource::Config);
    assert_eq!(effective.transport, IngressTransport::Loopback);
    write_overlay_fixture(&owner.path(), b"not json");
    let (effective, source, warning) = owner.startup();
    assert_eq!(source, IngressSource::Config);
    assert_eq!(effective.transport, IngressTransport::Loopback);
    assert_eq!(warning.as_deref(), Some("ingress_settings_file_invalid"));
}

#[test]
fn overlays_reject_reserved_transport_environment_on_save_and_load() {
    use crate::wire::loopback::ENV;

    for (field, ingress) in [
        ("env_allowlist", json!({"env_allowlist": [ENV]})),
        ("config.token_env", json!({"config": {"token_env": ENV}})),
    ] {
        let root = private_root();
        let data = root.path().join("data");
        let owner = IngressSettings::new(&data, base());
        let requested = serde_json::from_value(ingress.clone()).unwrap();
        assert!(matches!(
            owner.save(&requested, None),
            Err(SaveError::Invalid(error)) if error.field() == field && error.code() == "reserved_environment"
        ));
        assert!(!owner.path().exists());

        let file = json!({"version": 1, "revision": 1, "ingress": ingress});
        write_overlay_fixture(&owner.path(), &serde_json::to_vec(&file).unwrap());
        let error = owner.load().err().unwrap();
        assert_eq!(error.kind(), "reserved_environment");
        assert_eq!(error.rejected_revision(), Some(1));
        let (effective, source, warning) = owner.startup();
        assert_eq!(source, IngressSource::Config);
        assert_eq!(
            warning.as_deref(),
            Some("ingress_settings_file_reserved_environment")
        );
        assert!(effective.validate_reserved_environment().is_ok());
    }
}

#[test]
fn rejected_overlay_save_requires_the_matching_rejected_revision() {
    use crate::wire::loopback::ENV;

    let root = private_root();
    let data = root.path().join("data");
    let owner = IngressSettings::new(&data, base());
    let original = json!({"version": 1, "revision": 7, "ingress": {"env_allowlist": [ENV]}});
    let bytes = serde_json::to_vec(&original).unwrap();
    write_overlay_fixture(&owner.path(), &bytes);

    assert!(matches!(owner.save(&base(), None), Err(SaveError::File(_))));
    assert!(matches!(
        owner.save(&base(), Some(Effective(0))),
        Err(SaveError::Conflict(Rejected { rejected: 7 }))
    ));
    assert!(matches!(
        owner.save(&base(), Some(Rejected { rejected: 6 })),
        Err(SaveError::Conflict(Rejected { rejected: 7 }))
    ));
    assert_eq!(fs::read(owner.path()).unwrap(), bytes);

    let fixed = IngressConfig {
        name: "replacement".into(),
        ..base()
    };
    let saved = owner.save(&fixed, Some(Rejected { rejected: 7 })).unwrap();
    assert_eq!(saved.revision, 8);
    let (effective, source, warning) = owner.startup();
    assert_eq!(source, IngressSource::Settings);
    assert_eq!(effective.name, "replacement");
    assert!(warning.is_none());
}

#[test]
fn rejected_overlay_recovery_cannot_touch_a_recreated_effective_overlay() {
    use crate::wire::loopback::ENV;

    let root = private_root();
    let data = root.path().join("data");
    let owner = IngressSettings::new(&data, base());
    let original = json!({"version": 1, "revision": 1, "ingress": {"config": {"token_env": ENV}}});
    write_overlay_fixture(&owner.path(), &serde_json::to_vec(&original).unwrap());
    let rejected = owner.load().err().unwrap().rejected_revision().unwrap();
    let expected = Some(Rejected { rejected });
    assert!(matches!(
        owner.reset(Some(Effective(0))),
        Err(ResetError::Conflict(Rejected { rejected: 1 }))
    ));
    owner.reset(expected).unwrap();
    assert!(owner.load().unwrap().is_none());

    let replacement = IngressConfig {
        name: "other-editor".into(),
        ..base()
    };
    assert_eq!(
        owner
            .save(&replacement, Some(Effective(0)))
            .unwrap()
            .revision,
        1
    );
    assert!(matches!(
        owner.reset(expected),
        Err(ResetError::Conflict(Effective(1)))
    ));
    assert!(matches!(
        owner.save(&base(), expected),
        Err(SaveError::Conflict(Effective(1)))
    ));
    assert_eq!(owner.load().unwrap().unwrap().ingress.name, "other-editor");
}

#[test]
fn invalid_or_insecure_files_have_no_recovery_revision() {
    use crate::wire::loopback::ENV;

    let root = private_root();
    let data = root.path().join("data");
    let owner = IngressSettings::new(&data, base());
    let valid_legacy = json!({"env_allowlist": [ENV]});
    let invalid_legacy = json!({"env_allowlist": [ENV], "startup_timeout_ms": 0});
    for (version, revision, ingress, mode, kind) in [
        (2, 9, &valid_legacy, 0o600, "invalid"),
        (1, 0, &valid_legacy, 0o600, "invalid"),
        (1, 9, &invalid_legacy, 0o600, "invalid"),
        #[cfg(unix)]
        (1, 9, &valid_legacy, 0o644, "insecure"),
    ] {
        let bytes = serde_json::to_vec(
            &json!({"version": version, "revision": revision, "ingress": ingress}),
        )
        .unwrap();
        write_overlay_fixture(&owner.path(), &bytes);
        #[cfg(unix)]
        fs::set_permissions(owner.path(), fs::Permissions::from_mode(mode)).unwrap();
        #[cfg(not(unix))]
        let _ = mode;
        let error = owner.load().err().unwrap();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.rejected_revision(), None);
        let expected = Some(Rejected { rejected: 9 });
        assert!(matches!(
            owner.save(&base(), expected),
            Err(SaveError::File(_))
        ));
        assert!(matches!(owner.reset(expected), Err(ResetError::File(_))));
        assert_eq!(fs::read(owner.path()).unwrap(), bytes);
    }
}
