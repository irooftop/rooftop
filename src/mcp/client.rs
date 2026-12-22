//! One connected MCP server: version negotiation, its tools and calling them.

use super::config::{ServerConfig, Transport};
use super::http::Http;
use super::rpc::RpcError;
use super::stdio::Stdio;
use crate::util::truncate;
use anyhow::{Result, anyhow, bail};
use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

const MODERN_VERSIONS: &[&str] = &["2026-07-28"];
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", SSE_VERSION];
/// The version of the deprecated HTTP+SSE transport.
const SSE_VERSION: &str = "2024-11-05";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CLIENT_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
const ERR_HEADER_MISMATCH: i64 = -32020;
const ERR_MISSING_CAPABILITY: i64 = -32021;
const ERR_UNSUPPORTED_VERSION: i64 = -32022;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

fn client_info() -> Value {
    json!({"name": "iroof.top", "title": "iRoof.top", "version": env!("CARGO_PKG_VERSION")})
}

fn header_safe(v: &str) -> bool {
    !v.is_empty() && v == v.trim() && v.bytes().all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
}

fn encode_header_value(v: &str) -> String {
    if header_safe(v) { v.to_string() } else { format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(v.as_bytes())) }
}

enum Conn {
    Http(Http),
    Stdio(Arc<Stdio>),
}

