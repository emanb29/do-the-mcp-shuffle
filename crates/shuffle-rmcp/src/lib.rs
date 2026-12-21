//! MCP wire adapter for Shuffle (ADR-0003): the only crate that depends on rmcp.
//!
//! - [`RmcpBackends`] implements the core's `Transport` and `ToolSource` over
//!   rmcp's streamable HTTP client (MCP `2026-07-28`, stateless).
//! - [`ShuffleServer`] serves one Backend Pool to Clients as an rmcp
//!   `ServerHandler`, over any byte stream ([`serve_stream`]) or streamable
//!   HTTP ([`http_router`]).

mod backend;
mod classify;
mod connection;
mod convert;
mod http;
mod server;

pub use backend::RmcpBackends;
pub use connection::ListChangedHook;
pub use http::http_router;
pub use server::{ServeError, ShuffleServer, serve_stream};
