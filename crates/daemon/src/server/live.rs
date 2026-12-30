//! The parts of config.toml a running daemon rereads: `[limits]`, `[policy]` and
//! `[workers] close_idle_s`.
//!
//! Each spawn and each approval request asks for them, and the file is read again only when its
//! modification time or size changed. So a raised `max_workers_per_supervisor` or a new hold
//! rule applies at once, without a restart that would end the live workers.
//! `max_concurrent_wakes` is the one limit read only at start.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use fleetos_proto::{Limits, Permissions};

use super::policy::{self, Hold};
use crate::config::Config;

/// `[limits]` and `[policy]` as last read.
#[derive(Debug, Clone)]
pub(super) struct Live {
    pub limits: Limits,
    /// `[policy] default`.
    pub default: Option<Permissions>,
    pub allow_tools: Vec<String>,
    pub hold: Hold,
    /// `[workers] close_idle_s`.
    pub close_idle_s: u64,
    /// What is wrong with the config as read: shown by `fleetos status`, logged once.
    pub warnings: Vec<String>,
}

impl Live {
    /// From a config read without error. A hold rule that does not compile holds everything.
    pub fn from_config(cfg: &Config) -> Self {
        let (hold, warnings) = policy::compile_hold_or_all(&cfg.policy.hold);
        Live {
            limits: cfg.limits,
            default: cfg.policy.default,
            allow_tools: cfg.policy.allow_tools.clone(),
            hold,
            close_idle_s: cfg.workers.close_idle_s,
            warnings,
        }
    }
}

/// What tells a changed file: modification time and size. `None` when there is no file.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &std::path::Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub(super) struct LiveConfig {
    path: PathBuf,
    state: Mutex<(Stamp, Arc<Live>)>,
}

impl LiveConfig {
    /// `live` was read from `path` just now.
    pub fn new(path: PathBuf, live: Live) -> Self {
        for w in &live.warnings {
            eprintln!("fleetosd: config: {w}");
        }
        let at = stamp(&path);
        LiveConfig {
            path,
            state: Mutex::new((at, Arc::new(live))),
        }
    }

    /// The settings now, reading the file again if it changed. A file that no longer parses
    /// keeps the last good settings, with a warning that says so.
    pub fn get(&self) -> Arc<Live> {
        let now = stamp(&self.path);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.0 == now {
            return state.1.clone();
        }
        let live = match Config::load(&self.path) {
            Ok(cfg) => Live::from_config(&cfg),
            Err(e) => {
                let mut kept = (*state.1).clone();
                kept.warnings.retain(|w| !w.starts_with("config.toml does not parse"));
                kept.warnings.insert(
                    0,
                    format!("config.toml does not parse, so the last good [limits] and [policy] still apply: {e}"),
                );
                kept
            }
        };
        for w in &live.warnings {
            eprintln!("fleetosd: config: {w}");
        }
        *state = (now, Arc::new(live));
        state.1.clone()
    }

    /// Change the settings in place, for a test.
    #[cfg(test)]
    pub fn edit(&self, f: impl FnOnce(&mut Live)) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut live = (*state.1).clone();
        f(&mut live);
        state.1 = Arc::new(live);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_file_is_read_again_and_a_broken_one_keeps_the_last_good() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[limits]\nmax_workers_per_supervisor = 6\n").expect("write");
        let cfg = Config::load(&path).expect("load");
        let live = LiveConfig::new(path.clone(), Live::from_config(&cfg));
        assert_eq!(live.get().limits.max_workers_per_supervisor, 6);

        std::fs::write(&path, "[limits]\nmax_workers_per_supervisor = 10\n").expect("write");
        assert_eq!(live.get().limits.max_workers_per_supervisor, 10);

        std::fs::write(&path, "[limits\n").expect("write");
        let kept = live.get();
        assert_eq!(kept.limits.max_workers_per_supervisor, 10);
        assert!(kept.warnings[0].starts_with("config.toml does not parse"), "{:?}", kept.warnings);
    }

    #[test]
    fn a_hold_rule_that_does_not_compile_holds_everything() {
        let cfg: Config =
            toml::from_str("[policy]\nhold = [\"*merge_pull_request*\"]\n").expect("parse");
        let live = Live::from_config(&cfg);
        assert!(live.warnings[0].contains("cmd:*merge_pull_request*"), "{:?}", live.warnings);
        let why = policy::held("Read", r#"{"file_path":"/tmp/x"}"#, &live.hold).expect("held");
        assert!(why.contains("every request is held"), "{why}");
    }
}
