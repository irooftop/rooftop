//! JSON-file persistence under the data directory:
//!
//! ```text
//! data/settings.json
//! data/exports/<id>/export.json   parsed export + media library (written once, at import)
//! data/exports/<id>/descriptions.json   media descriptions, small and rewritten on every edit
//! data/exports/<id>/files/…       referenced media (original relative paths)
//! data/chats/<id>.json            chat metadata + live events
//! data/shares/<id>.json           share links + visitor sessions
//! ```

use crate::chat::Chat;
use crate::error::NotFound;
use crate::llm::LlmConfig;
use crate::mcp::McpConfig;
use crate::model::ChatExport;
use crate::share::{GuestSession, Share};
use crate::util::{JsonStyle, now_string, read_json, record_id, write_json};
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRecord {
    pub id: String,
    pub imported_at: String,
    /// Content fingerprint used to skip duplicate imports.
    pub fingerprint: String,
    pub export: ChatExport,
}

impl ExportRecord {
    pub fn new(fingerprint: String, export: ChatExport) -> Self {
        Self { id: record_id(), imported_at: now_string(), fingerprint, export }
    }

    /// The export without its messages and library, for the UI.
    pub fn summary(&self) -> Value {
        let e = &self.export;
        json!({
            "id": self.id,
            "title": e.title,
            "imported_at": self.imported_at,
            "participants": e.participants,
            "exporter": e.exporter(),
            "messages": e.messages.len(),
            "library": e.library.len(),
            "described": e.library.iter().filter(|i| i.description.is_some()).count(),
            "blank": e.blank,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Overrides for the env-provided LLM config, and empty fields fall back to env.
    pub llm: LlmConfig,
    pub history_budget_chars: usize,
    pub max_tool_steps: usize,
    /// Model for image descriptions and voice transcripts (must accept images /
    /// audio), empty uses `OPENAI_MEDIA_MODEL`, then the chat model.
    pub media_model: String,
    #[serde(rename = "mcpServers")]
    pub mcp_servers: McpConfig,
    /// Telegram relay for share links (the `TELEGRAM_BOT_TOKEN` env var wins).
    pub telegram: TelegramSettings,
    /// Where share links can be opened besides this device (desktop / local server).
    pub sharing: SharingSettings,
    /// Offline mode: only local models, nothing leaves this computer (`ROOFTOP_OFFLINE` / `--offline` force it on).
    pub offline: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelegramMode {
    #[default]
    Off,
    /// The owner's own bot (token from @BotFather).
    Own,
    /// The relay's shared bot (e.g. the iroof.top bot), reached through the relay.
    Shared,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramSettings {
    pub mode: TelegramMode,
    /// Token of the own bot. Never sent to the browser.
    pub token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SharingSettings {
    /// Serve share links to devices on the local network (Wi-Fi / LAN).
    pub lan: bool,
    /// Port of the local network listener (0: pick one and remember it).
    pub lan_port: u16,
    /// Serve share links at `https://<name>.<relay domain>` through the relay.
    pub internet: bool,
    /// Subdomain claimed at the relay.
    pub name: String,
    /// Account secret at the relay. Never sent to the browser.
    pub secret: String,
    /// Relay base URL, empty: [`crate::config::Config::relay_url`].
    pub relay_url: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            llm: LlmConfig::default(),
            history_budget_chars: 120_000,
            max_tool_steps: 6,
            media_model: String::new(),
            mcp_servers: McpConfig::new(),
            telegram: TelegramSettings::default(),
            sharing: SharingSettings::default(),
            offline: false,
        }
    }
}

#[derive(Default)]
pub struct Db {
    pub exports: BTreeMap<String, Arc<ExportRecord>>,
    pub chats: BTreeMap<String, Chat>,
    pub shares: BTreeMap<String, Share>,
    pub settings: Settings,
}

/// Lookups that name what is missing, and deletions with everything that depends on the record.
impl Db {
    pub fn export(&self, id: &str) -> Result<&Arc<ExportRecord>, NotFound> {
        self.exports.get(id).ok_or(NotFound("export"))
    }

    pub fn chat(&self, id: &str) -> Result<&Chat, NotFound> {
        self.chats.get(id).ok_or(NotFound("chat"))
    }

    pub fn chat_mut(&mut self, id: &str) -> Result<&mut Chat, NotFound> {
        self.chats.get_mut(id).ok_or(NotFound("chat"))
    }

    pub fn share(&self, id: &str) -> Result<&Share, NotFound> {
        self.shares.get(id).ok_or(NotFound("share"))
    }

    fn chat_ids(&self, matches: impl Fn(&Chat) -> bool) -> Vec<String> {
        self.chats.values().filter(|c| matches(c)).map(|c| c.id.clone()).collect()
    }

    fn drop_chat(&mut self, paths: &Paths, id: &str) -> Result<()> {
        self.chats.remove(id);
        paths.delete_chat(id)
    }

    /// Deletes a chat. The owner's chat takes its share links with it (and its blank export,
    /// which nothing else can use), a visitor conversation the sessions that point at it.
    pub fn remove_chat(&mut self, paths: &Paths, id: &str) -> Result<()> {
        let chat = self.chat(id)?.clone();
        self.drop_chat(paths, id)?;
        if let Some(guest) = chat.guest {
            if let Some(share) = self.shares.get_mut(&guest.share_id) {
                share.forget_chat(id);
                paths.save_share(share)?;
            }
            return Ok(());
        }
        let shares: Vec<String> = self.shares.values().filter(|s| s.chat_id == id).map(|s| s.id.clone()).collect();
        for share in &shares {
            self.remove_share(paths, share)?;
        }
        let blank = self.exports.get(&chat.export_id).is_some_and(|r| r.export.blank);
        if blank && !self.chats.values().any(|c| c.export_id == chat.export_id) {
            self.exports.remove(&chat.export_id);
            paths.delete_export(&chat.export_id)?;
        }
        Ok(())
    }

    /// Deletes an export with its chats and their share links. Returns the ids of the chats.
    pub fn remove_export(&mut self, paths: &Paths, id: &str) -> Result<Vec<String>> {
        self.export(id)?;
        let chats = self.chat_ids(|c| c.export_id == id);
        for chat in &chats {
            // The visitor conversations go with the owner's chat they belong to.
            if self.chats.contains_key(chat) {
                self.remove_chat(paths, chat)?;
            }
        }
        self.exports.remove(id);
        paths.delete_export(id)?;
        Ok(chats)
    }

    /// Deletes a share link with its visitor conversations.
    pub fn remove_share(&mut self, paths: &Paths, id: &str) -> Result<()> {
        let mut share = self.shares.remove(id).ok_or(NotFound("share"))?;
        self.end_all_sessions(paths, &mut share)?;
        paths.delete_share(id)
    }

    /// Deletes all visitor conversations of `share`, a copy the caller stores back.
    pub fn end_all_sessions(&mut self, paths: &Paths, share: &mut Share) -> Result<()> {
        for chat in self.chat_ids(|c| c.guest.as_ref().is_some_and(|g| g.share_id == share.id)) {
            self.drop_chat(paths, &chat)?;
        }
        share.sessions.clear();
        share.room_chat_id = None;
        Ok(())
    }

    /// Ends the visitor sessions of `share` (a copy the caller stores back) that match. Their
    /// conversations are deleted, unless others still use them (a room).
    pub fn end_sessions(&mut self, paths: &Paths, share: &mut Share, matches: impl Fn(&GuestSession) -> bool) -> Result<()> {
        let ended: Vec<GuestSession> = share.sessions.extract_if(.., |s| matches(s)).collect();
        for s in ended {
            if !share.sessions.iter().any(|other| other.chat_id == s.chat_id) {
                self.drop_chat(paths, &s.chat_id)?;
                share.forget_chat(&s.chat_id);
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Paths {
    pub root: PathBuf,
}

/// Library descriptions by item id.
type Descriptions = BTreeMap<String, String>;

impl Paths {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }
    pub fn export_dir(&self, id: &str) -> PathBuf {
        self.root.join("exports").join(id)
    }
    pub fn export_files(&self, id: &str) -> PathBuf {
        self.export_dir(id).join("files")
    }
    fn descriptions(&self, id: &str) -> PathBuf {
        self.export_dir(id).join("descriptions.json")
    }
    pub fn chat(&self, id: &str) -> PathBuf {
        self.root.join("chats").join(format!("{id}.json"))
    }
    pub fn share(&self, id: &str) -> PathBuf {
        self.root.join("shares").join(format!("{id}.json"))
    }
    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn load(&self) -> Result<Db> {
        // Uploads and unpacked archives of the previous run.
        let _ = std::fs::remove_dir_all(self.tmp());
        let exports = subpaths(&self.root.join("exports"))?.into_iter().map(|dir| dir.join("export.json"));
        Ok(Db {
            exports: load_all(exports, |p| self.read_export(p), |r| r.id.clone()).into_iter().map(|(id, r)| (id, Arc::new(r))).collect(),
            chats: load_all(json_files(&self.root.join("chats"))?, read_required::<Chat>, |c| c.id.clone()),
            shares: load_all(json_files(&self.root.join("shares"))?, read_required::<Share>, |s| s.id.clone()),
            settings: read_json(&self.settings())?.unwrap_or_default(),
        })
    }

    /// Reads an export and applies the descriptions saved next to it, if any.
    fn read_export(&self, path: &Path) -> Result<ExportRecord> {
        let mut rec: ExportRecord = read_required(path)?;
        if let Some(saved) = read_json::<Descriptions>(&self.descriptions(&rec.id))? {
            for item in rec.export.library.iter_mut() {
                item.description = saved.get(&item.id).cloned();
            }
        }
        Ok(rec)
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        write_json(&self.settings(), s, JsonStyle::Pretty)
    }
    pub fn save_export(&self, rec: &ExportRecord) -> Result<()> {
        write_json(&self.export_dir(&rec.id).join("export.json"), rec, JsonStyle::Compact)
    }
    /// Saves the descriptions of an export's library (the complete set replaces the previous one).
    pub fn save_descriptions(&self, rec: &ExportRecord) -> Result<()> {
        let all: Descriptions = rec.export.library.iter().filter_map(|i| Some((i.id.clone(), i.description.clone()?))).collect();
        write_json(&self.descriptions(&rec.id), &all, JsonStyle::Compact)
    }
    pub fn save_chat(&self, chat: &Chat) -> Result<()> {
        write_json(&self.chat(&chat.id), chat, JsonStyle::Compact)
    }
    /// Deletes a chat file and the media created in that chat (`files/generated/<id>/`).
    pub fn delete_chat(&self, id: &str) -> Result<()> {
        remove_file(&self.chat(id))?;
        for export in subpaths(&self.root.join("exports"))? {
            remove_dir(&export.join("files").join("generated").join(id))?;
        }
        Ok(())
    }
    pub fn save_share(&self, share: &Share) -> Result<()> {
        write_json(&self.share(&share.id), share, JsonStyle::Pretty)
    }
    pub fn delete_share(&self, id: &str) -> Result<()> {
        remove_file(&self.share(id))
    }
    pub fn delete_export(&self, id: &str) -> Result<()> {
        remove_dir(&self.export_dir(id))
    }
}

/// The entries of `dir`, none when it doesn't exist yet.
fn subpaths(dir: &Path) -> Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(entries.flatten().map(|e| e.path()).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
}

fn json_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = subpaths(dir)?;
    files.retain(|p| p.extension().is_some_and(|x| x == "json"));
    Ok(files)
}

fn read_required<T: DeserializeOwned>(path: &Path) -> Result<T> {
    read_json(path)?.with_context(|| format!("{} is missing", path.display()))
}

/// Reads the records of `files` by id. One that can't be read is skipped, not fatal.
fn load_all<T>(
    files: impl IntoIterator<Item = PathBuf>,
    read: impl Fn(&Path) -> Result<T>,
    id: impl Fn(&T) -> String,
) -> BTreeMap<String, T> {
    files
        .into_iter()
        .filter_map(|p| read(&p).inspect_err(|e| tracing::warn!("skipping {}: {e:#}", p.display())).ok())
        .map(|r| (id(&r), r))
        .collect()
}

fn remove_file(path: &Path) -> Result<()> {
    ignore_missing(std::fs::remove_file(path)).with_context(|| format!("deleting {}", path.display()))
}

fn remove_dir(path: &Path) -> Result<()> {
    ignore_missing(std::fs::remove_dir_all(path)).with_context(|| format!("deleting {}", path.display()))
}

fn ignore_missing(r: std::io::Result<()>) -> std::io::Result<()> {
    r.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
}
