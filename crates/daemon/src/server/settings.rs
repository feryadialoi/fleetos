//! The settings of a computer the page changes (specs/web-console.md R-026 to R-028): what the
//! page calls each computer, the limits in `config.toml`, and closing idle workers.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fleetos_proto::{AgentKind};
use serde_json::{Value, json};
use tokio::time::Instant;
use toml_edit::{DocumentMut, Item, Table, value};

use super::control::{HUMAN, KillParams};
use super::{Daemon, RpcResult, store_err};
use crate::config::Config;
use crate::rpc::RpcError;

/// Longest name of a computer, in characters.
const NAME_MAX: usize = 40;
/// Most agents one may allow at once from the page.
const AGENTS_MAX: u64 = 100;
/// Longest wait before an idle worker is closed: 30 days.
const IDLE_MAX_S: u64 = 30 * 24 * 60 * 60;
/// How many of the latest tasks are searched for work the person has not looked at.
const TASKS_SEARCHED: u32 = 1000;
const HANDLED_SEARCHED: u32 = 5000;

/// One key of `config.toml` and its new value.
type Change = (&'static str, &'static str, toml_edit::Value);

/// What `p` asks to change, checked.
fn changes(p: &Value) -> Result<Vec<Change>, RpcError> {
    let number = |key: &str, least: u64, most: u64| match &p[key] {
        Value::Null => Ok(None),
        v => v.as_u64().filter(|n| (least..=most).contains(n)).map(Some).ok_or_else(|| {
            RpcError::invalid_params(format!("give a whole number from {least} to {most}"))
        }),
    };
    let int = |n: u64| toml_edit::Value::from(i64::try_from(n).unwrap_or(i64::MAX));
    let mut out: Vec<Change> = Vec::new();
    if let Some(n) = number("agents", 1, AGENTS_MAX)? {
        out.push(("limits", "max_workers", int(n)));
    }
    if let Some(n) = number("per_lead", 1, AGENTS_MAX)? {
        out.push(("limits", "max_workers_per_supervisor", int(n)));
    }
    if let Some(n) = number("close_idle_s", 0, IDLE_MAX_S)? {
        out.push(("workers", "close_idle_s", int(n)));
    }
    if !p["may"].is_null() {
        // "bypass" is only ever an explicit choice of one spawn (DESIGN.md 9.7).
        let may = p["may"].as_str().filter(|m| ["ask", "worktree", "auto"].contains(m));
        let may = may.ok_or_else(|| RpcError::invalid_params("may: use ask, worktree or auto"))?;
        out.push(("policy", "default", may.into()));
    }
    if out.is_empty() {
        return Err(RpcError::invalid_params("nothing to change"));
    }
    Ok(out)
}

/// Put `changes` into the config text; everything else in it stays as it was.
fn edited(text: &str, changes: Vec<Change>) -> Result<String, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("config.toml does not parse: {e}"))?;
    for (section, key, new) in changes {
        let table = doc.entry(section).or_insert(Item::Table(Table::new()));
        let table = table.as_table_like_mut().ok_or_else(|| format!("[{section}] is not a table"))?;
        match table.get_mut(key).and_then(Item::as_value_mut) {
            // The comment after the old value belongs to the line, not to the value.
            Some(old) => {
                let decor = old.decor().clone();
                *old = new;
                *old.decor_mut() = decor;
            }
            None => {
                table.insert(key, value(new));
            }
        }
    }
    let out = doc.to_string();
    toml::from_str::<Config>(&out).map_err(|e| format!("config.toml is not valid: {e}"))?;
    Ok(out)
}

fn write_config(path: &Path, changes: Vec<Change>) -> Result<(), String> {
    // A linked config stays a link: what it points to is changed.
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let (text, mode) = match std::fs::read_to_string(&real) {
        Ok(t) => (t, std::fs::metadata(&real).ok().map(|m| m.permissions())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
        Err(e) => return Err(format!("could not read config.toml: {e}")),
    };
    let out = edited(&text, changes)?;
    let failed = |e: std::io::Error| format!("could not write config.toml: {e}");
    let tmp = real.with_extension("toml.new");
    // It can hold a secret: never readable by more than the old one was.
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(failed)?;
        f.write_all(out.as_bytes()).map_err(failed)?;
    }
    if let Some(mode) = mode {
        std::fs::set_permissions(&tmp, mode).map_err(failed)?;
    }
    std::fs::rename(&tmp, &real).map_err(failed)
}

impl Daemon {
    pub(super) fn settings(self: &Arc<Self>, p: &Value) -> RpcResult {
        if p["as"] != json!(HUMAN) {
            return Err(RpcError::app("human_only", "only the human changes settings"));
        }
        match p["op"].as_str() {
            Some("get") => Ok(self.settings_now()),
            Some("set") => {
                let changes = changes(p)?;
                let what: Vec<&str> = changes.iter().map(|(_, key, _)| *key).collect();
                let what = what.join(", ");
                write_config(&self.home.join("config.toml"), changes)
                    .map_err(|e| RpcError::app("config", e))?;
                self.event(None, HUMAN, "settings_changed", json!({ "what": what }));
                Ok(self.settings_now())
            }
            // What this daemon's page calls each computer: '' is this one.
            Some("computers") => {
                let all = self.store().computers().map_err(store_err)?;
                Ok(json!(all
                    .into_iter()
                    .map(|(label, name, agent)| json!({ "label": label, "name": name,
                        "agent": agent.and_then(|a| serde_json::from_str::<Value>(&a).ok()) }))
                    .collect::<Vec<_>>()))
            }
            Some("computer") => self.set_computer(p),
            Some("agents") => Ok(self.agents_here()),
            Some("agent") => self.turn_agent(p),
            _ => Err(RpcError::invalid_params("op: use get, set, computers, computer, agents, agent or try_agent")),
        }
    }

