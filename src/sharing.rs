//! Where share links can be opened, for an app whose owner UI is only on this
//! device (the desktop app, or the server bound to localhost):
//!
//! * **Local network**: a second listener on all interfaces that serves only
//!   the visitor routes, so phones on the same Wi-Fi can open the links. The
//!   owner UI stays on localhost.
//! * **Internet**: the relay client ([`crate::relay::client`]) publishes the links
//!   at `https://<name>.iroof.top` while the app runs.

use crate::relay::client::{self, ClientParams, RegisterError, RelayState, RelayStatus};
use crate::state::AppState;
use crate::store::Settings;
use crate::util::{random_id, random_secret};
use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Ports tried for the local network listener, so links and QR codes stay the same across restarts.
const LAN_PORTS: std::ops::RangeInclusive<u16> = 8737..=8746;
/// How often a generated name may turn out to be taken.
const NAME_TRIES: usize = 5;

pub const OFFLINE_RELAY: &str = "Offline mode: sharing over the internet is off. Wi-Fi share links still work.";

struct Lan {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

/// The relay client. Each run reports into a status of its own, so one that is still
/// shutting down can't overwrite what its successor says.
#[derive(Default)]
struct Relay {
    running: Option<CancellationToken>,
    status: Arc<Mutex<RelayStatus>>,
}

impl Relay {
    fn status(&self) -> RelayStatus {
        self.status.lock().expect("relay status").clone()
    }

    fn set_status(&mut self, status: RelayStatus) {
        self.status = Arc::new(Mutex::new(status));
    }

