//! A conversation continued on top of an imported export.

use crate::model::{ChatExport, Message};
use crate::persona::style::infer_reactors;
use crate::util::{now_string, record_id};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub export_id: String,
    pub title: String,
    /// Participant the LLM speaks as.
    pub persona: String,
    /// Participant the human plays.
    pub user: String,
    #[serde(default)]
    pub notes: String,
    /// TTS voice for the persona's generated voice messages (e.g. `Puck`), empty
    /// uses the speech server's default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub events: Vec<Event>,
    pub next_id: i64,
    /// Rolling summary of the history turns that no longer fit the budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    /// Token usage reported by the provider for the last LLM request of this chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<Usage>,
    /// Set for conversations of share-link visitors (hidden from the owner's chat list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<GuestChat>,
    /// Media created by tools during this chat (`gen_…` ids, e.g. a generated
    /// photo or voice message), which the persona can send with `send_media`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub generated: std::collections::BTreeMap<String, crate::model::Media>,
}

impl Chat {
    /// An empty conversation between `persona` and `user` that continues `export`.
    pub fn new(export_id: &str, export: &ChatExport, persona: &str, user: &str) -> Self {
        let now = now_string();
        Self {
            id: record_id(),
            export_id: export_id.to_string(),
            title: persona.to_string(),
            persona: persona.to_string(),
            user: user.to_string(),
            notes: String::new(),
            voice: String::new(),
            created_at: now.clone(),
            updated_at: now,
            events: Vec::new(),
            next_id: export.last_id() + 1,
            memory: None,
            last_usage: None,
            guest: None,
            generated: Default::default(),
        }
    }

    /// The owner's chat with `persona`, a participant of the export. Without `user` the human
    /// plays the other participant.
    pub fn with_persona(export_id: &str, export: &ChatExport, persona: &str, user: Option<&str>) -> Result<Self> {
        ensure!(export.participant(persona).is_some(), "`{persona}` is not a participant of this export");
        let user = user
            .filter(|u| !u.trim().is_empty())
            .or_else(|| export.participants.iter().map(|p| p.name.as_str()).find(|n| *n != persona))
            .unwrap_or("Me");
        ensure!(user != persona, "persona and user must be different people");
        Ok(Self::new(export_id, export, persona, user))
    }

    /// The live message `id`, or one of the export.
    pub fn find_message<'a>(&'a self, export: &'a ChatExport, id: i64) -> Option<&'a Message> {
        self.messages().rev().chain(&export.messages).find(|m| m.id == id)
    }

    /// Adds what just happened.
    pub fn append(&mut self, events: &[Event]) {
        self.events.extend_from_slice(events);
        let last = events.iter().filter_map(Event::message).map(|m| m.id + 1).max();
        self.next_id = self.next_id.max(last.unwrap_or(0));
        self.updated_at = now_string();
    }

    /// The messages written in this chat (not those of the export).
    pub fn messages(&self) -> impl DoubleEndedIterator<Item = &Message> {
        self.events.iter().filter_map(Event::message)
    }
}

/// Link between a visitor conversation and its share.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GuestChat {
    pub share_id: String,
    /// The owner's name in the template chat: whom the export history and the notes are
    /// about ([`Chat::user`] is the visitor).
    pub host: String,
    /// Message id -> author session id (room mode: who wrote which message).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub authors: std::collections::BTreeMap<i64, String>,
}

/// History compaction state. The first `turns` history turns are replaced by
/// `summary`. It only moves forward in large steps, so the prompt prefix
/// (system prompt + summary + kept turns) stays byte-identical between
/// requests and provider prompt caches keep hitting.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Memory {
    pub turns: usize,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub updated_at: String,
}

/// `usage` of an OpenAI-compatible response: the exact context size in tokens.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    /// Characters of the serialized request `messages`, to calibrate chars per token.
    #[serde(default)]
    pub prompt_chars: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // stored once per chat event, so boxing buys nothing here
pub enum Event {
    Message(Message),
    Reaction {
        target: i64,
        emoji: String,
        from: String,
        date: String,
        /// `true` removes a previously set reaction.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        removed: bool,
    },
}

impl Event {
    pub fn message(&self) -> Option<&Message> {
        match self {
            Event::Message(m) => Some(m),
            Event::Reaction { .. } => None,
        }
    }

    pub fn actor(&self) -> &str {
        match self {
            Event::Message(m) => &m.from,
            Event::Reaction { from, .. } => from,
        }
    }
}

/// One entry of the merged export + live timeline.
#[derive(Debug, Clone)]
pub enum Item<'a> {
    Msg(&'a Message),
    React { target: i64, emoji: String, from: String, removed: bool },
}

impl Item<'_> {
    pub fn actor(&self) -> &str {
        match self {
            Item::Msg(m) => &m.from,
            Item::React { from, .. } => from,
        }
    }
}

/// Builds the chronological timeline. Export reactions have no timestamp, so
/// each one is placed right before the reactor's next action after the target
/// message (or at the end of the export).
pub fn timeline<'a>(export: &'a ChatExport, events: &'a [Event]) -> Vec<Item<'a>> {
    let names: Vec<String> = export.participants.iter().map(|p| p.name.clone()).collect();
    let mut out = Vec::with_capacity(export.messages.len() + events.len());
    let mut pending: Vec<Item<'a>> = Vec::new();
    for m in &export.messages {
        if !m.service {
            let (now, later): (Vec<Item>, Vec<Item>) = pending.drain(..).partition(|p| p.actor() == m.from);
            out.extend(now);
            pending = later;
        }
        out.push(Item::Msg(m));
        for r in &m.reactions {
            for who in infer_reactors(m, r.count, &r.from, &names) {
                pending.push(Item::React { target: m.id, emoji: r.emoji.clone(), from: who, removed: false });
            }
        }
    }
    out.extend(pending);
    for e in events {
        out.push(match e {
            Event::Message(m) => Item::Msg(m),
            Event::Reaction { target, emoji, from, removed, .. } => {
                Item::React { target: *target, emoji: emoji.clone(), from: from.clone(), removed: *removed }
            }
        });
    }
    out
}
