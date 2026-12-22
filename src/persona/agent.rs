//! One persona turn: prompt → LLM → tool calls → chat events.

use super::prompt::{self, Compaction, PromptOptions};
use super::tools;
use crate::chat::{Chat, Event, Memory, Usage};
use crate::llm::{Completion, LlmConfig, ToolCall};
use crate::mcp::{MediaTools, result_to_text};
use crate::media::capture::{self, Captured};
use crate::media::size;
use crate::model::{ChatExport, Media, MediaKind, Message};
use crate::state::AppState;
use crate::util::{now_string, random_id, truncate};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::sync::Arc;

/// What `send_media` can send from the library.
const SENDABLE: &[MediaKind] =
    &[MediaKind::Photo, MediaKind::Video, MediaKind::RoundVideo, MediaKind::Voice, MediaKind::Audio, MediaKind::File];

pub struct TurnOutcome {
    pub events: Vec<Event>,
    pub error: Option<String>,
    pub usage: Option<Usage>,
}

/// A turn in progress.
struct Turn<'a> {
    state: &'a AppState,
    export: &'a ChatExport,
    chat: Chat,
    events: Vec<Event>,
    /// Media created by tools in this turn (persisted with the chat).
    generated: Vec<(String, Media)>,
    media_tools: MediaTools,
    usage: Option<Usage>,
}

/// The result of a tool call, for the model.
struct ToolResult {
    content: String,
    /// The model has to see it before the turn can end (what a search found, an error).
    follow_up: bool,
}

impl ToolResult {
    fn info(content: String) -> Self {
        Self { content, follow_up: true }
    }

    fn failed(error: impl std::fmt::Display) -> Self {
        Self::info(json!({"ok": false, "error": error.to_string()}).to_string())
    }
}

/// MCP arguments without `null` / empty-string values: some models fill every
/// optional field with placeholders, which servers then reject.
fn clean_args(args: &Value) -> Value {
    match args {
        Value::Object(m) => {
            Value::Object(m.iter().filter(|(_, v)| !v.is_null() && v.as_str() != Some("")).map(|(k, v)| (k.clone(), v.clone())).collect())
        }
        other => other.clone(),
    }
}

fn arg_str<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn arg_id(args: &Value, key: &str) -> Option<i64> {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    }
}

/// A required text argument.
fn required<'v>(args: &'v Value, key: &str) -> Result<&'v str> {
    arg_str(args, key).with_context(|| format!("`{key}` is required"))
}

