//! Local MCP servers that hold the tool result until the client answers a ping.
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::stream;
use progressive_agent::mcp::{
    McpCallResult, McpClient, McpManager, McpServerConfig, McpServerSaveInput, McpSettings,
    McpSettingsStore, McpTransportError,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type Events = Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>;

fn open_stream(events: &Events, first: String) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(first).unwrap();
    *events.lock().unwrap() = Some(tx);
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|msg| (Ok::<_, std::io::Error>(msg), rx))
    });
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn legacy_stream(State(events): State<Events>) -> Response {
    open_stream(&events, "event: endpoint\ndata: /messages\n\n".into())
}

async fn handle_post(
    State(events): State<Events>,
    uri: Uri,
    headers: HeaderMap,
    Json(msg): Json<Value>,
) -> Response {
    let id = &msg["id"];
    let legacy = uri.path() == "/messages";
    if !legacy
        && msg["method"] != "initialize"
        && headers.get("mcp-session-id").and_then(|s| s.to_str().ok()) != Some("session-1")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let reply = match msg["method"].as_str() {
        Some("initialize") => {
            let version = if legacy { "2024-11-05" } else { "2025-03-26" };
            let init = json!({"jsonrpc":"2.0","id":id,"result":{
                "protocolVersion":version,"capabilities":{"tools":{}},
                "serverInfo":{"name":"local","version":"1"}
            }});
            if !legacy {
                return ([("mcp-session-id", "session-1")], Json(init)).into_response();
            }
            init
        }
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{
            "name":"slow","inputSchema":{"type":"object"}
        }]}}),
        Some("tools/call") if uri.path() == "/wrong-id" => json!({
            "jsonrpc":"2.0", "id":id.as_u64().unwrap()+1, "result":{"content":[]}
        }),
        Some("tools/call") => {
            // The two peers may use the same request ID independently.
            let ping = json!({"jsonrpc":"2.0","method":"ping","id":id});
            if !legacy {
                return open_stream(&events, format!("data: {ping}\r\n\r\n"));
            }
            ping
        }
        None if msg["result"] == json!({}) => json!({"jsonrpc":"2.0","id":id,"result":{
            "content":[{"type":"text","text":"已完成"}]
        }}),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    if let Some(tx) = events.lock().unwrap().as_ref() {
        tx.send(format!("data: {reply}\n\n")).unwrap();
        StatusCode::ACCEPTED.into_response()
    } else {
        Json(reply).into_response()
    }
}

#[tokio::test]
async fn renaming_preserves_the_connection_tools_and_managed_token() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let endpoint = move |uri: Uri, headers: HeaderMap, msg: Json<Value>| {
        if msg["method"] == "initialize" {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        handle_post(State(Events::default()), uri, headers, msg)
    };
    let app = Router::new().route("/mcp", post(endpoint));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let manager = McpManager::new(dir.path().into(), McpSettings::default());
    let mut input = McpServerSaveInput {
        id: "notes".into(),
        url: Some(url),
        bearer_token: Some("test-only".into()),
        ..Default::default()
    };
    let saved = manager.settings_save(0, vec![input.clone()]).await.unwrap();
    assert_eq!(
        saved["servers"][0]["status"], "ready",
        "{}",
        saved["servers"][0]["last_error"]
    );
    input.bearer_token = None;
    input.display_name = Some("  项目笔记  ".into());
    let renamed = manager.settings_save(1, vec![input.clone()]).await.unwrap();
    let entry = &renamed["servers"][0];
    assert_eq!(entry["display_name"], "项目笔记");
    assert_eq!(entry["server_name"], "local");
    assert_eq!(entry["id"], "notes");
    assert_eq!(entry["has_bearer_token"], true);
    assert!(manager.find_tool("mcp__notes__slow").is_some());
    // A client predating display names omits the field on save.
    input.display_name = None;
    manager.settings_save(2, vec![input.clone()]).await.unwrap();
    let reloaded = McpSettingsStore::load(dir.path().into(), McpSettings::default());
    let notes = &reloaded.effective().servers["notes"];
    assert_eq!(notes.display_name.as_deref(), Some("项目笔记"));
    assert_eq!(
        notes.resolve_bearer_token().unwrap().as_deref(),
        Some("test-only")
    );
    input.display_name = Some(String::new());
    let cleared = manager.settings_save(3, vec![input.clone()]).await.unwrap();
    assert!(cleared["servers"][0]["display_name"].is_null());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    input.timeout_ms = Some(12_000);
    manager.settings_save(4, vec![input]).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    manager.shutdown().await;
    server.abort();
}

async fn call_tool(endpoint: &str) -> Result<McpCallResult, McpTransportError> {
    let app = Router::new()
        .route("/mcp", post(handle_post))
        .route("/wrong-id", post(handle_post))
        .route("/legacy", get(legacy_stream))
        .route("/messages", post(handle_post))
        .with_state(Events::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = McpServerConfig {
        url: Some(format!("http://{address}/{endpoint}")),
        timeout_ms: Some(2000),
        ..Default::default()
    };
    let (client, _, tools) = McpClient::connect(&cfg, None, CancellationToken::new())
        .await
        .unwrap();
    let result = client
        .call_tool(&tools[0].name, json!({}), CancellationToken::new())
        .await;
    client.close().await;
    server.abort();
    result
}

#[tokio::test]
async fn streamable_http_answers_ping_before_tool_result() {
    assert_eq!(call_tool("mcp").await.unwrap().content_text, "已完成");
}

#[tokio::test]
async fn legacy_sse_answers_ping_before_tool_result() {
    assert_eq!(call_tool("legacy").await.unwrap().content_text, "已完成");
}

#[tokio::test]
async fn http_does_not_accept_another_calls_json_result() {
    assert!(matches!(
        call_tool("wrong-id").await,
        Err(McpTransportError::Protocol(_))
    ));
}
