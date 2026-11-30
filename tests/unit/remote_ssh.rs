use super::*;
use crate::history_access::{HistoryAccess, SourcePermission};

pub(crate) fn settings() -> RemoteSshSettings {
    let mut blob = Vec::new();
    for value in [b"ssh-ed25519".as_slice(), &[42u8; 32]] {
        blob.extend_from_slice(&(value.len() as u32).to_be_bytes());
        blob.extend_from_slice(value);
    }
    let config = ConnectionConfig {
        host: "fixture.invalid".into(),
        port: 22,
        user: "reader".into(),
        identity_file: "/nonexistent/private-credential-reference".into(),
        host_key_type: "ssh-ed25519".into(),
        host_key_base64: STANDARD.encode(&blob),
        host_key_sha256: format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob))),
        authorization_scope: AuthorizationScope::AccountReadonly,
        allow_execute: false,
        allow_write: false,
    };
    RemoteSshSettings {
        ssh_program: Some("/nonexistent/ssh".into()),
        connections: [("fixture".into(), config)].into(),
    }
}
#[test]
fn configuration_is_pure_closed_and_redacted_and_hash_binds_every_field() {
    let settings = settings();
    settings.validate().unwrap();
    assert!(RemoteSshSettings::default().validate().is_ok());
    let original = settings.resolve().unwrap()["fixture"]
        .configuration_sha256
        .clone();
    for field in 0..8 {
        let mut changed = settings.clone();
        let c = changed.connections.get_mut("fixture").unwrap();
        match field {
            0 => c.host = "other.invalid".into(),
            1 => c.port = 2222,
            2 => c.user = "other".into(),
            3 => c.identity_file = "/other/key".into(),
            4 => changed.ssh_program = Some("/other/ssh".into()),
            5 => {
                let mut blob = STANDARD.decode(&c.host_key_base64).unwrap();
                *blob.last_mut().unwrap() = 43;
                c.host_key_base64 = STANDARD.encode(&blob);
                c.host_key_sha256 =
                    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)));
            }
            6 => {
                let value = changed.connections.remove("fixture").unwrap();
                changed.connections.insert("other".into(), value);
            }
            _ => c.host = "127.0.0.1".into(),
        }
        let resolved = changed.resolve().unwrap();
        assert!(
            resolved
                .values()
                .all(|c| c.configuration_sha256 != original)
        );
    }
    let resolved = settings.resolve().unwrap();
    for debug in [
        format!("{settings:?}"),
        format!("{:?}", settings.connections["fixture"]),
        format!("{:?}", resolved["fixture"]),
    ] {
        assert!(!debug.contains("private-credential-reference"));
    }
    let source = resolved["fixture"].source(Uuid::new_v4());
    let json = serde_json::to_value(SourcePermission::remote_ssh(source)).unwrap();
    assert!(json.get("ssh").is_some());
    assert_eq!(json["access"], "ssh_read");
    assert!(!json.to_string().contains("credential"));
    let mut invalid = json;
    invalid["ssh"]["identity_file"] = serde_json::json!("secret");
    assert!(serde_json::from_value::<SourcePermission>(invalid).is_err());
}
#[test]
#[cfg(target_os = "linux")]
fn execute_requires_opt_in_a_matching_grant_scope_and_old_sources_default_off() {
    let (creator, workspace, consumer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut settings = settings();
    let base = settings.resolve().unwrap()["fixture"]
        .configuration_sha256
        .clone();
    settings
        .connections
        .get_mut("fixture")
        .unwrap()
        .allow_execute = true;
    let resolved = settings.resolve().unwrap();
    assert_ne!(resolved["fixture"].configuration_sha256, base);
    let source = resolved["fixture"].source(workspace);
    assert!(source.execute);
    assert_eq!(source.required_scopes().to_vec(), vec!["read", "execute"]);
    assert_eq!(source.grant_scope(), "read_execute");

    let mut old = serde_json::to_value(&source).unwrap();
    old.as_object_mut().unwrap().remove("execute");
    let parsed: RemoteSshSource = serde_json::from_value(old).unwrap();
    assert!(!parsed.execute);
    assert_eq!(parsed.grant_scope(), "read");

    let (sender, _) = tokio::sync::broadcast::channel(8);
    let access = HistoryAccess::new(sender);
    access.install_remote_ssh(&settings).unwrap();
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                &source.configuration_sha256,
                &["read".to_string()],
                access.prepare_generation().unwrap(),
            )
            .is_err()
    );
    let grant = access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string(), "execute".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(grant.scope, "read_execute");
    assert!(grant.source.execute);
}

