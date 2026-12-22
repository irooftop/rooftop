//! Shared Telegram bot of a relay hub: one bot (e.g. @iRoofTopBot) serves the
//! Telegram relay of many iRoof.top apps that don't have a bot of their own.
//!
//! * The hub alone polls Telegram (a bot token allows one poller). Each update
//!   goes to the app whose group it comes from.
//! * Apps talk to a Bot API-compatible proxy: `<hub>/relay/v1/tg/bot<secret>/<method>`.
//!   So the app's [`crate::telegram`] works unchanged, with the account secret in
//!   place of a bot token. The proxy only allows the methods the relay needs,
//!   and only for the app's own groups (and its own button presses).
//! * A group is linked to an app with a one-time code: the app shows
//!   `https://t.me/<bot>?startgroup=<code>`, Telegram adds the bot to the chosen
//!   group and posts `/start <code>` there.
//! * Messages pass through the hub in plain text (Telegram bots have no
//!   end-to-end encryption). Whoever runs the hub could read them.

use crate::relay::hub::{Hub, account_id};
use crate::share::limiter::Limiter;
use crate::telegram::api::{BotApi, command, is_group, joined};
use crate::util::{JsonStyle, random_secret, read_json, write_json};
use anyhow::Result;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const CODE_TTL: Duration = Duration::from_secs(3600);
const QUEUE_MAX: usize = 1000;
const MAX_POLL: u64 = 50;
/// Telegram accepts answers to a button press only for a while.
const CALLBACK_TTL: Duration = Duration::from_secs(900);
const HOW_TO_CONNECT: &str = "👋 I relay iRoof.top share links. To connect a group, open iRoof.top → Settings → Telegram → <b>Shared bot</b> → <b>Add to a group</b> and pick the group there.";

