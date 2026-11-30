use super::*;

#[test]
fn empty_registry_reports_zero_usage() {
    let registry = ClientRegistry::new(4);
    assert_eq!(registry.limit(), 4);
    assert_eq!(registry.len(), 0);
    assert!(registry.is_empty());
    assert!(!registry.contains(Uuid::new_v4(), Uuid::new_v4()));
}

#[test]
#[should_panic(expected = "client capacity")]
fn zero_capacity_is_a_startup_error() {
    let _ = ClientRegistry::new(0);
}

#[test]
fn capacity_is_shared_and_a_fifth_client_is_rejected() {
    let mut registry = ClientRegistry::new(4);
    let instance = Uuid::new_v4();
    for index in 0..4 {
        let client = registry
            .open(instance, &format!("client-{index}"))
            .expect("slot is available");
        assert!(registry.contains(instance, client));
    }
    assert_eq!(registry.len(), 4);
    assert!(!registry.is_empty());

    let error = registry
        .open(instance, "client-4")
        .expect_err("a fifth client must be rejected");
    assert_eq!(error.code, CAPACITY_FULL);
    assert!(!error.message.contains("client-4"));
    let data = error.data.expect("capacity error carries occupancy data");
    assert_eq!(data["limit"], json!(4));
    assert_eq!(data["active"], json!(4));
    assert_eq!(registry.len(), 4);
}

#[test]
fn reopening_the_same_key_is_idempotent_at_capacity() {
    let mut registry = ClientRegistry::new(1);
    let instance = Uuid::new_v4();
    let first = registry.open(instance, "webui").expect("first client");
    let again = registry
        .open(instance, "webui")
        .expect("repeated open is idempotent");
    assert_eq!(first, again);
    assert_eq!(registry.len(), 1);

    let error = registry
        .open(instance, "other")
        .expect_err("a different key competes for capacity");
    assert_eq!(error.code, CAPACITY_FULL);
    assert_eq!(registry.len(), 1);
}

#[test]
fn plugin_instances_share_capacity_but_not_keys() {
    let mut registry = ClientRegistry::new(2);
    let first_plugin = Uuid::new_v4();
    let second_plugin = Uuid::new_v4();

    let first = registry
        .open(first_plugin, "shared-key")
        .expect("first client");
    let second = registry
        .open(second_plugin, "shared-key")
        .expect("second client");
    assert_ne!(first, second);
    assert_eq!(registry.len(), 2);
    assert!(registry.contains(first_plugin, first));
    assert!(registry.contains(second_plugin, second));
    assert!(!registry.contains(first_plugin, second));
    assert!(!registry.contains(second_plugin, first));

    let error = registry
        .open(second_plugin, "third")
        .expect_err("capacity is shared");
    assert_eq!(error.code, CAPACITY_FULL);
    assert_eq!(error.data.expect("occupancy data")["active"], json!(2));
}

#[test]
fn closing_a_client_from_another_instance_is_refused_without_removal() {
    let mut registry = ClientRegistry::new(2);
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let client = registry.open(owner, "webui").expect("client");

    let error = registry
        .close(other, client)
        .expect_err("foreign reference is refused");
    assert_eq!(error.code, CLIENT_CLOSED);
    assert!(!error.message.contains("webui"));
    assert!(registry.contains(owner, client));
    assert_eq!(registry.len(), 1);

    assert!(registry.close(owner, client).expect("the owner may close"));
    assert!(!registry.contains(owner, client));
    assert!(registry.is_empty());
}

#[test]
fn repeated_and_unknown_closes_are_no_ops() {
    let mut registry = ClientRegistry::new(3);
    let instance = Uuid::new_v4();
    let client = registry.open(instance, "webui").expect("client");

    assert!(
        registry
            .close(instance, client)
            .expect("first close releases the slot")
    );
    assert!(
        !registry
            .close(instance, client)
            .expect("second close is a no-op")
    );
    assert!(
        !registry
            .close(instance, Uuid::new_v4())
            .expect("unknown reference is a no-op")
    );
    assert_eq!(registry.len(), 0);
    assert!(registry.is_empty());

    let reopened = registry
        .open(instance, "webui")
        .expect("capacity was released");
    assert_ne!(reopened, client);
    assert!(registry.contains(instance, reopened));
}

#[test]
fn clearing_an_instance_reclaims_only_its_clients() {
    let mut registry = ClientRegistry::new(4);
    let leaving = Uuid::new_v4();
    let staying = Uuid::new_v4();
    let first = registry.open(leaving, "one").expect("client");
    let second = registry.open(leaving, "two").expect("client");
    let retained = registry.open(staying, "one").expect("client");

    assert_eq!(registry.clear_instance(leaving), 2);
    assert_eq!(registry.len(), 1);
    assert!(!registry.contains(leaving, first));
    assert!(!registry.contains(leaving, second));
    assert!(registry.contains(staying, retained));
    assert_eq!(registry.clear_instance(leaving), 0);
    assert_eq!(registry.clear_instance(Uuid::new_v4()), 0);

    // A restarted instance gets capacity back and starts a fresh mapping.
    let restarted = registry
        .open(leaving, "one")
        .expect("the slot was released");
    assert_ne!(restarted, first);
    assert_eq!(registry.len(), 2);
}

#[test]
fn invalid_keys_are_rejected_without_echoing_them() {
    let mut registry = ClientRegistry::new(2);
    let instance = Uuid::new_v4();
    let secret = "pa-live-SECRET-0815";

    for key in [
        String::new(),
        String::from("   \t\r\n"),
        String::from("left\0right"),
        format!("{secret}\0suffix"),
    ] {
        let error = registry
            .open(instance, &key)
            .expect_err("invalid key is rejected");
        assert_eq!(error.code, -32602);
        assert!(!error.message.contains(secret));
        assert!(!error.message.contains(key.as_str()) || key.is_empty());
    }
    assert_eq!(registry.len(), 0, "invalid keys must not consume capacity");

    let too_long = "z".repeat(MAX_KEY_BYTES + 1);
    let error = registry
        .open(instance, &too_long)
        .expect_err("oversized key is rejected");
    assert_eq!(error.code, -32602);
    assert!(!error.message.contains(too_long.as_str()));
    let data = error.data.expect("length error carries the limit");
    assert_eq!(data["max_key_bytes"], json!(MAX_KEY_BYTES));
    assert_eq!(registry.len(), 0);

    let boundary = "y".repeat(MAX_KEY_BYTES);
    let client = registry
        .open(instance, &boundary)
        .expect("exactly the byte limit is allowed");
    assert!(registry.contains(instance, client));

    // Four-byte characters: the limit counts bytes, not characters.
    let multibyte = "\u{1F980}".repeat(MAX_KEY_BYTES / 4);
    let multibyte_client = registry
        .open(instance, &multibyte)
        .expect("256 bytes of UTF-8 is allowed");
    assert_ne!(client, multibyte_client);
    assert_eq!(registry.len(), 2);
}

#[test]
fn debug_reports_occupancy_without_client_keys() {
    let mut registry = ClientRegistry::new(4);
    let instance = Uuid::new_v4();
    registry
        .open(instance, "SECRET-KEY-MARKER")
        .expect("client");

    let debug = format!("{registry:?}");
    assert!(!debug.contains("SECRET-KEY-MARKER"));
    assert!(debug.contains("limit: 4"));
    assert!(debug.contains("len: 1"));
}
