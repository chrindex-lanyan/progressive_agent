use super::*;

#[test]
fn staged_key_failure_keeps_published_credentials_and_requires_unique_owned_paths() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    let old = settings.new_managed_key_path("alpha");
    settings
        .write_managed_key("alpha", &old, "fake-old")
        .unwrap();
    let mut published = catalog();
    published.providers.get_mut("alpha").unwrap().api_key_file = old.to_str().unwrap().into();
    let revision = settings.save_revision(&published).unwrap();
    let next_alpha = settings.new_managed_key_path("alpha");
    let next_beta = settings.new_managed_key_path("beta");
    settings
        .write_managed_key("alpha", &next_alpha, "fake-next")
        .unwrap();
    fs::create_dir(&next_beta).unwrap();
    assert!(
        settings
            .write_managed_key("beta", &next_beta, "fake-beta")
            .is_err()
    );
    assert!(
        settings
            .write_managed_key("alpha", &old, "overwrite")
            .is_err()
    );
    assert!(
        settings
            .write_managed_key("beta", &old, "wrong-owner")
            .is_err()
    );
    assert!(
        settings
            .write_managed_key(
                "alpha",
                &settings.managed_key_path("alpha"),
                "legacy-overwrite"
            )
            .is_err()
    );
    assert_eq!(fs::read_to_string(&old).unwrap(), "fake-old");
    assert_eq!(settings.revision().unwrap(), revision);
    let reopened = ProviderSettings::new(&data, catalog());
    assert_eq!(
        reopened.load().unwrap().unwrap().providers["alpha"].api_key_file,
        old.to_str().unwrap()
    );
    let referenced = BTreeSet::from([old.clone()]);
    assert!(reopened.managed_key_cleanup_pending(&referenced));
    fs::remove_dir(next_beta).unwrap();
    reopened
        .prune_unreferenced_managed_keys(&referenced)
        .unwrap();
    assert!(!next_alpha.exists());
    assert_eq!(fs::read_to_string(old).unwrap(), "fake-old");
    assert!(!reopened.managed_key_cleanup_pending(&referenced));
}

#[cfg(unix)]
#[test]
fn workbench_pin_allows_private_and_reserved_paths_but_not_a_retarget() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let data = root.join("private");
    let previous = root.join("before");
    let replacement = root.join("after");
    for path in [&data, &previous, &replacement] {
        private_dir(path);
    }
    let alias = root.join("alias");
    symlink(&previous, &alias).unwrap();
    let path = alias.join("reserved-fixture");
    let mut candidate = catalog();
    candidate.providers.get_mut("alpha").unwrap().api_key_file = path.to_str().unwrap().into();
    let mut settings = ProviderSettings::new(&data, candidate.clone());
    settings
        .pin_workbench_credentials(&[(path.clone(), previous.join("reserved-fixture"))], None)
        .unwrap();
    assert!(settings.check_workbench_credentials(&candidate).is_ok());
    fs::remove_file(&alias).unwrap();
    symlink(&replacement, &alias).unwrap();
    let refused = settings
        .check_workbench_credentials(&candidate)
        .unwrap_err();
    assert_eq!(
        refused.data.unwrap()["code"],
        "credential_reference_requires_workbench_startup"
    );
    let provider = candidate.providers.get_mut("alpha").unwrap();
    provider.api_key_file = data.join("pending-file").to_str().unwrap().into();
    assert!(settings.check_workbench_credentials(&candidate).is_ok());
    assert!(!path.exists());
}

fn catalog() -> ProviderCatalog {
    #[cfg(unix)]
    let key_file = "/tmp/pa-test-settings-provider.key";
    #[cfg(windows)]
    let key_file = r"C:\tmp\pa-test-settings-provider.key";
    serde_json::from_value(serde_json::json!({
        "default": {"provider_id": "alpha", "model_id": "m1"},
        "providers": {
            "alpha": {
                "name": "Alpha provider",
                "enabled": true,
                "profile": "open_ai",
                "base_url": "http://127.0.0.1:9/v1",
                "api_key_env": "PA_TEST_SETTINGS_KEY_MUST_NOT_BE_READ",
                "api_key_file": key_file,
                "connect_timeout_ms": 1000,
                "idle_timeout_ms": 2000,
                "total_timeout_ms": 3000,
                "headers": {"x-client": {"value_env": "PA_TEST_HEADER_MUST_NOT_BE_READ"}},
                "proxy": null,
                "models": {
                    "m1": {
                        "wire_model": "wire-one",
                        "label": "One",
                        "enabled": true,
                        "context_window": 8192,
                        "max_output_tokens": 1024,
                        "vision": false,
                        "thinking": false,
                        "thinking_levels": [],
                        "default_thinking_level": null,
                        "thinking_level_map": {},
                        "tools": true
                    }
                }
            }
        }
    }))
    .expect("fixture catalog parses")
}