#[derive(Debug, Clone)]
pub struct SharedBotConfig {
    pub token: String,
    pub api_base: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Links {
    /// Telegram group id → account id.
    #[serde(default)]
    chats: BTreeMap<i64, String>,
}

struct Queue {
    next: i64,
    items: VecDeque<(i64, Value)>,
    notify: Arc<Notify>,
}

impl Queue {
    fn new() -> Self {
        // Ids keep growing across hub restarts, so an app's offset never skips new updates.
        Self { next: chrono::Utc::now().timestamp_millis(), items: VecDeque::new(), notify: Arc::new(Notify::new()) }
    }
}

pub struct SharedBot {
    api: BotApi,
    path: PathBuf,
    links: std::sync::Mutex<Links>,
    me: std::sync::Mutex<Option<Value>>,
    queues: std::sync::Mutex<HashMap<String, Queue>>,
    /// One-time group link codes → (account, created).
    codes: std::sync::Mutex<HashMap<String, (String, Instant)>>,
    /// Button presses → (account, received): only that app may answer them.
    callbacks: std::sync::Mutex<HashMap<String, (String, Instant)>>,
    limiter: std::sync::Mutex<Limiter>,
}

/// An error reply in the format of the Bot API.
pub fn refuse(status: StatusCode, description: &str) -> Response {
    (status, axum::Json(json!({"ok": false, "error_code": status.as_u16(), "description": description}))).into_response()
}

fn ok(result: Value) -> Response {
    axum::Json(json!({"ok": true, "result": result})).into_response()
}

/// `chat_id` as a number (Telegram also accepts it as a string).
fn chat_of(body: &Value) -> Option<i64> {
    match &body["chat_id"] {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The chat an update belongs to.
fn update_chat(u: &Value) -> Option<&Value> {
    ["message", "edited_message", "my_chat_member"]
        .iter()
        .find_map(|k| u.get(*k).map(|m| &m["chat"]))
        .or_else(|| u.get("callback_query").map(|c| &c["message"]["chat"]))
        .filter(|c| c.is_object())
}

impl SharedBot {
    pub fn new(cfg: SharedBotConfig, data_dir: &std::path::Path) -> Result<Arc<Self>> {
        let path = data_dir.join("relay-telegram.json");
        Ok(Arc::new(Self {
            api: BotApi::new(&cfg.api_base, &cfg.token),
            links: std::sync::Mutex::new(read_json(&path)?.unwrap_or_default()),
            path,
            me: Default::default(),
            queues: Default::default(),
            codes: Default::default(),
            callbacks: Default::default(),
            limiter: Default::default(),
        }))
    }

    pub fn username(&self) -> Option<String> {
        self.me.lock().expect("tg me").as_ref().and_then(|m| m["username"].as_str().map(String::from))
    }

    fn bot_id(&self) -> Option<i64> {
        self.me.lock().expect("tg me").as_ref().and_then(|m| m["id"].as_i64())
    }

    /// Changes the links between groups and apps, and saves them.
    fn update_links<R>(&self, change: impl FnOnce(&mut BTreeMap<i64, String>) -> R) -> R {
        let mut links = self.links.lock().expect("tg links");
        let result = change(&mut links.chats);
        if let Err(e) = write_json(&self.path, &*links, JsonStyle::Pretty) {
            tracing::warn!("saving the groups of the shared bot: {e:#}");
        }
        result
    }

    fn owner(&self, chat: i64) -> Option<String> {
        self.links.lock().expect("tg links").chats.get(&chat).cloned()
    }

    fn push(&self, account: &str, mut update: Value) {
        let mut queues = self.queues.lock().expect("tg queues");
        let q = queues.entry(account.to_string()).or_insert_with(Queue::new);
        let id = q.next;
        q.next += 1;
        update["update_id"] = json!(id);
        q.items.push_back((id, update));
        while q.items.len() > QUEUE_MAX {
            q.items.pop_front();
        }
        q.notify.notify_waiters();
    }

    /// A fresh one-time code that links a group to `account`.
    fn new_code(&self, account: &str) -> String {
        let mut codes = self.codes.lock().expect("tg codes");
        codes.retain(|_, (_, t)| t.elapsed() < CODE_TTL);
        let code = random_secret(16);
        codes.insert(code.clone(), (account.to_string(), Instant::now()));
        code
    }

    /// The account a link code was made for. A code works once.
    fn redeem(&self, code: &str) -> Option<String> {
        let (account, created) = self.codes.lock().expect("tg codes").remove(code)?;
        (created.elapsed() < CODE_TTL).then_some(account)
    }

    fn member_update(&self, chat: &Value, status: &str) -> Value {
        let me = self.me.lock().expect("tg me").clone().unwrap_or_default();
        json!({"my_chat_member": {"chat": chat, "date": chrono::Utc::now().timestamp(), "new_chat_member": {"status": status, "user": me}}})
    }

    /// Routes one update from Telegram.
    async fn route(&self, hub: &Hub, u: Value) {
        let Some(chat) = update_chat(&u).cloned() else { return };
        let Some(chat_id) = chat["id"].as_i64() else { return };
        if let Some(code) = self.link_code(&u) {
            return self.connect_group(hub, &chat, chat_id, code).await;
        }
        let member = u.get("my_chat_member").and_then(joined);
        let Some(owner) = self.owner(chat_id) else {
            let asked = u["message"]["text"].as_str().is_some_and(|t| matches!(command(t).0, "/start" | "/help"));
            if (is_group(&chat) && member == Some(true)) || asked {
                self.api.notify(chat_id, HOW_TO_CONNECT, None).await;
            }
            return;
        };
        if let Some(new_id) = u["message"]["migrate_to_chat_id"].as_i64() {
            self.update_links(|links| {
                links.remove(&chat_id);
                links.insert(new_id, owner.clone());
            });
        }
        if let Some(id) = u["callback_query"]["id"].as_str() {
            let mut callbacks = self.callbacks.lock().expect("tg callbacks");
            callbacks.retain(|_, (_, received)| received.elapsed() < CALLBACK_TTL);
            callbacks.insert(id.to_string(), (owner.clone(), Instant::now()));
        }
        if member == Some(false) {
            self.update_links(|links| links.remove(&chat_id));
        }
        self.push(&owner, u);
    }

    /// The code of a `/start <code>` addressed to this bot.
    fn link_code<'a>(&self, u: &'a Value) -> Option<&'a str> {
        let text = u["message"]["text"].as_str()?;
        let (command, bot) = command(text);
        let for_me = bot.is_none_or(|b| self.username().is_some_and(|me| me.eq_ignore_ascii_case(b)));
        text.split_whitespace().nth(1).filter(|_| command == "/start" && for_me)
    }

    /// Links a group to the app that made `code`.
    async fn connect_group(&self, hub: &Hub, chat: &Value, chat_id: i64, code: &str) {
        if !is_group(chat) {
            return self.api.notify(chat_id, "Add me to a group from iRoof.top: Settings → Telegram → <b>Add to a group</b>.", None).await;
        }
        let Some(account) = self.redeem(code) else {
            let text = "⚠️ This invite expired or was already used. In iRoof.top press <b>Add to a group</b> again.";
            return self.api.notify(chat_id, text, None).await;
        };
        let previous = self.update_links(|links| links.insert(chat_id, account.clone()));
        if let Some(previous) = previous.filter(|p| *p != account) {
            self.push(&previous, self.member_update(chat, "left"));
        }
        tracing::info!(name = hub.account_name(&account).unwrap_or_default(), chat_id, "relay bot: group linked");
        // The app registers the group and greets it, as when its own bot is added.
        self.push(&account, self.member_update(chat, "member"));
    }
}

/// Polls the shared bot and routes updates to the apps.
pub fn start(hub: Arc<Hub>, tg: Arc<SharedBot>) {
    tokio::spawn(async move {
        loop {
            match tg.api.call("getMe", &json!({})).await {
                Ok(me) => {
                    tracing::info!("relay: shared Telegram bot @{} connected", me["username"].as_str().unwrap_or("?"));
                    *tg.me.lock().expect("tg me") = Some(me);
                    break;
                }
                Err(e) => tracing::warn!("relay bot: {e}"),
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
        let mut offset = 0;
        loop {
            match tg.api.updates(&mut offset).await {
                Ok(updates) => {
                    for u in updates {
                        tg.route(&hub, u).await;
                    }
                }
                Err(e) => {
                    tracing::warn!("relay bot: {e}");
                    tokio::time::sleep(Duration::from_secs(if e.code().is_some() { 10 } else { 5 })).await;
                }
            }
        }
    });
}

/// `POST <TG_PATH>/bot<secret>/<method>`: the Bot API, limited to the app's groups.
pub async fn handle(hub: &Hub, tg: &SharedBot, rest: &str, req: Request) -> Response {
    let Some((token, method)) = rest.split_once('/') else { return refuse(StatusCode::NOT_FOUND, "Not Found") };
    let Some(account) = token.strip_prefix("bot").and_then(account_id).filter(|a| hub.account_name(a).is_some()) else {
        return refuse(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let body: Value = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) if b.is_empty() => json!({}),
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(v) => v,
            Err(_) => return refuse(StatusCode::BAD_REQUEST, "Bad Request: invalid JSON"),
        },
        Err(_) => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "Request Entity Too Large"),
    };
    if !matches!(method, "getUpdates" | "getMe")
        && tg.limiter.lock().expect("tg limiter").hit(&account, 120, Duration::from_secs(60)).is_err()
    {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "Too Many Requests: retry after 30");
    }
    let Some(me) = tg.me.lock().expect("tg me").clone() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable: the shared bot is starting");
    };
    match method {
        "getMe" => ok(me),
        "getUpdates" => ok(poll(tg, &account, &body).await),
        "iroofLink" => {
            let code = tg.new_code(&account);
            let username = tg.username().unwrap_or_default();
            ok(json!({"username": username, "code": code, "url": format!("https://t.me/{username}?startgroup={code}")}))
        }
        "sendMessage" | "editMessageReplyMarkup" | "editMessageText" | "getChat" | "getChatMember" | "setMessageReaction" => {
            let Some(chat) = chat_of(&body) else { return refuse(StatusCode::BAD_REQUEST, "Bad Request: chat_id is required") };
            if tg.owner(chat).as_deref() != Some(account.as_str()) {
                return refuse(StatusCode::FORBIDDEN, "Forbidden: this group isn't linked to your app");
            }
            if method == "getChatMember" && body["user_id"].as_i64() != tg.bot_id() {
                return refuse(StatusCode::FORBIDDEN, "Forbidden: only the bot's own membership can be read");
            }
            forward(tg, method, &body).await
        }
        "answerCallbackQuery" => {
            let id = body["callback_query_id"].as_str().unwrap_or_default();
            let mine = tg.callbacks.lock().expect("tg callbacks").get(id).is_some_and(|(a, _)| *a == account);
            if !mine {
                return refuse(StatusCode::FORBIDDEN, "Forbidden: unknown callback query");
            }
            forward(tg, method, &body).await
        }
        _ => refuse(StatusCode::FORBIDDEN, "Forbidden: this method isn't available through the shared bot"),
    }
}

