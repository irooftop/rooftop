use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rooftop::chat::Chat;
use rooftop::config::{Config, DEFAULT_TELEGRAM_API};
use rooftop::import::{Placement, import_dir, jobs};
use rooftop::persona::prompt::{self, PromptOptions};
use rooftop::persona::tools;
use rooftop::relay::hub::{Hub, HubConfig};
use rooftop::relay::shared_bot::SharedBotConfig;
use rooftop::server::{self, ServerOptions, TrustedProxies};
use rooftop::sharing;
use rooftop::state::AppState;
use rooftop::store::Paths;
use rooftop::telegram::{self, BotConfig, BotSource};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "rooftop",
    version,
    about = "iRoof.top — chat with people dear to you, in their own style, from a Telegram or WhatsApp export"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(clap::Args, Clone)]
struct ServeArgs {
    /// Listen address.
    #[arg(long, env = "ROOFTOP_ADDR", default_value = "127.0.0.1:8080")]
    addr: String,
    /// Data directory (imported exports, chats, settings).
    #[arg(long, env = "ROOFTOP_DATA", default_value = "./data")]
    data: PathBuf,
    /// Telegram or WhatsApp exports (a folder, or a WhatsApp .txt) to import on start (idempotent). Separate several with ':' in the env var.
    #[arg(long = "import", env = "ROOFTOP_IMPORT", value_delimiter = ':')]
    import: Vec<PathBuf>,
    /// Require HTTP Basic auth with this password.
    #[arg(long, env = "ROOFTOP_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Maximum upload size in MiB for the owner (0: unlimited; exports are many GB).
    #[arg(long, env = "ROOFTOP_MAX_UPLOAD_MB", default_value_t = 0)]
    max_upload_mb: usize,
    /// Reverse proxies whose `X-Forwarded-For` names the client (PIN throttling): comma-separated addresses or networks.
    #[arg(long, env = "ROOFTOP_TRUSTED_PROXIES", default_value = "")]
    trusted_proxies: TrustedProxies,
    /// Telegram bot token: share links can relay visitor messages to a Telegram
    /// group, where you answer yourself or let the AI answer.
    #[arg(long, env = "TELEGRAM_BOT_TOKEN", hide_env_values = true)]
    telegram_token: Option<String>,
    /// Telegram group id(s) the relay may use, comma-separated.
    /// Default: every group the bot is added to.
    #[arg(long, env = "TELEGRAM_CHAT_ID", value_delimiter = ',', allow_negative_numbers = true)]
    telegram_chat: Vec<i64>,
    /// Telegram Bot API base URL (e.g. a self-hosted Bot API server).
    #[arg(long, env = "TELEGRAM_API_URL", default_value = DEFAULT_TELEGRAM_API)]
    telegram_api: String,
    /// Offline mode: only local models (Ollama, LM Studio, …) and this network. Refuses
    /// remote LLM and MCP endpoints, turns off internet sharing (<name>.iroof.top) and the Telegram bot.
    #[arg(long, env = "ROOFTOP_OFFLINE", action = clap::ArgAction::SetTrue, value_parser = clap::builder::BoolishValueParser::new())]
    offline: bool,
    /// Run a relay hub for this domain (e.g. iroof.top): iRoof.top apps publish their
    /// share links at https://<name>.<domain>. Needs a wildcard DNS record and certificate.
    #[arg(long, env = "ROOFTOP_RELAY_DOMAIN")]
    relay_domain: Option<String>,
    /// Shared Telegram bot of the relay hub, for apps without a bot of their own.
    /// Must not be the TELEGRAM_BOT_TOKEN bot (one token allows one poller).
    #[arg(long, env = "ROOFTOP_RELAY_BOT_TOKEN", hide_env_values = true)]
    relay_bot_token: Option<String>,
    /// Most accounts (names) the relay hub keeps.
    #[arg(long, env = "ROOFTOP_RELAY_MAX_ACCOUNTS", default_value_t = 5000)]
    relay_max_accounts: usize,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server (default).
    Serve(ServeArgs),
    /// Exit successfully when the server on this machine answers (for container health checks).
    Healthcheck {
        /// The server's listen address.
        #[arg(long, env = "ROOFTOP_ADDR", default_value = "127.0.0.1:8080")]
        addr: SocketAddr,
    },
    /// Print the parsed, normalized export as JSON.
    Parse { dir: PathBuf },
    /// Print the OpenAI `messages` array (+ tools) for an export.
    Convert {
        dir: PathBuf,
        /// Participant the LLM should speak as (default: the chat title / other person).
        #[arg(long)]
        persona: Option<String>,
        /// Participant the human plays (default: the other participant).
        #[arg(long)]
        user: Option<String>,
        /// History budget in characters.
        #[arg(long, default_value_t = 120_000)]
        budget: usize,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    rooftop::util::ensure_crypto_provider();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,rooftop=info".into()))
        .init();
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Parse { dir }) => {
            let e = import_dir(&dir, None)?;
            println!("{}", serde_json::to_string_pretty(&e)?);
            Ok(())
        }
        Some(Command::Convert { dir, persona, user, budget }) => {
            let e = import_dir(&dir, None)?;
            let persona = persona.as_deref().or_else(|| e.default_persona()).context("cannot determine persona, pass --persona")?;
            let chat = Chat::with_persona("cli", &e, persona, user.as_deref())?;
            let p = prompt::build(&e, &chat, &PromptOptions { budget_chars: budget, ..Default::default() });
            let model = Config::from_env().llm.model;
            let out = serde_json::json!({"model": model, "messages": p.messages, "tools": tools::definitions()});
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Some(Command::Serve(args)) => serve(args).await,
        Some(Command::Healthcheck { addr }) => healthcheck(addr).await,
        None => serve(cli.serve).await,
    }
}