fn value(catalog: &ProviderCatalog) -> serde_json::Value {
    serde_json::to_value(catalog).expect("catalog serializes")
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("directory mode");
    }
}

fn private_file(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).expect("fixture file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("file mode");
    }
}

#[test]
fn load_downgrades_only_valid_legacy_search_allow_without_rewriting() {
    use crate::providers::{chat::Profile, registry::ProviderRegistry};
    use sha2::{Digest, Sha256};
    let legacy_hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "pa-search-trust-v1",
                "search",
                Profile::DeepSeek,
                "https://search.example/v1/tools/search"
            ))
            .unwrap()
        )
    );
    let legacy: ProviderCatalog =
        serde_json::from_value(serde_json::json!({"providers":{"search":{
            "profile":"deep_seek", "web_search":true, "base_url":"https://search.example/v1/",
            "headers":{"X-Scope":{"value_env":"PA_UNRESOLVED_HEADER"}},
            "proxy":{"url_env":"PA_UNRESOLVED_PROXY"},
            "web_search_policy":{"mode":"allow","binding_sha256":legacy_hash}
        }}}))
        .unwrap();
    assert!(legacy.validate().is_err()); // Direct/new saves never accept v1.
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    let bytes = serde_json::to_vec(&legacy).unwrap();
    private_file(&settings.path(), &bytes);
    let revision = settings.revision().unwrap();
    assert_eq!(revision, format!("{:x}", Sha256::digest(&bytes)));
    let mut loaded = settings.load().unwrap().unwrap();
    loaded.validate().unwrap();
    assert!(loaded.providers["search"].web_search_policy.is_none());
    assert_eq!(fs::read(settings.path()).unwrap(), bytes);
    assert_eq!(settings.revision().unwrap(), revision);
    assert!(settings.save(&legacy).is_err());
    assert_eq!(fs::read(settings.path()).unwrap(), bytes);

    for (field, invalid) in [
        (
            "web_search_policy",
            serde_json::json!({"mode":"allow","binding_sha256":"0".repeat(64)}),
        ),
        ("enabled", serde_json::json!(false)),
        ("web_search", serde_json::json!(false)),
        ("profile", serde_json::json!("open_ai")),
        (
            "models",
            serde_json::json!({"bad":{"wire_model":"bad","context_window":0}}),
        ),
        (
            "headers",
            serde_json::json!({"X-Scope":{"value_env":"INVALID-NAME"}}),
        ),
    ] {
        let mut invalid_catalog = value(&legacy);
        invalid_catalog["providers"]["search"][field] = invalid;
        let decoded: ProviderCatalog = serde_json::from_value(invalid_catalog.clone()).unwrap();
        let bytes = serde_json::to_vec(&invalid_catalog).unwrap();
        private_file(&settings.path(), &bytes);
        let rejected = settings.load().unwrap().unwrap();
        assert!(rejected.validate().is_err(), "{field}");
        assert_eq!(
            value(&rejected),
            value(&decoded),
            "invalid catalog must not be repaired"
        );
        assert_eq!(fs::read(settings.path()).unwrap(), bytes);
    }
    let mut static_header = value(&legacy);
    static_header["providers"]["search"]["headers"] =
        serde_json::json!({"X-Scope":{"value":"synthetic-secret"}});
    let bytes = serde_json::to_vec(&static_header).unwrap();
    private_file(&settings.path(), &bytes);
    assert_eq!(settings.load().unwrap_err().kind(), "invalid");
    assert_eq!(fs::read(settings.path()).unwrap(), bytes);

    let review = ProviderRegistry::new(loaded.clone())
        .unwrap()
        .search_policy_review()
        .unwrap();
    loaded
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = Some(crate::providers::search::SearchPolicy::Allow {
        binding_sha256: review.binding_sha256,
    });
    settings.save(&loaded).unwrap();
    assert_eq!(value(&settings.load().unwrap().unwrap()), value(&loaded));
}

