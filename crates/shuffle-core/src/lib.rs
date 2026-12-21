//! Core of Shuffle, an MCP server multiplexer. No MCP SDK dependency (ADR-0003).

pub mod affinity;
pub mod call;
pub mod catalog;
pub mod classify;
pub mod config;
pub mod dispatch;
pub mod effective;
pub mod health;
mod preset;
mod report;
pub mod route;
pub mod state;
