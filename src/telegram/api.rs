//! Client of the Telegram Bot API (Telegram's, a self-hosted one, or the relay hub's proxy).

use serde_json::{Value, json};
use std::time::Duration;

/// How long `getUpdates` waits for something to happen.
const POLL_SECS: u64 = 30;
const POLL_TIMEOUT: Duration = Duration::from_secs(POLL_SECS + 40);
const TIMEOUT: Duration = Duration::from_secs(30);

/// Why a call failed. Never contains the URL, which holds the token.
#[derive(Debug)]
pub enum BotApiError {
    /// The API answered with an error.
    Rejected { method: String, code: u16, description: String },
    /// No usable answer.
    Failed { method: String, source: reqwest::Error },
}

impl BotApiError {
    fn failed(method: &str, source: reqwest::Error) -> Self {
        Self::Failed { method: method.to_string(), source: source.without_url() }
    }

    /// The API's error code (those of HTTP).
    pub fn code(&self) -> Option<u16> {
        match self {
            Self::Rejected { code, .. } => Some(*code),
            Self::Failed { .. } => None,
        }
    }

    /// The token is wrong (404 when it isn't even shaped like one).
    pub fn is_bad_token(&self) -> bool {
        matches!(self.code(), Some(401 | 404))
    }

    /// Another program polls the same bot, or it has a webhook.
    pub fn is_conflict(&self) -> bool {
        self.code() == Some(409)
    }
}

impl std::fmt::Display for BotApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected { method, description, .. } => write!(f, "telegram {method}: {description}"),
            Self::Failed { method, source } => write!(f, "telegram {method}: {source}"),
        }
    }
}

impl std::error::Error for BotApiError {}

pub struct BotApi {
    http: reqwest::Client,
    /// `<API base>/bot<token>`
    root: String,
}

impl BotApi {
    pub fn new(base: &str, token: &str) -> Self {
        crate::util::ensure_crypto_provider();
        Self {
            http: reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().expect("http client"),
            root: format!("{}/bot{token}", base.trim_end_matches('/')),
        }
    }

    /// Calls a method and returns the whole reply, whether `ok` or not.
    pub async fn reply(&self, method: &str, body: &Value) -> Result<Value, BotApiError> {
        let timeout = if method == "getUpdates" { POLL_TIMEOUT } else { TIMEOUT };
        let req = self.http.post(format!("{}/{method}", self.root)).json(body).timeout(timeout);
        let resp = req.send().await.map_err(|e| BotApiError::failed(method, e))?;
        let status = resp.status().as_u16();
        let mut reply: Value = resp.json().await.map_err(|e| BotApiError::failed(method, e))?;
        if reply["ok"] != json!(true) && reply["error_code"].is_null() && reply.is_object() {
            reply["error_code"] = json!(status);
        }
        Ok(reply)
    }

    /// Calls a method and returns its result.
    pub async fn call(&self, method: &str, body: &Value) -> Result<Value, BotApiError> {
        let mut reply = self.reply(method, body).await?;
        if reply["ok"] == json!(true) {
            return Ok(reply["result"].take());
        }
        Err(BotApiError::Rejected {
            method: method.to_string(),
            code: reply["error_code"].as_u64().and_then(|c| c.try_into().ok()).unwrap_or_default(),
            description: reply["description"].as_str().unwrap_or("request failed").to_string(),
        })
    }

    /// Waits for updates from `offset` on, and moves it past them.
    pub async fn updates(&self, offset: &mut i64) -> Result<Vec<Value>, BotApiError> {
        let body = json!({
            "offset": *offset,
            "timeout": POLL_SECS,
            "allowed_updates": ["message", "callback_query", "my_chat_member"],
        });
        let Value::Array(updates) = self.call("getUpdates", &body).await? else { return Ok(Vec::new()) };
        *offset = updates.iter().filter_map(|u| u["update_id"].as_i64()).map(|id| id + 1).fold(*offset, i64::max);
        Ok(updates)
    }

    /// Sends an HTML message. Returns its id.
    pub async fn send(&self, chat: i64, text: &str, reply_to: Option<i64>, markup: Option<Value>) -> Result<i64, BotApiError> {
        let mut body = json!({"chat_id": chat, "text": text, "parse_mode": "HTML", "link_preview_options": {"is_disabled": true}});
        if let Some(id) = reply_to {
            body["reply_parameters"] = json!({"message_id": id, "allow_sending_without_reply": true});
        }
        if let Some(markup) = markup {
            body["reply_markup"] = markup;
        }
        let sent = self.call("sendMessage", &body).await?;
        Ok(sent["message_id"].as_i64().unwrap_or_default())
    }

    /// Sends a message nothing depends on: a failure is only logged.
    pub async fn notify(&self, chat: i64, text: &str, reply_to: Option<i64>) {
        if let Err(e) = self.send(chat, text, reply_to, None).await {
            tracing::debug!("{e}");
        }
    }
}

/// Whether a chat (of an update) is a group.
pub fn is_group(chat: &Value) -> bool {
    matches!(chat["type"].as_str(), Some("group" | "supergroup"))
}

/// The membership in a `my_chat_member` update: `Some(true)` when the bot is in, `Some(false)` when it is out.
pub fn joined(member: &Value) -> Option<bool> {
    match member["new_chat_member"]["status"].as_str()? {
        "member" | "administrator" => Some(true),
        "left" | "kicked" => Some(false),
        _ => None,
    }
}

/// The command and the bot it is addressed to: `/start@some_bot` → (`/start`, `some_bot`).
pub fn command(text: &str) -> (&str, Option<&str>) {
    let first = text.split_whitespace().next().unwrap_or_default();
    first.split_once('@').map_or((first, None), |(command, bot)| (command, Some(bot)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_membership() {
        assert_eq!(command(" /start@iRoofBot code"), ("/start", Some("iRoofBot")));
        assert_eq!(command("/help"), ("/help", None));
        assert_eq!(command(""), ("", None));
        assert_eq!(joined(&json!({"new_chat_member": {"status": "kicked"}})), Some(false));
        assert_eq!(joined(&json!({})), None);
    }

    #[test]
    fn errors_are_told_apart_by_code() {
        let err = |code| BotApiError::Rejected { method: "getMe".into(), code, description: "Unauthorized".into() };
        assert!(err(401).is_bad_token() && !err(401).is_conflict());
        assert!(err(409).is_conflict());
        assert_eq!(err(401).to_string(), "telegram getMe: Unauthorized");
    }
}
