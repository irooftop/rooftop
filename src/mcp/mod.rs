//! Tools-only Model Context Protocol client.
//!
//! Supported revisions:
//! * `2026-07-28` ("modern"): stateless, no `initialize`, and every request carries
//!   `_meta` (`io.modelcontextprotocol/protocolVersion`, `clientInfo`,
//!   `clientCapabilities`) and, on HTTP, `MCP-Protocol-Version`, `Mcp-Method`,
//!   `Mcp-Name` and `Mcp-Param-*` (`x-mcp-header`) headers. Era detection via
//!   `server/discover` with `UnsupportedProtocolVersionError` (-32022) handling.
//! * `2025-11-25`, `2025-06-18`, `2025-03-26` ("legacy" Streamable HTTP):
//!   `initialize` handshake, `Mcp-Session-Id`, `MCP-Protocol-Version`,
//!   JSON or SSE responses, re-initialize on 404.
//! * `2024-11-05`: deprecated HTTP+SSE transport (GET stream + `endpoint` event).
//! * stdio transport for all of the above (newline-delimited JSON-RPC).
//!
//! [`McpManager`] keeps the configured servers connected, [`McpClient`] speaks the protocol
//! with one of them over a transport (`http`, `stdio`).

mod client;
mod config;
mod http;
mod manager;
mod rpc;
mod sse;
mod stdio;

pub use client::{McpClient, McpTool, result_to_text};
pub use config::{McpConfig, ServerConfig};
pub use manager::{McpManager, MediaTools, ServerStatus};
