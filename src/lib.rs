//! iRoof.top — continue a Telegram or WhatsApp conversation with an LLM that writes in the
//! style of a person from an exported chat.
//!
//! * Data: [`model`] (an export), [`chat`] (what was added to it), [`share`] (links for
//!   visitors), [`store`] (files on disk) and [`state`] (all of it in memory).
//! * Work: [`import`] reads exports, [`persona`] answers through the [`llm`] with tools of
//!   [`mcp`] servers, [`media`] looks into photos, videos and voice messages.
//! * Edges: [`server`] is the HTTP API and web UI, [`sharing`] opens share links to the
//!   network, [`relay`] to the internet, [`telegram`] lets the owner answer from a group.

pub mod chat;
pub mod config;
pub mod error;
pub mod import;
pub mod llm;
pub mod mcp;
pub mod media;
pub mod model;
pub mod persona;
pub mod relay;
pub mod server;
pub mod share;
pub mod sharing;
pub mod state;
pub mod store;
pub mod telegram;
pub mod util;
