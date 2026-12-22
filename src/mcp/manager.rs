//! The configured MCP servers and their tools, as functions for the LLM.

use super::client::McpClient;
use super::config::{McpConfig, ServerConfig, Transport};
use crate::llm::Offline;
use crate::util::truncate;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long connecting to a server (and listing its tools) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// LLM function names of media-creating MCP tools.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaTools {
    pub image: Option<String>,
    pub speech: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tools: Vec<String>,
}

/// Lazily connects configured servers and exposes their tools to the LLM as
/// `mcp_<server>_<tool>` functions.
#[derive(Default)]
pub struct McpManager {
    config: McpConfig,
    clients: BTreeMap<String, Arc<McpClient>>,
    errors: BTreeMap<String, String>,
    /// OpenAI function name -> (server, tool)
    names: HashMap<String, (String, String)>,
    workspace_root: Option<PathBuf>,
    /// Offline mode: servers reached over HTTP must be local. (stdio servers are programs on this computer.)
    offline: Offline,
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

impl McpManager {
    pub fn new(config: McpConfig) -> Self {
        Self { config, ..Default::default() }
    }

    /// Stdio servers run in `<root>/<server name>` (created on demand).
    pub fn with_workspace(mut self, root: PathBuf) -> Self {
        self.workspace_root = Some(root);
        self
    }

    pub fn with_offline(mut self, offline: Offline) -> Self {
        self.offline = offline;
        self
    }

    pub fn config(&self) -> &McpConfig {
        &self.config
    }

    pub async fn ensure_connected(&mut self) {
        let todo: Vec<(String, ServerConfig)> = self
            .config
            .iter()
            .filter(|(n, c)| !c.disabled && !self.clients.contains_key(*n) && !self.errors.contains_key(*n))
            .map(|(n, c)| {
                let mut c = c.resolved();
                c.workdir = self.workspace_root.as_ref().map(|r| r.join(sanitize(n)));
                (n.clone(), c)
            })
            .collect();
        let mut allowed = Vec::new();
        for (name, cfg) in todo {
            match self.offline_refusal(&cfg) {
                Some(reason) => {
                    self.errors.insert(name, reason);
                }
                None => allowed.push((name, cfg)),
            }
        }
        let results = futures::future::join_all(allowed.into_iter().map(|(n, c)| async move {
            let r = tokio::time::timeout(CONNECT_TIMEOUT, McpClient::connect(&n, &c)).await;
            (n, r)
        }))
        .await;
        for (name, r) in results {
            match r {
                Ok(Ok(c)) => {
                    tracing::info!(server = %name, version = %c.protocol_version, tools = c.tools.len(), "MCP server connected");
                    self.clients.insert(name, Arc::new(c));
                }
                Ok(Err(e)) => {
                    tracing::warn!(server = %name, "MCP connect failed: {e:#}");
                    self.errors.insert(name, format!("{e:#}"));
                }
                Err(_) => {
                    self.errors.insert(name, "connection timed out".into());
                }
            }
        }
        self.names.clear();
        for (server, c) in &self.clients {
            for t in &c.tools {
                let mut fname: String = format!("mcp_{}_{}", sanitize(server), sanitize(&t.name)).chars().take(64).collect();
                let mut n = 2;
                while self.names.contains_key(&fname) {
                    fname = format!("{}_{n}", fname.chars().take(60).collect::<String>());
                    n += 1;
                }
                self.names.insert(fname, (server.clone(), t.name.clone()));
            }
        }
    }

    /// Why Offline mode keeps a server from being contacted, if it does.
    fn offline_refusal(&self, cfg: &ServerConfig) -> Option<String> {
        if cfg.transport() == Transport::Stdio {
            return None;
        }
        self.offline.check(cfg.url.as_deref().unwrap_or_default()).err().map(|e| e.to_string())
    }

