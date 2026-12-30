//! Keeps the terminals of the agent sessions a person opens (specs/held-sessions.md).
//!
//! The holder (`serve`) is one small process that owns the PTYs, passes bytes and keeps the last
//! 1 MB of each. It understands nothing of what it holds. The window (`window::run`) is what the
//! shell runs for `claude`: it joins its terminal to the holder, byte for byte. fleetosd is in
//! neither, so its restart or crash is not noticed there.

pub mod client;
pub mod proto;
pub mod repeat;
mod run;
mod serve;
mod sys;
pub mod window;

pub use run::run;
pub use serve::{Options, serve};