#[test]
#[cfg(target_os = "linux")]
fn write_requires_account_readwrite_and_a_matching_grant_scope() {
    let (creator, workspace, consumer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut settings = settings();
    let base = settings.resolve().unwrap()["fixture"]
        .configuration_sha256
        .clone();
    {
        let config = settings.connections.get_mut("fixture").unwrap();
        config.authorization_scope = AuthorizationScope::AccountReadwrite;
        config.allow_write = true;
    }
    let resolved = settings.resolve().unwrap();
    assert_ne!(resolved["fixture"].configuration_sha256, base);
    let source = resolved["fixture"].source(workspace);
    assert!(source.write && !source.execute);
    assert_eq!(source.required_scopes().to_vec(), vec!["read", "write"]);
    assert_eq!(source.grant_scope(), "read_write");

    let mut old = serde_json::to_value(&source).unwrap();
    old.as_object_mut().unwrap().remove("write");
    let parsed: RemoteSshSource = serde_json::from_value(old).unwrap();
    assert!(!parsed.write);
    assert_eq!(parsed.grant_scope(), "read");

    let mut invalid = settings.clone();
    invalid
        .connections
        .get_mut("fixture")
        .unwrap()
        .authorization_scope = AuthorizationScope::AccountReadonly;
    assert!(invalid.validate().is_err());

    let (sender, _) = tokio::sync::broadcast::channel(8);
    let access = HistoryAccess::new(sender);
    access.install_remote_ssh(&settings).unwrap();
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                &source.configuration_sha256,
                &["read".to_string()],
                access.prepare_generation().unwrap(),
            )
            .is_err()
    );
    let grant = access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string(), "write".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(grant.scope, "read_write");
    assert!(grant.source.write && !grant.source.execute);
}