impl Turn<'_> {
    fn find(&self, id: i64) -> Option<&Message> {
        self.chat.find_message(self.export, id)
    }

    /// The message the `message_id` argument names.
    fn target(&self, args: &Value) -> Result<&Message> {
        let id = arg_id(args, "message_id").context("`message_id` is required")?;
        self.find(id).with_context(|| format!("message #{id} not found"))
    }

    async fn new_message(&mut self, args: &Value) -> Result<Message> {
        let id = self.state.alloc_id(&self.chat.id).await?;
        let reply_to = arg_id(args, "reply_to").filter(|r| self.find(*r).is_some());
        // A quote must be a real fragment of the replied message, quoting the whole
        // text is just a plain reply (Telegram shows no quote block for it).
        let quote = arg_str(args, "quote")
            .filter(|q| reply_to.and_then(|r| self.find(r)).is_some_and(|t| t.text.contains(q) && t.text.trim() != *q))
            .map(String::from);
        Ok(Message { id, from: self.chat.persona.clone(), date: Some(now_string()), reply_to, quote, ..Default::default() })
    }

    fn push(&mut self, e: Event) {
        self.chat.events.push(e.clone());
        self.events.push(e);
    }

    /// Sends a message with `text` and `media`, and reports its id.
    async fn send(&mut self, args: &Value, text: &str, media: Option<Media>) -> Result<Value> {
        let m = Message { text: text.to_string(), media, ..self.new_message(args).await? };
        let id = m.id;
        self.push(Event::Message(m));
        Ok(json!({"ok": true, "message_id": id}))
    }

    /// Stores a file produced by a tool as a `gen_…` media item of this chat.
    async fn store_generated(&mut self, cap: Captured, description: Option<String>) -> Result<Media> {
        let id = format!("gen_{}", random_id(10));
        let rel = format!("generated/{}/{id}.{}", self.chat.id, cap.ext);
        let path = self.state.paths.export_files(&self.chat.export_id).join(&rel);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&path, &cap.bytes).await?;
        let media = Media {
            kind: Some(cap.kind),
            library_id: Some(id.clone()),
            file: Some(rel),
            status: capture::wav_duration(&cap.bytes),
            description,
            size: size::parse(&cap.bytes).map(|(w, h)| [w, h]),
            ..Default::default()
        };
        self.chat.generated.insert(id.clone(), media.clone());
        self.generated.push((id, media.clone()));
        Ok(media)
    }

    /// A generated or library item the persona can send, by its id.
    fn library_media(&self, id: &str, kinds: &[MediaKind]) -> Result<Media> {
        if let Some(m) = self.chat.generated.get(id) {
            return Ok(m.clone());
        }
        let item = self.export.library_item(id).filter(|i| kinds.contains(&i.kind));
        item.map(|i| i.to_media())
            .with_context(|| format!("unknown id `{id}` for this tool, use one of the ids listed in the system prompt"))
    }

    /// Runs the MCP tool behind `send_voice` / `send_photo` and stores its output.
    async fn create_media(&mut self, fname: Option<String>, args: Value, want: &[MediaKind], description: String) -> Result<Media> {
        let fname = fname.ok_or_else(|| anyhow!("no MCP server for this is connected"))?;
        let (client, tool) = self.state.mcp.lock().await.resolve(&fname).ok_or_else(|| anyhow!("the media tool is not available"))?;
        tracing::info!(chat = %self.chat.id, server = %client.name, tool = %tool, args = %truncate(&args.to_string(), 300), "media tool call");
        let r = client.call_tool(&tool, args).await?;
        if r.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!(result_to_text(&r));
        }
        let cap = capture::collect(&r, client.workspace.as_deref())
            .into_iter()
            .find(|c| want.contains(&c.kind))
            .ok_or_else(|| anyhow!("the tool returned no usable file: {}", truncate(&result_to_text(&r), 400)))?;
        self.store_generated(cap, Some(description)).await
    }

    async fn speak(&mut self, text: &str) -> Result<Media> {
        let file = format!("voice-{}", random_id(8));
        let mut call = json!({"text": text, "output": format!("{file}.wav")});
        if !self.chat.voice.trim().is_empty() {
            call["voice"] = json!(self.chat.voice.trim());
        }
        let tool = self.media_tools.speech.clone();
        match self.create_media(tool.clone(), call.clone(), &[MediaKind::Voice], text.to_string()).await {
            Ok(media) => Ok(media),
            // Some providers only produce mp3.
            Err(e) => {
                tracing::warn!(chat = %self.chat.id, "wav speech failed, retrying as mp3: {e:#}");
                call["output"] = json!(format!("{file}.mp3"));
                self.create_media(tool, call, &[MediaKind::Voice], text.to_string()).await
            }
        }
    }

    fn gif(&self, args: &Value) -> Result<Media> {
        if let Some(id) = arg_str(args, "gif_id") {
            return self.library_media(id, &[MediaKind::Gif]);
        }
        let url = arg_str(args, "url").context("provide `gif_id` or `url`")?;
        let url = reqwest::Url::parse(url).map_err(|_| anyhow!("`url` is not a valid URL"))?;
        ensure!(matches!(url.scheme(), "https" | "http"), "`url` must be http(s)");
        // The browser would fetch it: not in Offline mode, unless it is on this network.
        self.state.llm.offline().check(url.as_str())?;
        Ok(Media { kind: Some(MediaKind::Gif), url: Some(url.to_string()), ..Default::default() })
    }

    async fn forward(&mut self, args: &Value) -> Result<Value> {
        let src = self.target(args)?.clone();
        ensure!(!src.service, "service messages cannot be forwarded");
        let copy = Message {
            forwarded_from: Some(src.forwarded_from.filter(|f| !f.is_empty()).unwrap_or(src.from)),
            text: src.text,
            media: src.media,
            link_preview: src.link_preview,
            ..self.new_message(&json!({})).await?
        };
        let mut result = json!({"ok": true, "message_id": copy.id});
        self.push(Event::Message(copy));
        if let Some(comment) = arg_str(args, "comment") {
            result["comment_message_id"] = self.send(&json!({}), comment, None).await?["message_id"].take();
        }
        Ok(result)
    }

    fn react(&mut self, args: &Value) -> Result<Value> {
        let target = self.target(args)?.id;
        let emoji = arg_str(args, "emoji").unwrap_or_default().to_string();
        ensure!(emoji.chars().count() <= 8, "`emoji` must be a single emoji");
        let from = self.chat.persona.clone();
        self.push(Event::Reaction { target, removed: emoji.is_empty(), emoji, from, date: now_string() });
        Ok(json!({"ok": true}))
    }

    /// Does what the persona decided to do in the chat.
    async fn action(&mut self, name: &str, args: &Value) -> Result<Value> {
        let caption = arg_str(args, "caption").unwrap_or_default();
        match name {
            tools::SEND_MESSAGE => self.send(args, required(args, "text")?, None).await,
            tools::SEND_VOICE => {
                let media = self.speak(required(args, "text")?).await?;
                self.send(args, "", Some(media)).await
            }
            tools::SEND_PHOTO => {
                let prompt = required(args, "prompt")?;
                let call = json!({"prompt": prompt, "output": format!("photo-{}.jpg", random_id(8))});
                let tool = self.media_tools.image.clone();
                let media = self.create_media(tool, call, &[MediaKind::Photo, MediaKind::Gif], prompt.to_string()).await?;
                self.send(args, caption, Some(media)).await
            }
            tools::SEND_STICKER => {
                let media = self.library_media(required(args, "sticker_id")?, &[MediaKind::Sticker])?;
                self.send(args, "", Some(media)).await
            }
            tools::SEND_GIF => self.send(args, caption, Some(self.gif(args)?)).await,
            tools::SEND_MEDIA => {
                let media = self.library_media(required(args, "media_id")?, SENDABLE)?;
                self.send(args, caption, Some(media)).await
            }
            tools::FORWARD_MESSAGE => self.forward(args).await,
            tools::REACT => self.react(args),
            other => bail!("unknown tool `{other}`"),
        }
    }

    /// Calls a tool of an MCP server. Images and audio it produced become sendable chat media.
    async fn mcp_tool(&mut self, name: &str, args: &Value) -> Result<String> {
        let (client, tool) = self.state.mcp.lock().await.resolve(name).with_context(|| format!("unknown tool `{name}`"))?;
        let clean = clean_args(args);
        tracing::info!(chat = %self.chat.id, server = %client.name, tool = %tool, args = %truncate(&clean.to_string(), 300), "MCP tool call");
        let result = client.call_tool(&tool, clean).await?;
        let mut text = result_to_text(&result);
        let description = capture::description_from_args(args);
        for file in capture::collect(&result, client.workspace.as_deref()) {
            let kind = file.kind.label();
            match self.store_generated(file, description.clone()).await {
                Ok(media) => {
                    let id = media.library_id.unwrap_or_default();
                    text.push_str(&format!("\n[saved as chat media `{id}` ({kind}). To send it: send_media {{\"media_id\": \"{id}\"}}]"));
                }
                Err(e) => tracing::warn!(chat = %self.chat.id, "storing tool media failed: {e:#}"),
            }
        }
        Ok(text)
    }

    async fn run_tool(&mut self, call: &ToolCall) -> ToolResult {
        let arguments = if call.arguments.trim().is_empty() { "{}" } else { &call.arguments };
        let args: Value = match serde_json::from_str(arguments) {
            Ok(args) => args,
            Err(e) => return ToolResult::failed(format!("arguments are not valid JSON: {e}")),
        };
        if tools::is_action(&call.name) {
            return match self.action(&call.name, &args).await {
                Ok(v) => ToolResult { content: v.to_string(), follow_up: false },
                Err(e) => ToolResult::failed(format!("{e:#}")),
            };
        }
        if call.name == tools::SEARCH_HISTORY {
            let limit = args["limit"].as_u64().unwrap_or(12).clamp(1, 30) as usize;
            let hits = prompt::search(self.export, &self.chat, arg_str(&args, "query").unwrap_or_default(), limit);
            return ToolResult::info(if hits.is_empty() { "no matches".to_string() } else { hits.join("\n") });
        }
        ToolResult::info(self.mcp_tool(&call.name, &args).await.unwrap_or_else(|e| format!("ERROR: {e:#}")))
    }

    /// Asks the model until it is done, or `max_steps` times.
    async fn run(&mut self, cfg: &LlmConfig, mut messages: Vec<Value>, tool_defs: &[Value], max_steps: usize) -> Result<()> {
        for _ in 0..max_steps {
            let completion = self.state.llm.complete(cfg, &messages, tool_defs).await?;
            if let Some(u) = completion.usage {
                tracing::info!(
                    chat = %self.chat.id,
                    prompt_tokens = u.prompt_tokens,
                    cached_tokens = u.cached_tokens,
                    completion_tokens = u.completion_tokens,
                    "llm usage"
                );
                self.usage = Some(u);
            }
            if completion.tool_calls.is_empty() {
                // Models without tool support answer in plain text: deliver it.
                if self.events.is_empty()
                    && let Some(text) = completion.content.as_deref().map(str::trim)
                {
                    ensure!(!text.is_empty(), "`text` is required");
                    self.send(&json!({}), text, None).await?;
                }
                break;
            }
            messages.push(assistant_message(&completion));
            let mut follow_up = false;
            for call in &completion.tool_calls {
                let result = self.run_tool(call).await;
                follow_up |= result.follow_up;
                messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": result.content}));
            }
            if !follow_up {
                break;
            }
        }
        Ok(())
    }
}

