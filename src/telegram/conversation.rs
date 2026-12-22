//! The conversation in the group: visitor messages with their buttons, the countdown to the
//! AI's answer, and the owner's answers.

use super::api::{command, is_group, joined};
use super::bot::{Bot, Pending, Thread};
use super::{DEFAULT_AI_DELAY_SECS, UNTITLED};
use crate::chat::Event;
use crate::model::Message;
use crate::persona::agent;
use crate::share::{GuestSession, Share};
use crate::state::AppState;
use crate::util::{now_string, truncate};
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// After **Reply**, the presser's plain (non-reply) messages go to that visitor for this long…
const ANSWER_WINDOW: Duration = Duration::from_secs(15 * 60);
/// …and after each answer for this long, so an answer can span several messages.
const FOLLOW_UP: Duration = Duration::from_secs(2 * 60);
/// Telegram's limit for a message, in characters.
const TELEGRAM_MAX_TEXT: usize = 4096;
/// How much of a message is relayed: leaves room for the header around it.
const MAX_TEXT: usize = 3500;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Text of a message for the group: its text, or a media label plus the
/// transcript / description when there is one.
fn describe(m: &Message) -> String {
    let base = m.preview(MAX_TEXT);
    match m.media.as_ref().and_then(|md| md.description.as_deref()).filter(|d| !d.trim().is_empty()) {
        Some(d) if m.text.trim().is_empty() => format!("{base} {}", truncate(d.trim(), MAX_TEXT)),
        _ => base,
    }
}

fn keyboard(chat_id: &str, seq: u64, countdown: Option<u32>) -> Value {
    let ai = match countdown {
        Some(s) if s > 0 => format!("🤖 AI reply ({s} s)"),
        _ => "🤖 AI reply".to_string(),
    };
    json!({"inline_keyboard": [[
        {"text": "✍️ Reply", "callback_data": format!("r:{chat_id}:{seq}")},
        {"text": ai, "callback_data": format!("a:{chat_id}:{seq}")},
    ]]})
}

fn guest_name(session: &GuestSession) -> String {
    session.name.clone().unwrap_or_else(|| format!("Guest {}", &session.id[..4.min(session.id.len())]))
}

/// Posts a new visitor message to the share's group with the answer buttons
/// and starts the AI countdown. Errors are logged: the visitor's message is
/// already stored, and the AI still answers if Telegram is unreachable.
pub async fn relay_guest_message(st: &Arc<AppState>, share: &Share, session: &GuestSession, msg_id: i64) {
    let (Some(bot), Some(tg_chat)) = (super::bot(st), share.telegram_chat_id) else { return };
    let _order = bot.relay_lock.lock().await;
    let chat_id = session.chat_id.clone();
    let Ok((rec, chat)) = st.snapshot(&chat_id).await else { return };
    let Some(m) = chat.find_message(&rec.export, msg_id) else { return };
    let guest = guest_name(session);
    let mut text = format!("💬 <b>{}</b> <i>· /s/{}</i>\n", esc(&guest), esc(&share.slug));
    if let Some(r) = m.reply_to.and_then(|r| chat.find_message(&rec.export, r)) {
        text.push_str(&format!("<i>↩️ {}</i>\n", esc(&r.preview(80))));
    }
    text.push_str(&esc(&describe(m)));

    let seq = bot.seq.fetch_add(1, Ordering::Relaxed);
    let previous = bot.take_pending(&chat_id, None);
    let human = previous.as_ref().is_some_and(|p| p.human);
    if let Some(p) = &previous {
        p.stop_countdown();
        if let Some(msg) = p.tg_msg {
            bot.strip_keyboard(p.tg_chat, msg).await;
        }
    }
    let delay = share.ai_delay_secs;
    let countdown = (!human).then_some(delay);
    let tg_msg = match bot.api.send(tg_chat, &text, None, Some(keyboard(&chat_id, seq, countdown))).await {
        Ok(id) => {
            bot.remember(Thread { tg_chat, tg_msg: id, share_id: share.id.clone(), chat_id: chat_id.clone(), msg_id: Some(msg_id) });
            Some(id)
        }
        Err(e) => {
            tracing::warn!(slug = %share.slug, "relaying a visitor message failed: {e:#}");
            None
        }
    };
    // Nobody can press a button that wasn't delivered: the AI answers anyway.
    let delay = if tg_msg.is_none() { delay.max(DEFAULT_AI_DELAY_SECS) } else { delay };
    let timer = (!human && delay > 0).then(|| {
        let st = st.clone();
        let chat_id = chat_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay.into())).await;
            if let Some(p) = super::bot(&st).and_then(|b| b.take_pending(&chat_id, Some(seq))) {
                ai_answer(st, chat_id, p).await;
            }
        })
        .abort_handle()
    });
    let pending = Pending {
        seq,
        share_id: share.id.clone(),
        tg_chat,
        tg_msg,
        prompt_msg: previous.as_ref().and_then(|p| p.prompt_msg).filter(|_| human),
        human,
        timer,
        guest,
    };
    bot.pending.lock().expect("tg pending").insert(chat_id, pending);
}