    fn settings_now(&self) -> Value {
        let live = self.live.get();
        json!({
            "agents": live.limits.max_workers, "per_lead": live.limits.max_workers_per_supervisor,
            "may": live.default.unwrap_or_default(), "close_idle_s": live.close_idle_s,
        })
    }

    /// Set `name` or `agent` of the computer `label`, or both.
    fn set_computer(self: &Arc<Self>, p: &Value) -> RpcResult {
        let label = p["label"].as_str().unwrap_or("");
        if !label.is_empty() && self.store().host(label).map_err(store_err)?.is_none() {
            return Err(RpcError::app("unknown_host", format!("no computer {label}")));
        }
        if let Some(name) = p["name"].as_str() {
            let name = name.trim();
            if name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
                return Err(RpcError::invalid_params(format!("use at most {NAME_MAX} letters")));
            }
            self.store().set_computer_name(label, Some(name).filter(|n| !n.is_empty())).map_err(store_err)?;
        }
        if let Some(agent) = p["agent"].as_object() {
            let known = agent.get("kind").and_then(Value::as_str).is_some_and(|k| k.parse::<AgentKind>().is_ok());
            if !known {
                return Err(RpcError::invalid_params("no such agent"));
            }
            let kept: serde_json::Map<String, Value> = agent
                .iter()
                .filter(|(k, v)| ["kind", "tier", "model", "effort"].contains(&k.as_str()) && v.is_string())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            self.store().set_computer_agent(label, &Value::Object(kept).to_string()).map_err(store_err)?;
        }
        self.event(None, HUMAN, "settings_changed", json!({ "what": "computer" }));
        Ok(json!({ "ok": true }))
    }

    /// Close workers that had nothing to do for `[workers] close_idle_s` (R-028). It sleeps until
    /// the next one is due, and looks again at each event.
    pub(super) fn start_closing_idle(self: &Arc<Self>) {
        let d = self.clone();
        tokio::spawn(async move {
            let mut since: HashMap<String, Instant> = HashMap::new();
            loop {
                let changed = d.notify.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let keep = Duration::from_secs(d.live.get().close_idle_s);
                let next = d.close_idle(&mut since, keep);
                let due = async {
                    match next {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = changed => {}
                    () = due => {}
                }
            }
        });
    }

    /// Close those idle for `keep`; when the next one is due.
    fn close_idle(self: &Arc<Self>, since: &mut HashMap<String, Instant>, keep: Duration) -> Option<Instant> {
        let idle = self.closable();
        since.retain(|name, _| idle.contains(name));
        let now = Instant::now();
        for name in idle {
            since.entry(name).or_insert(now);
        }
        if keep.is_zero() {
            return None;
        }
        let mut next = None;
        for (name, from) in since.iter() {
            let due = *from + keep;
            if due > now {
                next = Some(next.map_or(due, |n: Instant| n.min(due)));
            } else if !self.unseen_work(name) && !self.watched(name) {
                eprintln!("fleetosd: {name} had nothing to do for {} s: closing it", keep.as_secs());
                let _ = self.kill_worker(KillParams::by_human(name));
            }
        }
        next
    }

    /// Whether the person gave `worker` work that ended and that they have not dealt with.
    fn unseen_work(&self, worker: &str) -> bool {
        let store = self.store();
        let (Ok(tasks), Ok(handled)) = (store.tasks(TASKS_SEARCHED), store.handled(HANDLED_SEARCHED)) else {
            // Not known: keep it.
            return true;
        };
        tasks.iter().any(|t| {
            t.worker == worker && t.supervisor == HUMAN && matches!(t.state.as_str(), "done" | "failed")
                && !handled.contains(&format!("task:{}", t.id))
        })
    }

    /// Whether somebody has its terminal open, apart from the pane it was given in Rex.
    fn watched(&self, worker: &str) -> bool {
        let panes = self.rex_panes.lock().unwrap_or_else(|e| e.into_inner()).get(worker).map_or(0, Vec::len);
        self.terminal_of(worker).is_ok_and(|t| t.viewers() > panes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: web-console.AC-027
    #[test]
    fn only_the_asked_keys_change() {
        let text = "# mine\n[limits]\nmax_workers = 10 # enough\n\n[tiers.pi]\nfast = { model = \"m\" }\n";
        let got = edited(text, changes(&json!({ "agents": 4, "may": "worktree" })).expect("valid")).expect("edited");
        assert_eq!(got, "# mine\n[limits]\nmax_workers = 4 # enough\n\n[tiers.pi]\nfast = { model = \"m\" }\n\n[policy]\ndefault = \"worktree\"\n");
        let got = edited("", changes(&json!({ "close_idle_s": 60 })).expect("valid")).expect("edited");
        assert_eq!(got, "[workers]\nclose_idle_s = 60\n");
    }

    // spec: web-console.AC-028
    #[test]
    fn what_is_not_allowed_is_refused() {
        for p in [json!({ "may": "bypass" }), json!({ "agents": 0 }), json!({ "agents": "many" }), json!({ "per_lead": 101 }), json!({})] {
            assert!(changes(&p).is_err(), "{p}");
        }
        assert!(edited("[limits\n", changes(&json!({ "agents": 4 })).expect("valid")).is_err());
    }
}
