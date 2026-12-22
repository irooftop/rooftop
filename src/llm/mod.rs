//! Minimal OpenAI-compatible `/chat/completions` client (OpenAI, OpenRouter,
//! Ollama, vLLM, LM Studio, …).

mod endpoint;

pub use endpoint::{Offline, host_of, is_local, origin_of};

use crate::chat::Usage;
use crate::util::{ensure_crypto_provider, one_line, truncate};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LlmConfig {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct Completion {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// The raw assistant message, to append back into the conversation.
    pub raw_message: Value,
    /// `usage` of the response, when the provider reports it.
    pub usage: Option<Usage>,
}

/// Reads OpenAI-style `usage`, including cached prompt tokens
/// (`prompt_tokens_details.cached_tokens`, some providers use `cache_read_input_tokens`).
pub fn parse_usage(v: &Value) -> Option<Usage> {
    let u = v.get("usage")?;
    let n = |p: &str| u.pointer(p).and_then(Value::as_u64);
    Some(Usage {
        prompt_tokens: n("/prompt_tokens")?,
        completion_tokens: n("/completion_tokens").unwrap_or(0),
        cached_tokens: n("/prompt_tokens_details/cached_tokens").or_else(|| n("/cache_read_input_tokens")).unwrap_or(0),
        prompt_chars: 0,
    })
}

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    /// Offline mode: only local endpoints are contacted.
    offline: Offline,
}

impl LlmClient {
    /// The Offline mode this client obeys.
    pub fn offline(&self) -> &Offline {
        &self.offline
    }