async fn strip_buttons(bot: &Bot, p: &Pending) {
    for msg in [p.tg_msg, p.prompt_msg].into_iter().flatten() {
        bot.strip_keyboard(p.tg_chat, msg).await;
    }
}

/// Runs the persona for a taken pending answer and posts what it said.
async fn ai_answer(st: Arc<AppState>, chat_id: String, p: Pending) {
    let Some(bot) = super::bot(&st) else { return };
    bot.stop_answering(&chat_id);
    strip_buttons(&bot, &p).await;
    let share = st.db.read().await.shares.get(&p.share_id).cloned();
    let Some(share) = share.filter(|s| s.is_active()) else { return };
    // Same accounting as the web flow: AI answers count against the limit.
    {
        let mut db = st.db.write().await;
        let Some(s) = db.shares.get_mut(&p.share_id) else { return };
        if s.is_exhausted(&chat_id) {
            drop(db);
            bot.api.notify(p.tg_chat, "⛔ This link reached its limit of AI answers. Reply yourself to keep talking.", p.tg_msg).await;
            return;
        }
        if let Some(g) = s.sessions.iter_mut().filter(|g| g.chat_id == chat_id).max_by(|a, b| a.last_seen.cmp(&b.last_seen)) {
            g.replies += 1;
        }
        if let Err(e) = st.paths.save_share(s) {
            tracing::warn!("saving share: {e:#}");
        }
    }
    bot.busy.lock().expect("tg busy").insert(chat_id.clone());
    let outcome = agent::respond(&st, &chat_id).await;
    bot.busy.lock().expect("tg busy").remove(&chat_id);
    let (events, error) = match outcome {
        Ok(o) => (o.events, o.error),
        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
    };
    let mut lines = Vec::new();
    for e in &events {
        match e {
            Event::Message(m) => lines.push(esc(&describe(m))),
            Event::Reaction { emoji, removed: false, .. } => lines.push(format!("<i>reacted {}</i>", esc(emoji))),
            Event::Reaction { .. } => {}
        }
    }
    let guest = esc(&p.guest);
    let text = match error {
        _ if !lines.is_empty() => format!("🤖 <b>AI</b> → {guest}:\n{}", truncate(&lines.join("\n"), MAX_TEXT)),
        Some(err) => format!("⚠️ The AI couldn't answer {guest}: {}", esc(&truncate(&err, 300))),
        None => format!("🤖 The AI chose not to answer {guest}."),
    };
    match bot.api.send(p.tg_chat, &text, p.tg_msg, None).await {
        Ok(id) => bot.remember(Thread { tg_chat: p.tg_chat, tg_msg: id, share_id: share.id.clone(), chat_id, msg_id: None }),
        Err(e) => tracing::warn!("posting the AI answer failed: {e:#}"),
    }
}

