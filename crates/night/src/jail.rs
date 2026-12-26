//! Keeps a worker inside its clone and away from the checker (specs/night-shift.md R-003, R-004).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What a jailed process may do with files. Reading is allowed everywhere but `hide`; writing
/// nowhere but `write`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jail {
    pub write: Vec<PathBuf>,
    /// Below a `write` path, but read-only all the same: `~/.claude/settings.json`.
    pub keep: Vec<PathBuf>,
    /// Not even readable.
    pub hide: Vec<PathBuf>,
}
