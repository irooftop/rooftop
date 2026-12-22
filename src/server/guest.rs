//! The visitor's side, under `/s/<slug>` and `/api/s/<slug>`: the start page, PIN check,
//! the conversation and its media. Every request in a conversation resolves the visitor's
//! session token first (see [`Visitor`]).

use super::access::ClientIp;
use super::chats::{page_messages, timeline_messages, view_messages_as};
use super::media::serve_media;
use super::messages::{PostMessage, PostReaction, add_message, add_reaction, add_voice, turn_view};
use super::{ApiError, ApiResult, S, assets, bad, forbidden, not_found};
use crate::chat::{Chat, Event, GuestChat};
use crate::model::{ChatExport, Message};
use crate::persona::{agent, prompt};
use crate::share::limiter::{IP_FAILS, LINK_FAILS, TOKEN_FAILS};
use crate::share::{self, GuestSession, HistoryVisibility, Share, pin};
use crate::state::{AppState, Author};
use crate::telegram;
use crate::util::{now_string, one_line};
use axum::extract::{Extension, FromRequestParts, Multipart, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

const GONE: &str = "This link doesn't exist or is no longer active.";
const ENDED: &str = "This conversation was ended by the owner of the link, or the link is incomplete.";
/// For an address the owner blocked: no detail on why.
const BLOCKED: &str = "This link isn't available to you.";
/// Longest message and largest voice message of a visitor.
const MAX_CHARS: usize = 4000;
const MAX_VOICE_BYTES: usize = 5 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 40;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/s/{slug}", get(assets::guest_gate_index))
        .route("/s/{slug}/{token}", get(assets::guest_chat_index))
        .route("/api/s/{slug}", get(guest_info))
        .route("/api/s/{slug}/avatar", get(guest_avatar))
        .route("/api/s/{slug}/sessions", post(guest_start))
        .route("/api/s/{slug}/c/{token}", get(guest_chat))
        .route("/api/s/{slug}/c/{token}/messages", post(guest_message))
        .route("/api/s/{slug}/c/{token}/react", post(guest_react))
        .route("/api/s/{slug}/c/{token}/voice", post(guest_voice))
        .route("/api/s/{slug}/c/{token}/respond", post(guest_respond))
        .route("/api/s/{slug}/c/{token}/regenerate", post(guest_regenerate))
        .route("/api/s/{slug}/c/{token}/media/{*path}", get(guest_media))
}

fn too_many(wait: Duration) -> ApiError {
    let secs = wait.as_secs().max(1);
    let human = if secs >= 120 { format!("{} min", secs.div_ceil(60)) } else { format!("{secs} s") };
    ApiError(StatusCode::TOO_MANY_REQUESTS, format!("Too many attempts. Try again in {human}."))
}

/// The active share at `slug`, unless `ip` is blocked from it.
async fn open_share(st: &AppState, slug: &str, ip: &str) -> Result<Share, ApiError> {
    let slug = slug.to_lowercase();
    let db = st.db.read().await;
    let share = db.shares.values().find(|s| s.slug == slug && s.is_active()).ok_or_else(|| not_found(GONE))?;
    if share.is_blocked(ip) { Err(forbidden(BLOCKED)) } else { Ok(share.clone()) }
}

/// Someone in a conversation, by the `{slug}` and `{token}` of the request's path.
struct Visitor {
    share: Share,
    session: GuestSession,
    ip: String,
}

impl FromRequestParts<Arc<AppState>> for Visitor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, ApiError> {
        #[derive(Deserialize)]
        struct Conversation {
            slug: String,
            token: String,
        }
        let Path(at) = Path::<Conversation>::from_request_parts(parts, st).await.map_err(|e| bad(e.body_text()))?;
        let Extension(ClientIp(ip)) =
            Extension::from_request_parts(parts, st).await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.body_text()))?;
        // Unknown tokens count as failed attempts per address.
        let key = format!("token:{ip}");
        st.limiter.lock().expect("limiter").check_locked(&key).map_err(too_many)?;
        let share = open_share(st, &at.slug, &ip).await?;
        match share.session_by_token(&at.token).cloned() {
            Some(session) => Ok(Self { share, session, ip }),
            None => {
                st.limiter.lock().expect("limiter").fail(&key, TOKEN_FAILS);
                Err(not_found(ENDED))
            }
        }
    }
}

