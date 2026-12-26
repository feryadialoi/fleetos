//! The night shift (specs/night-shift.md): a backlog in, one tested line of merged work out.
//!
//! This crate knows git, tests and the journal, and nothing of FleetOS's daemon: agents reach it
//! through the [`crew::Crew`] trait, so a test drives a whole night with scripts.

pub mod backlog;
pub mod check;
pub mod crew;
pub mod engine;
pub mod gates;
pub mod git;
pub mod jail;
pub mod journal;
pub mod line;
pub mod report;
pub mod suite;

mod model;

pub use model::*;

#[derive(Debug, thiserror::Error)]
pub enum NightError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("git {args}: {stderr}")]
    Git { args: String, stderr: String },
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, NightError>;

pub(crate) fn other(why: impl Into<String>) -> NightError {
    NightError::Other(why.into())
}