#[test]
fn missing_overlay_means_configured_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let settings = ProviderSettings::new(temp.path().join("data"), catalog());
    assert_eq!(
        settings.path().file_name().unwrap(),
        std::ffi::OsStr::new(SETTINGS_FILE)
    );
    assert!(settings.load().unwrap().is_none());
    assert_eq!(value(settings.base()), value(&catalog()));
}

#[test]
fn save_is_private_atomic_and_round_trips_exactly() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let settings = ProviderSettings::new(&data, catalog());
    settings.save(&catalog()).unwrap();

    let metadata = std::fs::symlink_metadata(settings.path()).unwrap();
    assert!(metadata.is_file());
    assert!(!metadata.file_type().is_symlink());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
    let loaded = settings.load().unwrap().expect("saved catalog");
    assert_eq!(value(&loaded), value(&catalog()));
    // The payload is the editable structure, not the redacted catalog: base_url
    // and header environment references must survive a round trip.
    let raw = std::fs::read_to_string(settings.path()).unwrap();
    assert!(raw.contains("http://127.0.0.1:9/v1"));
    assert!(raw.contains("PA_TEST_HEADER_MUST_NOT_BE_READ"));
    assert!(raw.contains("PA_TEST_SETTINGS_KEY_MUST_NOT_BE_READ"));
    // A credential file reference is catalog configuration, not a secret.
    let expected_key_file = &catalog().providers["alpha"].api_key_file;
    assert_eq!(loaded.providers["alpha"].api_key_file, *expected_key_file);
    assert!(raw.contains(&serde_json::to_string(expected_key_file).unwrap()));

    let mut replacement = catalog();
    replacement
        .providers
        .get_mut("alpha")
        .unwrap()
        .models
        .get_mut("m1")
        .unwrap()
        .context_window = 16384;
    settings.save(&replacement).unwrap();
    let loaded = settings.load().unwrap().expect("replaced catalog");
    assert_eq!(value(&loaded), value(&replacement));

    // No temporary publication survives a successful write.
    let entries: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from(SETTINGS_FILE)]);
}

#[test]
fn failed_catalog_rename_leaves_the_target_and_no_temporary_file() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    // A directory at this path makes rename fail before publication.
    fs::create_dir(settings.path()).unwrap();
    let sentinel = settings.path().join("untouched");
    fs::write(&sentinel, b"retained").unwrap();

    let error = settings.save_revision(&catalog()).unwrap_err();
    assert_eq!(error.kind(), "write_failed");
    assert_eq!(fs::read(sentinel).unwrap(), b"retained");
    let entries: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from(SETTINGS_FILE)]);
}

#[test]
fn invalid_catalog_is_never_published() {
    let temp = tempfile::tempdir().unwrap();
    let settings = ProviderSettings::new(temp.path().join("data"), catalog());
    let mut invalid = catalog();
    invalid
        .providers
        .insert("bad id".into(), invalid.providers["alpha"].clone());
    assert_eq!(settings.save(&invalid).unwrap_err().kind(), "invalid");
    assert!(!settings.path().exists());
    assert!(settings.load().unwrap().is_none());

    // A rejected save must leave the previous good publication untouched.
    settings.save(&catalog()).unwrap();
    let before = std::fs::read_to_string(settings.path()).unwrap();
    assert_eq!(settings.save(&invalid).unwrap_err().kind(), "invalid");
    assert_eq!(std::fs::read_to_string(settings.path()).unwrap(), before);
}