pub(super) async fn handle_update(st: &Arc<AppState>, bot: &Arc<Bot>, u: &Value) -> Result<()> {
    if let Some(cq) = u.get("callback_query") {
        return on_callback(st, bot, cq).await;
    }
    if let Some(m) = u.get("my_chat_member") {
        let chat = &m["chat"];
        let id = chat["id"].as_i64().unwrap_or_default();
        if !is_group(chat) {
            return Ok(());
        }
        match joined(m) {
            Some(true) => {
                let title = chat["title"].as_str().unwrap_or(UNTITLED);
                if bot.register(id, title) {
                    let text = format!(
                        "👋 Ready. In iRoof.top open a chat → <b>Share</b> → pick <b>{}</b> under Telegram. Visitor messages will appear here with <b>Reply</b> and <b>AI reply</b> buttons.",
                        esc(title)
                    );
                    bot.api.notify(id, &text, None).await;
                } else if !bot.allowed(id) {
                    tracing::info!("Telegram group {id} is not in TELEGRAM_CHAT_ID, ignoring it");
                }
            }
            Some(false) => bot.unregister(id),
            None => {}
        }
        return Ok(());
    }
    if let Some(m) = u.get("message") {
        return on_message(st, bot, m).await;
    }
    Ok(())
}

/// The share of a visitor conversation, if it is linked to `tg_chat`.
async fn linked_share(st: &AppState, chat_id: &str, tg_chat: i64) -> Option<Share> {
    let db = st.db.read().await;
    let share_id = db.chats.get(chat_id)?.guest.as_ref()?.share_id.clone();
    db.shares.get(&share_id).filter(|s| s.telegram_chat_id == Some(tg_chat)).cloned()
}

async fn on_callback(st: &Arc<AppState>, bot: &Arc<Bot>, cq: &Value) -> Result<()> {
    let id = cq["id"].as_str().unwrap_or_default();
    let tg_chat = cq["message"]["chat"]["id"].as_i64().unwrap_or_default();
    let tg_msg = cq["message"]["message_id"].as_i64();
    let data = cq["data"].as_str().unwrap_or_default();
    let mut parts = data.splitn(3, ':');
    let (Some(kind), Some(chat_id), Some(seq)) = (parts.next(), parts.next(), parts.next().and_then(|s| s.parse::<u64>().ok())) else {
        bot.answer_callback(id, "Unknown button.").await;
        return Ok(());
    };
    let Some(share) = linked_share(st, chat_id, tg_chat).await else {
        bot.answer_callback(id, "This conversation is no longer linked to this group.").await;
        if let Some(m) = tg_msg {
            bot.strip_keyboard(tg_chat, m).await;
        }
        return Ok(());
    };
    let stale = || async {
        bot.answer_callback(id, "Already answered.").await;
        if let Some(m) = tg_msg {
            bot.strip_keyboard(tg_chat, m).await;
        }
    };
    match kind {
        "a" => {
            let Some(p) = bot.take_pending(chat_id, Some(seq)) else {
                stale().await;
                return Ok(());
            };
            p.stop_countdown();
            bot.answer_callback(id, "🤖 The AI is answering…").await;
            tokio::spawn(ai_answer(st.clone(), chat_id.to_string(), p));
        }
        "r" => {
            let taken = {
                let mut all = bot.pending.lock().expect("tg pending");
                match all.get_mut(chat_id) {
                    Some(p) if p.seq == seq => {
                        p.stop_countdown();
                        p.timer = None;
                        p.human = true;
                        Some((p.tg_msg, p.guest.clone()))
                    }
                    _ => None,
                }
            };
            let Some((msg, guest)) = taken else {
                stale().await;
                return Ok(());
            };
            let who = &cq["from"];
            let user = who["id"].as_i64().unwrap_or_default();
            bot.start_answering(tg_chat, user, chat_id, &share.id, ANSWER_WINDOW);
            let plain = bot.sees_all(tg_chat).await;
            bot.answer_callback(id, if plain { "Write your answer." } else { "Write your answer as a reply." }).await;
            if let Some(m) = msg {
                bot.set_keyboard(
                    tg_chat,
                    m,
                    json!({"inline_keyboard": [[{"text": "🤖 Let the AI answer", "callback_data": format!("a:{chat_id}:{seq}")}]]}),
                )
                .await;
            }
            let mention = format!("<a href=\"tg://user?id={user}\">{}</a>", esc(who["first_name"].as_str().unwrap_or("You")));
            let text = if plain {
                format!("✍️ {mention}, write your answer to <b>{}</b>: just send it, or reply to this message.", esc(&guest))
            } else {
                format!("✍️ {mention}, reply to this message with your answer to <b>{}</b>.", esc(&guest))
            };
            let markup =
                json!({"force_reply": true, "selective": true, "input_field_placeholder": truncate(&format!("Answer {guest}"), 60)});
            match bot.api.send(tg_chat, &text, msg, Some(markup)).await {
                Ok(prompt) => {
                    bot.remember(Thread {
                        tg_chat,
                        tg_msg: prompt,
                        share_id: share.id.clone(),
                        chat_id: chat_id.to_string(),
                        msg_id: None,
                    });
                    if let Some(p) = bot.pending.lock().expect("tg pending").get_mut(chat_id).filter(|p| p.seq == seq) {
                        p.prompt_msg = Some(prompt);
                    }
                }
                Err(e) => tracing::warn!("{e:#}"),
            }
        }
        _ => bot.answer_callback(id, "Unknown button.").await,
    }
    Ok(())
}

