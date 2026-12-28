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
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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

/// The reverse proxies whose `X-Forwarded-For` is believed: comma-separated addresses or
/// networks, such as `172.18.0.2, 10.0.0.0/8`. The default is none.
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies {
    any: bool,
    networks: Vec<(IpAddr, u8)>,
}

impl TrustedProxies {
    /// Every peer: for a router that only the relay client calls, which has no socket.
    pub(crate) fn any() -> Self {
        Self { any: true, networks: Vec::new() }
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.any
            || self.networks.iter().any(|(network, prefix)| match (network, ip) {
                (IpAddr::V4(a), IpAddr::V4(b)) => (u32::from(*a) ^ u32::from(b)).leading_zeros() >= u32::from(*prefix),
                (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(*a) ^ u128::from(b)).leading_zeros() >= u32::from(*prefix),
                _ => false,
            })
    }
}

impl std::str::FromStr for TrustedProxies {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let network = |item: &str| {
            let (ip, prefix) = item.split_once('/').map_or((item, None), |(ip, prefix)| (ip, Some(prefix)));
            let ip: IpAddr = ip.parse().ok()?;
            let widest = if ip.is_ipv4() { 32 } else { 128 };
            let prefix = prefix.map_or(Some(widest), |p| p.parse().ok()).filter(|p| *p <= widest)?;
            Some((ip, prefix))
        };
        let items = text.split(',').map(str::trim).filter(|item| !item.is_empty());
        let networks =
            items.map(|item| network(item).ok_or_else(|| format!("`{item}` is not an address or a network"))).collect::<Result<_, _>>()?;
        Ok(Self { any: false, networks })
    }
}

/// Notes the client address on every request to `router`.
pub(super) fn with_client_ip(router: Router<Arc<AppState>>, trusted: TrustedProxies) -> Router<Arc<AppState>> {
    let trusted = Arc::new(trusted);
    router.layer(middleware::from_fn(move |mut req: Request, next: Next| {
        let ip = client_ip(&req, &trusted);
        req.extensions_mut().insert(ClientIp(ip));
        async move { next.run(req).await }
    }))
}

/// The nearest address that is not a trusted proxy, read from the socket outwards: a client
/// can only add entries to the far end of `X-Forwarded-For`.
pub(crate) fn client_ip(req: &Request, trusted: &TrustedProxies) -> String {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_canonical());
    if trusted.any || peer.is_some_and(|ip| trusted.contains(ip)) {
        let headers = req.headers().get_all("x-forwarded-for");
        let hops: Vec<&str> = headers.iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim).collect();
        for hop in hops.iter().rev() {
            match hop.parse::<IpAddr>() {
                Ok(ip) if !trusted.any && trusted.contains(ip) => {}
                Ok(ip) => return ip.to_canonical().to_string(),
                Err(_) => break,
            }
        }
    }
    peer.map_or_else(|| "unknown".into(), |ip| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(peer: &str, forwarded: &str, trusted: &str) -> String {
        let mut req = Request::builder().header("x-forwarded-for", forwarded).body(axum::body::Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(peer.parse().unwrap(), 1)));
        client_ip(&req, &trusted.parse().unwrap())
    }

    #[test]
    fn only_trusted_proxies_name_the_client() {
        assert_eq!(seen("10.0.0.2", "203.0.113.7", ""), "10.0.0.2");
        assert_eq!(seen("10.0.0.2", "203.0.113.7", "10.0.0.2"), "203.0.113.7");
        assert_eq!(seen("192.0.2.1", "203.0.113.7", "10.0.0.0/8"), "192.0.2.1");
        // What the client wrote itself stays at the far end.
        assert_eq!(seen("10.0.0.2", "1.1.1.1, 203.0.113.7, 10.0.0.9", "10.0.0.0/8"), "203.0.113.7");
        assert_eq!(seen("10.0.0.2", "not an address", "10.0.0.0/8"), "10.0.0.2");
        assert_eq!(seen("::ffff:10.0.0.2", "2001:db8::1", "10.0.0.0/8"), "2001:db8::1");
    }

    #[test]
    fn bad_lists_are_refused() {
        for text in ["proxy", "10.0.0.0/33", "10.0.0.0/x", "true"] {
            assert!(text.parse::<TrustedProxies>().is_err(), "{text}");
        }
    }
}
