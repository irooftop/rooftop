//! Configuration of the process, read from the environment once at start-up. Everything the
//! owner can change while the app runs is in [`crate::store::Settings`] and wins over it.

use crate::llm::LlmConfig;
use crate::telegram::BotConfig;

pub const DEFAULT_LLM_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_LLM_MODEL: &str = "openai/gpt-6-luna";
pub const DEFAULT_RELAY_URL: &str = "https://iroof.top";
pub const DEFAULT_TELEGRAM_API: &str = "https://api.telegram.org";

#[derive(Debug, Clone)]
pub struct Config {
    /// `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_MODEL`, `OPENAI_TEMPERATURE`.
    pub llm: LlmConfig,
    /// Someone chose the endpoint in the environment (it isn't the built-in default).
    pub llm_endpoint_set: bool,
    /// `OPENAI_MEDIA_MODEL`: describes images and transcribes voice messages. Empty: the chat model.
    pub media_model: String,
    /// `ROOFTOP_RELAY_URL`: the hub that publishes share links on the internet.
    pub relay_url: String,
    /// `TELEGRAM_API_URL`: Telegram's Bot API, or a self-hosted one.
    pub telegram_api: String,
    /// `TELEGRAM_BOT_TOKEN`: a bot that Settings can't change. Set by the command line.
    pub telegram_bot: Option<BotConfig>,
    /// `ROOFTOP_OFFLINE`: Offline mode that Settings can't turn off.
    pub offline: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            llm: LlmConfig { base_url: DEFAULT_LLM_BASE_URL.into(), model: DEFAULT_LLM_MODEL.into(), ..Default::default() },
            llm_endpoint_set: false,
            media_model: String::new(),
            relay_url: DEFAULT_RELAY_URL.into(),
            telegram_api: DEFAULT_TELEGRAM_API.into(),
            telegram_bot: None,
            offline: false,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// Reads the variables with `get`. An empty variable counts as unset.
    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Self {
        let var = |name: &str| get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let default = Self::default();
        let base_url = var("OPENAI_BASE_URL");
        Self {
            llm_endpoint_set: base_url.is_some(),
            llm: LlmConfig {
                base_url: base_url.unwrap_or(default.llm.base_url),
                api_key: var("OPENAI_API_KEY").unwrap_or_default(),
                model: var("OPENAI_MODEL").unwrap_or(default.llm.model),
                temperature: var("OPENAI_TEMPERATURE").and_then(|t| t.parse().ok()),
            },
            media_model: var("OPENAI_MEDIA_MODEL").unwrap_or_default(),
            relay_url: var("ROOFTOP_RELAY_URL").unwrap_or(default.relay_url),
            telegram_api: var("TELEGRAM_API_URL").unwrap_or(default.telegram_api),
            telegram_bot: None,
            offline: var("ROOFTOP_OFFLINE").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        }
    }
}

/// Defaults with this chat model.
impl From<LlmConfig> for Config {
    fn from(llm: LlmConfig) -> Self {
        Self { llm, ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_variables_and_ignores_empty_ones() {
        let c = Config::from_vars(|name| {
            let v = match name {
                "OPENAI_BASE_URL" => " http://localhost:11434/v1 ",
                "OPENAI_MODEL" | "ROOFTOP_RELAY_URL" => "",
                "OPENAI_TEMPERATURE" => "0.9",
                "ROOFTOP_OFFLINE" => "Yes",
                _ => return None,
            };
            Some(v.to_string())
        });
        assert_eq!(c.llm.base_url, "http://localhost:11434/v1");
        assert_eq!(c.llm.model, DEFAULT_LLM_MODEL);
        assert_eq!(c.llm.temperature, Some(0.9));
        assert_eq!(c.relay_url, DEFAULT_RELAY_URL);
        assert!(c.llm_endpoint_set && c.offline);
        let unset = Config::from_vars(|_| None);
        assert!(!unset.llm_endpoint_set && !unset.offline);
        assert_eq!(unset.llm.base_url, DEFAULT_LLM_BASE_URL);
    }
}
