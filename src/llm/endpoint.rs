//! Where a model or MCP server runs: on this computer and network, or somewhere else. Offline
//! mode allows only the former.

use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The Offline mode switch, shared by everything that could leave the local network.
#[derive(Debug, Clone, Default)]
pub struct Offline(Arc<AtomicBool>);

impl Offline {
    pub fn new(on: bool) -> Self {
        Self(Arc::new(AtomicBool::new(on)))
    }

    pub fn is_on(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }

    /// `Err` with the reason when Offline mode is on and `url` isn't local.
    pub fn check(&self, url: &str) -> Result<()> {
        if self.is_on() && !is_local(url) {
            bail!(
                "Offline mode: {} is not a local endpoint. Use a model on this computer or network (Ollama, LM Studio), or turn Offline mode off in Settings.",
                origin_of(url)
            );
        }
        Ok(())
    }
}

/// Host part of a base URL, for messages ("openrouter.ai").
pub fn host_of(base_url: &str) -> String {
    reqwest::Url::parse(base_url.trim()).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| base_url.trim().to_string())
}

/// Whether an endpoint is on this computer or this network: no key is needed, and Offline mode allows it.
///
/// Local: `localhost`, loopback (127.0.0.0/8, ::1), private LAN ranges (10/8, 172.16/12, 192.168/16, fc00::/7),
/// link-local (169.254/16, fe80::/10), `*.local` (mDNS) and `*.internal` (e.g. `host.docker.internal`).
/// Names are judged by their spelling, they are not resolved.
pub fn is_local(base_url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(base_url.trim()) else { return false };
    let Some(host) = u.host_str() else { return false };
    match host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified(),
        Ok(std::net::IpAddr::V6(ip)) => {
            let seg = ip.segments()[0];
            ip.is_loopback() || ip.is_unspecified() || (seg & 0xfe00) == 0xfc00 || (seg & 0xffc0) == 0xfe80
        }
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal")
        }
    }
}

/// `scheme://host[:port]` of a URL, for messages.
pub fn origin_of(url: &str) -> String {
    match reqwest::Url::parse(url.trim()) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(_) => url.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_hosts() {
        for u in [
            "http://localhost:11434/v1",
            "http://LocalHost/v1",
            "http://127.0.0.1:1234/v1",
            "http://127.9.9.9/v1",
            "http://[::1]:8080/v1",
            "http://10.0.0.7/v1",
            "http://172.16.0.1/v1",
            "http://172.31.255.1/v1",
            "http://192.168.1.5:8000/v1",
            "http://169.254.1.1/v1",
            "http://[fd12:3456::1]/v1",
            "http://[fe80::1]/v1",
            "http://studio.local:11434/v1",
            "http://host.docker.internal:11434/v1",
        ] {
            assert!(is_local(u), "{u} should be local");
        }
        for u in [
            "https://openrouter.ai/api/v1",
            "https://api.openai.com/v1",
            "http://8.8.8.8/v1",
            "http://172.32.0.1/v1",
            "http://172.15.0.1/v1",
            "http://[2606:4700::1111]/v1",
            "http://localhost.example.com/v1",
            "http://notlocal/v1",
            "not a url",
            "",
        ] {
            assert!(!is_local(u), "{u} should not be local");
        }
    }

    #[test]
    fn hosts_of_urls() {
        assert_eq!(host_of("https://openrouter.ai/api/v1"), "openrouter.ai");
        assert_eq!(origin_of("http://127.0.0.1:9/x"), "http://127.0.0.1:9");
    }

    #[test]
    fn the_switch_is_shared() {
        let offline = Offline::default();
        let other = offline.clone();
        assert!(offline.check("https://openrouter.ai/api/v1").is_ok());
        other.set(true);
        assert!(offline.check("https://openrouter.ai/api/v1").is_err());
        assert!(offline.check("http://localhost:11434/v1").is_ok());
    }
}
