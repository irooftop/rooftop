//! What the running app knows: the loaded data, the settings in effect and its live parts
//! (model client, MCP servers, imports, Telegram bot, sharing).

use crate::chat::{Chat, Event, Memory, Usage};
use crate::config::Config;
use crate::error::NotFound;
use crate::llm::{LlmClient, LlmConfig, Offline};
use crate::mcp::{McpConfig, McpManager};
use crate::model::{Media, Message};
use crate::store::{Db, ExportRecord, Paths};
use crate::util::now_string;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

pub struct AppState {
    pub paths: Paths,
    /// From the environment. Read it for defaults: what is in effect is in the methods below.
    pub config: Config,
    pub db: RwLock<Db>,
    pub llm: LlmClient,
    pub mcp: Mutex<McpManager>,
    /// One persona turn at a time per chat.
    gen_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Imports started by uploads, for progress polling.
    pub imports: crate::import::jobs::Jobs,
    /// PIN brute-force protection and guest rate limits.
    pub limiter: std::sync::Mutex<crate::share::limiter::Limiter>,
    /// Telegram relay for share links, while a bot is configured.
    pub telegram: std::sync::RwLock<Option<Arc<crate::telegram::Bot>>>,
    /// Local network / internet sharing, when the owner UI runs on this device.
    pub sharing: std::sync::OnceLock<Arc<crate::sharing::Sharing>>,
    /// Serializes reconfiguration of the bot and of sharing.
    pub control: Mutex<()>,
    /// Offline mode in effect, shared with the model client and the MCP servers.
    offline: Offline,
}

/// Who wrote a message in a shared room: the visitor's session.
#[derive(Debug, Clone, Copy)]
pub struct Author<'a> {
    pub session_id: &'a str,
    pub name: &'a str,
}

impl AppState {
    pub fn new(paths: Paths, db: Db, config: impl Into<Config>) -> Arc<Self> {
        let config = config.into();
        let offline = Offline::new(config.offline || db.settings.offline);
        let mcp = mcp_manager(&paths, &offline, db.settings.mcp_servers.clone());
        Arc::new(Self {
            paths,
            config,
            db: RwLock::new(db),
            llm: LlmClient::new(offline.clone()),
            mcp: Mutex::new(mcp),
            gen_locks: Default::default(),
            imports: Default::default(),
            limiter: Default::default(),
            telegram: Default::default(),
            sharing: Default::default(),
            control: Mutex::new(()),
            offline,
        })
    }

    /// A fresh MCP manager for `config` (stdio servers run in the data dir; remote ones obey Offline mode).
    pub fn mcp_manager(&self, config: McpConfig) -> McpManager {
        mcp_manager(&self.paths, &self.offline, config)
    }

    /// Whether Offline mode is on: only local models and this network, no relay, no Telegram.
    pub fn is_offline(&self) -> bool {
        self.offline.is_on()
    }

    /// Applies the saved setting. `--offline` / `ROOFTOP_OFFLINE` keep Offline mode on regardless.
    pub fn set_offline(&self, on: bool) {
        self.offline.set(on || self.config.offline);
    }

    /// The model in effect: Settings, then the environment.
    pub async fn llm_config(&self) -> LlmConfig {
        let s = self.db.read().await.settings.llm.clone();
        let env = &self.config.llm;
        let pick = |a: String, b: &String| if a.trim().is_empty() { b.clone() } else { a };
        LlmConfig {
            base_url: pick(s.base_url, &env.base_url),
            api_key: pick(s.api_key, &env.api_key),
            model: pick(s.model, &env.model),
            temperature: s.temperature.or(env.temperature),
        }
    }

    /// The model that describes images and transcribes voice messages.
    pub async fn media_llm_config(&self) -> LlmConfig {
        let cfg = self.llm_config().await;
        let configured = self.db.read().await.settings.media_model.trim().to_string();
        match [configured, self.config.media_model.clone()].into_iter().find(|m| !m.is_empty()) {
            Some(model) => LlmConfig { model, ..cfg },
            None => cfg,
        }
    }

