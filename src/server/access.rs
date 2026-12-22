//! Who a request comes from: the owner's password, protection against other web sites, and
//! the client address.

use super::error::forbidden;
use crate::state::AppState;
use crate::util::ct_eq;
use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

/// Whether the request carries the password (HTTP Basic auth, any user name).
fn is_authorized(password: &str, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| STANDARD.decode(b.trim()).ok())
        .and_then(|d| String::from_utf8(d).ok())
        .is_some_and(|credentials| {
            let given = credentials.split_once(':').map_or("", |(_, password)| password);
            // Digests, so that the time doesn't tell the length either.
            ct_eq(&Sha256::digest(given), &Sha256::digest(password))
        })
}

/// Lets only the owner through: refuses requests other web sites cause, then asks for the
/// password if there is one.
pub(super) async fn require_owner(password: Option<Arc<str>>, req: Request, next: Next) -> Response {
    // Before auth: a refused cross-site request doesn't get the Basic-auth prompt.
    if let Some(reason) = owner_request_refusal(&req, password.is_some()) {
        return forbidden(reason).into_response();
    }
    match password {
        Some(password) if !is_authorized(&password, req.headers()) => {
            let prompt = [(header::WWW_AUTHENTICATE, "Basic realm=\"iRoof.top\"")];
            (StatusCode::UNAUTHORIZED, prompt, "authentication required").into_response()
        }
        _ => next.run(req).await,
    }
}

/// Why an owner request is refused, if it is: protection against other web sites.
///
/// * DNS rebinding: without a password, a page from any site can point its own host name
///   at 127.0.0.1 and read or change everything (settings include MCP `command`s, which
///   are run). Such a request carries the attacker's host name, so without a password
///   only `localhost` and IP addresses are accepted in `Host`.
/// * CSRF: a cross-site form can POST (multipart, text/plain) without a CORS preflight,
///   and the browser adds cached Basic-auth credentials. Requests that change something
///   must come from this origin when the browser names one.
fn owner_request_refusal(req: &Request, has_password: bool) -> Option<&'static str> {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).map(str::trim);
    if !has_password && let Some(host) = host.filter(|h| !host_is_local_or_ip(h)) {
        tracing::warn!(host, "refused an owner request for an unknown host name (set ROOFTOP_PASSWORD to allow host names)");
        return Some(
            "This host name is not allowed without a password: open iRoof.top at localhost or an IP address, or set ROOFTOP_PASSWORD",
        );
    }
    if !req.method().is_safe()
        && let Some(origin) = req.headers().get(header::ORIGIN)
    {
        let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, rest)| rest.trim_end_matches('/'));
        let same = matches!((origin_host, host), (Some(o), Some(h)) if o.eq_ignore_ascii_case(h));
        if !same {
            return Some("cross-origin request refused");
        }
    }
    None
}

/// `localhost`, `*.localhost` or an IP address (with an optional port): names a DNS
/// rebinding attack can't use.
fn host_is_local_or_ip(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').is_some_and(|(ip, _)| ip.parse::<Ipv6Addr>().is_ok());
    }
    let name = host.rsplit_once(':').map_or(host, |(h, _)| h).trim_end_matches('.').to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost") || name.parse::<Ipv4Addr>().is_ok()
}

/// The visitor's address, for throttling and blocking.
#[derive(Clone, Debug)]
pub(super) struct ClientIp(pub(super) String);

/// Notes the client address on every request to `router`.
pub(super) fn with_client_ip(router: Router<Arc<AppState>>, trust_proxy: bool) -> Router<Arc<AppState>> {
    router.layer(middleware::from_fn(move |mut req: Request, next: Next| async move {
        let ip = client_ip(&req, trust_proxy);
        req.extensions_mut().insert(ClientIp(ip));
        next.run(req).await
    }))
}

pub(crate) fn client_ip(req: &Request, trust_proxy: bool) -> String {
    if trust_proxy {
        let h = req.headers();
        let fwd = h
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .or_else(|| h.get("x-real-ip").and_then(|v| v.to_str().ok()))
            .map(str::trim)
            .filter(|v| !v.is_empty());
        if let Some(ip) = fwd {
            return ip.to_string();
        }
    }
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string()).unwrap_or_else(|| "unknown".into())
}
