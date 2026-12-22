//! Public share links: `/s/<slug>` lets other people talk to a persona without
//! access to the owner's UI, the export, the notes or the LLM prompt.
//!
//! * A [`Share`] points at a *template* chat (export + persona + user + notes).
//! * Every visitor gets an own [`GuestSession`] backed by a separate chat that
//!   starts at the end of the export (`private` mode), or all visitors write
//!   into one chat (`room` mode).
//! * An optional PIN is stored as an Argon2id hash ([`pin`]), and failed attempts are
//!   throttled per client IP and per link ([`limiter`]).

pub mod limiter;
pub mod pin;

use crate::util::{ct_eq, now_string, random_id};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// What the persona calls a visitor who gave no name.
pub const GUEST_NAME: &str = "Guest";
/// The `user` of a room conversation (its visitors write under their own names).
pub const ROOM_USER: &str = "Visitors";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    /// Each visitor gets an own conversation.
    #[default]
    Private,
    /// All visitors share one conversation and see each other's messages.
    Room,
}

/// How much of the exported history visitors can read.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryVisibility {
    /// Only the new conversation (the persona still knows the whole export).
    #[default]
    None,
    /// The last `history_recent` messages of the export.
    Recent,
    /// The whole export.
    Full,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestSession {
    /// Public id (shown to the owner, stored as message author in rooms).
    pub id: String,
    /// Secret bearer token, part of the visitor's URL `/s/<slug>/<token>`.
    pub token: String,
    /// Chat holding this conversation (the same for all sessions in a room).
    pub chat_id: String,
    /// Optional name the visitor typed in (shown to the owner and in rooms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub last_seen: String,
    /// Persona answers requested by this session.
    #[serde(default)]
    pub replies: u32,
    /// The address the visitor last came from (shown to the owner, used to block them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
}

/// An address the owner blocked from a link.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Blocked {
    pub ip: String,
    /// The visitor's name when they were blocked, to recognise the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Share {
    pub id: String,
    /// Template chat.
    pub chat_id: String,
    /// URL part: `/s/<slug>`.
    pub slug: String,
    /// Name of the persona shown to visitors.
    pub display_name: String,
    /// Optional line on the landing page.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub greeting: String,
    /// Argon2id PHC-like string `argon2id$<salt hex>$<hash hex>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_hash: Option<String>,
    /// The PIN is digits only (visitors get a numeric keypad).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pin_numeric: bool,
    #[serde(default)]
    pub mode: ShareMode,
    #[serde(default)]
    pub history: HistoryVisibility,
    pub history_recent: usize,
    pub enabled: bool,
    /// Local time `YYYY-MM-DDTHH:MM:SS` after which the link stops working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// 0 = unlimited.
    pub max_sessions: usize,
    /// Persona answers per session (per room in room mode), 0 = unlimited.
    pub max_replies: u32,
    pub created_at: String,
    #[serde(default)]
    pub sessions: Vec<GuestSession>,
    /// Telegram group that receives visitor messages with **Reply** / **AI reply**
    /// buttons (see [`crate::telegram`]). `None`: the AI answers directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram_chat_id: Option<i64>,
    /// With a Telegram group: seconds before the AI answers on its own, 0 = only on request.
    pub ai_delay_secs: u32,
    /// Addresses that may not open this link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<Blocked>,
    /// Visitors may ask the persona to write first, without a message of their own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_nudge: bool,
    /// Visitors may have the persona's last answer written again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_regenerate: bool,
    /// The shared conversation in room mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_chat_id: Option<String>,
}

