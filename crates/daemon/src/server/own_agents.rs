//! The agents of this computer for the page and for a joined computer (specs/own-agents.md): what
//! is there, turning on what FleetOS found, and following the person's files. An id is all another
//! computer or a browser can give: the command is always the one in the file here (R-011).

use std::path::Path;
use std::sync::{Arc, PoisonError};

use fleetos_proto::AgentKind;
use fleetos_proto::agent;
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::control::HUMAN;
use super::{Daemon, RpcResult};
use crate::agentos_logo;
use crate::agents::{self, Problem};
use crate::rpc::RpcError;

#[derive(Default)]
pub(super) struct Own {
    problems: Vec<Problem>,
    /// Held so that it goes on.
    watcher: Option<notify::RecommendedWatcher>,
    /// The same for the configuration of AgentOS.
    colors: Option<notify::RecommendedWatcher>,
}

impl Daemon {
    /// Follow the folder of the person's agents, so a saved file is known at once.
    pub(super) fn follow_agents(self: &Arc<Self>) {
        let dir = agents::folder(&self.home);
        let watcher = std::fs::create_dir_all(&dir).map_err(notify::Error::io).and_then(|()| self.watch_agents(&dir));
        let watcher = watcher.map_err(|e| eprintln!("fleetosd: {}: {e}", dir.display())).ok();
        self.own().watcher = watcher;
        // After the watch began, so nothing saved in between is missed.
        self.read_agents();
        let colors = self.watch_color().map_err(|e| eprintln!("fleetosd: the color of AgentOS: {e}")).ok().flatten();
        self.own().colors = colors;
    }

    fn own(&self) -> std::sync::MutexGuard<'_, Own> {
        self.own_agents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch_agents(self: &Arc<Self>, dir: &Path) -> notify::Result<notify::RecommendedWatcher> {
        self.watch_folder(dir, RecursiveMode::Recursive, |_| true, |d| {
            d.read_agents();
            d.event(None, HUMAN, "agents_changed", json!({}));
        })
    }

    /// Follow the color a person chooses in AgentOS, which its logo has on the page. Without a folder
    /// for its configuration there is nothing to follow; the color is then read when a page opens.
    fn watch_color(self: &Arc<Self>) -> notify::Result<Option<notify::RecommendedWatcher>> {
        let Some(file) = agentos_logo::config() else { return Ok(None) };
        let (Some(dir), Some(name)) = (file.parent().filter(|d| d.is_dir()), file.file_name()) else { return Ok(None) };
        let (name, file) = (name.to_owned(), file.clone());
        let mut last = agentos_logo::color(&file).ok().flatten();
        // AgentOS keeps its database in that folder too, which changes all the time.
        let of_it = move |e: &notify::Event| e.need_rescan() || e.paths.iter().any(|p| p.file_name() == Some(&name));
        let watcher = self.watch_folder(dir, RecursiveMode::NonRecursive, of_it, move |d| {
            // What cannot be read now is being written: another event follows.
            let Ok(now) = agentos_logo::color(&file) else { return };
            if now != last {
                last = now;
                d.event(None, HUMAN, "agents_changed", json!({}));
            }
        })?;
        Ok(Some(watcher))
    }

    /// Call `then` after changes in `dir` that are `wanted`, once for those that come together.
    fn watch_folder(
        self: &Arc<Self>,
        dir: &Path,
        mode: RecursiveMode,
        wanted: impl Fn(&notify::Event) -> bool + Send + 'static,
        mut then: impl FnMut(&Arc<Daemon>) + Send + 'static,
    ) -> notify::Result<notify::RecommendedWatcher> {
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        let mut watcher = notify::recommended_watcher(move |got: notify::Result<notify::Event>| {
            if got.is_ok_and(|e| !matches!(e.kind, EventKind::Access(_)) && wanted(&e)) {
                let _ = tx.send(());
            }
        })?;
        watcher.watch(dir, mode)?;
        // Weak: a daemon that ends is not held by what it watches.
        let d = Arc::downgrade(self);
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                // One save is several events.
                while rx.try_recv().is_ok() {}
                let Some(d) = d.upgrade() else { return };
                then(&d);
            }
        });
        Ok(watcher)
    }

    fn read_agents(&self) {
        let problems = agents::load(&self.home);
        let mut own = self.own();
        for p in problems.iter().filter(|p| !own.problems.contains(p)) {
            eprintln!("fleetosd: {}: {}", p.file, p.why);
        }
        own.problems = problems;
    }

    /// Every agent here, those found and still off, and the files that cannot be used.
    pub(super) fn agents_here(&self) -> Value {
        let mut agents = agents::list();
        for a in &mut agents {
            // A program named in config.toml is the one that runs.
            let Ok(kind) = a.id.parse::<AgentKind>() else { continue };
            if let Some(program) = self.cfg.programs.get(&kind) {
                a.found = agents::find(program).is_some();
            }
            a.plain = !a.built_in && agents::is_plain(&self.home, &a.id);
            a.picture = agents::picture(&self.home, &a.id, kind.agent());
        }
        json!({ "agents": agents, "problems": self.own().problems })
    }

    /// Turn on the agent `id` that FleetOS knows, or turn it off again.
    pub(super) fn turn_agent(self: &Arc<Self>, p: &Value) -> RpcResult {
        let id = p["id"].as_str().unwrap_or_default();
        let done = match p["on"].as_bool() {
            Some(true) => agents::turn_on(&self.home, id),
            Some(false) if self.in_use(id) => Err(format!("an agent of {id} is running; end it first")),
            Some(false) if !agents::is_plain(&self.home, id) => {
                Err(format!("{} has lines of yours; on that computer, `fleetos agent remove {id}` takes it away", agents::file_of(&self.home, id).display()))
            }
            Some(false) => agents::remove(&self.home, id),
            None => return Err(RpcError::invalid_params("on: use true or false")),
        };
        done.map_err(|e| RpcError::app("agent", e))?;
        self.read_agents();
        self.event(None, HUMAN, "agents_changed", json!({}));
        Ok(self.agents_here())
    }

    fn in_use(&self, id: &str) -> bool {
        self.workers().values().any(|w| w.kind().as_str() == id)
    }

    /// Whether the agent `id`, on or only found, can open a session now. Uses no model.
    pub(super) async fn try_agent(&self, p: &Value) -> RpcResult {
        if p["as"] != json!(HUMAN) {
            return Err(RpcError::app("human_only", "only the human tries an agent"));
        }
        let id = p["id"].as_str().unwrap_or_default();
        let (agent, program) = match id.parse::<AgentKind>() {
            Ok(kind) => (kind.agent(), self.cfg.program(kind)),
            Err(_) => {
                let known = agent::more().into_iter().find(|(m, _)| *m == id);
                let (_, agent) = known.ok_or_else(|| RpcError::invalid_params("no such agent"))?;
                (agent, agent.worker_program().to_owned())
            }
        };
        if agent.driver != agent::Driver::Acp {
            return Ok(json!({ "ok": true }));
        }
        let got = agents::try_out(id, agent, &program).await.map_err(|e| RpcError::app("not_ready", e))?;
        Ok(json!({ "ok": true, "model": got.model, "models": got.models.len() }))
    }
}