    pub fn tool_definitions(&self) -> Vec<Value> {
        let mut defs: Vec<(String, Value)> = self
            .names
            .iter()
            .filter_map(|(fname, (server, tool))| {
                let t = self.clients.get(server)?.tools.iter().find(|t| &t.name == tool)?;
                let mut params = t.input_schema.clone();
                if params.get("type").is_none() {
                    params["type"] = json!("object");
                }
                if params.get("properties").is_none() {
                    params["properties"] = json!({});
                }
                let desc = format!(
                    "[MCP server `{server}`] {}",
                    if t.description.is_empty() { t.title.clone().unwrap_or_default() } else { t.description.clone() }
                );
                Some((
                    fname.clone(),
                    json!({"type": "function", "function": {"name": fname, "description": truncate(&desc, 1000), "parameters": params}}),
                ))
            })
            .collect();
        defs.sort_by(|a, b| a.0.cmp(&b.0));
        defs.into_iter().map(|(_, d)| d).collect()
    }

    pub fn instructions_note(&self) -> Option<String> {
        if self.names.is_empty() {
            return None;
        }
        let mut s = String::from(
            "Extra tools from MCP servers are available (names start with `mcp_`). Their results are only visible to you. \
             If one returns a GIF/sticker/image URL you want to send, pass a direct media URL to send_gif(url=…). Use them only when the person would naturally do so.",
        );
        if self.has_media_tools() {
            s.push_str(
                "\nSome of these tools create new images or audio. Every image or audio file a tool returns is saved as chat media and the result names its id \
                 (`gen_…`), and nothing reaches the chat until you send it with send_media {\"media_id\": \"gen_…\", \"caption\"?: …}. An image arrives as a photo, \
                 audio as a voice message. Use this to share media the way the person does, judging by the history and the style profile: \
                 if they often send photos, send a fresh photo when they would (write the prompt as a casual phone photo of their real life: \
                 places, food, pets, things you talk about, with no text in the image unless natural). If they talk in voice messages, answer with a voice message: \
                 generate speech of exactly what they would say, in their words, language and tone, and send that instead of typing it. \
                 Give output files a short relative name (e.g. `photo.jpg`, `voice.wav`, and prefer wav or mp3 for speech) and generate one item per tool call. \
                 For an ordinary voice message or photo, prefer the built-in send_voice / send_photo tools: they do all of this in one step.",
            );
        }
        for (name, c) in &self.clients {
            if let Some(i) = &c.instructions {
                s.push_str(&format!("\nServer `{name}` notes: {}", truncate(i, 600)));
            }
        }
        Some(s)
    }

    /// The function names (as exposed to the LLM) of tools that create a photo
    /// and speech, if a connected server offers them.
    pub fn media_tools(&self) -> MediaTools {
        let find = |pred: &dyn Fn(&str) -> bool| {
            let mut names: Vec<&String> = self.names.iter().filter(|(_, (_, tool))| pred(&tool.to_lowercase())).map(|(f, _)| f).collect();
            names.sort();
            names.first().map(|s| s.to_string())
        };
        MediaTools {
            image: find(&|t| t.contains("image") && ["generate", "create", "draw", "make"].iter().any(|v| t.contains(v))),
            speech: find(&|t| ["speech", "tts", "speak", "voice"].iter().any(|v| t.contains(v)) && !t.starts_with("list")),
        }
    }

    /// Whether a connected server offers tools that create images or audio.
    pub fn has_media_tools(&self) -> bool {
        const HINTS: [&str; 7] = ["image", "speech", "tts", "audio", "voice", "photo", "picture"];
        self.clients.values().flat_map(|c| c.tools.iter()).any(|t| {
            let text = format!("{} {}", t.name, t.description).to_lowercase();
            HINTS.iter().any(|h| text.contains(h))
        })
    }

    pub fn resolve(&self, fname: &str) -> Option<(Arc<McpClient>, String)> {
        let (server, tool) = self.names.get(fname)?;
        Some((self.clients.get(server)?.clone(), tool.clone()))
    }

    pub fn status(&self) -> Vec<ServerStatus> {
        self.config
            .iter()
            .map(|(name, cfg)| {
                let c = self.clients.get(name);
                ServerStatus {
                    name: name.clone(),
                    connected: c.is_some(),
                    protocol_version: c.map(|c| c.protocol_version.clone()),
                    error: if cfg.disabled { Some("disabled".into()) } else { self.errors.get(name).cloned() },
                    tools: c.map(|c| c.tools.iter().map(|t| t.name.clone()).collect()).unwrap_or_default(),
                }
            })
            .collect()
    }
}
