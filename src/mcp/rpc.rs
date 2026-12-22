//! JSON-RPC messages: errors, answers and matching them to their requests.

use crate::util::truncate;
use anyhow::anyhow;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{Mutex, oneshot};

pub(super) fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[derive(Debug)]
pub(super) enum RpcError {
    /// JSON-RPC error object.
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// Non-JSON-RPC HTTP failure.
    Http {
        status: u16,
        body: String,
    },
    Other(anyhow::Error),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Rpc { code, message, .. } => write!(f, "MCP error {code}: {message}"),
            RpcError::Http { status, body } => write!(f, "MCP HTTP {status}: {}", truncate(body, 300)),
            RpcError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for RpcError {
    fn from(e: anyhow::Error) -> Self {
        RpcError::Other(e)
    }
}

pub(super) fn response_to_result(msg: Value) -> Result<Value, RpcError> {
    if let Some(err) = msg.get("error") {
        return Err(RpcError::Rpc {
            code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: err.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
            data: err.get("data").cloned(),
        });
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

/// Correlates responses with requests on a full-duplex channel (stdio, HTTP+SSE).
#[derive(Default)]
pub(super) struct Mux {
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
}

impl Mux {
    /// Registers a request before it is sent. The answer goes to the receiver.
    pub(super) async fn expect(&self, id: &Value) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id_key(id), tx);
        rx
    }

    /// Waits for the answer to request `id`.
    pub(super) async fn answer(&self, id: &Value, rx: oneshot::Receiver<Value>, timeout: Duration) -> Result<Value, RpcError> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(response)) => response_to_result(response),
            Ok(Err(_)) => Err(anyhow!("MCP server closed the connection").into()),
            Err(_) => {
                self.forget(id).await;
                Err(anyhow!("MCP request timed out").into())
            }
        }
    }

    /// Gives up on a request.
    pub(super) async fn forget(&self, id: &Value) {
        self.pending.lock().await.remove(&id_key(id));
    }

    /// Returns a reply for server-initiated requests.
    pub(super) async fn dispatch(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
        match (id, method) {
            (Some(id), None) => {
                if let Some(tx) = self.pending.lock().await.remove(&id_key(&id)) {
                    let _ = tx.send(msg);
                }
                None
            }
            (Some(id), Some(method)) => Some(server_request_reply(&id, &method)),
            _ => None, // notification
        }
    }
}

pub(super) fn server_request_reply(id: &Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("client does not support {method}")}})
    }
}