#[test]
fn unusable_files_are_rejected_with_static_errors() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    let path = settings.path();

    private_file(&path, b"{not json");
    assert_eq!(settings.load().unwrap_err().kind(), "invalid");

    private_file(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "default": null,
            "providers": {"alpha": {"name": "A", "api_key": "secret-value"}}
        }))
        .unwrap()
        .as_slice(),
    );
    assert_eq!(settings.load().unwrap_err().kind(), "invalid");

    private_file(
        &path,
        serde_json::to_vec(&serde_json::json!({"default": null, "providers": {}}))
            .unwrap()
            .as_slice(),
    );
    assert!(settings.load().unwrap().is_some());

    std::fs::write(&path, b"{\"default\": null, \"providers\": {}}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(settings.load().unwrap_err().kind(), "insecure");
    }

    #[cfg(unix)]
    {
        let target = temp.path().join("outside.json");
        private_file(&target, b"{\"default\": null, \"providers\": {}}");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(settings.load().unwrap_err().kind(), "insecure");
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(not(unix))]
    let _ = std::fs::remove_file(&path);

    std::fs::create_dir(&path).unwrap();
    assert_eq!(settings.load().unwrap_err().kind(), "insecure");
    std::fs::remove_dir(&path).unwrap();

    let oversized = vec![b' '; MAX_SETTINGS_BYTES + 1];
    private_file(&path, &oversized);
    assert_eq!(settings.load().unwrap_err().kind(), "oversized");
}

#[test]
fn reset_removes_the_overlay_idempotently() {
    let temp = tempfile::tempdir().unwrap();
    let base = catalog();
    let settings = ProviderSettings::new(temp.path().join("data"), base.clone());
    settings.save(&catalog()).unwrap();
    assert!(settings.path().is_file());
    settings.reset().unwrap();
    assert!(!settings.path().exists());
    assert!(settings.load().unwrap().is_none());
    settings.reset().unwrap();
    assert_eq!(value(settings.base()), value(&base));
}

#[cfg(unix)]
#[test]
fn insecure_data_directory_is_refused_instead_of_widened() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = ProviderSettings::new(&data, catalog());
    assert_eq!(settings.save(&catalog()).unwrap_err().kind(), "insecure");
    assert!(!settings.path().exists());
    assert_eq!(
        std::fs::metadata(&data).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn revision_is_content_addressed_stable_and_restart_safe() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    let baseline = settings.revision().unwrap();
    assert!(baseline.starts_with("config:"));
    assert_eq!(baseline.len(), "config:".len() + 64);
    assert_eq!(baseline, settings.config_revision().unwrap());

    let first = settings.save_revision(&catalog()).unwrap();
    assert_eq!(first.len(), 64);
    assert!(!first.starts_with("config:"));
    assert_eq!(settings.revision().unwrap(), first);
    let bytes = std::fs::read(settings.path()).unwrap();
    assert_eq!(first, format!("{:x}", Sha256::digest(&bytes)));

    // A fresh owner pointing at the same directory produces the same revision,
    // exactly as a restarted process would.
    let reopened = ProviderSettings::new(&data, catalog());
    assert_eq!(reopened.revision().unwrap(), first);
    // Re-saving identical content is byte-identical and keeps the revision.
    assert_eq!(settings.save_revision(&catalog()).unwrap(), first);

    let mut changed = catalog();
    changed.providers.get_mut("alpha").unwrap().name = "Changed provider".into();
    let second = settings.save_revision(&changed).unwrap();
    assert_ne!(second, first);
    assert_eq!(settings.revision().unwrap(), second);
}

#[test]
fn revision_uses_the_config_baseline_when_the_file_is_not_effective() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    private_dir(&data);
    let settings = ProviderSettings::new(&data, catalog());
    let baseline = settings.config_revision().unwrap();
    assert_eq!(settings.revision().unwrap(), baseline);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Insecure mode is rejected by startup, so the configured baseline stays
        // the effective revision.
        std::fs::write(settings.path(), serde_json::to_vec(&catalog()).unwrap()).unwrap();
        std::fs::set_permissions(settings.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(settings.revision().unwrap(), baseline);
        std::fs::set_permissions(settings.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Malformed and unknown-field files are also ineffective.
    std::fs::write(settings.path(), b"{ not json").unwrap();
    assert_eq!(settings.revision().unwrap(), baseline);
    std::fs::write(settings.path(), br#"{"unknown":true}"#).unwrap();
    assert_eq!(settings.revision().unwrap(), baseline);
}