/// The model's message with its tool calls, to send back with their results.
fn assistant_message(completion: &Completion) -> Value {
    let calls: Vec<Value> = completion
        .tool_calls
        .iter()
        .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}))
        .collect();
    let mut message = json!({"role": "assistant", "content": completion.content, "tool_calls": calls});
    if let Some(r) = completion.raw_message.get("reasoning_details") {
        message["reasoning_details"] = r.clone();
    }
    message
}

/// Summarizes the oldest turns into the chat's memory. Runs lazily, only when a reply is
/// requested and the kept history outgrew the budget (never at import time).
async fn compact(state: &AppState, cfg: &LlmConfig, chat: &mut Chat, c: Compaction) -> Result<()> {
    let previous = chat.memory.take().map(|m| m.summary);
    let request = prompt::summary_request(chat, previous.as_deref(), &c.transcript);
    let summary = match state.llm.complete(cfg, &request, &[]).await {
        Ok(r) => r.content.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
        Err(e) => {
            tracing::warn!(chat = %chat.id, "history summary failed: {e:#}");
            None
        }
    };
    if summary.is_none() {
        tracing::warn!(chat = %chat.id, "no new history summary, keeping the previous one");
    }
    // Even without a new summary the cut point is persisted, so the
    // prompt prefix stays stable instead of sliding by one turn per request.
    let memory = Memory { turns: c.to, summary: summary.or(previous).unwrap_or_default(), updated_at: now_string() };
    tracing::info!(chat = %chat.id, from = c.from, to = c.to, chars = memory.summary.len(), "compacted history");
    state.set_memory(&chat.id, memory.clone()).await?;
    chat.memory = Some(memory);
    Ok(())
}

