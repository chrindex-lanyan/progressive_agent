//! Explicit settings check. Never share a profile, session or target with real work.
use std::{path::Path, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use crate::{executable, launch};

pub(super) async fn dependency(dir: &Path) -> Value {
    let mut status = executable::dependency();
    if status["browser"].is_null() {
        return status;
    }
    status["verified"] = json!(false);
    let Ok(Ok((mut instance, mut socket))) = timeout(
        Duration::from_secs(8),
        launch::launch(dir, true, None, &Default::default()),
    )
    .await
    else {
        return status;
    };
    status["verified"] = json!(
        timeout(Duration::from_secs(2), handshake(&mut socket))
            .await
            .unwrap_or(false)
    );
    let close = async {
        let _ = socket
            .send(Message::text(r#"{"id":2,"method":"Browser.close"}"#))
            .await;
        let _ = instance.child.wait().await;
    };
    if timeout(Duration::from_secs(2), close).await.is_err() {
        let _ = instance.child.kill().await;
    }
    status
}

async fn handshake(socket: &mut launch::Socket) -> bool {
    if socket
        .send(Message::text(r#"{"id":1,"method":"Browser.getVersion"}"#))
        .await
        .is_err()
    {
        return false;
    }
    while let Some(Ok(message)) = socket.next().await {
        if let Ok(reply) = serde_json::from_slice::<Value>(&message.into_data())
            && reply["id"] == 1
        {
            return reply["result"]["protocolVersion"].is_string();
        }
    }
    false
}