    pub fn new(offline: Offline) -> Self {
        ensure_crypto_provider();
        // In Offline mode a redirect must not lead away from the local network either.
        let flag = offline.clone();
        let redirects = reqwest::redirect::Policy::custom(move |a| {
            if a.previous().len() >= 10 {
                a.error("too many redirects")
            } else if flag.is_on() && !is_local(a.url().as_str()) {
                let msg = format!("Offline mode: redirected to {}, which is not a local endpoint", origin_of(a.url().as_str()));
                a.error(msg)
            } else {
                a.follow()
            }
        });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(20))
            .redirect(redirects)
            .build()
            .expect("http client");
        Self { http, offline }
    }

    pub async fn complete(&self, cfg: &LlmConfig, messages: &[Value], tools: &[Value]) -> Result<Completion> {
        if cfg.base_url.trim().is_empty() || cfg.model.trim().is_empty() {
            bail!("LLM is not configured: set the base URL and model in Settings (or OPENAI_BASE_URL / OPENAI_MODEL)");
        }
        self.offline.check(&cfg.base_url)?;
        let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
        let mut body = json!({"model": cfg.model, "messages": messages});
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(t) = cfg.temperature {
            body["temperature"] = json!(t);
        }
        let host = host_of(&cfg.base_url);
        if cfg.api_key.trim().is_empty() && !is_local(&cfg.base_url) {
            bail!("No API key is set for {host}. Add your key in Settings → API key (or set OPENAI_API_KEY before starting).");
        }
        let mut req = self.http.post(&url).header("X-Title", "iRoof.top").header("HTTP-Referer", "https://iroof.top").json(&body);
        if !cfg.api_key.is_empty() {
            req = req.bearer_auth(&cfg.api_key);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                anyhow!("{host} took too long to answer. Try again, or pick a faster model in Settings.")
            } else if e.is_connect() {
                anyhow!("Can't reach {host}. Check the base URL in Settings and your internet connection. ({e})")
            } else {
                anyhow!("Request to {host} failed: {e}")
            }
        })?;
        let status = resp.status();
        let text = resp.text().await.context("reading the model's response")?;
        if !status.is_success() {
            bail!("{}", explain_failure(status.as_u16(), &host, &cfg.model, &provider_message(&text)));
        }
        let v: Value =
            serde_json::from_str(&text).with_context(|| format!("{host} returned something that is not JSON: {}", truncate(&text, 300)))?;
        if let Some(err) = v.get("error") {
            let code = err.get("code").and_then(Value::as_u64).unwrap_or(0) as u16;
            bail!("{}", explain_failure(code, &host, &cfg.model, &provider_message(&v.to_string())));
        }
        let msg =
            v.pointer("/choices/0/message").cloned().ok_or_else(|| anyhow!("LLM response has no choices: {}", truncate(&text, 300)))?;
        let content = msg.get("content").and_then(Value::as_str).map(str::to_string).filter(|s| !s.trim().is_empty());
        let tool_calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .map(|(i, c)| ToolCall {
                        id: c.get("id").and_then(Value::as_str).map(String::from).unwrap_or_else(|| format!("call_{i}")),
                        name: c.pointer("/function/name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        arguments: match c.pointer("/function/arguments") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => other.to_string(),
                            None => "{}".into(),
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        let usage = parse_usage(&v).map(|mut u| {
            u.prompt_chars = messages.iter().map(|m| m.to_string().len() as u64).sum();
            u
        });
        Ok(Completion { content, tool_calls, raw_message: msg, usage })
    }
}

/// The provider's own error text (`error.message` of an OpenAI-style body), else the raw body.
fn provider_message(body: &str) -> String {
    let v: Option<Value> = serde_json::from_str(body).ok();
    let msg = v
        .as_ref()
        .and_then(|v| v.pointer("/error/message").or_else(|| v.get("message")).or_else(|| v.get("error")))
        .map(|m| m.as_str().map(String::from).unwrap_or_else(|| m.to_string()))
        .unwrap_or_else(|| body.trim().to_string());
    truncate(&one_line(&msg), 300)
}

/// A human explanation of a failed request: what happened and what to do, plus the provider's words.
pub fn explain_failure(status: u16, host: &str, model: &str, provider: &str) -> String {
    let lower = provider.to_lowercase();
    let what = match status {
        401 => format!("{host} rejected the API key (401). Check the key in Settings → API key."),
        402 => format!("Your {host} account is out of credits (402). Top up there, or choose a cheaper model in Settings."),
        403 => format!("{host} refused access (403): the key may not be allowed to use the model `{model}`. Check Settings."),
        404 => format!("{host} doesn't know the model `{model}` (404). Check Model and Base URL in Settings."),
        408 | 504 | 524 => format!("{host} timed out (HTTP {status}). Try again in a moment."),
        413 => format!("The request is too large for `{model}` (413). Lower the history budget in Settings."),
        429 => format!("Too many requests to {host}, or a usage limit was reached (429). Wait a moment and try again."),
        400 if lower.contains("tool") => {
            format!("The model `{model}` can't use tools (400), which the persona needs. Choose another model in Settings.")
        }
        400 if lower.contains("context") || lower.contains("too long") || lower.contains("maximum") => {
            format!("The conversation is too long for `{model}` (400). Lower the history budget in Settings.")
        }
        400 => format!("{host} rejected the request (400)."),
        500..=599 => format!("{host} is having trouble (HTTP {status}). Try again in a moment."),
        0 => format!("{host} returned an error."),
        s => format!("{host} answered with HTTP {s}."),
    };
    if provider.is_empty() { what } else { format!("{what} {host} says: “{provider}”") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_failures() {
        let m = explain_failure(
            401,
            "openrouter.ai",
            "x",
            &provider_message(r#"{"error":{"message":"No cookie auth credentials found","code":401}}"#),
        );
        assert!(m.starts_with("openrouter.ai rejected the API key (401). Check the key in Settings"), "{m}");
        assert!(m.contains("“No cookie auth credentials found”"));
        assert!(explain_failure(404, "h", "m/x", "").contains("doesn't know the model `m/x`"));
        assert!(explain_failure(400, "h", "m", "tools are not supported").contains("can't use tools"));
    }

    #[tokio::test]
    async fn missing_key_fails_fast_with_guidance() {
        let cfg =
            LlmConfig { base_url: "https://openrouter.ai/api/v1".into(), api_key: String::new(), model: "m".into(), temperature: None };
        let e = LlmClient::new(Offline::default())
            .complete(&cfg, &[json!({"role": "user", "content": "hi"})], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("No API key is set for openrouter.ai. Add your key in Settings"), "{e}");
    }

    #[tokio::test]
    async fn offline_refuses_remote_endpoints_without_a_request() {
        let client = LlmClient::new(Offline::new(true));
        let cfg = LlmConfig { base_url: "https://openrouter.ai/api/v1".into(), api_key: "k".into(), model: "m".into(), temperature: None };
        let e = client.complete(&cfg, &[json!({"role": "user", "content": "hi"})], &[]).await.unwrap_err().to_string();
        assert!(e.starts_with("Offline mode: https://openrouter.ai is not a local endpoint"), "{e}");
    }

    #[test]
    fn usage_with_cache() {
        let v = json!({"usage": {"prompt_tokens": 1200, "completion_tokens": 30, "prompt_tokens_details": {"cached_tokens": 1024}}});
        let u = parse_usage(&v).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cached_tokens), (1200, 30, 1024));
        assert!(parse_usage(&json!({})).is_none());
    }
}