async fn on_message(st: &Arc<AppState>, bot: &Arc<Bot>, m: &Value) -> Result<()> {
    let chat = &m["chat"];
    let tg_chat = chat["id"].as_i64().unwrap_or_default();
    let group = is_group(chat);
    if group {
        bot.register(tg_chat, chat["title"].as_str().unwrap_or(UNTITLED));
    }
    // A group upgraded to a supergroup gets a new id: move the links along.
    if let Some(new_id) = m["migrate_to_chat_id"].as_i64() {
        bot.migrate(tg_chat, new_id);
        relink_shares(st, tg_chat, new_id).await;
        return Ok(());
    }
    let text = m["text"].as_str().or_else(|| m["caption"].as_str()).unwrap_or_default().trim().to_string();
    if matches!(command(&text).0, "/start" | "/chatid" | "/help") {
        let reply = if group && bot.allowed(tg_chat) {
            format!(
                "This group is ready (id <code>{tg_chat}</code>). In iRoof.top open a chat → <b>Share</b> → pick it under Telegram. Visitor messages then appear here: press <b>Reply</b> and answer, or let the AI answer when the countdown ends."
            )
        } else if group {
            format!("This group (id <code>{tg_chat}</code>) isn't in TELEGRAM_CHAT_ID of the iRoof.top server.")
        } else {
            "Add me to a group, then pick that group when you share a chat in iRoof.top.".to_string()
        };
        bot.api.notify(tg_chat, &reply, m["message_id"].as_i64()).await;
        return Ok(());
    }
    if m["from"]["is_bot"] == json!(true) {
        return Ok(());
    }
    let user = m["from"]["id"].as_i64();
    let replied = &m["reply_to_message"];
    // In forum groups every message "replies" to its topic's first message.
    let topic_root = m["is_topic_message"] == json!(true) && replied["message_id"] == m["message_thread_id"];
    let thread = if replied.is_object() && !topic_root {
        // An explicit reply counts only when it replies to the relay: the visitor
        // message, the ✍️ prompt or an AI answer.
        let (Some(rt_id), Some(bot_id)) = (replied["message_id"].as_i64(), bot.bot_id()) else { return Ok(()) };
        if replied["from"]["id"].as_i64() != Some(bot_id) {
            return Ok(());
        }
        let Some(thread) = bot.thread(tg_chat, rt_id) else { return Ok(()) };
        thread
    } else {
        // A plain message counts only from someone who pressed Reply or just answered
        // (the bot receives these only with privacy mode off or as an admin).
        let Some((chat_id, share_id)) = user.and_then(|u| bot.answering_for(tg_chat, u)) else { return Ok(()) };
        Thread { tg_chat, tg_msg: 0, share_id, chat_id, msg_id: None }
    };
    let Some(share) = linked_share(st, &thread.chat_id, tg_chat).await else {
        bot.api.notify(tg_chat, "This conversation is no longer linked to this group.", m["message_id"].as_i64()).await;
        return Ok(());
    };
    if text.is_empty() {
        bot.api.notify(tg_chat, "Only text answers reach the visitor.", m["message_id"].as_i64()).await;
        return Ok(());
    }
    if text.chars().count() > TELEGRAM_MAX_TEXT {
        return Ok(());
    }
    owner_reply(st, &thread, &text).await?;
    if let Some(u) = user {
        bot.start_answering(tg_chat, u, &thread.chat_id, &share.id, FOLLOW_UP);
    }
    // The owner answered: the countdown and the buttons are no longer needed.
    if let Some(p) = bot.take_pending(&thread.chat_id, None) {
        p.stop_countdown();
        strip_buttons(bot, &p).await;
    }
    if let Some(mid) = m["message_id"].as_i64() {
        let body = json!({"chat_id": tg_chat, "message_id": mid, "reaction": [{"type": "emoji", "emoji": "👍"}]});
        if let Err(e) = bot.api.call("setMessageReaction", &body).await {
            tracing::debug!("{e}");
        }
    }
    tracing::info!(slug = %share.slug, "owner answered a visitor from Telegram");
    Ok(())
}

