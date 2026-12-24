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
use progressive_agent::mcp::{McpCallResult, McpClient, McpServerConfig, McpTransportError};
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