impl Visitor {
    fn chat_id(&self) -> &str {
        &self.session.chat_id
    }

    fn name(&self) -> String {
        self.share.visitor_name(&self.session)
    }

    /// `name` as the author of what they do in a room; elsewhere they are the chat's user.
    fn author<'a>(&'a self, name: &'a str) -> Option<Author<'a>> {
        self.share.is_room().then_some(Author { session_id: &self.session.id, name })
    }

    /// Limits how often this visitor may do `what`, per minute.
    fn rate(&self, st: &AppState, what: &str, per_minute: u32) -> Result<(), ApiError> {
        rate(st, format!("{what}:{}", self.session.id), per_minute)
    }

    /// Marks the visitor as active now, counting an answer when `add_reply`.
    async fn touch(&self, st: &AppState, add_reply: bool) -> Result<(), ApiError> {
        let mut db = st.db.write().await;
        let share = db.shares.get_mut(&self.share.id).ok_or_else(|| not_found(GONE))?;
        if let Some(s) = share.sessions.iter_mut().find(|s| s.id == self.session.id) {
            s.last_seen = now_string();
            s.ip = share::known_ip(&self.ip).or(s.ip.take());
            s.replies += u32::from(add_reply);
        }
        st.paths.save_share(share)?;
        Ok(())
    }

    /// Hands their new message `id` on (to the owner's Telegram group, if linked) and returns its view.
    async fn sent(&self, st: &Arc<AppState>, id: i64) -> ApiResult {
        self.touch(st, false).await?;
        telegram::relay_guest_message(st, &self.share, &self.session, id).await;
        let (rec, chat) = st.snapshot(self.chat_id()).await?;
        let message: Vec<&Message> = chat.find_message(&rec.export, id).into_iter().collect();
        Ok(Json(json!({"messages": self.view(&rec.export, &chat, &message)})))
    }

    /// What they see of `messages` (hidden ones are dropped): the persona under its display
    /// name, no media descriptions, and in a room who wrote what.
    fn view(&self, export: &ChatExport, chat: &Chat, messages: &[&Message]) -> Vec<Value> {
        let share = &self.share;
        let sees = visibility(export, share);
        let shown: Vec<&Message> = messages.iter().copied().filter(|m| sees(m)).collect();
        let last_export_id = export.last_id();
        let authors = chat.guest.as_ref().map(|g| &g.authors);
        let names: HashMap<&str, String> = share.sessions.iter().map(|s| (s.id.as_str(), share.visitor_name(s))).collect();
        // Whose reactions are "mine": in a room each visitor reacts under their own name.
        let viewer = if share.is_room() { self.name() } else { chat.user.clone() };
        let mut views = view_messages_as(export, chat, &viewer, &shown);
        for (v, m) in views.iter_mut().zip(shown) {
            if let Some(media) = v.get_mut("media").and_then(Value::as_object_mut) {
                media.remove("description");
            }
            if m.from == chat.persona {
                v["from"] = json!(share.display_name);
            } else if share.is_room() && m.id > last_export_id {
                // Room messages are mine by their author session, whatever the names say.
                let author = authors.and_then(|a| a.get(&m.id));
                let mine = author == Some(&self.session.id);
                v["mine"] = json!(mine);
                if !mine && let Some(name) = author.and_then(|a| names.get(a.as_str())) {
                    v["from"] = json!(name);
                }
            }
        }
        views
    }
}

fn rate(st: &AppState, key: String, per_minute: u32) -> Result<(), ApiError> {
    let hit = st.limiter.lock().expect("limiter").hit(&key, per_minute, Duration::from_secs(60));
    hit.map_err(|d| ApiError(StatusCode::TOO_MANY_REQUESTS, format!("Slow down a little. Try again in {} s.", d.as_secs().max(1))))
}

