//! Telegram relay for share links: the owner watches visitor conversations in
//! a Telegram group and decides who answers.
//!
//! * The bot token comes from the configuration (`TELEGRAM_BOT_TOKEN`). Updates
//!   are fetched by long polling, so no public URL or webhook is needed.
//! * A share link can point at a group the bot is a member of
//!   ([`crate::share::Share::telegram_chat_id`]). Every visitor message is posted
//!   there with two inline buttons: **✍️ Reply** and **🤖 AI reply (10 s)**.
//!   Nobody clicks → the persona (LLM) answers when the countdown ends. **AI
//!   reply** answers right away. **Reply** stops the countdown and asks for a
//!   reply (ForceReply). The owner's text then reaches the visitor as a
//!   message of the persona, indistinguishable from an AI answer.
//! * Bots in groups run in privacy mode by default: they still receive button
//!   presses, replies to their own messages, commands and membership changes,
//!   which is all this relay needs. Any reply to a relayed message (or to an
//!   AI answer) is delivered to that visitor.
//! * Only members of the selected group can act: callbacks and replies are
//!   accepted only from the group the share is linked to.

pub mod api;
mod bot;
mod conversation;

pub use bot::Bot;
pub use conversation::relay_guest_message;

use crate::share::Share;
use crate::state::AppState;
use crate::store::TelegramMode;
use anyhow::{Result, bail};
use api::BotApiError;
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Default countdown before the AI answers on its own.
pub const DEFAULT_AI_DELAY_SECS: u32 = 10;
/// Name of a group whose title is unknown.
const UNTITLED: &str = "Telegram group";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BotSource {
    /// `TELEGRAM_BOT_TOKEN`.
    Env,
    /// The owner's own bot, from Settings.
    Own,
    /// The relay hub's shared bot ([`crate::relay::shared_bot`]).
    Shared,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BotConfig {
    pub token: String,
    /// Bot API base URL, `https://api.telegram.org` (or a local Bot API server, or the relay hub).
    pub api_base: String,
    /// Groups the relay may use. Empty: every group the bot is added to.
    pub allowed_chats: Vec<i64>,
    pub source: BotSource,
}

/// The running bot.
pub fn bot(st: &AppState) -> Option<Arc<Bot>> {
    st.telegram.read().expect("tg bot").clone()
}

/// Whether visitor messages of `share` go to Telegram (instead of the AI answering directly).
pub fn relay_active(st: &AppState, share: &Share) -> bool {
    share.telegram_chat_id.is_some() && bot(st).is_some()
}

pub fn is_typing(st: &AppState, chat_id: &str) -> bool {
    bot(st).is_some_and(|b| b.is_typing(chat_id))
}

/// Starts the bot (replacing a running one): resolves its identity and polls
/// for updates in the background.
pub fn start(st: &Arc<AppState>, cfg: BotConfig) -> Result<()> {
    if cfg.token.trim().is_empty() {
        bail!("empty Telegram bot token");
    }
    stop(st);
    let bot = Bot::new(cfg, &st.paths.root);
    *st.telegram.write().expect("tg bot") = Some(bot.clone());
    let task = tokio::spawn(run(st.clone(), bot.clone()));
    *bot.task.lock().expect("tg task") = Some(task.abort_handle());
    Ok(())
}

/// Stops the bot. Pending countdowns end without an answer from Telegram.
pub fn stop(st: &AppState) {
    if let Some(old) = st.telegram.write().expect("tg bot").take() {
        old.shut_down();
    }
}

/// Starts, switches or stops the bot to match the configuration, else Settings → Telegram.
pub async fn apply(st: &Arc<AppState>) -> Result<()> {
    let _guard = st.control.lock().await;
    // Offline mode: no Telegram, own bot or shared.
    if st.is_offline() {
        stop(st);
        return Ok(());
    }
    let tg = st.db.read().await.settings.telegram.clone();
    let cfg = match tg.mode {
        _ if st.config.telegram_bot.is_some() => st.config.telegram_bot.clone(),
        TelegramMode::Off => None,
        TelegramMode::Own if tg.token.trim().is_empty() => None,
        TelegramMode::Own => Some(BotConfig {
            token: tg.token.trim().to_string(),
            api_base: st.config.telegram_api.clone(),
            allowed_chats: Vec::new(),
            source: BotSource::Own,
        }),
        TelegramMode::Shared => {
            let account = crate::sharing::ensure_account(st, false).await?;
            Some(BotConfig {
                token: account.secret,
                api_base: format!("{}{}", account.base, crate::relay::protocol::TG_PATH),
                allowed_chats: Vec::new(),
                source: BotSource::Shared,
            })
        }
    };
    match cfg {
        Some(cfg) if bot(st).is_some_and(|b| b.runs(&cfg)) => Ok(()),
        Some(cfg) => start(st, cfg),
        None => {
            stop(st);
            Ok(())
        }
    }
}

/// Connects, retrying as long as it takes, then handles updates for good.
async fn run(st: Arc<AppState>, bot: Arc<Bot>) {
    let mut wait = 5;
    loop {
        match bot.api.call("getMe", &json!({})).await {
            Ok(me) => {
                bot.connected(&me);
                break;
            }
            Err(e) => {
                tracing::warn!("Telegram bot: {e}, retrying in {wait} s");
                bot.set_error(Some(explain(bot.source(), &e)));
                if bot.source() == BotSource::Shared && e.is_bad_token() {
                    // The hub lost the account (or it expired): claim it again with the same secret.
                    if let Err(e) = crate::sharing::ensure_account(&st, true).await {
                        bot.set_error(Some(e.to_string()));
                    }
                }
                tokio::time::sleep(Duration::from_secs(wait)).await;
                wait = (wait * 2).min(120);
            }
        }
    }
    // Configured groups get their title (and show up before anyone writes there).
    for chat in &bot.cfg.allowed_chats {
        match bot.api.call("getChat", &json!({"chat_id": chat})).await {
            Ok(c) => {
                bot.register(*chat, c["title"].as_str().unwrap_or(UNTITLED));
            }
            Err(e) => tracing::warn!("Telegram group {chat}: {e}"),
        }
    }
    let mut offset = 0;
    loop {
        match bot.api.updates(&mut offset).await {
            Ok(updates) => {
                bot.set_error(None);
                for u in updates {
                    if let Err(e) = conversation::handle_update(&st, &bot, &u).await {
                        tracing::warn!("Telegram update: {e:#}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!("{e}");
                bot.set_error(Some(explain(bot.source(), &e)));
                tokio::time::sleep(Duration::from_secs(if e.is_conflict() { 30 } else { 5 })).await;
            }
        }
    }
}

/// What a failure means for the owner.
fn explain(source: BotSource, e: &BotApiError) -> String {
    match (source, e.code()) {
        (BotSource::Shared, Some(501)) => "This relay doesn't offer a shared bot. Use your own bot instead.".into(),
        (_, Some(409)) => "Another program uses this bot (or it has a webhook). One bot token works in one place only.".into(),
        (BotSource::Shared, _) if e.is_bad_token() => "The relay doesn't know this app yet, registering again…".into(),
        (_, _) if e.is_bad_token() => "Telegram rejected the bot token. Copy it again from @BotFather.".into(),
        (BotSource::Shared, _) => format!("Can't reach the shared bot: {e}"),
        _ => format!("Can't reach Telegram: {e}"),
    }
}
