//! fleetosd: the per-machine daemon (DESIGN.md sections 3, 6 and 12) and the client that reaches it.
//!
//! Wire: JSON-RPC 2.0, one JSON object per line, over `$FLEETOS_HOME/fleetosd.sock`.
//! A connection that calls `register` holds that endpoint live until it closes.
//! Every other call names its caller with the `as` param.

mod agent_args;
pub mod agent_check;
mod agentos_logo;
pub mod agents;
mod changes;
pub mod client;
pub mod config;
pub mod cron;
pub mod lineage;
pub mod mailtext;
pub mod models;
pub mod pane;
pub mod pages;
pub mod paths;
pub mod push;
pub mod restart;
pub mod rpc;
pub mod server;
pub mod summary;
pub mod tools;

pub use client::{Client, Presence, ensure_running};
pub use config::Config;
pub use paths::Paths;
pub use rpc::RpcError;
pub use server::{Subject, check_config, is_unnamed, only_words, Page, PageHost, serve, serve_in, serve_with_page, subject};

/// The version of the program this daemon is part of, set as it starts: a server's page says which
/// computer has an older one (specs/web-console.md R-046).
pub static VERSION: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
