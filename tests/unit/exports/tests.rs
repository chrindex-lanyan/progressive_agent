use super::*;
use crate::bundle::RedactionMode;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::atomic::AtomicUsize;

struct Fixture {
    root: tempfile::TempDir,
    service: Arc<ExportService>,
    store: Arc<Mutex<Storage>>,
    session: Uuid,
    asset: AssetRef,
    failures: Arc<AtomicUsize>,
}
fn fixture(settings: ExportSettings) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let mut storage = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "../../not a filename")
        .unwrap()
        .id;
    let asset = storage
        .put_asset(b"historical replay asset must survive exports")
        .unwrap();
    let store = Arc::new(Mutex::new(storage));
    let failures = Arc::new(AtomicUsize::new(0));
    let count = failures.clone();
    let callback_store = store.clone();
    let (events, _) = broadcast::channel(16);
    let service = ExportService::new(
        store.clone(),
        &root.path().join("data"),
        settings,
        events,
        Arc::new(move || {
            // A failure callback must never reenter Core while holding Store.
            assert!(callback_store.try_lock().is_ok());
            count.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .unwrap();
    Fixture {
        root,
        service,
        store,
        session,
        asset,
        failures,
    }
}
fn archive(value: &Value) -> AssetRef {
    serde_json::from_value(value["archive"].clone()).unwrap()
}
fn product(f: &Fixture, operation: Uuid) -> std::path::PathBuf {
    f.root.path().join("data/exports").join(zip_name(operation))
}
fn assert_asset(f: &Fixture) {
    assert_eq!(
        f.store.lock().unwrap().read_asset(&f.asset).unwrap(),
        b"historical replay asset must survive exports"
    );
}
async fn download(f: &Fixture, operation: Uuid, reference: AssetRef) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let page = f
            .service
            .read(f.session, operation, reference.clone(), offset, 257)
            .await
            .unwrap();
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        offset = page["next_offset"].as_u64().unwrap();
        if page["eof"] == true {
            break;
        }
    }
    assert_eq!(bytes.len() as u64, reference.bytes);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), reference.sha256);
    bytes
}
struct GateGuard(Arc<TestGate>);
impl std::ops::Deref for GateGuard {
    type Target = TestGate;
    fn deref(&self) -> &TestGate {
        &self.0
    }
}
impl Drop for GateGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}
fn gate(service: &ExportService, stage: &'static str) -> GateGuard {
    let gate = TestGate::new();
    *service.hooks.gate.lock().unwrap() = Some((stage, gate.clone()));
    GateGuard(gate)
}
fn launch(f: &Fixture, operation: Uuid) -> JoinHandle<Result<Value, RpcError>> {
    let service = f.service.clone();
    let session = f.session;
    tokio::spawn(async move {
        service
            .export(session, operation, ExportOptions::default())
            .await
    })
}
async fn cleanup(service: &Arc<ExportService>) {
    let service = service.clone();
    tokio::task::spawn_blocking(move || service.cleanup_expired())
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn settings_are_pure_strict_and_bounded() {
    let settings: ExportSettings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(settings.ttl_seconds, 3600);
    assert_eq!(settings.max_concurrent, 2);
    assert_eq!(settings.max_cached_exports, 32);
    assert_eq!(settings.max_cache_bytes, 64 * MIB);
    assert_eq!(settings.max_build_seconds, 60);
    settings.validate().unwrap();
    assert!(serde_json::from_value::<ExportSettings>(json!({"fault":true})).is_err());
    for value in [
        json!({"ttl_seconds":0}),
        json!({"ttl_seconds":604801}),
        json!({"max_concurrent":0}),
        json!({"max_concurrent":9}),
        json!({"max_cached_exports":0}),
        json!({"max_cached_exports":257}),
        json!({"max_cache_bytes":16*MIB-1}),
        json!({"max_cache_bytes":512*MIB+1}),
        json!({"max_build_seconds":0}),
        json!({"max_build_seconds":601}),
    ] {
        assert!(
            serde_json::from_value::<ExportSettings>(value)
                .unwrap()
                .validate()
                .is_err()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_and_redacted_verify_without_changing_replay_assets() {
    let f = fixture(ExportSettings::default());
    for redaction in [RedactionMode::Full, RedactionMode::MetadataOnly] {
        let operation = Uuid::new_v4();
        let value = f
            .service
            .export(f.session, operation, ExportOptions { redaction })
            .await
            .unwrap();
        assert_eq!(value["export_id"], json!(operation));
        assert_eq!(value["temporary"], true);
        assert_eq!(value["not_full_backup"], true);
        assert_eq!(value["redacted"], redaction == RedactionMode::MetadataOnly);
        let expected_name = format!(
            "{}{}.zip",
            f.session,
            if redaction == RedactionMode::MetadataOnly {
                "-redacted"
            } else {
                ""
            }
        );
        assert_eq!(value["filename"], expected_name);
        let bytes = download(&f, operation, archive(&value)).await;
        bundle::verify_bundle(&bytes).unwrap();
        let event = f
            .store
            .lock()
            .unwrap()
            .event_status(f.session, operation)
            .unwrap()
            .unwrap();
        assert_eq!(event.kind, "session.exported");
        assert_eq!(event.payload["archive"], value["archive"]);
        assert!(
            event.seq.parse::<u64>().unwrap()
                > value["cutoff_seq"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
        );
        assert_eq!(
            fs::metadata(product(&f, operation))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_asset(&f);
    }
    assert_eq!(
        fs::metadata(f.root.path().join("data/exports"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
    assert_eq!(f.failures.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_same_operation_builds_and_audits_once() {
    let f = fixture(ExportSettings::default());
    let hold = gate(&f.service, "before_build");
    let operation = Uuid::new_v4();
    let first = launch(&f, operation);
    hold.reached().await;
    let mut duplicate = Box::pin(
        f.service
            .export(f.session, operation, ExportOptions::default()),
    );
    assert!(futures_util::poll!(duplicate.as_mut()).is_pending());
    assert_eq!(
        f.service
            .export(
                f.session,
                operation,
                ExportOptions {
                    redaction: RedactionMode::MetadataOnly
                }
            )
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        f.service
            .export(Uuid::new_v4(), operation, ExportOptions::default())
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        f.service.status(f.session, operation).await.unwrap()["state"],
        "building"
    );
    hold.release();
    let a = first.await.unwrap().unwrap();
    let b = duplicate.await.unwrap();
    assert_eq!(a, b);
    assert_eq!(f.service.hooks.builds.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.store
            .lock()
            .unwrap()
            .events(f.session, 0, 1000)
            .unwrap()
            .iter()
            .filter(|event| event.event_id == operation)
            .count(),
        1
    );
    assert_eq!(
        f.service.cancel(f.session, operation).unwrap()["effective"],
        false
    );
    assert_eq!(
        f.service.cancel(f.session, operation).unwrap()["state"],
        "ready"
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_and_verify_run_after_the_store_snapshot_is_released() {
    let f = fixture(ExportSettings::default());
    let original = {
        let mut store = f.store.lock().unwrap();
        let original = store.read_asset(&f.asset).unwrap();
        let now = utc_now();
        let rendered = crate::context::render_injected(
            crate::journal::InputOrigin::OperatorVerification,
            &now,
            &now,
            std::str::from_utf8(&original).unwrap(),
        )
        .unwrap();
        let input = Uuid::new_v4();
        assert!(matches!(
            store.append(EventDraft {
                event_id: input,
                session_id: f.session,
                kind: "user.message".into(),
                created_at: now.clone(),
                payload: json!({
                    "input_id":input,"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),
                    "origin":"operator_verification","created_at":now,"injected_at":rendered.injected_at,
                    "timezone":"UTC","rendering_version":1,"message":rendered.message,
                    "original_content_asset":f.asset
                }),
            }),
            AppendOutcome::Committed(_)
        ));
        original
    };
    let hold = gate(&f.service, "building");
    let operation = Uuid::new_v4();
    let task = launch(&f, operation);
    hold.reached().await;
    assert_eq!(f.service.hooks.snapshot_scans.load(Ordering::SeqCst), 1);
    let built = gate(&f.service, "after_build");
    let appended = Uuid::new_v4();
    let cutoff_before = tokio::task::block_in_place(|| {
        let mut store = f.store.try_lock().expect("snapshot must release Storage");
        let last = store
            .events(f.session, 0, 1000)
            .unwrap()
            .last()
            .unwrap()
            .seq
            .clone();
        match store.append(EventDraft {
            event_id: appended,
            session_id: f.session,
            kind: "audit.note".into(),
            created_at: utc_now(),
            payload: json!({"type":"concurrent_append_during_export"}),
        }) {
            AppendOutcome::Committed(event) => {
                assert_eq!(event.seq, (last.parse::<u64>().unwrap() + 1).to_string())
            }
            _ => panic!("concurrent append was not committed"),
        }
        // Keep Storage held until dependency I/O, compression and verification
        // all finish. A per-asset Store acquisition would block at this point.
        hold.release();
        tokio::runtime::Handle::current()
            .block_on(tokio::time::timeout(
                Duration::from_secs(5),
                built.reached(),
            ))
            .expect("build including the required asset must finish while Storage is held");
        last
    });
    built.release();
    let value = task.await.unwrap().unwrap();
    // The bundle is bound to the snapshot cutoff, not to the append that raced
    // with the lock-free build.
    assert_eq!(value["cutoff_seq"], json!(cutoff_before));
    assert_eq!(
        value["event_count"],
        json!(cutoff_before.parse::<u64>().unwrap())
    );
    let bytes = download(&f, operation, archive(&value)).await;
    bundle::verify_bundle(&bytes).unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    use std::io::Read as _;
    let mut dependency = Vec::new();
    archive
        .by_name(&format!("assets/{}", f.asset.sha256))
        .unwrap()
        .read_to_end(&mut dependency)
        .unwrap();
    assert_eq!(dependency, original);
    let mut events = String::new();
    archive
        .by_name("events.jsonl")
        .unwrap()
        .read_to_string(&mut events)
        .unwrap();
    assert!(!events.contains(&appended.to_string()));
    let last_event: JournalEvent = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(last_event.seq, cutoff_before);
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_spanning_multiple_old_pages_still_exports_and_verifies() {
    let f = fixture(ExportSettings::default());
    let mut appended = 0_u64;
    {
        let mut store = f.store.lock().unwrap();
        for _ in 0..1_100 {
            match store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: f.session,
                kind: "audit.note".into(),
                created_at: utc_now(),
                payload: json!({"type":"bulk_export_fixture"}),
            }) {
                AppendOutcome::Committed(_) => appended += 1,
                _ => panic!("fixture append was not committed"),
            }
        }
    }
    let operation = Uuid::new_v4();
    let value = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    // session.created plus every appended event, read in one verified snapshot.
    assert_eq!(value["event_count"], json!(appended + 1));
    let bytes = download(&f, operation, archive(&value)).await;
    bundle::verify_bundle(&bytes).unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut events = String::new();
    {
        use std::io::Read as _;
        archive
            .by_name("events.jsonl")
            .unwrap()
            .read_to_string(&mut events)
            .unwrap();
    }
    assert_eq!(events.lines().count() as u64, appended + 1);
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_before_build_and_after_build_cleans_products() {
    for stage in ["before_build", "after_build", "before_commit"] {
        let f = fixture(ExportSettings::default());
        let hold = gate(&f.service, stage);
        let operation = Uuid::new_v4();
        let task = launch(&f, operation);
        hold.reached().await;
        let reference = AssetRef {
            sha256: "0".repeat(64),
            bytes: 0,
        };
        assert!(
            f.service
                .read(f.session, operation, reference, 0, 64)
                .await
                .is_err()
        );
        let response = f.service.cancel(f.session, operation).unwrap();
        assert_eq!(response["effective"], true);
        assert_eq!(response["state"], "cancellation_requested");
        hold.release();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "export_cancelled");
        assert!(!product(&f, operation).exists());
        let event = f
            .store
            .lock()
            .unwrap()
            .event_status(f.session, operation)
            .unwrap()
            .unwrap();
        assert_eq!(event.kind, "audit.note");
        assert_eq!(event.payload["type"], "export_operation");
        assert_eq!(event.payload["outcome"], "cancelled");
        assert!(event.payload.get("error").is_none());
        assert_asset(&f);
        assert!(f.service.drain(Duration::from_secs(5)).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalizing_cancel_cannot_claim_successful_cancellation() {
    let f = fixture(ExportSettings::default());
    let hold = gate(&f.service, "finalizing");
    let operation = Uuid::new_v4();
    let task = launch(&f, operation);
    hold.reached().await;
    let cancel = f.service.cancel(f.session, operation).unwrap();
    assert_eq!(cancel["effective"], false);
    assert_eq!(cancel["state"], "finishing");
    hold.release();
    let value = task.await.unwrap().unwrap();
    bundle::verify_bundle(&download(&f, operation, archive(&value)).await).unwrap();
    assert_eq!(
        f.service.cancel(f.session, operation).unwrap()["state"],
        "ready"
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_request_does_not_abandon_worker_and_timeout_cooperates() {
    let f = fixture(ExportSettings::default());
    let hold = gate(&f.service, "after_build");
    let operation = Uuid::new_v4();
    let request = launch(&f, operation);
    hold.reached().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let job = f.service.jobs.lock().unwrap().entries[&operation]
        .job
        .clone();
    // Deterministically inject the supervisor's deadline action, not wall time.
    f.service.request_timeout(&job);
    assert!(job.cancel.is_cancelled());
    hold.release();
    let error = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "export_timeout");
    assert!(!product(&f, operation).exists());
    assert_eq!(
        f.store
            .lock()
            .unwrap()
            .event_status(f.session, operation)
            .unwrap()
            .unwrap()
            .payload["outcome"],
        "timed_out"
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
    assert!(f.service.tasks.lock().unwrap().handles.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_between_precheck_and_open_is_not_storage_corruption() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let f = fixture(ExportSettings {
            ttl_seconds: 1,
            ..Default::default()
        });
        let operation = Uuid::new_v4();
        let value = f
            .service
            .export(f.session, operation, ExportOptions::default())
            .await
            .unwrap();
        let gate = TestGate::new();
        struct Release(Arc<TestGate>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = Release(gate.clone());
        *f.service.hooks.gate.lock().unwrap() = Some(("before_asset_read", gate.clone()));
        let reader = {
            let service = f.service.clone();
            let reference = archive(&value);
            let session = f.session;
            tokio::spawn(async move { service.read(session, operation, reference, 0, 64).await })
        };
        gate.reached().await;
        f.service.clock.advance_ms.store(1001, Ordering::SeqCst);
        cleanup(&f.service).await;
        assert!(!product(&f, operation).exists());
        gate.release();
        let error = reader.await.unwrap().unwrap_err();
        assert!(error.message.contains("unavailable"));
        assert_eq!(f.failures.load(Ordering::SeqCst), 0);
        assert!(!f.service.failed.load(Ordering::SeqCst));
        *f.service.hooks.gate.lock().unwrap() = None;
        assert!(
            f.service
                .export(f.session, Uuid::new_v4(), ExportOptions::default())
                .await
                .is_ok()
        );
        assert_asset(&f);
        assert!(f.service.drain(Duration::from_secs(5)).await);
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monotonic_expiry_rejects_read_before_janitor_and_removes_zip() {
    let f = fixture(ExportSettings {
        ttl_seconds: 1,
        ..ExportSettings::default()
    });
    let operation = Uuid::new_v4();
    let value = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    assert!(product(&f, operation).exists());
    f.service.clock.advance_ms.store(1001, Ordering::SeqCst);
    assert!(
        f.service
            .read(f.session, operation, archive(&value), 0, 64)
            .await
            .is_err()
    );
    assert_eq!(
        f.service.status(f.session, operation).await.unwrap()["state"],
        "expired"
    );
    cleanup(&f.service).await;
    assert!(!product(&f, operation).exists());
    assert!(f.service.jobs.lock().unwrap().entries.is_empty());
    assert_eq!(f.service.jobs.lock().unwrap().charged, 0);
    assert!(
        f.service
            .export(f.session, operation, ExportOptions::default())
            .await
            .unwrap_err()
            .message
            .contains("unavailable")
    );
    assert_asset(&f);
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_cleans_only_cache_and_old_operation_cannot_reexport() {
    let f = fixture(ExportSettings::default());
    let operation = Uuid::new_v4();
    let value = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    let path = product(&f, operation);
    assert!(path.exists());
    assert!(f.service.drain(Duration::from_secs(5)).await);
    let Fixture {
        root,
        service,
        store,
        session,
        asset,
        ..
    } = f;
    drop(service);
    drop(store);
    let store = Arc::new(Mutex::new(
        Storage::open(&root.path().join("data"), root.path()).unwrap(),
    ));
    let (events, _) = broadcast::channel(8);
    let service = ExportService::new(
        store.clone(),
        &root.path().join("data"),
        ExportSettings::default(),
        events,
        Arc::new(|| {}),
    )
    .unwrap();
    assert!(!path.exists());
    assert_eq!(
        service.status(session, operation).await.unwrap()["state"],
        "expired"
    );
    assert!(
        service
            .read(session, operation, archive(&value), 0, 64)
            .await
            .is_err()
    );
    assert!(
        service
            .export(session, operation, ExportOptions::default())
            .await
            .unwrap_err()
            .message
            .contains("unavailable")
    );
    assert_eq!(
        service
            .export(
                session,
                operation,
                ExportOptions {
                    redaction: RedactionMode::MetadataOnly
                }
            )
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(service.hooks.builds.load(Ordering::SeqCst), 0);
    assert_eq!(
        store.lock().unwrap().read_asset(&asset).unwrap(),
        b"historical replay asset must survive exports"
    );
    assert!(service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_entry_and_byte_reservations_are_bounded() {
    for settings in [
        ExportSettings {
            max_concurrent: 1,
            ..ExportSettings::default()
        },
        ExportSettings {
            max_cached_exports: 1,
            ..ExportSettings::default()
        },
        ExportSettings {
            max_cache_bytes: 16 * MIB,
            ..ExportSettings::default()
        },
    ] {
        let f = fixture(settings);
        let hold = gate(&f.service, "before_build");
        let first = Uuid::new_v4();
        let task = launch(&f, first);
        hold.reached().await;
        assert_eq!(f.service.jobs.lock().unwrap().charged, RESERVATION);
        assert_eq!(
            f.service
                .export(f.session, Uuid::new_v4(), ExportOptions::default())
                .await
                .unwrap_err()
                .code,
            BUSY
        );
        assert_eq!(f.service.jobs.lock().unwrap().entries.len(), 1);
        hold.release();
        task.await.unwrap().unwrap();
        assert!(f.service.jobs.lock().unwrap().charged <= f.service.settings.max_cache_bytes);
        assert!(f.service.drain(Duration::from_secs(5)).await);
    }
    let f = fixture(ExportSettings {
        max_cached_exports: 1,
        ..ExportSettings::default()
    });
    f.service
        .export(f.session, Uuid::new_v4(), ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        f.service
            .export(f.session, Uuid::new_v4(), ExportOptions::default())
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
    let f = fixture(ExportSettings {
        max_cache_bytes: 16 * MIB,
        ..ExportSettings::default()
    });
    f.service
        .export(f.session, Uuid::new_v4(), ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        f.service
            .export(f.session, Uuid::new_v4(), ExportOptions::default())
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_checks_session_reference_bounds_and_hash() {
    let f = fixture(ExportSettings::default());
    let operation = Uuid::new_v4();
    let value = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    let reference = archive(&value);
    assert_eq!(
        f.service
            .read(Uuid::new_v4(), operation, reference.clone(), 0, 64)
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    let mut wrong = reference.clone();
    wrong.sha256 = "0".repeat(64);
    assert_eq!(
        f.service
            .read(f.session, operation, wrong, 0, 64)
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    let mut wrong = reference.clone();
    wrong.bytes += 1;
    assert_eq!(
        f.service
            .read(f.session, operation, wrong, 0, 64)
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(
        f.service
            .read(f.session, operation, reference.clone(), 0, CHUNK + 1)
            .await
            .is_err()
    );
    assert!(
        f.service
            .read(
                f.session,
                operation,
                reference.clone(),
                reference.bytes + 1,
                64
            )
            .await
            .is_err()
    );
    let mut bytes = fs::read(product(&f, operation)).unwrap();
    bytes[0] ^= 1;
    fs::write(product(&f, operation), bytes).unwrap();
    assert_eq!(
        f.service
            .read(f.session, operation, reference, 0, 64)
            .await
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
    assert!(f.failures.load(Ordering::SeqCst) >= 1);
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_download_pages_cross_blocks_and_reject_a_changed_archive() {
    let f = fixture(ExportSettings::default());
    // A deterministic, relatively incompressible audit payload produces a ZIP
    // with at least two full integrity blocks, without any external fixtures.
    let data: String = (0_u32..5_120)
        .map(|i| format!("{:x}", Sha256::digest(i.to_le_bytes())))
        .collect();
    assert!(matches!(
        f.store.lock().unwrap().append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: f.session,
            kind: "audit.note".into(),
            created_at: utc_now(),
            payload: json!({"type":"temporary_page_fixture", "data":data}),
        }),
        AppendOutcome::Committed(_)
    ));
    let operation = Uuid::new_v4();
    let value = f
        .service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    let reference = archive(&value);
    let path = product(&f, operation);
    let mut bytes = fs::read(&path).unwrap();
    bundle::verify_bundle(&bytes).unwrap();
    assert!(bytes.len() > 2 * ASSET_BLOCK_BYTES);
    for offset in [
        ASSET_BLOCK_BYTES - 9,
        2 * ASSET_BLOCK_BYTES - 9,
        bytes.len() - 7,
        bytes.len(),
    ] {
        let page = f
            .service
            .read(f.session, operation, reference.clone(), offset as u64, 97)
            .await
            .unwrap();
        let end = (offset + 97).min(bytes.len());
        assert_eq!(page["bytes"], bytes.len());
        assert_eq!(page["next_offset"], end);
        assert_eq!(page["eof"], end == bytes.len());
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
            bytes[offset..end]
        );
    }
    // Same size and inode, but a changed version must not serve even a page
    // whose content is intact. Set a distinct mtime even on coarse filesystems.
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        f.service
            .read(f.session, operation, reference, 0, 97)
            .await
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_event_identity_cannot_be_reused() {
    let f = fixture(ExportSettings::default());
    let foreign = Uuid::new_v4();
    assert!(matches!(
        f.store.lock().unwrap().append(EventDraft {
            event_id: foreign,
            session_id: f.session,
            kind: "audit.note".into(),
            created_at: utc_now(),
            payload: json!({"type":"another_operation"}),
        }),
        AppendOutcome::Committed(_)
    ));
    assert_eq!(
        f.service
            .export(f.session, foreign, ExportOptions::default())
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(!product(&f, foreign).exists());
    let other = f
        .store
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "other")
        .unwrap()
        .id;
    let operation = Uuid::new_v4();
    f.service
        .export(f.session, operation, ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        f.service.status(other, operation).await.unwrap_err().code,
        CONFLICT
    );
    assert_eq!(
        f.service.cancel(other, operation).unwrap_err().code,
        CONFLICT
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_audit_never_delivers_and_callback_runs_without_store_lock() {
    let f = fixture(ExportSettings::default());
    f.service.hooks.indeterminate.store(true, Ordering::SeqCst);
    let operation = Uuid::new_v4();
    assert_eq!(
        f.service
            .export(f.session, operation, ExportOptions::default())
            .await
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
    assert!(!product(&f, operation).exists());
    assert!(f.failures.load(Ordering::SeqCst) >= 1);
    assert!(f.service.failed.load(Ordering::SeqCst));
    assert!(
        f.service
            .export(f.session, Uuid::new_v4(), ExportOptions::default())
            .await
            .is_err()
    );
    assert!(f.service.drain(Duration::from_secs(5)).await);
    assert_asset(&f);
}

#[test]
fn startup_preserves_unknown_symlink_and_hardlink_entries() {
    for attack in ["unknown", "symlink", "hardlink", "directory_symlink"] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let store = Arc::new(Mutex::new(Storage::open(&data, root.path()).unwrap()));
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        fs::write(&sentinel, b"do not delete or modify").unwrap();
        fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o600)).unwrap();
        let cache = data.join("exports");
        if attack == "directory_symlink" {
            symlink(&outside, &cache).unwrap();
        } else {
            fs::create_dir(&cache).unwrap();
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
            let name = cache.join(zip_name(Uuid::new_v4()));
            match attack {
                "unknown" => fs::write(cache.join("user-notes.txt"), b"keep me").unwrap(),
                "symlink" => symlink(&sentinel, &name).unwrap(),
                "hardlink" => fs::hard_link(&sentinel, &name).unwrap(),
                _ => unreachable!(),
            }
        }
        let (events, _) = broadcast::channel(8);
        assert!(
            ExportService::new(
                store,
                &data,
                ExportSettings::default(),
                events,
                Arc::new(|| {})
            )
            .is_err()
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"do not delete or modify");
        if attack == "unknown" {
            assert_eq!(fs::read(cache.join("user-notes.txt")).unwrap(), b"keep me");
        }
        assert!(fs::symlink_metadata(&cache).is_ok());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_drain_future_keeps_worker_owned_for_later_drain() {
    let f = fixture(ExportSettings::default());
    let hold = gate(&f.service, "after_build");
    let operation = Uuid::new_v4();
    let request = launch(&f, operation);
    hold.reached().await;
    let mut drain = Box::pin(f.service.drain(Duration::from_secs(60)));
    assert!(futures_util::poll!(drain.as_mut()).is_pending());
    drop(drain);
    assert!(!f.service.tasks.lock().unwrap().handles.is_empty());
    hold.release();
    assert!(request.await.unwrap().is_err());
    assert!(f.service.drain(Duration::from_secs(5)).await);
    assert!(f.service.tasks.lock().unwrap().handles.is_empty());
    assert!(!product(&f, operation).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_download_symlink_and_hardlink_are_never_followed() {
    for hardlink in [false, true] {
        let f = fixture(ExportSettings::default());
        let operation = Uuid::new_v4();
        let value = f
            .service
            .export(f.session, operation, ExportOptions::default())
            .await
            .unwrap();
        let path = product(&f, operation);
        let bytes = fs::read(&path).unwrap();
        let outside = f.root.path().join("outside.zip");
        fs::write(&outside, &bytes).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();
        if hardlink {
            fs::hard_link(&outside, &path).unwrap();
        } else {
            symlink(&outside, &path).unwrap();
        }
        assert!(
            f.service
                .read(f.session, operation, archive(&value), 0, CHUNK)
                .await
                .is_err()
        );
        assert_eq!(fs::read(&outside).unwrap(), bytes);
        assert!(f.service.drain(Duration::from_secs(5)).await);
    }
}

#[test]
fn startup_validates_entire_listing_before_deleting_controlled_stale_files() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let store = Arc::new(Mutex::new(Storage::open(&data, root.path()).unwrap()));
    let cache = data.join("exports");
    fs::create_dir(&cache).unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
    let zip = cache.join(zip_name(Uuid::new_v4()));
    let part = cache.join(format!("{}.part", Uuid::new_v4()));
    for path in [&zip, &part] {
        fs::write(path, b"stale cache").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let unknown = cache.join("user-notes.txt");
    fs::write(&unknown, b"user owned").unwrap();
    let (events, _) = broadcast::channel(8);
    assert!(
        ExportService::new(
            store.clone(),
            &data,
            ExportSettings::default(),
            events.clone(),
            Arc::new(|| {})
        )
        .is_err()
    );
    assert!(zip.exists() && part.exists() && unknown.exists());
    fs::remove_file(&unknown).unwrap(); // Test owner explicitly removes its own unknown file.
    let service = ExportService::new(
        store,
        &data,
        ExportSettings::default(),
        events,
        Arc::new(|| {}),
    )
    .unwrap();
    assert!(!zip.exists() && !part.exists());
    assert!(service.tasks.lock().unwrap().handles.is_empty()); // new starts no task.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_cancels_builders_and_drains_its_only_janitor() {
    let f = fixture(ExportSettings::default());
    f.service.start();
    f.service.start();
    assert_eq!(f.service.tasks.lock().unwrap().handles.len(), 1);
    let hold = gate(&f.service, "after_build");
    let operation = Uuid::new_v4();
    let task = launch(&f, operation);
    hold.reached().await;
    f.service.shutdown();
    assert!(
        f.service.jobs.lock().unwrap().entries[&operation]
            .job
            .cancel
            .is_cancelled()
    );
    hold.release();
    assert!(task.await.unwrap().is_err());
    assert!(f.service.drain(Duration::from_secs(5)).await);
    assert!(f.service.tasks.lock().unwrap().handles.is_empty());
    assert!(!product(&f, operation).exists());
    assert!(
        f.service
            .export(f.session, Uuid::new_v4(), ExportOptions::default())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kb_building_cancel_is_deterministic_and_audits_without_artifact() {
    use crate::kb::{KbLimits, KbScope, KbService};

    let f = fixture(ExportSettings::default());
    let kb = KbService::new(
        f.store.clone(),
        f.root.path(),
        KbLimits::default(),
        Vec::new(),
    )
    .unwrap();
    kb.install_exports(f.service.clone()).unwrap();
    let category = kb
        .handle(
            "kb.category.create",
            json!({"scope":"workspace","name":"Cancel Root"}),
            "test-subject",
        )
        .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    kb.handle(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"cancel item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
        "test-subject",
    )
    .unwrap();

    let hold = gate(&f.service, "before_kb_build");
    let operation = Uuid::new_v4();
    let admitted = kb
        .handle(
            "kb.export",
            json!({"scope":"workspace","confirm":true,"operation_id":operation}),
            "test-subject",
        )
        .unwrap();
    assert_eq!(admitted["state"], "building");
    hold.reached().await;
    assert_eq!(
        kb.handle(
            "kb.export.status",
            json!({"scope":"workspace","export_id":operation}),
            "test-subject",
        )
        .unwrap()["state"],
        "building"
    );
    let cancel = kb
        .handle(
            "kb.export.cancel",
            json!({"scope":"workspace","export_id":operation}),
            "test-subject",
        )
        .unwrap();
    assert_eq!(cancel["effective"], true);
    assert_eq!(cancel["state"], "cancellation_requested");
    assert_eq!(cancel["cancellation_requested"], true);
    assert_eq!(
        kb.handle(
            "kb.export.status",
            json!({"scope":"workspace","export_id":operation}),
            "test-subject",
        )
        .unwrap()["state"],
        "cancellation_requested"
    );
    hold.release();
    let cancelled = loop {
        let status = kb
            .handle(
                "kb.export.status",
                json!({"scope":"workspace","export_id":operation}),
                "test-subject",
            )
            .unwrap();
        if status["state"] == "cancelled" {
            break status;
        }
        assert!(
            !matches!(
                status["state"].as_str(),
                Some("ready" | "failed" | "timed_out" | "expired")
            ),
            "unexpected terminal state: {status}"
        );
        tokio::task::yield_now().await;
    };
    assert!(cancelled.get("archive").is_none());
    assert!(cancelled.get("filename").is_none());
    assert!(!product(&f, operation).exists());
    let reference = AssetRef {
        sha256: "0".repeat(64),
        bytes: 0,
    };
    assert!(
        kb.handle(
            "kb.export.asset",
            json!({
                "scope":"workspace","export_id":operation,"reference":reference
            }),
            "test-subject",
        )
        .is_err()
    );
    let audits = f
        .store
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    let (action, audit) = audits
        .iter()
        .find(|(action, value)| action == "kb.export" && value["outcome"] == "cancelled")
        .expect("kb cancellation audit");
    assert_eq!(action, "kb.export");
    assert_eq!(audit["code"], "kb_export_cancelled");
    assert_eq!(audit["temporary"], true);
    assert!(audit.get("archive").is_none());
    assert!(f.service.drain(Duration::from_secs(5)).await);
}