async fn guest_info(State(st): S, Path(slug): Path<String>, Extension(ClientIp(ip)): Extension<ClientIp>) -> ApiResult {
    let share = open_share(&st, &slug, &ip).await?;
    let db = st.db.read().await;
    let chat = db.chats.get(&share.chat_id).ok_or_else(|| not_found(GONE))?;
    let has_avatar = db.exports.get(&chat.export_id).is_some_and(|r| r.export.avatar(&chat.persona).is_some());
    Ok(Json(json!({
        "slug": share.slug,
        "display_name": share.display_name,
        "greeting": share.greeting,
        "pin": share.pin_hash.is_some(),
        "pin_numeric": share.pin_numeric,
        "mode": share.mode,
        // The avatar is public only for links without a PIN.
        "avatar": has_avatar && share.pin_hash.is_none(),
        "full": share.is_full(),
    })))
}

async fn guest_avatar(
    State(st): S,
    Path(slug): Path<String>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let share = open_share(&st, &slug, &ip).await?;
    if share.pin_hash.is_some() {
        return Err(not_found("not found"));
    }
    let (rec, chat) = st.snapshot(&share.chat_id).await.map_err(|_| not_found(GONE))?;
    let path = rec.export.avatar(&chat.persona).ok_or_else(|| not_found("not found"))?;
    serve_media(&st, &rec.id, path, headers).await
}

#[derive(Deserialize, Default)]
struct StartReq {
    pin: Option<String>,
    name: Option<String>,
}

/// Checks the PIN a visitor entered, limiting how often it can be tried.
async fn check_pin(st: &AppState, share: &Share, ip: &str, hash: String, given: String) -> Result<(), ApiError> {
    // Failures count per address and per link.
    let ip_key = format!("pin:{}:{ip}", share.id);
    let link_key = format!("pin:{}", share.id);
    // Held until the attempt is counted, even if the client goes away meanwhile.
    struct Attempt<'a>(&'a AppState, Vec<&'a str>);
    impl Drop for Attempt<'_> {
        fn drop(&mut self) {
            let mut l = self.0.limiter.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.1.iter().for_each(|k| l.end_attempt(k));
        }
    }
    let mut attempt = Attempt(st, Vec::with_capacity(2));
    {
        let mut l = st.limiter.lock().expect("limiter");
        for (key, limit) in [(ip_key.as_str(), IP_FAILS), (link_key.as_str(), LINK_FAILS)] {
            l.begin_attempt(key, limit).map_err(too_many)?;
            attempt.1.push(key);
        }
    }
    let given = given.trim().to_string();
    let ok = !given.is_empty() && tokio::task::spawn_blocking(move || pin::verify(&hash, &given)).await.unwrap_or(false);
    // Declared after `attempt`, so released before it ends the attempt: the failure
    // is counted before the attempt stops counting.
    let mut l = st.limiter.lock().expect("limiter");
    if !ok {
        let lock = [l.fail(&ip_key, IP_FAILS), l.fail(&link_key, LINK_FAILS)].into_iter().flatten().max();
        tracing::warn!(slug = %share.slug, %ip, "wrong share PIN");
        return Err(match lock {
            Some(d) => too_many(d),
            None => forbidden("Wrong PIN."),
        });
    }
    l.success(&ip_key);
    Ok(())
}

