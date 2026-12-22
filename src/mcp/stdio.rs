//! stdio transport: the server is a program on this computer, one JSON-RPC message per line.

use super::config::ServerConfig;
use super::rpc::{Mux, RpcError};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

pub(super) struct Stdio {
    stdin: Mutex<tokio::process::ChildStdin>,
    mux: Arc<Mux>,
    _child: Mutex<tokio::process::Child>,
}

impl Stdio {
    pub(super) async fn spawn(name: &str, cfg: &ServerConfig) -> Result<Arc<Self>> {
        let cmd = cfg.command.as_deref().ok_or_else(|| anyhow!("missing command"))?;
        let mut command = tokio::process::Command::new(cmd);
        if let Some(dir) = &cfg.workdir {
            std::fs::create_dir_all(dir).with_context(|| format!("creating MCP workspace {}", dir.display()))?;
            command.current_dir(dir);
        }
        let mut child = command
            .args(&cfg.args)
            .envs(&cfg.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning MCP server `{cmd}`"))?;
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let me = Arc::new(Self { stdin: Mutex::new(stdin), mux: Arc::new(Mux::default()), _child: Mutex::new(child) });
        let weak = Arc::downgrade(&me);
        let mux = me.mux.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
                if let Some(reply) = mux.dispatch(msg).await
                    && let Some(me) = weak.upgrade()
                {
                    let _ = me.write(&reply).await;
                }
            }
        });
        let label = name.to_string();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server = %label, "mcp stderr: {line}");
            }
        });
        Ok(me)
    }

    pub(super) async fn write(&self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&line).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub(super) async fn request(&self, msg: Value, timeout: Duration) -> Result<Value, RpcError> {
        let rx = self.mux.expect(&msg["id"]).await;
        if let Err(e) = self.write(&msg).await {
            self.mux.forget(&msg["id"]).await;
            return Err(e.into());
        }
        self.mux.answer(&msg["id"], rx, timeout).await
    }
}