    /// Stops the client. The public URL stays known.
    fn stop(&mut self) {
        if let Some(cancel) = self.running.take() {
            cancel.cancel();
        }
        self.set_status(RelayStatus { url: self.status().url, ..Default::default() });
    }
}

pub struct Sharing {
    /// Loopback address of the owner UI.
    local: SocketAddr,
    lan: Mutex<Option<Lan>>,
    lan_error: Mutex<Option<String>>,
    relay: Mutex<Relay>,
}

/// The IPv4 address other devices on the local network can open: Wi-Fi /
/// Ethernet before VPN tunnels and virtual bridges, private ranges first.
pub fn lan_ip() -> Option<std::net::Ipv4Addr> {
    const VIRTUAL: &[&str] = &[
        "utun",
        "tun",
        "tap",
        "wg",
        "ppp",
        "ipsec",
        "tailscale",
        "zt",
        "docker",
        "br-",
        "veth",
        "vmnet",
        "vboxnet",
        "virbr",
        "bridge",
        "awdl",
        "llw",
        "anpi",
        "gif",
        "stf",
        "lxc",
        "cni",
        "flannel",
    ];
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .filter(|i| !i.is_loopback() && !i.is_link_local() && i.oper_status != if_addrs::IfOperStatus::Down)
        .filter_map(|i| {
            let std::net::IpAddr::V4(ip) = i.ip() else { return None };
            let name = i.name.to_lowercase();
            let virtual_if = i.is_p2p() || VIRTUAL.iter().any(|p| name.starts_with(p)) || name.contains("virtual") || name.contains("vpn");
            Some((u8::from(virtual_if) * 2 + u8::from(!ip.is_private()), ip))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, ip)| ip)
}

fn sharing(st: &AppState) -> Option<Arc<Sharing>> {
    st.sharing.get().cloned()
}

/// Whether this app can share beyond its own address (it runs on the owner's device).
pub fn is_available(st: &AppState) -> bool {
    st.sharing.get().is_some()
}

/// Enables local network / internet sharing for an app served on `local`
/// (a loopback address) and applies the saved settings.
pub async fn init(st: &Arc<AppState>, local: SocketAddr) {
    let s = Sharing { local, lan: Default::default(), lan_error: Default::default(), relay: Default::default() };
    if st.sharing.set(Arc::new(s)).is_ok() {
        reapply(st).await;
    }
}

/// Applies the saved settings (after Offline mode was switched).
pub async fn reapply(st: &Arc<AppState>) {
    let _guard = st.control.lock().await;
    apply(st).await;
}

/// Starts or stops the listener and the relay client to match the settings.
/// The caller holds [`AppState::control`].
async fn apply(st: &Arc<AppState>) {
    let Some(s) = sharing(st) else { return };
    let cfg = st.db.read().await.settings.sharing.clone();
    apply_lan(st, &s, cfg.lan, cfg.lan_port).await;
    // Offline mode keeps the relay off without touching the saved choice.
    apply_relay(st, &s, cfg.internet && !st.is_offline()).await;
}

async fn apply_lan(st: &Arc<AppState>, s: &Sharing, on: bool, saved_port: u16) {
    if !on {
        if let Some(lan) = s.lan.lock().expect("lan").take() {
            lan.task.abort();
        }
        return;
    }
    if s.lan.lock().expect("lan").is_some() {
        return;
    }
    let error = match start_lan(st, saved_port).await {
        Ok(lan) => {
            tracing::info!("share links on the local network: port {}", lan.port);
            if lan.port != saved_port
                && let Err(e) = save(st, |settings| settings.sharing.lan_port = lan.port).await
            {
                tracing::warn!("saving settings: {e:#}");
            }
            *s.lan.lock().expect("lan") = Some(lan);
            None
        }
        Err(e) => Some(format!("{e:#}")),
    };
    *s.lan_error.lock().expect("lan") = error;
}

async fn apply_relay(st: &Arc<AppState>, s: &Sharing, on: bool) {
    if !on {
        return s.relay.lock().expect("relay").stop();
    }
    if s.relay.lock().expect("relay").running.is_some() {
        return;
    }
    let account = ensure_account(st, false).await;
    let mut relay = s.relay.lock().expect("relay");
    match account {
        Ok(Account { base, secret, name }) => {
            let url = relay.status().url;
            relay.set_status(RelayStatus { state: RelayState::Connecting, error: None, url });
            let cancel = CancellationToken::new();
            relay.running = Some(cancel.clone());
            let guest = crate::server::guest_router(st.clone(), crate::server::TrustedProxies::any());
            tokio::spawn(client::run(ClientParams { base, secret, name, guest, status: relay.status.clone(), cancel }));
        }
        Err(e) => relay.set_status(RelayStatus { state: RelayState::Error, error: Some(e.to_string()), url: None }),
    }
}

async fn start_lan(st: &Arc<AppState>, saved: u16) -> anyhow::Result<Lan> {
    // The remembered port, the usual ones, then any (0 is "any" for the system).
    let candidates = Some(saved).filter(|p| *p != 0).into_iter().chain(LAN_PORTS.filter(|p| *p != saved)).chain([0]);
    let mut last = None;
    for port in candidates {
        match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => {
                let port = listener.local_addr()?.port();
                let app = crate::server::guest_router(st.clone(), crate::server::TrustedProxies::default());
                let task = tokio::spawn(async move {
                    if let Err(e) = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await {
                        tracing::warn!("local network listener: {e}");
                    }
                });
                return Ok(Lan { port, task });
            }
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow::anyhow!("can't open a port for the local network: {}", last.map(|e| e.to_string()).unwrap_or_default()))
}

async fn save(st: &AppState, change: impl FnOnce(&mut Settings)) -> Result<()> {
    let mut db = st.db.write().await;
    change(&mut db.settings);
    st.paths.save_settings(&db.settings)
}

/// The app's account at the relay.
#[derive(Debug, Clone)]
pub struct Account {
    /// Base URL of the hub.
    pub base: String,
    pub secret: String,
    pub name: String,
}

/// The saved account, as far as there is one.
async fn saved_account(st: &AppState) -> Account {
    let cfg = st.db.read().await.settings.sharing.clone();
    Account { base: client::relay_base(&cfg.relay_url, &st.config.relay_url), secret: cfg.secret, name: cfg.name }
}

/// Registers the account and saves it. Returns the public URL.
async fn claim(st: &AppState, account: &Account) -> Result<String> {
    let url = client::register(&account.base, &account.secret, &account.name).await?;
    save(st, |s| {
        s.sharing.secret = account.secret.clone();
        s.sharing.name = account.name.clone();
    })
    .await?;
    Ok(url)
}

/// The relay account, created and registered on first use.
/// `force` registers again (the hub may have lost the account).
pub async fn ensure_account(st: &AppState, force: bool) -> Result<Account> {
    if st.is_offline() {
        bail!(OFFLINE_RELAY);
    }
    let mut account = saved_account(st).await;
    if account.secret.is_empty() {
        account.secret = random_secret(48);
    } else if !account.name.is_empty() && !force {
        return Ok(account);
    }
    if !account.name.is_empty() {
        claim(st, &account).await?;
        return Ok(account);
    }
    // A generated name may happen to be taken: try another one.
    let mut tries = 0;
    loop {
        account.name = format!("roof-{}", random_id(6));
        tries += 1;
        match claim(st, &account).await {
            Ok(_) => return Ok(account),
            Err(e) if tries <= NAME_TRIES && matches!(e.downcast_ref(), Some(RegisterError::Name(_))) => {}
            Err(e) => return Err(e),
        }
    }
}

/// What the owner changed.
#[derive(Debug, Default, Deserialize)]
pub struct Changes {
    pub lan: Option<bool>,
    pub internet: Option<bool>,
    /// Another name at the relay.
    pub name: Option<String>,
}

/// Saves and applies changes. A name the relay refuses changes nothing.
pub async fn update(st: &Arc<AppState>, changes: Changes) -> Result<()> {
    let s = sharing(st).ok_or_else(|| anyhow!("sharing isn't available"))?;
    let _guard = st.control.lock().await;
    if let Some(name) = changes.name {
        let mut account = saved_account(st).await;
        if name != account.name {
            account.name = name;
            if account.secret.is_empty() {
                account.secret = random_secret(48);
            }
            let url = claim(st, &account).await?;
            // The client connects again under the new name.
            let mut relay = s.relay.lock().expect("relay");
            relay.stop();
            relay.set_status(RelayStatus { url: Some(url), ..Default::default() });
        }
    }
    save(st, |settings| {
        settings.sharing.lan = changes.lan.unwrap_or(settings.sharing.lan);
        settings.sharing.internet = changes.internet.unwrap_or(settings.sharing.internet);
    })
    .await?;
    apply(st).await;
    Ok(())
}

/// Gives a fresh relay connection a moment (up to `max`) to be established.
pub async fn settle(st: &AppState, max: Duration) {
    let Some(s) = sharing(st) else { return };
    let connecting = || s.relay.lock().expect("relay").status().state == RelayState::Connecting;
    let deadline = tokio::time::Instant::now() + max;
    while connecting() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Where share links work right now, for the UI.
pub async fn status(st: &AppState) -> Value {
    let account = saved_account(st).await;
    let host = client::relay_host(&account.base);
    let offline = st.is_offline();
    let Some(s) = sharing(st) else {
        return json!({"available": false, "offline": offline, "relay_host": host});
    };
    let cfg = st.db.read().await.settings.sharing.clone();
    let lan_port = s.lan.lock().expect("lan").as_ref().map(|l| l.port);
    let lan_ip = lan_ip();
    let lan_url = lan_port.zip(lan_ip).map(|(p, ip)| format!("http://{ip}:{p}"));
    let lan_error = s.lan_error.lock().expect("lan").clone().or_else(|| {
        (lan_port.is_some() && lan_ip.is_none())
            .then(|| "This computer isn't connected to a local network (Wi-Fi or Ethernet).".to_string())
    });
    let relay = s.relay.lock().expect("relay").status();
    let url = relay.url.or_else(|| (!cfg.name.is_empty()).then(|| default_public_url(&account.base, &cfg.name)));
    // The links' domain (`iroof.top`): the public URL without the name.
    let domain = url.as_deref().map(client::relay_host).and_then(|h| h.split_once('.').map(|(_, d)| d.to_string()));
    json!({
        "available": true,
        "offline": offline,
        "local": format!("http://{}", s.local),
        "lan": {"enabled": cfg.lan, "url": lan_url, "error": lan_error},
        "internet": {
            "enabled": cfg.internet && !offline,
            "name": cfg.name,
            "url": url.filter(|_| !offline),
            "state": relay.state,
            "error": relay.error,
            "domain": domain.unwrap_or_else(|| host.clone()),
        },
        "relay_host": host,
    })
}

/// `https://<name>.<hub host>` before the hub said otherwise.
fn default_public_url(base: &str, name: &str) -> String {
    let host = client::relay_host(base);
    let scheme = if base.starts_with("http://") { "http" } else { "https" };
    format!("{scheme}://{name}.{host}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_urls() {
        assert_eq!(default_public_url("https://iroof.top", "alice"), "https://alice.iroof.top");
        assert_eq!(default_public_url("http://127.0.0.1:9", "bob"), "http://bob.127.0.0.1:9");
    }
}
