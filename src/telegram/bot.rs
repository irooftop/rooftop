//! The running bot: its identity, groups, the visitor conversations behind relayed messages,
//! and the answers it waits for.

use super::api::{BotApi, BotApiError};
use super::{BotConfig, BotSource};
use crate::util::{JsonStyle, read_json, write_json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Relayed messages remembered for routing replies.
const MAX_THREADS: usize = 5000;

/// A relayed Telegram message and the visitor conversation it belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Thread {
    pub(super) tg_chat: i64,
    pub(super) tg_msg: i64,
    pub(super) share_id: String,
    pub(super) chat_id: String,
    /// The visitor message this Telegram message shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) msg_id: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    /// The bot these groups belong to (another token starts afresh).
    #[serde(default)]
    bot_id: Option<i64>,
    /// Groups the bot is a member of: id → title.
    #[serde(default)]
    groups: BTreeMap<i64, String>,
    #[serde(default)]
    threads: Vec<Thread>,
}

/// A visitor message waiting for an answer.
pub(super) struct Pending {
    pub(super) seq: u64,
    pub(super) share_id: String,
    pub(super) tg_chat: i64,
    /// Message carrying the buttons, if it was delivered.
    pub(super) tg_msg: Option<i64>,
    /// ForceReply prompt sent after **Reply**.
    pub(super) prompt_msg: Option<i64>,
    /// The owner pressed **Reply**: no countdown until the next visitor message.
    pub(super) human: bool,
    pub(super) timer: Option<tokio::task::AbortHandle>,
    pub(super) guest: String,
}

impl Pending {
    pub(super) fn stop_countdown(&self) {
        if let Some(timer) = &self.timer {
            timer.abort();
        }
    }
}

/// Whose plain messages in a group are answers to a visitor (see [`ANSWER_WINDOW`]).
struct Answering {
    chat_id: String,
    share_id: String,
    until: Instant,
}