#[test]
fn rejects_fingerprint_unknown_options_and_ambiguous_targets() {
    for value in [
        "-option",
        "host%name",
        "host name",
        "user@host",
        "host/path",
        "[::1]",
        "a..b",
    ] {
        let mut s = settings();
        s.connections.get_mut("fixture").unwrap().host = value.into();
        assert!(s.validate().is_err());
    }
    for path in ["key", "/a/../key", "/a//key", "/a/./key", "/key\n"] {
        let mut s = settings();
        s.connections.get_mut("fixture").unwrap().identity_file = path.into();
        assert!(s.validate().is_err());
    }
    let mut s = settings();
    s.connections
        .get_mut("fixture")
        .unwrap()
        .host_key_sha256
        .push('x');
    assert!(s.validate().is_err());
    assert!(toml::from_str::<RemoteSshSettings>("ssh_options = []").is_err());
    let mut s = settings();
    for n in 0..8 {
        s.connections
            .insert(format!("extra{n}"), s.connections["fixture"].clone());
    }
    assert!(s.validate().is_err());
}
#[test]
#[cfg(target_os = "linux")]
fn exact_bound_authority_cannot_revive_after_regrant_but_history_can() {
    let (sender, _) = tokio::sync::broadcast::channel(8);
    let access = HistoryAccess::new(sender);
    access.install_remote_ssh(&settings()).unwrap();
    let (creator, workspace, consumer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let source = access.configured_remote_ssh(workspace).pop().unwrap();
    assert!(
        access
            .capture_remote_ssh(workspace, consumer, "fixture")
            .is_err()
    );
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                "wrong",
                &["read".to_string()],
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
    let grant = access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let captured = access
        .capture_remote_ssh(workspace, consumer, "fixture")
        .unwrap();
    access
        .load_dependencies(workspace, consumer, Default::default())
        .unwrap();
    access
        .admit_bound_remote_ssh(workspace, consumer, &captured)
        .unwrap();
    assert!(
        access
            .capture_remote_ssh(Uuid::new_v4(), consumer, "fixture")
            .is_err()
    );
    assert!(
        access
            .capture_remote_ssh(workspace, Uuid::new_v4(), "fixture")
            .is_err()
    );
    assert!(
        access
            .revoke_remote_ssh(Uuid::new_v4(), grant.grant_id)
            .is_err()
    );
    access.revoke_remote_ssh(creator, grant.grant_id).unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
    let fresh = access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_ne!(grant.grant_id, fresh.grant_id);
    assert!(
        access
            .check_bound_remote_ssh(workspace, consumer, &captured)
            .is_err()
    );
    access.check_consumer(workspace, consumer).unwrap();
    access.clear_client(creator);
    assert!(access.check_consumer(workspace, consumer).is_err());
    let (sender, _) = tokio::sync::broadcast::channel(8);
    let restarted = HistoryAccess::new(sender);
    restarted.install_remote_ssh(&settings()).unwrap();
    restarted
        .load_dependencies(
            workspace,
            consumer,
            [SourcePermission::remote_ssh(source)].into(),
        )
        .unwrap();
    assert!(restarted.check_consumer(workspace, consumer).is_err());
}
#[test]
#[cfg(target_os = "linux")]
fn lifecycle_fence_invalidates_preparation_and_revokes_session_grants() {
    let (sender, _) = tokio::sync::broadcast::channel(8);
    let access = Arc::new(HistoryAccess::new(sender));
    access.install_remote_ssh(&settings()).unwrap();
    let (creator, workspace, consumer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let source = access.configured_remote_ssh(workspace).pop().unwrap();
    let generation = access.prepare_generation().unwrap();
    let mut fence = access.fence(consumer).unwrap();
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                &source.configuration_sha256,
                &["read".to_string()],
                generation
            )
            .is_err()
    );
    fence.commit().unwrap();
    drop(fence);
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                &source.configuration_sha256,
                &["read".to_string()],
                generation
            )
            .is_err()
    );
    access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let mut fence = access.fence(consumer).unwrap();
    assert!(access.remote_ssh_sources(workspace, consumer).is_err());
    fence.commit().unwrap();
    drop(fence);
    assert!(
        access
            .remote_ssh_sources(workspace, consumer)
            .unwrap()
            .is_empty()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn same_endpoint_with_changed_credential_reference_does_not_authorize_old_history() {
    let workspace = Uuid::new_v4();
    let consumer = Uuid::new_v4();
    let creator = Uuid::new_v4();
    let old = settings().resolve().unwrap()["fixture"].source(workspace);
    let mut changed = settings();
    changed
        .connections
        .get_mut("fixture")
        .unwrap()
        .identity_file = "/new/credential-reference".into();
    let (sender, _) = tokio::sync::broadcast::channel(8);
    let access = HistoryAccess::new(sender);
    access.install_remote_ssh(&changed).unwrap();
    let current = access.configured_remote_ssh(workspace).pop().unwrap();
    assert_ne!(old.configuration_sha256, current.configuration_sha256);
    assert!(
        access
            .grant_remote_ssh(
                creator,
                workspace,
                consumer,
                "fixture",
                &old.configuration_sha256,
                &["read".to_string()],
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
    access
        .grant_remote_ssh(
            creator,
            workspace,
            consumer,
            "fixture",
            &current.configuration_sha256,
            &["read".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access
        .load_dependencies(
            workspace,
            consumer,
            [SourcePermission::remote_ssh(old)].into(),
        )
        .unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
}
