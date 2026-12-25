use super::*;
use crate::plugin_registry::RuntimeSnapshot;

async fn fixture() -> (
    tempfile::TempDir,
    Arc<Core>,
    Uuid,
    Arc<crate::plugin_supervisor::PluginSupervisor>,
) {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let mut store = Storage::open(&data, temp.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "browser").unwrap().id;
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        Default::default(),
    )
    .await
    .unwrap();
    let supervisor = core.configure_worker_plugins(data).unwrap();
    let plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    assert!(
        supervisor
            .registry()
            .ensure_preset_plugins(Some(&plugins))
            .is_empty()
    );
    core.initialized();
    (temp, core, session, supervisor)
}

#[tokio::test]
async fn browser_control_follows_operator_and_enabled_preset_without_exposing_worker_management() {
    let (_temp, core, session, supervisor) = fixture().await;
    let panel = |info: Value| {
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("browser.control"))
    };
    let args = json!({"session_id":session,"action":"frame"});
    assert!(!panel(
        core.business("system.info", json!({})).await.unwrap()
    ));
    assert_eq!(
        core.business("browser.control", args.clone())
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
    supervisor
        .registry()
        .dispatch_rpc(
            "plugin.enable",
            json!({"id":"browser"}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    let info = core.business("system.info", json!({})).await.unwrap();
    assert!(
        !info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("plugin.install"))
    );
    assert!(panel(info));
    assert!(!panel(
        core.business_with_access("system.info", json!({}), "untrusted", false)
            .await
            .unwrap()
    ));
    assert_eq!(
        core.business_with_access("browser.control", args.clone(), "untrusted", false)
            .await
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    assert_eq!(
        core.business(
            "browser.control",
            json!({"session_id":session,"action":"evaluate"})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    assert_eq!(
        core.business(
            "browser.control",
            json!({"session_id":Uuid::new_v4(),"action":"frame"})
        )
        .await
        .unwrap_err()
        .code,
        wire::NOT_FOUND
    );
    supervisor
        .registry()
        .dispatch_rpc(
            "plugin.disable",
            json!({"id":"browser"}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    assert!(!panel(
        core.business("system.info", json!({})).await.unwrap()
    ));
    supervisor.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a local Chromium and the bundled pa-browser binary"]
async fn cancelling_a_browser_tool_preserves_takeover_until_archive() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    let (_temp, core, session, supervisor) = fixture().await;
    for (method, params) in [
        (
            "plugin.config.set",
            json!({"id":"browser","expected_revision":0,"values":{"headless":true}}),
        ),
        ("plugin.enable", json!({"id":"browser"})),
    ] {
        supervisor
            .registry()
            .dispatch_rpc(method, params, &RuntimeSnapshot::default())
            .unwrap();
    }
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", site.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = site.accept().await {
            tokio::spawn(async move {
                let _ = socket.read(&mut [0u8; 1024]).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    core.business(
        "browser.control",
        json!({"session_id":session,"action":"navigate","url":origin}),
    )
    .await
    .unwrap();
    let hanging = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow = format!("http://{}", hanging.local_addr().unwrap());
    let cancel = CancellationToken::new();
    let call = supervisor.invoke_tool_with_context(
        "plugin_browser__browser",
        json!({"action":"navigate","url":slow}),
        None,
        json!({"session_id":Uuid::new_v4()}),
        cancel.clone(),
    );
    let (error, _connection) = tokio::join!(call, async {
        let socket = tokio::time::timeout(std::time::Duration::from_secs(15), hanging.accept())
            .await
            .unwrap()
            .unwrap();
        cancel.cancel();
        socket
    });
    assert_eq!(error.err().unwrap().message, "plugin tool cancelled");
    let frame = json!({"session_id":session,"action":"frame"});
    assert_eq!(
        core.business("browser.control", frame.clone())
            .await
            .unwrap()["takeover"],
        true
    );
    core.runtime()
        .unwrap()
        .lifecycle(
            session,
            Uuid::new_v4(),
            crate::journal::SessionAction::Archive,
        )
        .await
        .unwrap();
    let state = supervisor
        .call_daemon_rpc(
            "browser",
            "browser.control",
            frame,
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(state["active"], false);
    server.abort();
    supervisor.shutdown().await;
}

#[tokio::test]
#[ignore = "build the pa-browser executable next to the test binaries first"]
async fn browser_operator_rpc_reaches_the_daemon_without_journaling_private_input() {
    let (_temp, core, session, supervisor) = fixture().await;
    supervisor
        .registry()
        .dispatch_rpc(
            "plugin.enable",
            json!({"id":"browser"}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    let loopback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", loopback.local_addr().unwrap());
    core.plugin_running(
        Uuid::new_v4(),
        &wire::PluginReady {
            plugin_type: "access".into(),
            endpoint: endpoint.clone(),
            authentication: "configured_token".into(),
        },
    );
    let count = || {
        core.storage
            .lock()
            .unwrap()
            .events(session, 0, 100)
            .unwrap()
            .len()
    };
    let before = count();
    let frame = core
        .business(
            "browser.control",
            json!({"session_id":session,"action":"frame"}),
        )
        .await
        .unwrap();
    assert_eq!(frame["active"], false);
    let error = core
        .business(
            "browser.control",
            json!({"session_id":session,"action":"navigate","url":endpoint,"webui_port":1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message, "browser_origin_denied");
    let error = core
        .business(
            "browser.control",
            json!({"session_id":session,"action":"type","text":"private input"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message, "browser_not_active");
    assert_eq!(before, count());
    supervisor
        .registry()
        .dispatch_rpc(
            "plugin.disable",
            json!({"id":"browser"}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    core.reconcile_worker_tool("browser").await;
    let mut snapshot = RuntimeSnapshot::default();
    supervisor.apply_snapshot(&mut snapshot);
    assert_eq!(snapshot.managed["browser"].runtime_state, "stopped");
    supervisor.shutdown().await;
}