async fn guest_start(
    State(st): S,
    Path(slug): Path<String>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    body: Option<Json<StartReq>>,
) -> ApiResult {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let share = open_share(&st, &slug, &ip).await?;
    if let Some(hash) = share.pin_hash.clone() {
        check_pin(&st, &share, &ip, hash, req.pin.unwrap_or_default()).await?;
    }
    st.limiter.lock().expect("limiter").hit(&format!("start:{ip}"), 20, Duration::from_secs(3600)).map_err(too_many)?;
    let name = req.name.map(|n| one_line(&n).chars().take(MAX_NAME_CHARS).collect::<String>()).filter(|n| !n.is_empty());

    let mut db = st.db.write().await;
    // Re-read under the write lock: the share may have changed meanwhile.
    let mut share = db.shares.get(&share.id).cloned().ok_or_else(|| not_found(GONE))?;
    if share.is_full() {
        return Err(forbidden("This link has reached its limit of conversations."));
    }
    let template = db.chats.get(&share.chat_id).cloned().ok_or_else(|| not_found(GONE))?;
    let rec = db.exports.get(&template.export_id).cloned().ok_or_else(|| not_found(GONE))?;
    // A name the persona could take for someone else (itself, the owner, another visitor
    // of the room) gets a suffix: the conversation must tell people apart.
    let name = name.map(|n| {
        let people = [template.persona.as_str(), share.display_name.as_str(), template.user.as_str()];
        let others: Vec<String> = share.sessions.iter().filter(|_| share.is_room()).map(|s| share.visitor_name(s)).collect();
        share::distinct_name(n, &people, &others.iter().map(String::as_str).collect::<Vec<_>>())
    });
    let visitor = name.clone().unwrap_or_else(|| share::GUEST_NAME.to_string());
    let chat_id = match share.room_chat_id.clone() {
        Some(id) if share.is_room() && db.chats.contains_key(&id) => id,
        _ => {
            let chat = guest_chat_from(&template, &rec.export, &share, &visitor);
            st.paths.save_chat(&chat)?;
            let id = chat.id.clone();
            db.chats.insert(id.clone(), chat);
            if share.is_room() {
                share.room_chat_id = Some(id.clone());
            }
            id
        }
    };
    let session = GuestSession::new(&chat_id, name, &ip);
    let token = session.token.clone();
    share.sessions.push(session);
    st.paths.save_share(&share)?;
    db.shares.insert(share.id.clone(), share);
    Ok(Json(json!({"token": token})))
}

/// A fresh visitor conversation on the template's export: no live events, the
/// template's notes, and its memory summary when that only covers the export. The persona
/// talks to `visitor` (a private link) or to everyone in the room; the template's user is
/// the host, whom the export history and the notes are about.
fn guest_chat_from(template: &Chat, export: &ChatExport, share: &Share, visitor: &str) -> Chat {
    // Room messages carry each visitor's name; `user` is only who "you" are in the owner's view.
    let user = if share.is_room() { share::ROOM_USER } else { visitor };
    let mut chat = Chat {
        title: share.display_name.clone(),
        notes: template.notes.clone(),
        voice: template.voice.clone(),
        guest: Some(GuestChat { share_id: share.id.clone(), host: template.user.clone(), authors: Default::default() }),
        ..Chat::new(&template.export_id, export, &template.persona, user)
    };
    if let Some(m) = &template.memory
        && m.turns < prompt::history_turn_count(export, &chat)
    {
        chat.memory = Some(m.clone());
    }
    chat
}

/// Tells which messages visitors may read: everything written since the export ended, and
/// as much of the export as the owner shows.
fn visibility(export: &ChatExport, share: &Share) -> impl Fn(&Message) -> bool + use<> {
    let last_export_id = export.last_id();
    let shown: Option<HashSet<i64>> = match share.history {
        HistoryVisibility::Full => None,
        HistoryVisibility::None => Some(HashSet::new()),
        HistoryVisibility::Recent => {
            let mut ids: HashSet<i64> = recent(export, share).map(|m| m.id).collect();
            // Keep day separators / service lines inside that range too.
            if let Some(first) = ids.iter().min().copied() {
                ids.extend(export.messages.iter().filter(|m| m.service && m.id > first).map(|m| m.id));
            }
            Some(ids)
        }
    };
    move |m| m.id > last_export_id || shown.as_ref().is_none_or(|ids| ids.contains(&m.id))
}

/// The last messages of the export, for [`HistoryVisibility::Recent`].
fn recent<'a>(export: &'a ChatExport, share: &Share) -> impl Iterator<Item = &'a Message> {
    export.messages.iter().rev().filter(|m| !m.service).take(share.history_recent)
}

#[derive(Deserialize)]
struct LimitQuery {
    limit: Option<usize>,
    before: Option<i64>,
}