/// Has the persona answer (or write first). Problems with the model are part of the
/// outcome: what the persona did before them stays.
pub async fn respond(state: &Arc<AppState>, chat_id: &str) -> Result<TurnOutcome> {
    let lock = state.gen_lock(chat_id);
    let _one_at_a_time = lock.lock().await;
    let (record, mut chat) = state.snapshot(chat_id).await?;
    let export = &record.export;
    let cfg = state.llm_config().await;
    let (budget_chars, max_steps) = {
        let settings = &state.db.read().await.settings;
        (settings.history_budget_chars.max(4_000), settings.max_tool_steps.clamp(1, 20))
    };
    let (mcp_defs, extra_tools_note, media_tools) = {
        let mut m = state.mcp.lock().await;
        m.ensure_connected().await;
        (m.tool_definitions(), m.instructions_note(), m.media_tools())
    };
    let mut tool_defs = tools::definitions();
    tool_defs.extend(tools::media_definitions(&media_tools));
    tool_defs.extend(mcp_defs);
    let opts = PromptOptions { budget_chars, extra_tools_note, media_tools: media_tools.clone() };
    let mut built = prompt::build(export, &chat, &opts);
    if let Some(c) = built.compaction.take() {
        compact(state, &cfg, &mut chat, c).await?;
        built = prompt::build(export, &chat, &opts);
    }
    let mut turn = Turn { state, export, chat, events: Vec::new(), generated: Vec::new(), media_tools, usage: None };
    let error = turn.run(&cfg, built.messages, &tool_defs, max_steps).await.err().map(|e| format!("{e:#}"));
    state.finish_turn(chat_id, &turn.events, turn.generated, turn.usage).await?;
    Ok(TurnOutcome { events: turn.events, error, usage: turn.usage })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_args() {
        assert_eq!(arg_id(&json!({"a": 5}), "a"), Some(5));
        assert_eq!(arg_id(&json!({"a": "#7"}), "a"), Some(7));
        assert_eq!(arg_id(&json!({}), "a"), None);
    }
}
