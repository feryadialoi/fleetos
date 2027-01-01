//! What a session is called and whether its agent works now (specs/web-console.md R-029).
//!
//! Claude Code keeps a file for each running session, `sessions/<pid>.json` in its config folder,
//! with the title it gave the session and its status. It is read when a session registers and on
//! each change of the folder, never by a timer. Other agents, and an older Claude Code, say it
//! through their hooks. Kept in memory: a session tells it again after a restart.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;

use super::{Daemon, RpcResult, store_err, to_value};

/// How long a session that ended is offered to go on here, and how many are read and offered.
const ENDED_FOR: time::Duration = time::Duration::days(3);
const ENDED_READ: u32 = 40;
const ENDED_SHOWN: usize = 12;

/// What is known of one session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct About {
    pub title: Option<String>,
    /// The agent's own id of the session it has open.
    pub session: Option<String>,
    /// `None` until something told it.
    pub working: Option<bool>,
    /// When the turn started, or the last one ended.
    pub since: Option<OffsetDateTime>,
}

/// `<config>/sessions`, the config folder being `CLAUDE_CONFIG_DIR` or `~/.claude`.
fn folder() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
        .map(|c| c.join("sessions"))
}

/// Whether a Claude Code that runs now has the session `id` open, started with FleetOS or not.
pub(super) fn claude_has_open(id: &str) -> bool {
    let files = folder().and_then(|d| std::fs::read_dir(d).ok());
    files.into_iter().flatten().flatten().any(|f| {
        let path = f.path();
        let Some(pid) = pid_of(&path) else { return false };
        let says = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        // A file may stay behind: its process, which has a group, says that it runs.
        says.is_some_and(|v| v["sessionId"] == json!(id)) && crate::lineage::chain_of(pid).is_some_and(|(_, group)| group.is_some())
    })
}

/// The process a file of that folder is about. The folder has other files too, which are private.
fn pid_of(path: &Path) -> Option<u32> {
    (path.extension()? == "json").then(|| path.file_stem()?.to_str()?.parse().ok())?
}

/// What a session file says. A name Claude Code made of the folder (`fleetos-aa`) is no title.
fn about(v: &Value) -> About {
    let at = |k: &str| {
        let ms = v[k].as_i64()?;
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
    };
    let title = v["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty() && v["nameSource"] != json!("derived"))
        .map(str::to_owned);
    let working = v["status"].as_str().map(|s| s == "busy");
    // A session that was only opened has done nothing yet.
    let since = match working {
        Some(true) => at("promptedAt").or_else(|| at("statusUpdatedAt")),
        _ => at("promptedAt").and_then(|p| Some(p.max(at("statusUpdatedAt")?))),
    };
    About { title, session: v["sessionId"].as_str().map(str::to_owned), working, since }
}

impl Daemon {
    /// Read the file of the session `name`, whose agent just registered, and follow the folder.
    pub(super) fn follow_session(self: &Arc<Self>, name: &str) {
        let Some(dir) = folder().filter(|d| d.is_dir()) else { return };
        let mut watch = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        if watch.is_none() {
            *watch = self.watch_sessions(&dir).map_err(|e| eprintln!("fleetosd: {}: {e}", dir.display())).ok();
        }
        drop(watch);
        let pid = self.nudges.agents().into_iter().find(|(_, names)| names.iter().any(|n| n == name));
        if let Some((pid, _)) = pid {
            self.read_session(&dir.join(format!("{pid}.json")));
        }
    }

    fn watch_sessions(self: &Arc<Self>, dir: &Path) -> notify::Result<notify::RecommendedWatcher> {
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let mut watcher = notify::recommended_watcher(move |got: notify::Result<notify::Event>| {
            let Ok(e) = got else { return };
            if !matches!(e.kind, EventKind::Access(_) | EventKind::Remove(_)) {
                for p in e.paths {
                    let _ = tx.send(p);
                }
            }
        })?;
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
        // Weak: a daemon that ends is not held by what it watches.
        let d = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(path) = rx.recv().await {
                let Some(d) = d.upgrade() else { return };
                d.read_session(&path);
            }
        });
        Ok(watcher)
    }

    fn read_session(self: &Arc<Self>, path: &Path) {
        let Some(pid) = pid_of(path) else { return };
        let Some(name) = self.nudges.agents().remove(&pid).and_then(|n| n.into_iter().next()) else { return };
        // Half written: its next event reads it whole.
        let Some(v) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return };
        self.session_told(&name, about(&v));
    }

    /// Keep what a session told, and say so when it is new.
    pub(super) fn session_told(self: &Arc<Self>, name: &str, got: About) {
        // One that was only opened has nothing to go on with.
        let (title, id, used) = (got.title.clone(), got.session.clone(), got.since.is_some());
        if self.nudges.told(name, got) {
            if let Some(id) = id.as_deref().filter(|_| used && !self.is_worker(name))
                && let Err(e) = self.store().own_session_used(name, id, title.as_deref(), OffsetDateTime::now_utc())
            {
                eprintln!("fleetosd: could not remember the session of {name}: {e}");
            }
            self.event(None, name, "session_changed", json!({}));
        }
    }

    /// The sessions of the person's own terminals that ended lately and can go on here
    /// (specs/conversation.md R-006), the latest first.
    pub(super) fn ended_sessions(&self, caller: &str) -> RpcResult {
        super::owner::human_only(caller)?;
        let since = OffsetDateTime::now_utc() - ENDED_FOR;
        let all = self.store().own_sessions(since, ENDED_READ).map_err(store_err)?;
        let mut out = Vec::new();
        for s in all {
            if out.len() < ENDED_SHOWN && Path::new(&s.cwd).is_dir() && self.open_with(&s.session)?.is_none() {
                out.push(s);
            }
        }
        to_value(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_file_says_title_and_turn() {
        // The shape of a real file of Claude Code 2.1.358.
        let mut v = json!({ "pid": 1, "name": "Alibaba migration", "nameSource": "auto", "status": "busy",
            "statusUpdatedAt": 2_000, "promptedAt": 1_000 });
        let at = |s| OffsetDateTime::from_unix_timestamp(s).ok();
        assert_eq!(about(&v), About { title: Some("Alibaba migration".into()), session: None, working: Some(true), since: at(1) });
        v["status"] = json!("idle");
        assert_eq!((about(&v).working, about(&v).since), (Some(false), at(2)));
        // Only opened, nothing asked: no title of its own and never used.
        let v = json!({ "name": "fleetos-aa", "nameSource": "derived", "status": "idle", "statusUpdatedAt": 2_000 });
        assert_eq!(about(&v), About { title: None, session: None, working: Some(false), since: None });
    }

    #[test]
    fn only_the_files_of_sessions_are_read() {
        assert_eq!(pid_of(Path::new("/x/22474.json")), Some(22474));
        assert_eq!(pid_of(Path::new("/x/22474.e2bc.key")), None);
        assert_eq!(pid_of(Path::new("/x/other.json")), None);
    }
}