async fn forward(tg: &SharedBot, method: &str, body: &Value) -> Response {
    match tg.api.reply(method, body).await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => refuse(StatusCode::BAD_GATEWAY, &format!("Bad Gateway: {e}")),
    }
}

/// Long poll of an app's queue, like `getUpdates` (`offset`, `timeout`, `limit`).
async fn poll(tg: &SharedBot, account: &str, body: &Value) -> Value {
    let offset = body["offset"].as_i64().unwrap_or(0);
    let limit = body["limit"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
    let wait = Duration::from_secs(body["timeout"].as_u64().unwrap_or(0).min(MAX_POLL));
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let notify = {
            let mut queues = tg.queues.lock().expect("tg queues");
            let q = queues.entry(account.to_string()).or_insert_with(Queue::new);
            while q.items.front().is_some_and(|(id, _)| *id < offset) {
                q.items.pop_front();
            }
            if !q.items.is_empty() {
                return Value::Array(q.items.iter().take(limit).map(|(_, u)| u.clone()).collect());
            }
            q.notify.clone()
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Re-check: an update may have arrived between the lock and `enable`.
        if tg.queues.lock().expect("tg queues").get(account).is_some_and(|q| q.items.iter().any(|(id, _)| *id >= offset)) {
            continue;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return json!([]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_ids_and_update_chats() {
        assert_eq!(chat_of(&json!({"chat_id": -100123})), Some(-100123));
        assert_eq!(chat_of(&json!({"chat_id": "-5"})), Some(-5));
        assert_eq!(chat_of(&json!({})), None);
        let cq = json!({"callback_query": {"id": "1", "message": {"chat": {"id": -7}}}});
        assert_eq!(update_chat(&cq).unwrap()["id"], -7);
        assert!(update_chat(&json!({"poll": {}})).is_none());
    }
}