async fn guest_chat(State(st): S, visitor: Visitor, Query(q): Query<LimitQuery>) -> ApiResult {
    let Visitor { share, session, .. } = &visitor;
    let (rec, chat) = st.snapshot(visitor.chat_id()).await.map_err(|_| not_found(GONE))?;
    let sees = visibility(&rec.export, share);
    let all: Vec<&Message> = timeline_messages(&rec.export, &chat).into_iter().filter(|m| sees(m)).collect();
    let total = all.len();
    let (page, has_more) = page_messages(&all, q.before, q.limit.unwrap_or(500))?;
    let messages = visitor.view(&rec.export, &chat, page);
    if q.before.is_some() {
        return Ok(Json(json!({"messages": messages, "total": total, "has_more": has_more})));
    }
    let library: Vec<Value> = rec
        .export
        .library
        .iter()
        .filter(|i| i.kind.is_pickable() && i.available)
        .map(|i| json!({"id": i.id, "kind": i.kind, "file": i.file, "thumb": i.thumb}))
        .collect();
    let avatar = rec.export.avatar(&chat.persona);
    let mut participants = vec![json!({"name": share.display_name, "avatar": avatar})];
    // Names on the bubbles wherever more than the visitor and the persona appear: a room,
    // a group export, or visible history (the host's messages are not the visitor's).
    let multi = share.is_room() || rec.export.participants.len() > 2 || share.history != HistoryVisibility::None;
    if share.history != HistoryVisibility::None {
        participants
            .extend(rec.export.participants.iter().filter(|p| p.name != chat.persona).map(|p| json!({"name": p.name, "avatar": p.avatar})));
    }
    let used = share.replies_in(visitor.chat_id());
    Ok(Json(json!({
        "chat": {"id": session.token, "title": share.display_name, "persona": share.display_name, "user": "You", "persona_avatar": avatar, "updated_at": chat.updated_at},
        "notes": "",
        "export": {"id": "guest", "title": share.display_name, "exporter": null, "participants": participants, "multi": multi},
        "messages": messages,
        "total": total,
        "has_more": has_more,
        "library": library,
        "share": {
            "slug": share.slug, "mode": share.mode, "greeting": share.greeting,
            "replies_left": (share.max_replies > 0).then(|| share.max_replies.saturating_sub(used)),
            "session_name": session.name,
            // Answers come from the owner's Telegram group (or the AI after a countdown):
            // the client waits for them instead of asking the persona to respond.
            "relay": telegram::relay_active(&st, share),
            // What the owner allows besides answering: "Let them write first", "Rewrite".
            "nudge": share.allow_nudge,
            "regenerate": share.allow_regenerate,
        },
        "typing": telegram::is_typing(&st, visitor.chat_id()),
    })))
}

async fn guest_message(State(st): S, visitor: Visitor, Json(req): Json<PostMessage>) -> ApiResult {
    visitor.rate(&st, "msg", 30)?;
    let name = visitor.name();
    let id = add_message(&st, visitor.chat_id(), req, MAX_CHARS, visitor.author(&name)).await?;
    visitor.sent(&st, id).await
}

async fn guest_voice(State(st): S, visitor: Visitor, mp: Multipart) -> ApiResult {
    // Each voice message costs a transcription call.
    visitor.rate(&st, "voice", 10)?;
    let name = visitor.name();
    let id = add_voice(&st, visitor.chat_id(), mp, MAX_VOICE_BYTES, visitor.author(&name)).await?;
    visitor.sent(&st, id).await
}

async fn guest_react(State(st): S, visitor: Visitor, Json(req): Json<PostReaction>) -> ApiResult {
    visitor.rate(&st, "msg", 30)?;
    let (rec, chat) = st.snapshot(visitor.chat_id()).await?;
    // Visitors can only react to what they can see.
    let sees = visibility(&rec.export, &visitor.share);
    if !chat.find_message(&rec.export, req.message_id).is_some_and(sees) {
        return Err(bad("message not found"));
    }
    let name = visitor.name();
    add_reaction(&st, visitor.chat_id(), req, visitor.author(&name).map(|a| a.name)).await?;
    Ok(Json(json!({"ok": true})))
}