impl Share {
    /// A private link to `chat_id` with the default limits and a random name.
    pub fn new(chat_id: &str, display_name: &str) -> Self {
        Self {
            id: random_id(12),
            chat_id: chat_id.to_string(),
            slug: random_id(10),
            display_name: display_name.to_string(),
            greeting: String::new(),
            pin_hash: None,
            pin_numeric: false,
            mode: ShareMode::Private,
            history: HistoryVisibility::None,
            history_recent: 30,
            enabled: true,
            expires_at: None,
            max_sessions: 50,
            max_replies: 200,
            created_at: now_string(),
            sessions: Vec::new(),
            telegram_chat_id: None,
            ai_delay_secs: crate::telegram::DEFAULT_AI_DELAY_SECS,
            blocked: Vec::new(),
            allow_nudge: false,
            allow_regenerate: false,
            room_chat_id: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled && self.expires_at.as_deref().is_none_or(|e| now_string().as_str() < e)
    }

    pub fn session_by_token(&self, token: &str) -> Option<&GuestSession> {
        // Tokens are random, but compare in constant time anyway.
        self.sessions.iter().find(|s| ct_eq(s.token.as_bytes(), token.as_bytes()))
    }

    pub fn is_blocked(&self, ip: &str) -> bool {
        self.blocked.iter().any(|b| b.ip == ip)
    }

    /// Drops every reference to a deleted conversation.
    pub fn forget_chat(&mut self, chat_id: &str) {
        self.sessions.retain(|s| s.chat_id != chat_id);
        self.room_chat_id.take_if(|id| id == chat_id);
    }

    pub fn is_room(&self) -> bool {
        self.mode == ShareMode::Room
    }

    /// Whether no more visitors can start a conversation.
    pub fn is_full(&self) -> bool {
        self.max_sessions > 0 && self.sessions.len() >= self.max_sessions
    }

    /// Persona answers in the conversation `chat_id` so far (of everyone in a room).
    pub fn replies_in(&self, chat_id: &str) -> u32 {
        self.sessions.iter().filter(|s| s.chat_id == chat_id).map(|s| s.replies).sum()
    }

    /// Whether the conversation `chat_id` reached the limit of answers.
    pub fn is_exhausted(&self, chat_id: &str) -> bool {
        self.max_replies > 0 && self.replies_in(chat_id) >= self.max_replies
    }

    /// The name a visitor goes by in the conversation: what they typed in, else "Guest"
    /// (in a room "Guest 3", so several unnamed visitors stay apart).
    pub fn visitor_name(&self, session: &GuestSession) -> String {
        match &session.name {
            Some(n) => n.clone(),
            None if self.is_room() => {
                let n = self.sessions.iter().position(|s| s.id == session.id).unwrap_or(self.sessions.len()) + 1;
                format!("{GUEST_NAME} {n}")
            }
            None => GUEST_NAME.to_string(),
        }
    }
}

const RESERVED: &[&str] = &["api", "s", "media", "new", "admin", "app", "static", "healthz"];

/// Normalizes and validates a custom slug: 3–40 of `a-z 0-9 - _`.
pub fn normalize_slug(s: &str) -> Result<String> {
    let s = s.trim().to_lowercase();
    if !(3..=40).contains(&s.chars().count()) {
        bail!("the link name must be 3–40 characters");
    }
    if !s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        bail!("the link name may contain only latin letters, digits, `-` and `_`");
    }
    if s.starts_with(['-', '_']) || s.ends_with(['-', '_']) {
        bail!("the link name must start and end with a letter or digit");
    }
    if RESERVED.contains(&s.as_str()) {
        bail!("`{s}` is reserved");
    }
    Ok(s)
}

/// `name`, changed where it would be mistaken for someone else in the conversation: the
/// persona's or the owner's name gets "(guest)" ("Alex (guest)"), another visitor's in a
/// room a number ("Ann 2").
pub fn distinct_name(name: String, people: &[&str], visitors: &[&str]) -> String {
    let clash = |n: &str| people.iter().chain(visitors).any(|t| t.eq_ignore_ascii_case(n));
    let base = if people.iter().any(|t| t.eq_ignore_ascii_case(&name)) { format!("{name} (guest)") } else { name };
    if !clash(&base) {
        return base;
    }
    (2..).map(|i| format!("{base} {i}")).find(|n| !clash(n)).expect("a free name")
}

/// `ip` when it is a real address (the server may not know it: "unknown"), so that one
/// block never covers every visitor whose address is missing.
pub fn known_ip(ip: &str) -> Option<String> {
    ip.parse::<std::net::IpAddr>().ok().map(|a| a.to_string())
}

impl GuestSession {
    pub fn new(chat_id: &str, name: Option<String>, ip: &str) -> Self {
        let now = now_string();
        Self {
            id: random_id(8),
            token: random_id(26),
            chat_id: chat_id.to_string(),
            name,
            created_at: now.clone(),
            last_seen: now,
            replies: 0,
            ip: known_ip(ip),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(normalize_slug(" Jonas-Weber ").unwrap(), "jonas-weber");
        assert!(normalize_slug("ab").is_err());
        assert!(normalize_slug("api").is_err());
        assert!(normalize_slug("a/b/c").is_err());
        assert!(normalize_slug("-abc").is_err());
        assert!(normalize_slug("привет").is_err());
    }
}