/// Which generation of the protocol the server speaks, and the agreed version.
#[derive(Debug, Clone, PartialEq)]
enum Era {
    Modern(String),
    Legacy(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
    /// `x-mcp-header` mirrors: (path of property keys, header suffix).
    #[serde(skip)]
    header_params: Vec<(Vec<String>, String)>,
}

pub struct McpClient {
    pub name: String,
    conn: Conn,
    era: Mutex<Era>,
    next_id: AtomicU64,
    pub tools: Vec<McpTool>,
    pub instructions: Option<String>,
    pub protocol_version: String,
    /// Canonical working directory of a stdio server (see [`ServerConfig::workdir`]).
    pub workspace: Option<std::path::PathBuf>,
}

fn pick_modern(supported: &[String]) -> Option<String> {
    MODERN_VERSIONS.iter().find(|v| supported.iter().any(|s| s == *v)).map(|s| s.to_string())
}

fn pick_legacy(supported: &[String]) -> Option<String> {
    LEGACY_VERSIONS.iter().find(|v| supported.iter().any(|s| s == *v)).map(|s| s.to_string())
}

fn supported_from_error(data: &Option<Value>) -> Vec<String> {
    data.as_ref()
        .and_then(|d| d.get("supported"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn is_modern_error(code: i64) -> bool {
    matches!(code, ERR_HEADER_MISMATCH | ERR_MISSING_CAPABILITY | ERR_UNSUPPORTED_VERSION)
}

/// Validates `x-mcp-header` annotations. `Err` means the tool must be excluded.
fn header_params(schema: &Value) -> Result<Vec<(Vec<String>, String)>, String> {
    fn tchar(c: char) -> bool {
        c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
    }
    fn walk(schema: &Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) -> Result<(), String> {
        let Some(obj) = schema.as_object() else { return Ok(()) };
        if let Some(h) = obj.get("x-mcp-header") {
            if path.is_empty() {
                return Err("x-mcp-header on a non statically reachable property".into());
            }
            let h = h.as_str().ok_or("x-mcp-header must be a string")?;
            if h.is_empty() || !h.chars().all(tchar) {
                return Err(format!("invalid x-mcp-header `{h}`"));
            }
            let ty = obj.get("type").and_then(Value::as_str).unwrap_or_default();
            if !matches!(ty, "string" | "integer" | "boolean") {
                return Err(format!("x-mcp-header `{h}` on non-primitive type `{ty}`"));
            }
            if out.iter().any(|(_, x)| x.eq_ignore_ascii_case(h)) {
                return Err(format!("duplicate x-mcp-header `{h}`"));
            }
            out.push((path.clone(), h.to_string()));
        }
        for (key, sub) in obj {
            match key.as_str() {
                "properties" => {
                    if let Some(props) = sub.as_object() {
                        for (name, s) in props {
                            path.push(name.clone());
                            walk(s, path, out)?;
                            path.pop();
                        }
                    }
                }
                "x-mcp-header" => {}
                _ => {
                    // Anything outside a pure `properties` chain must not carry annotations.
                    if contains_header(sub) {
                        return Err(format!("x-mcp-header under `{key}` is not statically reachable"));
                    }
                }
            }
        }
        Ok(())
    }
    fn contains_header(v: &Value) -> bool {
        match v {
            Value::Object(o) => o.contains_key("x-mcp-header") || o.values().any(contains_header),
            Value::Array(a) => a.iter().any(contains_header),
            _ => false,
        }
    }
    let mut out = Vec::new();
    walk(schema, &mut Vec::new(), &mut out)?;
    Ok(out)
}

impl McpClient {
    pub async fn connect(name: &str, cfg: &ServerConfig) -> Result<Self> {
        let transport = cfg.transport();
        let conn = match transport {
            Transport::Stdio => Conn::Stdio(Stdio::spawn(name, cfg).await?),
            Transport::Http | Transport::Sse => Conn::Http(Http::new(cfg)?),
        };
        let workspace = cfg.workdir.as_ref().filter(|_| transport == Transport::Stdio).and_then(|d| d.canonicalize().ok());
        let mut client = Self {
            name: name.to_string(),
            conn,
            era: Mutex::new(Era::Modern(MODERN_VERSIONS[0].into())),
            next_id: AtomicU64::new(1),
            tools: Vec::new(),
            instructions: None,
            protocol_version: String::new(),
            workspace,
        };
        match &client.conn {
            Conn::Http(http) if transport == Transport::Sse => client.initialize_over_sse(http).await?,
            _ => client.negotiate().await?,
        }
        client.protocol_version = match &*client.era.lock().await {
            Era::Modern(v) | Era::Legacy(v) => v.clone(),
        };
        client.tools = client.list_tools().await?;
        Ok(client)
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Era detection: probe with `server/discover`, fall back to `initialize`.
    async fn negotiate(&mut self) -> Result<()> {
        let preferred = MODERN_VERSIONS[0].to_string();
        match self.modern_request(&preferred, "server/discover", json!({}), None, PROBE_TIMEOUT).await {
            Ok(result) => {
                let supported: Vec<String> = result
                    .get("supportedVersions")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                self.instructions = result.get("instructions").and_then(Value::as_str).map(String::from);
                if let Some(v) = pick_modern(&supported).or_else(|| supported.is_empty().then(|| preferred.clone())) {
                    *self.era.lock().await = Era::Modern(v);
                    return Ok(());
                }
                self.initialize(&supported).await
            }
            Err(RpcError::Rpc { code: ERR_UNSUPPORTED_VERSION, data, .. }) => {
                let supported = supported_from_error(&data);
                if let Some(v) = pick_modern(&supported) {
                    *self.era.lock().await = Era::Modern(v);
                    Ok(())
                } else if pick_legacy(&supported).is_some() {
                    self.initialize(&supported).await
                } else {
                    bail!("no mutually supported MCP version (server supports {supported:?})")
                }
            }
            Err(RpcError::Rpc { code, message, .. }) if is_modern_error(code) => {
                bail!("MCP server rejected discovery: {message}")
            }
            Err(e) => {
                tracing::debug!(server = %self.name, "server/discover failed ({e}), falling back to initialize");
                let attempt = self.initialize(&[]).await;
                if attempt.is_err()
                    && let Conn::Http(h) = &self.conn
                {
                    tracing::debug!(server = %self.name, "falling back to deprecated HTTP+SSE transport");
                    return self.initialize_over_sse(h).await;
                }
                attempt
            }
        }
    }

    async fn initialize_over_sse(&self, http: &Http) -> Result<()> {
        http.open_sse().await?;
        self.initialize(&[SSE_VERSION.to_string()]).await
    }

    /// Legacy handshake (2025-11-25 … 2024-11-05).
    async fn initialize(&self, hint: &[String]) -> Result<()> {
        let requested = pick_legacy(hint).unwrap_or_else(|| LEGACY_VERSIONS[0].to_string());
        let msg = json!({
            "jsonrpc": "2.0", "id": self.next_id(), "method": "initialize",
            "params": {"protocolVersion": requested, "capabilities": {}, "clientInfo": client_info()}
        });
        let result = self.send_raw(&msg, &[], REQUEST_TIMEOUT).await.map_err(|e| anyhow!("initialize failed: {e}"))?;
        let version = result.get("protocolVersion").and_then(Value::as_str).unwrap_or_default().to_string();
        if !LEGACY_VERSIONS.contains(&version.as_str()) {
            bail!("server chose unsupported MCP version `{version}`");
        }
        *self.era.lock().await = Era::Legacy(version.clone());
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        self.send_raw(&note, &self.legacy_headers(&version), REQUEST_TIMEOUT).await.map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }

    fn legacy_headers(&self, version: &str) -> Vec<(String, String)> {
        if version == SSE_VERSION { vec![] } else { vec![("MCP-Protocol-Version".into(), version.into())] }
    }

    async fn send_raw(&self, msg: &Value, headers: &[(String, String)], timeout: Duration) -> Result<Value, RpcError> {
        match &self.conn {
            Conn::Http(h) => h.post(msg, headers, timeout).await,
            Conn::Stdio(s) => {
                if msg.get("id").is_some() {
                    s.request(msg.clone(), timeout).await
                } else {
                    s.write(msg).await?;
                    Ok(Value::Null)
                }
            }
        }
    }

    async fn modern_request(
        &self,
        version: &str,
        method: &str,
        mut params: Value,
        tool: Option<&McpTool>,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let meta = params.as_object_mut().expect("params object").entry("_meta").or_insert_with(|| json!({}));
        meta[META_VERSION] = json!(version);
        meta[META_CLIENT_INFO] = client_info();
        meta[META_CLIENT_CAPS] = json!({});
        let mut headers = vec![("MCP-Protocol-Version".to_string(), version.to_string()), ("Mcp-Method".to_string(), method.to_string())];
        if let Some(name) = params.get("name").or(params.get("uri")).and_then(Value::as_str) {
            headers.push(("Mcp-Name".into(), encode_header_value(name)));
        }
        if let Some(tool) = tool {
            for (path, header) in &tool.header_params {
                let mut v = &params["arguments"];
                for k in path {
                    v = &v[k.as_str()];
                }
                let s = match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Bool(b) => Some(b.to_string()),
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
                    _ => None,
                };
                if let Some(s) = s {
                    headers.push((format!("Mcp-Param-{header}"), encode_header_value(&s)));
                }
            }
        }
        let msg = json!({"jsonrpc": "2.0", "id": self.next_id(), "method": method, "params": params});
        let result = self.send_raw(&msg, &headers, timeout).await?;
        if result.get("resultType").and_then(Value::as_str) == Some("input_required") {
            return Err(anyhow!("MCP server requires interactive input (elicitation/sampling), which this client does not provide").into());
        }
        Ok(result)
    }

    async fn request(&self, method: &str, params: Value, tool: Option<&McpTool>) -> Result<Value, RpcError> {
        let era = self.era.lock().await.clone();
        match era {
            Era::Modern(v) => match self.modern_request(&v, method, params.clone(), tool, REQUEST_TIMEOUT).await {
                Err(RpcError::Rpc { code: ERR_UNSUPPORTED_VERSION, data, .. }) => {
                    let v2 = pick_modern(&supported_from_error(&data))
                        .ok_or_else(|| anyhow!("MCP server dropped support for our protocol versions"))?;
                    *self.era.lock().await = Era::Modern(v2.clone());
                    self.modern_request(&v2, method, params, tool, REQUEST_TIMEOUT).await
                }
                other => other,
            },
            Era::Legacy(v) => {
                let msg = json!({"jsonrpc": "2.0", "id": self.next_id(), "method": method, "params": params});
                match self.send_raw(&msg, &self.legacy_headers(&v), REQUEST_TIMEOUT).await {
                    // Session expired: re-initialize once and retry.
                    Err(RpcError::Http { status: 404, .. }) if self.drop_session().await => {
                        self.initialize(std::slice::from_ref(&v)).await?;
                        let msg = json!({"jsonrpc": "2.0", "id": self.next_id(), "method": method, "params": msg["params"]});
                        self.send_raw(&msg, &self.legacy_headers(&v), REQUEST_TIMEOUT).await
                    }
                    other => other,
                }
            }
        }
    }

    /// Forgets the HTTP session. Returns whether there was one.
    async fn drop_session(&self) -> bool {
        match &self.conn {
            Conn::Http(h) => h.drop_session().await,
            Conn::Stdio(_) => false,
        }
    }

    async fn list_tools(&self) -> Result<Vec<McpTool>> {
        let modern_http = matches!(&*self.era.lock().await, Era::Modern(_)) && matches!(self.conn, Conn::Http(_));
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("tools/list", params, None).await.map_err(|e| anyhow!("tools/list: {e}"))?;
            for t in result.get("tools").and_then(Value::as_array).cloned().unwrap_or_default() {
                let name = t.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                if name.is_empty() {
                    continue;
                }
                let schema = t.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"}));
                let hp = if modern_http {
                    match header_params(&schema) {
                        Ok(h) => h,
                        Err(reason) => {
                            tracing::warn!(server = %self.name, tool = %name, "excluding MCP tool: {reason}");
                            continue;
                        }
                    }
                } else {
                    Vec::new()
                };
                tools.push(McpTool {
                    title: t.get("title").and_then(Value::as_str).map(String::from),
                    description: t.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                    input_schema: schema,
                    header_params: hp,
                    name,
                });
            }
            cursor = result.get("nextCursor").and_then(Value::as_str).map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let tool = self.tools.iter().find(|t| t.name == name);
        self.request("tools/call", json!({"name": name, "arguments": arguments}), tool).await.map_err(|e| anyhow!("{e}"))
    }
}

/// Renders a `CallToolResult` for the LLM (text, links, structured content).
pub fn result_to_text(result: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        parts.push("ERROR:".into());
    }
    for c in result.get("content").and_then(Value::as_array).cloned().unwrap_or_default() {
        match c.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => parts.push(c.get("text").and_then(Value::as_str).unwrap_or_default().to_string()),
            "image" | "audio" => parts.push(format!(
                "[{} {}]",
                c["type"].as_str().unwrap_or_default(),
                c.get("mimeType").and_then(Value::as_str).unwrap_or_default()
            )),
            "resource_link" => parts.push(format!(
                "[resource_link {} {} {}]",
                c.get("name").and_then(Value::as_str).unwrap_or_default(),
                c.get("uri").and_then(Value::as_str).unwrap_or_default(),
                c.get("mimeType").and_then(Value::as_str).unwrap_or_default()
            )),
            "resource" => {
                let r = &c["resource"];
                let text = r.get("text").and_then(Value::as_str).map(|t| truncate(t, 4000)).unwrap_or_default();
                parts.push(format!("[resource {}] {text}", r.get("uri").and_then(Value::as_str).unwrap_or_default()));
            }
            _ => parts.push(c.to_string()),
        }
    }
    if let Some(sc) = result.get("structuredContent")
        && !sc.is_null()
    {
        parts.push(format!("structuredContent: {sc}"));
    }
    truncate(&parts.join("\n"), 12000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_param_validation() {
        let ok = json!({"type": "object", "properties": {"region": {"type": "string", "x-mcp-header": "Region"}, "q": {"type": "string"}}});
        assert_eq!(header_params(&ok).unwrap(), vec![(vec!["region".to_string()], "Region".to_string())]);
        let bad_type = json!({"type": "object", "properties": {"n": {"type": "number", "x-mcp-header": "N"}}});
        assert!(header_params(&bad_type).is_err());
        let in_items = json!({"type": "object", "properties": {"a": {"type": "array", "items": {"type": "string", "x-mcp-header": "A"}}}});
        assert!(header_params(&in_items).is_err());
        let dup = json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "X"}, "b": {"type": "string", "x-mcp-header": "x"}}});
        assert!(header_params(&dup).is_err());
    }

    #[test]
    fn header_encoding() {
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(encode_header_value("héllo"), format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode("héllo")));
        assert!(encode_header_value(" padded").starts_with("=?base64?"));
    }

    #[test]
    fn tool_result_rendering() {
        let r = json!({"content": [{"type": "text", "text": "hi"}, {"type": "resource_link", "uri": "https://x/y.gif", "name": "y", "mimeType": "image/gif"}], "structuredContent": {"a": 1}});
        let t = result_to_text(&r);
        assert!(t.contains("hi") && t.contains("https://x/y.gif") && t.contains("\"a\":1"));
    }
}
