#![cfg(unix)]

use super::*;
use std::os::unix::fs::PermissionsExt;

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn write_key(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    private_file(path);
}

fn private_file(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn none(_: &str) -> Option<String> {
    None
}

fn value(key: &'static str) -> impl Fn(&str) -> Option<String> {
    move |_| Some(key.to_owned())
}

#[test]
fn environment_reference_wins_and_the_file_is_never_inspected() {
    let dir = private_dir();
    // A directory would fail every file check, proving the file is not touched.
    let source = CredentialSource::select(
        "PA_TEST_CREDENTIAL_ENV",
        dir.path().to_str().unwrap(),
        &value("env-secret"),
    )
    .unwrap();
    assert_eq!(source.fingerprint(), CredentialFingerprint::Environment);
    let credential = source.materialize().unwrap();
    assert_eq!(credential.value, "env-secret");
    assert_eq!(credential.fingerprint, CredentialFingerprint::Environment);
}

#[test]
fn blank_or_missing_environment_falls_back_to_the_file() {
    let dir = private_dir();
    let path = dir.path().join("provider.key");
    write_key(&path, b"  file-secret  \n");
    let empty: &(dyn Fn(&str) -> Option<String> + Send + Sync) = &|_| Some(String::new());
    let blank: &(dyn Fn(&str) -> Option<String> + Send + Sync) = &|_| Some("   \t".to_owned());
    let missing: &(dyn Fn(&str) -> Option<String> + Send + Sync) = &none;
    for lookup in [empty, blank, missing] {
        let source =
            CredentialSource::select("PA_TEST_CREDENTIAL_ENV", path.to_str().unwrap(), lookup)
                .unwrap();
        assert!(matches!(
            source.fingerprint(),
            CredentialFingerprint::File(_)
        ));
        assert_eq!(source.materialize().unwrap().value, "file-secret");
    }
}

#[test]
fn absent_sources_are_one_static_not_ready_error() {
    let error = CredentialSource::select("PA_TEST_ABSENT_ENV", "", &none).unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.message, "provider credential unavailable");
    assert!(error.data.is_none());
    let error = CredentialSource::select("", "", &none).unwrap_err();
    assert_eq!(error.message, "provider credential unavailable");
}

#[test]
fn file_reference_requires_a_private_regular_file() {
    let dir = private_dir();
    let path = dir.path().join("provider.key");
    write_key(&path, b"file-secret");

    for mode in [0o644, 0o640, 0o604, 0o400, 0o700] {
        private_file(&path);
        std::fs::write(&path, b"file-secret").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let error = CredentialSource::select("", path.to_str().unwrap(), &none).unwrap_err();
        assert_eq!(error.code, NOT_READY, "mode {mode:o} must be refused");
        assert_eq!(error.message, "provider credential unavailable");
    }

    private_file(&path);
    let target = dir.path().join("outside.key");
    write_key(&target, b"file-secret");
    let link = dir.path().join("provider.link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(CredentialSource::select("", link.to_str().unwrap(), &none).is_err());

    assert!(CredentialSource::select("", dir.path().to_str().unwrap(), &none).is_err());
    assert!(
        CredentialSource::select("", dir.path().join("missing.key").to_str().unwrap(), &none)
            .is_err()
    );
    assert_eq!(
        CredentialSource::select("", path.to_str().unwrap(), &none)
            .unwrap()
            .materialize()
            .unwrap()
            .value,
        "file-secret"
    );

    let hardlink = dir.path().join("provider.hardlink");
    std::fs::hard_link(&path, &hardlink).unwrap();
    assert!(CredentialSource::select("", hardlink.to_str().unwrap(), &none).is_err());
    std::fs::remove_file(&hardlink).unwrap();
}

#[test]
fn fifo_credentials_are_rejected_without_waiting_for_a_writer() {
    const CHILD_PATH: &str = "PA_TEST_CREDENTIAL_FIFO_CHILD";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let error =
            CredentialSource::select("", Path::new(&path).to_str().unwrap(), &none).unwrap_err();
        assert_eq!(error.code, NOT_READY);
        assert_eq!(error.message, "provider credential unavailable");
        return;
    }
    let dir = private_dir();
    let path = dir.path().join("provider.fifo");
    let encoded = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: encoded is a live, NUL-terminated path; mkfifo retains no pointer.
    assert_eq!(unsafe { nix::libc::mkfifo(encoded.as_ptr(), 0o600) }, 0);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "providers::credentials::tests::fifo_credentials_are_rejected_without_waiting_for_a_writer",
        ])
        .env(CHILD_PATH, &path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(
                status.success(),
                "credential child failed: {:?}",
                child.wait_with_output().unwrap()
            );
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("credential selection blocked on a FIFO");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn empty_whitespace_control_and_oversized_contents_are_refused() {
    let dir = private_dir();
    let path = dir.path().join("provider.key");
    for bytes in [
        b"".as_slice(),
        b"   \n\t ".as_slice(),
        b"line\nbreak".as_slice(),
        b"two words".as_slice(),
        b"nul\0secret".as_slice(),
        b"\xff\xfe".as_slice(),
    ] {
        write_key(&path, bytes);
        let refused = CredentialSource::select("", path.to_str().unwrap(), &none)
            .and_then(|source| source.materialize());
        assert!(refused.is_err(), "{bytes:?} must be refused");
    }
    write_key(&path, &vec![b'a'; 8193]);
    assert!(CredentialSource::select("", path.to_str().unwrap(), &none).is_err());
    write_key(&path, &vec![b'a'; 8192]);
    assert!(CredentialSource::select("", path.to_str().unwrap(), &none).is_ok());
}

#[test]
fn identity_tracks_length_and_never_contains_the_secret() {
    let dir = private_dir();
    let path = dir.path().join("provider.key");
    write_key(&path, b"first-secret");
    let first = CredentialSource::select("", path.to_str().unwrap(), &none).unwrap();
    let first_fingerprint = first.fingerprint();
    assert!(format!("{first_fingerprint:?}").contains("File"));
    assert!(!format!("{first_fingerprint:?}").contains("first-secret"));
    let unchanged = CredentialSource::select("", path.to_str().unwrap(), &none).unwrap();
    assert_eq!(unchanged.fingerprint(), first_fingerprint);

    write_key(&path, b"second-secret-is-longer");
    let rewritten = CredentialSource::select("", path.to_str().unwrap(), &none).unwrap();
    assert_ne!(rewritten.fingerprint(), first_fingerprint);
}

#[test]
fn failures_never_reveal_the_path_or_content() {
    let dir = private_dir();
    let path = dir.path().join("private-location-name.key");
    write_key(&path, b"secret-that-must-not-leak");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = CredentialSource::select("", path.to_str().unwrap(), &none).unwrap_err();
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains("private-location-name"));
    assert!(!rendered.contains("secret-that-must-not-leak"));
}
