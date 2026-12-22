//! HTTP transports: Streamable HTTP, and the deprecated HTTP+SSE of 2024-11-05.

use super::config::ServerConfig;
use super::rpc::{Mux, RpcError, id_key, response_to_result, server_request_reply};
use super::sse;
use anyhow::{Result, anyhow, bail};
use futures::StreamExt;
use reqwest::RequestBuilder;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, oneshot};

const ACCEPT: &str = "application/json, text/event-stream";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the HTTP+SSE stream may take to name its endpoint.
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct Http {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session: Mutex<Option<String>>,
    sse: Mutex<Option<Arc<SseChannel>>>,
}

/// The HTTP+SSE transport: requests are POSTed to `endpoint`, answers arrive on one GET stream.
struct SseChannel {
    endpoint: String,
    mux: Arc<Mux>,
    reader: tokio::task::AbortHandle,
}

impl Drop for SseChannel {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Http {
    pub(super) fn new(cfg: &ServerConfig) -> Result<Self> {
        let url = cfg.url.clone().ok_or_else(|| anyhow!("missing url"))?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("MCP url must be http(s)");
        }
        crate::util::ensure_crypto_provider();
        Ok(Self {
            client: reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT).build()?,
            url,
            headers: cfg.headers.clone(),
            session: Mutex::new(None),
            sse: Mutex::new(None),
        })
    }

    /// `req` with the configured headers, then `extra`.
    fn with_headers(&self, req: RequestBuilder, extra: &[(String, String)]) -> RequestBuilder {
        let extra = extra.iter().map(|(k, v)| (k, v));
        self.headers.iter().chain(extra).fold(req, |req, (k, v)| req.header(k, v))
    }

    /// Forgets the session. Returns whether there was one.
    pub(super) async fn drop_session(&self) -> bool {
        self.session.lock().await.take().is_some()
    }

    /// POSTs one JSON-RPC message. Returns the response (for requests) or Null (notifications).
    pub(super) async fn post(&self, msg: &Value, extra: &[(String, String)], timeout: Duration) -> Result<Value, RpcError> {
        if let Some(channel) = self.sse.lock().await.clone() {
            return self.post_to_channel(&channel, msg, timeout).await;
        }
        let mut headers = extra.to_vec();
        if let Some(id) = self.session.lock().await.clone() {
            headers.push(("Mcp-Session-Id".into(), id));
        }
        let req = self.client.post(&self.url).timeout(timeout).header("Accept", ACCEPT);
        let resp = self.with_headers(req, &headers).json(msg).send().await.map_err(|e| RpcError::Other(e.into()))?;
        let status = resp.status();
        if let Some(sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *self.session.lock().await = Some(sid.to_string());
        }
        let is_request = msg.get("id").is_some();
        if status == 202 || (!is_request && status.is_success()) {
            return Ok(Value::Null);
        }
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_lowercase();
        if ctype.starts_with("text/event-stream") && status.is_success() {
            let found = tokio::time::timeout(timeout, self.read_response(resp, &id_key(&msg["id"]), extra))
                .await
                .map_err(|_| RpcError::Other(anyhow!("MCP request timed out")))??;
            return response_to_result(found);
        }
        let body = resp.text().await.map_err(|e| RpcError::Other(e.into()))?;
        let parsed = match serde_json::from_str(&body).ok() {
            Some(Value::Array(a)) => a.into_iter().find(|m| m.get("id") == msg.get("id")),
            other => other,
        };
        match parsed {
            Some(v) if v.get("error").is_some() || (v.get("result").is_some() && status.is_success()) => response_to_result(v),
            _ => Err(RpcError::Http { status: status.as_u16(), body }),
        }
    }

    /// The JSON-RPC response with id `want` from an SSE body. Requests of the server on the
    /// way there (e.g. ping, before 2026) are answered.
    async fn read_response(&self, resp: reqwest::Response, want: &str, extra: &[(String, String)]) -> Result<Value> {
        let mut stream = resp.bytes_stream();
        let mut decoder = sse::Decoder::default();
        while let Some(chunk) = stream.next().await {
            for event in decoder.push(&chunk?) {
                let Ok(msg) = serde_json::from_str::<Value>(&event.data) else { continue };
                let batch = match msg {
                    Value::Array(a) => a,
                    one => vec![one],
                };
                for m in batch {
                    match (m.get("id"), m.get("method").and_then(Value::as_str)) {
                        (Some(id), None) if id_key(id) == want => return Ok(m),
                        (Some(id), Some(method)) => self.reply(&server_request_reply(id, method), extra).await,
                        _ => {}
                    }
                }
            }
        }
        bail!("SSE stream ended without a response")
    }

    /// Sends an answer to a request of the server, in the background.
    async fn reply(&self, answer: &Value, extra: &[(String, String)]) {
        let version = extra.iter().filter(|(k, _)| k.eq_ignore_ascii_case("MCP-Protocol-Version"));
        let session = self.session.lock().await.clone().map(|id| ("Mcp-Session-Id".to_string(), id));
        let headers: Vec<(String, String)> = version.cloned().chain(session).collect();
        let req = self.client.post(&self.url).header("Accept", ACCEPT);
        let sent = self.with_headers(req, &headers).json(answer).send();
        tokio::spawn(async move {
            if let Err(e) = sent.await {
                tracing::debug!("answering an MCP server request: {e:#}");
            }
        });
    }

    /// Switches to the HTTP+SSE transport: opens the stream and waits for its `endpoint` event.
    pub(super) async fn open_sse(&self) -> Result<()> {
        let req = self.client.get(&self.url).header("Accept", "text/event-stream");
        let resp = self.with_headers(req, &[]).send().await?.error_for_status()?;
        let base = reqwest::Url::parse(&self.url)?;
        let mux = Arc::new(Mux::default());
        let (found, endpoint) = oneshot::channel::<String>();
        let reader = tokio::spawn(read_channel(self.client.clone(), resp, base, mux.clone(), found)).abort_handle();
        let endpoint = tokio::time::timeout(ENDPOINT_TIMEOUT, endpoint).await;
        let Ok(Ok(endpoint)) = endpoint else {
            reader.abort();
            bail!("HTTP+SSE: no endpoint event");
        };
        *self.sse.lock().await = Some(Arc::new(SseChannel { endpoint, mux, reader }));
        Ok(())
    }

    async fn post_to_channel(&self, channel: &SseChannel, msg: &Value, timeout: Duration) -> Result<Value, RpcError> {
        let waiting = match msg.get("id") {
            Some(id) => Some((id, channel.mux.expect(id).await)),
            None => None,
        };
        let sent = async {
            let resp = self.with_headers(self.client.post(&channel.endpoint), &[]).json(msg).send().await;
            let resp = resp.map_err(|e| RpcError::Other(e.into()))?;
            match resp.status() {
                s if s.is_success() => Ok(()),
                s => Err(RpcError::Http { status: s.as_u16(), body: resp.text().await.unwrap_or_default() }),
            }
        }
        .await;
        match (waiting, sent) {
            (Some((id, rx)), Ok(())) => channel.mux.answer(id, rx, timeout).await,
            (None, Ok(())) => Ok(Value::Null),
            (waiting, Err(e)) => {
                if let Some((id, _)) = waiting {
                    channel.mux.forget(id).await;
                }
                Err(e)
            }
        }
    }
}

/// Reads the stream of the HTTP+SSE transport: first where to POST, then the messages.
async fn read_channel(client: reqwest::Client, resp: reqwest::Response, base: reqwest::Url, mux: Arc<Mux>, found: oneshot::Sender<String>) {
    let mut found = Some(found);
    let mut endpoint: Option<reqwest::Url> = None;
    let mut decoder = sse::Decoder::default();
    let mut stream = resp.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        for event in decoder.push(&chunk) {
            if event.name == "endpoint" {
                if let Ok(url) = base.join(event.data.trim())
                    && let Some(found) = found.take()
                {
                    // The receiver is gone only when connecting was given up.
                    let _ = found.send(url.to_string());
                    endpoint = Some(url);
                }
            } else if let Ok(msg) = serde_json::from_str::<Value>(&event.data)
                && let Some(reply) = mux.dispatch(msg).await
                && let Some(url) = &endpoint
                && let Err(e) = client.post(url.clone()).json(&reply).send().await
            {
                tracing::debug!("answering an MCP server request: {e:#}");
            }
        }
    }
}
