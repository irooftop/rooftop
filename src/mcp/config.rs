//! Configuration of MCP servers.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type McpConfig = BTreeMap<String, ServerConfig>;

/// Same shape as the widespread `mcpServers` JSON (Claude Desktop, Cursor…).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Optional transport hint: "http" | "sse" | "stdio".
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Working directory of a stdio server (set by the manager, not configurable):
    /// file outputs of the server are picked up only from inside it.
    #[serde(skip)]
    pub workdir: Option<std::path::PathBuf>,
}

/// Replaces `${NAME}` with the environment variable `NAME` (so secrets such as
/// `${OPENAI_API_KEY}` stay in the server environment / `.env`, not in settings).
/// Unknown variables are left as they are.
fn expand_env(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) if !after[..end].is_empty() && after[..end].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        tracing::warn!("MCP config references unset environment variable `{name}`");
                        out.push_str(&rest[start..start + 2 + end + 1]);
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str("${");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// How a server is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Transport {
    Stdio,
    /// Streamable HTTP, or HTTP+SSE when the server turns out to speak only that.
    Http,
    /// The deprecated HTTP+SSE transport.
    Sse,
}

impl ServerConfig {
    pub(super) fn transport(&self) -> Transport {
        match self.kind.as_deref() {
            Some("sse") => Transport::Sse,
            Some("http") => Transport::Http,
            _ if self.command.is_some() => Transport::Stdio,
            _ => Transport::Http,
        }
    }

    /// Copy with `${VAR}` references resolved in url, headers, command, args and env.
    pub fn resolved(&self) -> Self {
        let map = |m: &BTreeMap<String, String>| m.iter().map(|(k, v)| (k.clone(), expand_env(v))).collect();
        Self {
            url: self.url.as_deref().map(expand_env),
            headers: map(&self.headers),
            command: self.command.as_deref().map(expand_env),
            args: self.args.iter().map(|a| expand_env(a)).collect(),
            env: map(&self.env),
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_env_references() {
        // SAFETY: test-only variable name, set before use.
        unsafe { std::env::set_var("ROOFTOP_TEST_SECRET", "s3cret") };
        assert_eq!(expand_env("Bearer ${ROOFTOP_TEST_SECRET}"), "Bearer s3cret");
        assert_eq!(expand_env("${ROOFTOP_TEST_UNSET_VAR}"), "${ROOFTOP_TEST_UNSET_VAR}");
        assert_eq!(expand_env("a ${ b} $${x"), "a ${ b} $${x");
        let mut cfg = ServerConfig::default();
        cfg.env.insert("KEY".into(), "${ROOFTOP_TEST_SECRET}".into());
        cfg.args = vec!["--k=${ROOFTOP_TEST_SECRET}".into()];
        let r = cfg.resolved();
        assert_eq!(r.env["KEY"], "s3cret");
        assert_eq!(r.args[0], "--k=s3cret");
        assert_eq!(cfg.env["KEY"], "${ROOFTOP_TEST_SECRET}", "the stored config keeps the reference");
    }

    #[test]
    fn transports() {
        let cfg = |command: Option<&str>, kind: Option<&str>| {
            let (command, kind) = (command.map(String::from), kind.map(String::from));
            ServerConfig { command, kind, ..Default::default() }.transport()
        };
        assert_eq!(cfg(Some("npx"), None), Transport::Stdio);
        assert_eq!(cfg(None, None), Transport::Http);
        assert_eq!(cfg(Some("npx"), Some("http")), Transport::Http);
        assert_eq!(cfg(None, Some("sse")), Transport::Sse);
    }
}