/// Appends the owner's Telegram answer as a message of the persona.
async fn owner_reply(st: &Arc<AppState>, thread: &Thread, text: &str) -> Result<()> {
    let (rec, chat) = st.snapshot(&thread.chat_id).await?;
    // Answering an older visitor message shows as a reply to it, answering the latest one doesn't.
    // A visitor's message is any that isn't the persona's: in a room visitors write under their own names.
    let last_user = chat.messages().rev().find(|m| m.from != chat.persona && !m.service).map(|m| m.id);
    let reply_to = thread.msg_id.filter(|id| Some(*id) != last_user && chat.find_message(&rec.export, *id).is_some());
    let id = st.alloc_id(&thread.chat_id).await?;
    let msg = Message { id, from: chat.persona.clone(), date: Some(now_string()), reply_to, text: text.to_string(), ..Default::default() };
    st.append_events(&thread.chat_id, &[Event::Message(msg)]).await
}

/// Moves share links along when a group gets a new id.
async fn relink_shares(st: &AppState, old: i64, new: i64) {
    let mut db = st.db.write().await;
    for s in db.shares.values_mut().filter(|s| s.telegram_chat_id == Some(old)) {
        s.telegram_chat_id = Some(new);
        if let Err(e) = st.paths.save_share(s) {
            tracing::warn!("saving share: {e:#}");
        }
    }
    tracing::info!("Telegram group {old} became supergroup {new}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html() {
        assert_eq!(esc("<b>&</b>"), "&lt;b&gt;&amp;&lt;/b&gt;");
    }

    #[test]
    fn callback_data_fits_telegram_limit() {
        let k = keyboard("0123456789ab", u64::MAX, Some(10));
        for b in k["inline_keyboard"][0].as_array().unwrap() {
            assert!(b["callback_data"].as_str().unwrap().len() <= 64);
        }
        assert_eq!(k["inline_keyboard"][0][1]["text"], "🤖 AI reply (10 s)");
        assert_eq!(keyboard("c", 1, Some(0))["inline_keyboard"][0][1]["text"], "🤖 AI reply");
    }
}