pub struct Bot {
    pub(super) cfg: BotConfig,
    pub(super) api: BotApi,
    path: PathBuf,
    data: Mutex<Persisted>,
    pub(super) pending: Mutex<HashMap<String, Pending>>,
    /// Chats whose AI answer is being generated.
    pub(super) busy: Mutex<HashSet<String>>,
    pub(super) seq: AtomicU64,
    me: Mutex<Option<(i64, String)>>,
    /// Privacy mode is off: the bot receives every group message, not only replies to it.
    reads_all: AtomicBool,
    /// (group, user) → the visitor their next plain message answers.
    answering: Mutex<HashMap<(i64, i64), Answering>>,
    /// Serializes relaying of visitor messages (keeps their order in the group).
    pub(super) relay_lock: tokio::sync::Mutex<()>,
    /// Why the bot can't work right now (wrong token, relay unreachable…).
    last_error: Mutex<Option<String>>,
    /// The polling task.
    pub(super) task: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Bot {
    pub fn new(cfg: BotConfig, data_dir: &std::path::Path) -> Arc<Self> {
        let file = if cfg.source == BotSource::Shared { "telegram-shared.json" } else { "telegram.json" };
        let path = data_dir.join(file);
        let data = read_json::<Persisted>(&path).unwrap_or_else(|e| {
            tracing::warn!("{e:#}");
            None
        });
        Arc::new(Self {
            api: BotApi::new(&cfg.api_base, &cfg.token),
            cfg,
            path,
            data: Mutex::new(data.unwrap_or_default()),
            pending: Default::default(),
            busy: Default::default(),
            seq: AtomicU64::new(1),
            me: Default::default(),
            reads_all: Default::default(),
            answering: Default::default(),
            relay_lock: Default::default(),
            last_error: Default::default(),
            task: Default::default(),
        })
    }

    pub(super) fn set_error(&self, e: Option<String>) {
        *self.last_error.lock().expect("tg error") = e;
    }

    /// Why the bot can't work right now.
    pub fn error(&self) -> Option<String> {
        self.last_error.lock().expect("tg error").clone()
    }

    pub fn source(&self) -> BotSource {
        self.cfg.source
    }

    fn save(&self) {
        let data = self.data.lock().expect("tg data");
        if let Err(e) = write_json(&self.path, &*data, JsonStyle::Compact) {
            tracing::warn!("saving the Telegram state: {e:#}");
        }
    }

    /// Whether this bot was started with the same configuration.
    pub(super) fn runs(&self, cfg: &BotConfig) -> bool {
        self.cfg == *cfg
    }

    /// Takes the identity `getMe` returned. The groups and threads of another bot are forgotten.
    pub(super) fn connected(&self, me: &Value) {
        let id = me["id"].as_i64().unwrap_or_default();
        let username = me["username"].as_str().unwrap_or_default().to_string();
        tracing::info!("Telegram bot @{username} connected");
        {
            let mut d = self.data.lock().expect("tg data");
            if d.bot_id.is_some_and(|previous| previous != id) {
                tracing::info!("Telegram bot changed, forgetting the groups of the previous one");
                *d = Persisted::default();
            }
            d.bot_id = Some(id);
        }
        self.save();
        // Privacy mode off: an answer can also be a plain message after pressing Reply.
        self.reads_all.store(me["can_read_all_group_messages"] == json!(true), Ordering::Relaxed);
        *self.me.lock().expect("tg me") = Some((id, username));
        self.set_error(None);
    }

    /// Follows a group to its new id.
    pub(super) fn migrate(&self, old: i64, new: i64) {
        {
            let mut d = self.data.lock().expect("tg data");
            if let Some(title) = d.groups.remove(&old).filter(|_| self.allowed(new)) {
                d.groups.insert(new, title);
            }
            for t in d.threads.iter_mut().filter(|t| t.tg_chat == old) {
                t.tg_chat = new;
            }
        }
        self.save();
    }

    /// Ends the polling and every countdown.
    pub(super) fn shut_down(&self) {
        if let Some(task) = self.task.lock().expect("tg task").take() {
            task.abort();
        }
        for (_, p) in self.pending.lock().expect("tg pending").drain() {
            p.stop_countdown();
        }
    }

    pub(super) async fn set_keyboard(&self, chat: i64, msg: i64, keyboard: Value) {
        let body = json!({"chat_id": chat, "message_id": msg, "reply_markup": keyboard});
        if let Err(e) = self.api.call("editMessageReplyMarkup", &body).await {
            // Also when the keyboard is already as asked for ("message is not modified").
            tracing::debug!("{e}");
        }
    }

    pub(super) async fn strip_keyboard(&self, chat: i64, msg: i64) {
        self.set_keyboard(chat, msg, json!({"inline_keyboard": []})).await;
    }

    pub(super) async fn answer_callback(&self, id: &str, text: &str) {
        if let Err(e) = self.api.call("answerCallbackQuery", &json!({"callback_query_id": id, "text": text})).await {
            tracing::debug!("{e}");
        }
    }

    pub fn username(&self) -> Option<String> {
        self.me.lock().expect("tg me").as_ref().map(|(_, u)| u.clone())
    }

    /// An invite from the hub that links a group to this app (shared bot only).
    pub async fn shared_link(&self) -> Result<Value, BotApiError> {
        self.api.call("iroofLink", &json!({})).await
    }

    pub(super) fn bot_id(&self) -> Option<i64> {
        self.me.lock().expect("tg me").as_ref().map(|(id, _)| *id)
    }

    pub(super) fn allowed(&self, chat: i64) -> bool {
        self.cfg.allowed_chats.is_empty() || self.cfg.allowed_chats.contains(&chat)
    }

    /// Groups that can be picked for a share link.
    pub fn groups(&self) -> Vec<(i64, String)> {
        let d = self.data.lock().expect("tg data");
        d.groups.iter().filter(|(id, _)| self.allowed(**id)).map(|(id, t)| (*id, t.clone())).collect()
    }

    pub fn has_group(&self, chat: i64) -> bool {
        self.allowed(chat) && self.data.lock().expect("tg data").groups.contains_key(&chat)
    }

    /// Remembers a group. Returns whether it is new.
    pub(super) fn register(&self, chat: i64, title: &str) -> bool {
        if !self.allowed(chat) {
            return false;
        }
        let changed = {
            let mut d = self.data.lock().expect("tg data");
            d.groups.insert(chat, title.to_string()).as_deref() != Some(title)
        };
        if changed {
            self.save();
        }
        changed
    }

    pub(super) fn unregister(&self, chat: i64) {
        if self.data.lock().expect("tg data").groups.remove(&chat).is_some() {
            self.save();
        }
    }

    pub(super) fn remember(&self, t: Thread) {
        {
            let mut d = self.data.lock().expect("tg data");
            d.threads.push(t);
            let n = d.threads.len();
            if n > MAX_THREADS {
                d.threads.drain(..n - MAX_THREADS);
            }
        }
        self.save();
    }

    pub(super) fn thread(&self, tg_chat: i64, tg_msg: i64) -> Option<Thread> {
        self.data.lock().expect("tg data").threads.iter().rev().find(|t| t.tg_chat == tg_chat && t.tg_msg == tg_msg).cloned()
    }

    /// From now on, plain messages of `user` in `tg_chat` answer the visitor of `chat_id`.
    pub(super) fn start_answering(&self, tg_chat: i64, user: i64, chat_id: &str, share_id: &str, window: Duration) {
        let a = Answering { chat_id: chat_id.to_string(), share_id: share_id.to_string(), until: Instant::now() + window };
        let mut all = self.answering.lock().expect("tg answering");
        all.retain(|_, a| a.until > Instant::now());
        all.insert((tg_chat, user), a);
    }

    pub(super) fn answering_for(&self, tg_chat: i64, user: i64) -> Option<(String, String)> {
        let all = self.answering.lock().expect("tg answering");
        all.get(&(tg_chat, user)).filter(|a| a.until > Instant::now()).map(|a| (a.chat_id.clone(), a.share_id.clone()))
    }

    /// The AI took over this visitor: plain messages no longer go there.
    pub(super) fn stop_answering(&self, chat_id: &str) {
        self.answering.lock().expect("tg answering").retain(|_, a| a.chat_id != chat_id);
    }

    /// Whether the bot receives plain (non-reply) messages in `tg_chat`:
    /// privacy mode is off, or the bot is an admin there.
    pub(super) async fn sees_all(&self, tg_chat: i64) -> bool {
        if self.reads_all.load(Ordering::Relaxed) {
            return true;
        }
        let Some(me) = self.bot_id() else { return false };
        match self.api.call("getChatMember", &json!({"chat_id": tg_chat, "user_id": me})).await {
            Ok(m) => matches!(m["status"].as_str(), Some("administrator" | "creator")),
            Err(_) => false,
        }
    }

    /// Whether the visitor of `chat_id` should see "typing…": an answer is
    /// being generated, the owner is writing, or the countdown runs.
    pub fn is_typing(&self, chat_id: &str) -> bool {
        self.busy.lock().expect("tg busy").contains(chat_id)
            || self.pending.lock().expect("tg pending").get(chat_id).is_some_and(|p| p.human || p.timer.is_some())
    }

    /// Removes the pending answer of `chat_id` (only if it is `seq`, when given).
    pub(super) fn take_pending(&self, chat_id: &str, seq: Option<u64>) -> Option<Pending> {
        let mut p = self.pending.lock().expect("tg pending");
        if seq.is_some_and(|s| p.get(chat_id).is_none_or(|x| x.seq != s)) {
            return None;
        }
        p.remove(chat_id)
    }
}