async fn healthcheck(mut addr: SocketAddr) -> Result<()> {
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() });
    }
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
    client.get(format!("http://{addr}/healthz")).send().await?.error_for_status()?;
    Ok(())
}

/// An option's value, unless it is blank (an env var set to nothing).
fn given(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

async fn serve(args: ServeArgs) -> Result<()> {
    let env = Config::from_env();
    let bot_token = given(&args.telegram_token);
    let config = Config {
        offline: args.offline || env.offline,
        telegram_api: args.telegram_api.clone(),
        telegram_bot: bot_token.map(|token| BotConfig {
            token: token.to_string(),
            api_base: args.telegram_api.clone(),
            allowed_chats: args.telegram_chat.clone(),
            source: BotSource::Env,
        }),
        ..env
    };
    let paths = Paths::new(args.data.clone());
    let db = paths.load().with_context(|| format!("loading data dir {}", args.data.display()))?;
    let state = AppState::new(paths, db, config);
    if state.is_offline() {
        tracing::info!("Offline mode: only local models, no internet sharing, no Telegram");
    }
    let relay_hub = match given(&args.relay_domain) {
        Some(_) if state.is_offline() => bail!("--offline can't be combined with --relay-domain (a relay hub is an internet service)"),
        Some(domain) => Some(start_hub(&args, domain, bot_token)?),
        None => None,
    };
    for dir in args.import.iter().filter(|d| !d.as_os_str().is_empty()) {
        if let Err(e) = import(&state, dir).await {
            tracing::error!("import of {} failed: {e:#}", dir.display());
        }
    }
    let app = server::router(
        state.clone(),
        ServerOptions {
            password: args.password,
            max_upload_bytes: args.max_upload_mb.saturating_mul(1024 * 1024),
            trusted_proxies: args.trusted_proxies.clone(),
            relay_hub,
            desktop: None,
        },
    );
    let listener = tokio::net::TcpListener::bind(&args.addr).await.with_context(|| format!("binding {}", args.addr))?;
    let bound = listener.local_addr().with_context(|| format!("binding {}", args.addr))?;
    if bound.ip().is_unspecified() {
        // All interfaces: show the address other devices on the network (Wi-Fi/LAN) can open.
        let ip = sharing::lan_ip().map_or(IpAddr::from([127, 0, 0, 1]), IpAddr::V4);
        tracing::info!("iRoof.top listening on http://{}", SocketAddr::new(ip, bound.port()));
    } else {
        tracing::info!("iRoof.top listening on http://{bound}");
    }
    // The owner UI is only on this computer: offer local network / internet sharing of the links.
    if bound.ip().is_loopback() {
        sharing::init(&state, bound).await;
    }
    tokio::spawn(async move {
        if let Err(e) = telegram::apply(&state).await {
            tracing::warn!("Telegram: {e:#}");
        }
    });
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stop_signal()).await?;
    Ok(())
}

fn start_hub(args: &ServeArgs, domain: &str, own_bot: Option<&str>) -> Result<Arc<Hub>> {
    let bot_token = given(&args.relay_bot_token);
    if bot_token.is_some() && bot_token == own_bot {
        bail!("ROOFTOP_RELAY_BOT_TOKEN must be another bot than TELEGRAM_BOT_TOKEN (a bot token allows one poller)");
    }
    let hub = Hub::new(HubConfig {
        domain: domain.to_string(),
        data_dir: args.data.clone(),
        trusted_proxies: args.trusted_proxies.clone(),
        max_accounts: args.relay_max_accounts,
        bot: bot_token.map(|t| SharedBotConfig { token: t.to_string(), api_base: args.telegram_api.clone() }),
    })?;
    hub.start();
    tracing::info!("relay hub for *.{domain}");
    Ok(hub)
}

/// Imports an export (unless it is already here) and opens a chat with its main person.
async fn import(state: &AppState, dir: &Path) -> Result<()> {
    let (rec, created) = jobs::run(state, dir.to_path_buf(), Placement::Copy, jobs::log_progress()).await?;
    let has_chat = state.db.read().await.chats.values().any(|c| c.export_id == rec.id);
    if !has_chat && let Some(persona) = rec.export.default_persona() {
        let chat = Chat::with_persona(&rec.id, &rec.export, persona, None)?;
        state.paths.save_chat(&chat)?;
        state.db.write().await.chats.insert(chat.id.clone(), chat);
    }
    let what = if created { "imported" } else { "already have" };
    tracing::info!("{what} export `{}` from {}", rec.export.title, dir.display());
    Ok(())
}

/// Resolves on Ctrl-C, and on SIGTERM where there is one.
async fn stop_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
