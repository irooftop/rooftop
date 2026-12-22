//! The Telegram bot, for the owner's UI.

use super::{ApiResult, S, bad};
use crate::telegram::{self, BotSource};
use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};

/// `GET /api/telegram`: whether the bot runs and which groups can be picked.
pub(super) async fn status(State(st): S) -> Json<Value> {
    let mode = st.db.read().await.settings.telegram.mode;
    let Some(bot) = telegram::bot(&st) else {
        return Json(json!({"enabled": false, "mode": mode, "groups": []}));
    };
    let groups: Vec<Value> = bot.groups().into_iter().map(|(id, title)| json!({"id": id, "title": title})).collect();
    let error = bot.error();
    Json(json!({
        "enabled": true,
        "mode": mode,
        "source": bot.source(),
        "username": bot.username(),
        "connected": bot.username().is_some() && error.is_none(),
        "error": error,
        "groups": groups,
    }))
}

/// `POST /api/telegram/link`: a `t.me` link that adds the bot to a group
/// (for the shared bot, with a one-time code that links the group to this app).
pub(super) async fn add_link(State(st): S) -> ApiResult {
    let bot = telegram::bot(&st).ok_or_else(|| bad("Telegram isn't set up"))?;
    if bot.source() == BotSource::Shared {
        let link = bot.shared_link().await.map_err(|e| bad(e.to_string()))?;
        return Ok(Json(json!({"url": link["url"], "username": link["username"]})));
    }
    let username = bot.username().ok_or_else(|| bad("The bot isn't connected yet"))?;
    Ok(Json(json!({"url": format!("https://t.me/{username}?startgroup=iroof"), "username": username})))
}