/// The persona's answer to a visitor (or, with `regenerate`, a new one instead of the last).
async fn guest_turn(st: Arc<AppState>, visitor: Visitor, regenerate: bool) -> ApiResult {
    let share = &visitor.share;
    if telegram::relay_active(&st, share) {
        return Err(ApiError(StatusCode::CONFLICT, format!("{} answers on their own here.", share.display_name)));
    }
    if share.is_exhausted(visitor.chat_id()) {
        return Err(forbidden(format!("{} has to go now. This conversation reached its limit.", share.display_name)));
    }
    if regenerate && !share.allow_regenerate {
        return Err(forbidden("Answers can't be rewritten on this link."));
    }
    // An answer needs something to answer: a visitor's message or reaction after the
    // persona's last message. Without one this is "write first", which the owner may not allow.
    if !regenerate && !share.allow_nudge {
        let (_, chat) = st.snapshot(visitor.chat_id()).await.map_err(|_| not_found(GONE))?;
        if !awaits_answer(&chat) {
            return Err(forbidden(format!("{} answers your messages here: write something first.", share.display_name)));
        }
    }
    visitor.rate(&st, "turn", 10)?;
    rate(&st, format!("turn-link:{}", share.id), 120)?;
    visitor.touch(&st, true).await?;
    if regenerate {
        st.drop_last_persona_turn(visitor.chat_id()).await?;
    }
    let outcome = agent::respond(&st, visitor.chat_id()).await?;
    // Provider errors may contain endpoint details, so visitors get a generic message.
    let outcome = agent::TurnOutcome {
        error: outcome.error.map(|e| {
            tracing::warn!(slug = %share.slug, "visitor turn failed: {e}");
            format!("{} can't answer right now. Try again in a moment.", share.display_name)
        }),
        usage: None,
        ..outcome
    };
    turn_view(&st, visitor.chat_id(), outcome, |export, chat, messages| visitor.view(export, chat, messages)).await
}

/// Whether the visitor did something the persona can answer since its last message: wrote,
/// or reacted (a ❤ on its message may get a reply, as in a real chat).
fn awaits_answer(chat: &Chat) -> bool {
    chat.events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Message(m) if !m.service => Some(m.from != chat.persona),
            Event::Reaction { from, removed: false, .. } if *from != chat.persona => Some(true),
            _ => None,
        })
        .unwrap_or(false)
}

async fn guest_respond(State(st): S, visitor: Visitor) -> ApiResult {
    guest_turn(st, visitor, false).await
}

async fn guest_regenerate(State(st): S, visitor: Visitor) -> ApiResult {
    guest_turn(st, visitor, true).await
}

/// Whether a visitor may load `path` of the export: stickers/GIFs (picker),
/// the persona avatar, media of live messages, and media of visible history.
fn guest_media_allowed(export: &ChatExport, chat: &Chat, share: &Share, path: &str) -> bool {
    if share.history == HistoryVisibility::Full {
        return true;
    }
    let is = |p: &Option<String>| p.as_deref() == Some(path);
    if export.library.iter().any(|i| i.kind.is_pickable() && (is(&i.file) || is(&i.thumb))) {
        return true;
    }
    if export.avatar(&chat.persona) == Some(path) {
        return true;
    }
    let msg_has = |m: &Message| {
        m.media.as_ref().is_some_and(|md| is(&md.file) || is(&md.thumb)) || m.link_preview.as_ref().is_some_and(|lp| is(&lp.photo))
    };
    if chat.messages().any(msg_has) {
        return true;
    }
    share.history == HistoryVisibility::Recent && recent(export, share).any(msg_has)
}

async fn guest_media(
    State(st): S,
    visitor: Visitor,
    Path((_, _, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (rec, chat) = st.snapshot(visitor.chat_id()).await.map_err(|_| not_found(GONE))?;
    if !guest_media_allowed(&rec.export, &chat, &visitor.share, &path) {
        return Err(not_found("not found"));
    }
    serve_media(&st, &rec.id, &path, headers).await
}