    pub fn gen_lock(&self, chat_id: &str) -> Arc<Mutex<()>> {
        self.gen_locks.lock().expect("generation locks").entry(chat_id.to_string()).or_default().clone()
    }

    pub async fn export(&self, id: &str) -> Result<Arc<ExportRecord>, NotFound> {
        self.db.read().await.export(id).cloned()
    }

    /// A chat as it is now, with its export.
    pub async fn snapshot(&self, chat_id: &str) -> Result<(Arc<ExportRecord>, Chat), NotFound> {
        let db = self.db.read().await;
        let chat = db.chat(chat_id)?.clone();
        Ok((db.export(&chat.export_id)?.clone(), chat))
    }

    /// Changes a chat and saves it.
    async fn update_chat<R>(&self, chat_id: &str, change: impl FnOnce(&mut Chat) -> R) -> Result<R> {
        let mut db = self.db.write().await;
        let chat = db.chat_mut(chat_id)?;
        let result = change(chat);
        self.paths.save_chat(chat)?;
        Ok(result)
    }

    /// Reserves a message id in a chat.
    pub async fn alloc_id(&self, chat_id: &str) -> Result<i64> {
        let mut db = self.db.write().await;
        let chat = db.chat_mut(chat_id)?;
        chat.next_id += 1;
        Ok(chat.next_id - 1)
    }

    /// Stores the history compaction state of a chat.
    pub async fn set_memory(&self, chat_id: &str, memory: Memory) -> Result<()> {
        self.update_chat(chat_id, |c| c.memory = Some(memory)).await
    }

    /// Adds a message of the human side, written now, and returns its id. In a room each
    /// visitor writes under their own name, and the session tells whose message it is.
    pub async fn add_message(&self, chat_id: &str, author: Option<Author<'_>>, message: Message) -> Result<i64> {
        self.update_chat(chat_id, |c| {
            let id = c.next_id;
            let from = author.map_or_else(|| c.user.clone(), |a| a.name.to_string());
            if let (Some(a), Some(guest)) = (author, c.guest.as_mut()) {
                guest.authors.insert(id, a.session_id.to_string());
            }
            c.append(&[Event::Message(Message { id, from, date: Some(now_string()), ..message })]);
            id
        })
        .await
    }

    /// Appends events.
    pub async fn append_events(&self, chat_id: &str, events: &[Event]) -> Result<()> {
        self.update_chat(chat_id, |c| c.append(events)).await
    }

    /// Stores a finished persona turn: what it did, the media its tools created (`gen_…`) and
    /// the token usage the provider reported.
    pub async fn finish_turn(&self, chat_id: &str, events: &[Event], generated: Vec<(String, Media)>, usage: Option<Usage>) -> Result<()> {
        if events.is_empty() && generated.is_empty() && usage.is_none() {
            return Ok(());
        }
        self.update_chat(chat_id, |c| {
            c.generated.extend(generated);
            c.last_usage = usage.or(c.last_usage);
            if !events.is_empty() {
                c.append(events);
            }
        })
        .await
    }

    /// Removes what the persona did since the human's last action, for a rewrite.
    pub async fn drop_last_persona_turn(&self, chat_id: &str) -> Result<()> {
        let lock = self.gen_lock(chat_id);
        let _turn = lock.lock().await;
        self.update_chat(chat_id, |c| {
            let kept = c.events.iter().rposition(|e| e.actor() != c.persona).map_or(0, |i| i + 1);
            c.events.truncate(kept);
        })
        .await
    }
}

fn mcp_manager(paths: &Paths, offline: &Offline, config: McpConfig) -> McpManager {
    McpManager::new(config).with_workspace(paths.root.join("mcp")).with_offline(offline.clone())
}
