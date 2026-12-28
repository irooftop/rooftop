//! HTTP API + embedded web UI.
//!
//! [`router`] assembles the owner's API and pages, [`guest_router`] the visitor side; the
//! handlers live in one submodule per area.

pub(crate) mod access;
mod assets;
mod chats;
mod error;
mod exports;
mod guest;
pub(crate) mod landing;
mod media;
mod messages;
mod settings;
mod shares;
mod sharing;
mod telegram;
mod uploads;

pub use access::TrustedProxies;
pub use error::ApiError;

use crate::state::AppState;
use access::{require_owner, with_client_ip};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::routing::{delete, get, patch, post};
use error::{ApiResult, bad, forbidden, not_found};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::compression::CompressionLayer;

type S = State<Arc<AppState>>;

#[derive(Default)]
pub struct ServerOptions {
    pub password: Option<String>,
    /// Largest request body the owner routes accept; 0 means no limit (the default:
    /// exports are many GB, and the owner uploads from their own computer).
    pub max_upload_bytes: usize,
    /// Reverse proxies whose `X-Forwarded-For` names the client (PIN throttling).
    pub trusted_proxies: TrustedProxies,
    /// Relay hub ([`crate::relay::hub`]): serves `<name>.<domain>` for iRoof.top apps.
    pub relay_hub: Option<Arc<crate::relay::hub::Hub>>,
    /// The desktop app's native file access (`/api/local/*`); `None` on a server.
    pub desktop: Option<Desktop>,
}

/// What the desktop app lends the server. Its webview can't always read the files the
/// user chooses (on macOS, WebKit's sandboxed networking process is refused some of them,
/// so an upload arrives empty or fails with `NotReadableError`): the app shows the native
/// picker, or hands over dropped paths, and the server imports from the paths directly.
#[derive(Clone)]
pub struct Desktop {
    /// Shows the native picker; `None` when it was cancelled.
    pub pick: Arc<dyn Fn(Pick) -> futures::future::BoxFuture<'static, Option<PathBuf>> + Send + Sync>,
}

/// What the native picker asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pick {
    /// An export folder.
    Folder,
    /// A `.zip` or a WhatsApp `.txt`.
    File,
}

/// Largest request a visitor can send (voice messages are ≤ 5 MiB).
const GUEST_MAX_BODY: usize = 16 * 1024 * 1024;

/// What visitors need: the share pages and their API, and the static assets.
fn public_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/app.js", get(assets::app_js))
        .route("/app.css", get(assets::app_css))
        .route("/favicon.svg", get(assets::favicon_svg))
        .route("/favicon.ico", get(assets::favicon_ico))
        .merge(guest::routes())
}

/// Only the visitor side (share links), for other devices on the local network
/// and for the internet relay: the owner UI and API are not part of it.
pub fn guest_router(state: Arc<AppState>, trusted_proxies: TrustedProxies) -> Router {
    with_client_ip(public_routes(), trusted_proxies)
        .route("/", get(assets::guest_root))
        .route("/healthz", get(|| async { "ok" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .layer(DefaultBodyLimit::max(GUEST_MAX_BODY))
        .layer(CompressionLayer::new())
        .with_state(state)
}

pub fn router(state: Arc<AppState>, opts: ServerOptions) -> Router {
    let password: Option<Arc<str>> = opts.password.filter(|p| !p.is_empty()).map(Into::into);
    let owner = Router::new()
        .route("/", get(assets::index))
        .route("/api/state", get(settings::api_state))
        .route("/api/exports", post(uploads::upload_export))
        .route("/api/uploads", post(uploads::create_upload))
        .route("/api/uploads/{id}", delete(uploads::cancel_upload))
        .route("/api/uploads/{id}/files", post(uploads::upload_batch))
        .route("/api/uploads/{id}/check", post(uploads::check_upload))
        .route("/api/uploads/{id}/import", post(uploads::finish_upload))
        .route("/api/imports/{id}", get(uploads::get_import))
        .route("/api/exports/{id}", get(exports::get_export).delete(exports::delete_export))
        .route("/api/exports/{id}/describe", post(exports::describe_export))
        .route("/api/exports/{id}/library/{item}", patch(exports::patch_library_item))
        .route("/api/chats", post(chats::create_chat))
        .route("/api/chats/{id}", get(chats::get_chat).patch(chats::update_chat).delete(chats::delete_chat))
        .route("/api/chats/{id}/messages", post(messages::post_message))
        .route("/api/chats/{id}/react", post(messages::post_reaction))
        .route("/api/chats/{id}/voice", post(messages::post_voice))
        .route("/api/chats/{id}/respond", post(messages::respond))
        .route("/api/chats/{id}/regenerate", post(messages::regenerate))
        .route("/api/chats/{id}/prompt", get(messages::get_prompt))
        .route("/api/chats/{id}/shares", get(shares::list_shares).post(shares::create_share))
        .route("/api/shares/{id}", patch(shares::update_share).delete(shares::delete_share))
        .route("/api/shares/{id}/sessions/{session}", delete(shares::delete_session))
        .route("/api/settings", get(settings::get_settings).put(settings::put_settings))
        .route("/api/llm/test", post(settings::test_llm))
        .route("/api/mcp", get(settings::mcp_status))
        .route("/api/mcp/reconnect", post(settings::mcp_reconnect))
        .route("/api/telegram", get(telegram::status))
        .route("/api/telegram/link", post(telegram::add_link))
        .route("/api/sharing", get(sharing::get_sharing).put(sharing::put_sharing))
        .route("/api/qr", get(sharing::qr))
        .merge(opts.desktop.map(uploads::local_routes).unwrap_or_default())
        .route("/media/{export_id}/{*path}", get(media::media))
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let password = password.clone();
            async move { require_owner(password, req, next).await }
        }));
    // Public: static assets and share links (they have their own PIN check).
    let app = with_client_ip(owner.merge(public_routes()), opts.trusted_proxies)
        .route("/healthz", get(|| async { "ok" }))
        .layer(match opts.max_upload_bytes {
            0 => DefaultBodyLimit::disable(),
            n => DefaultBodyLimit::max(n),
        })
        .layer(CompressionLayer::new())
        .with_state(state);
    match opts.relay_hub {
        // Outermost: `<name>.<domain>` never reaches the owner's routes.
        Some(hub) => app.layer(middleware::from_fn_with_state(hub, crate::relay::hub::middleware)),
        None => app,
    }
}
