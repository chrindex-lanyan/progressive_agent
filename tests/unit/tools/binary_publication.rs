use super::*;
use std::cell::RefCell;

thread_local! {
    static AFTER_STAGE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(super) fn after_stage() {
    if let Some(hook) = AFTER_STAGE.with(|hook| hook.take()) {
        hook();
    }
}

#[test]
fn binary_publication_creates_and_conditionally_replaces_exact_bytes() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let host = ToolHost::new(root.path(), ToolSettings::default()).unwrap();
    let path = root.path().join("binary");
    let cancel = CancellationToken::new();
    let first = b"\x00\xff\x89\x0d\x0a";
    let second = b"\x80\x81\x00\xff";
    let target = host.inner.resolve("binary".into(), true).unwrap();
    let _writer = target_lock(&target).unwrap().try_lock_owned().unwrap();

    let created = host
        .inner
        .publish_bytes(&target, true, None, first, &cancel, None)
        .unwrap();
    assert_eq!(created["sha256"], hash(first));
    assert_eq!(created["size"], first.len());
    assert_eq!(created["created"], true);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), first);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let (error, effect) = host
        .inner
        .publish_bytes(&target, true, None, second, &cancel, None)
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(!effect);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), first);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o754)).unwrap();
    let target = host.inner.resolve("binary".into(), false).unwrap();
    let (error, effect) = host
        .inner
        .publish_bytes(&target, false, Some(&hash(second)), second, &cancel, None)
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(!effect);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), first);

    let updated = host
        .inner
        .publish_bytes(&target, false, Some(&hash(first)), second, &cancel, None)
        .unwrap();
    assert_eq!(updated["sha256"], hash(second));
    assert_eq!(updated["size"], second.len());
    assert_eq!(updated["created"], false);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), second);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn binary_publication_expired_or_cancelled_before_staging_has_no_effect() {
    let root = tempfile::tempdir().unwrap();
    let host = ToolHost::new(root.path(), ToolSettings::default()).unwrap();
    let cancel = CancellationToken::new();
    let target = host.inner.resolve("binary".into(), true).unwrap();
    let _writer = target_lock(&target).unwrap().try_lock_owned().unwrap();

    let (error, effect) = host
        .inner
        .publish_bytes(
            &target,
            true,
            None,
            b"\x00\xff",
            &cancel,
            Some(std::time::Instant::now()),
        )
        .unwrap_err();
    assert_eq!(error.code, "timeout");
    assert!(!effect);

    cancel.cancel();
    let (error, effect) = host
        .inner
        .publish_bytes(&target, true, None, b"\x00\xff", &cancel, None)
        .unwrap_err();
    assert_eq!(error.code, "cancelled");
    assert!(!effect);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn binary_publication_create_conflict_after_staging_has_no_effect() {
    let root = tempfile::tempdir().unwrap();
    let host = ToolHost::new(root.path(), ToolSettings::default()).unwrap();
    let target = host.inner.resolve("binary".into(), true).unwrap();
    let _writer = target_lock(&target).unwrap().try_lock_owned().unwrap();

    let dir = root.path().to_owned();
    AFTER_STAGE.with(|hook| {
        let previous = hook.replace(Some(Box::new(move || {
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            std::fs::write(dir.join("binary"), b"external").unwrap();
        })));
        assert!(previous.is_none());
    });

    let (error, effect) = host
        .inner
        .publish_bytes(
            &target,
            true,
            None,
            b"\x00\xff",
            &CancellationToken::new(),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(!effect);
    assert_eq!(
        std::fs::read(root.path().join("binary"))
            .unwrap()
            .as_slice(),
        b"external"
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn binary_publication_overwrite_cas_conflict_after_staging_has_no_effect() {
    let root = tempfile::tempdir().unwrap();
    let host = ToolHost::new(root.path(), ToolSettings::default()).unwrap();
    let path = root.path().join("binary");
    std::fs::write(&path, b"original").unwrap();
    let target = host.inner.resolve("binary".into(), false).unwrap();
    let _writer = target_lock(&target).unwrap().try_lock_owned().unwrap();

    let dir = root.path().to_owned();
    AFTER_STAGE.with(|hook| {
        let previous = hook.replace(Some(Box::new(move || {
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
            std::fs::write(dir.join("binary"), b"external-update").unwrap();
        })));
        assert!(previous.is_none());
    });

    let (error, effect) = host
        .inner
        .publish_bytes(
            &target,
            false,
            Some(&hash(b"original")),
            b"staged-replacement",
            &CancellationToken::new(),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(!effect, "pre-rename CAS conflict must report no effect");
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), b"external-update");
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        1,
        "staged temp file must be cleaned up before returning"
    );
}
