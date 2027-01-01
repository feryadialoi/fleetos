//! Who is calling on the unix socket, from the calling process rather than from what it says
//! (DESIGN.md section 16.24).
//!
//! The `fleetos` CLI names its caller from `FLEETOS_WORKER`, which any process can set or
//! unset. So fleetosd reads the peer's pid from the socket and walks its ancestry:
//!
//! - A process under a worker's process (or in its process group) is that worker, whatever
//!   it claims. So is a process fleetosd runs on a worker's behalf: a task's check, the git
//!   hooks of a worktree it asked for.
//! - Else, a process under an agent session with a registered `fleetos mcp` is that session.
//!   It may claim another endpoint registered under the same agent, never `human`.
//! - Anything else is the person's own: a terminal, a script. Its claim stands.
//!
//! A worker may also not register an endpoint under another name, join a terminal it is not
//! above, or pair hosts. An agent session may register any name but `human`, so it could still
//! take a worker's name for a new endpoint: it is attended, and the limit is on workers.
//!
//! The walk stops at fleetosd itself, whose own ancestors (the session that started it) say
//! nothing about its children. All of this runs as one user, so it stops a worker or agent
//! acting as someone else by accident or by a plain env var. It is no sandbox against code
//! that leaves its process tree on purpose (a double fork with `setsid`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::lineage;
use crate::rpc::{Request, RpcError};

use super::Daemon;
use super::control::HUMAN;

/// Who a connection's process is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Caller {
    /// Inside this worker.
    Worker(String),
    /// Inside the agent session these endpoints registered under (nearest agent first).
    Agent(Vec<String>),
    /// Not inside a worker or an agent session: its claim stands.
    Free,
}

impl Caller {
    /// Whether this is the person's own terminal: the only viewer whose keys make a typed
    /// turn (specs/typed-prompt.md R-001). A worker or an agent session above a worker may
    /// join its terminal, and is still no one who types a prompt.
    pub(super) fn is_person(&self) -> bool {
        matches!(self, Caller::Free)
    }

    /// The name a request claiming `claim` acts as, or why it may not.
    pub(super) fn resolve(&self, claim: &str) -> Result<String, String> {
        match self {
            Caller::Free => Ok(claim.to_owned()),
            Caller::Worker(w) if claim == w || claim == HUMAN => Ok(w.clone()),
            Caller::Worker(w) => Err(format!(
                "this process runs inside worker {w}, so it acts as {w}, not as {claim}"
            )),
            Caller::Agent(names) if names.iter().any(|n| n == claim) => Ok(claim.to_owned()),
            // A plain `fleetos` in an agent's shell claims `human`: it is the agent.
            Caller::Agent(names) if claim == HUMAN => Ok(names[0].clone()),
            Caller::Agent(names) => Err(format!(
                "this process runs inside the agent session {}, so it acts as that session, not \
                 as {claim}",
                names[0]
            )),
        }
    }

}

/// Processes fleetosd runs on a worker's behalf, by pid, while they run.
#[derive(Default, Clone)]
pub(super) struct Delegated(Arc<Mutex<HashMap<u32, String>>>);

impl Delegated {
    /// `pid` acts as `worker` until the returned guard is dropped.
    pub(super) fn hold(&self, pid: Option<u32>, worker: &str) -> DelegatedGuard {
        if let Some(pid) = pid {
            self.lock().insert(pid, worker.to_owned());
        }
        DelegatedGuard(self.clone(), pid)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, String>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(super) struct DelegatedGuard(Delegated, Option<u32>);

impl Drop for DelegatedGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.1 {
            self.0.lock().remove(&pid);
        }
    }
}

/// Who the process `chain` (itself, then its ancestors, nearest first) in group `pgid` is.
/// `workers` and `delegated` map a pid to a worker; `agents` an agent's pid to its endpoints.
pub(super) fn classify(
    chain: &[u32],
    pgid: Option<u32>,
    daemon: u32,
    workers: &HashMap<u32, String>,
    agents: &HashMap<u32, Vec<String>>,
) -> Caller {
    // A process left in a worker's group after its parent exited is still that worker's.
    if let Some(w) = pgid.and_then(|g| workers.get(&g)) {
        return Caller::Worker(w.clone());
    }
    let mut agent = None;
    for pid in chain {
        if *pid == daemon {
            break;
        }
        if let Some(w) = workers.get(pid) {
            return Caller::Worker(w.clone());
        }
        if agent.is_none()
            && let Some(names) = agents.get(pid)
        {
            agent = Some(names.clone());
        }
    }
    agent.map_or(Caller::Free, Caller::Agent)
}

fn refused(why: String) -> RpcError {
    RpcError::app("not_this_caller", why)
}

impl Daemon {
    /// Check `req` against who its process is (`cache`, worked out once per connection, and
    /// only for a request that needs it): its `as` becomes the name it acts as, and what only
    /// the person may do is refused to a worker or an agent.
    pub(super) fn check_identity(
        &self,
        cache: &mut Option<Caller>,
        peer: Option<u32>,
        req: &mut Request,
    ) -> Result<(), RpcError> {
        let method = req.method.as_str();
        let claims = req.params.get("as").is_some_and(Value::is_string);
        if !claims && !matches!(method, "pair" | "unpair" | "leave" | "register" | "attach" | "browser") {
            return Ok(());
        }
        let who = cache.get_or_insert_with(|| self.caller_of(peer)).clone();
        let shown = |who: &Caller| match who {
            Caller::Worker(w) => format!("worker {w}"),
            Caller::Agent(names) => format!("the agent session {}", names[0]),
            Caller::Free => HUMAN.to_owned(),
        };
        match method {
            // A paired host can be given control here: never a worker's choice.
            "pair" | "unpair" | "leave" if matches!(who, Caller::Worker(_)) => {
                return Err(refused(format!(
                    "a worker cannot pair or unpair hosts; this process runs inside {}",
                    shown(&who)
                )));
            }
            // Only the person looks at a browser and points in it (specs/browser.md R-006): no
            // worker and no agent session opens one, whoever it claims to be.
            "browser" if !matches!(who, Caller::Free) => {
                return Err(refused(format!("only the person uses the browser; this process runs inside {}", shown(&who))));
            }
            "register" => {
                // An ancestry that does not start with the registering process is not its own.
                if let Some(pid) = peer
                    && let Some(sent) = req.params.get("pids").and_then(Value::as_array)
                    && !sent.is_empty()
                    && sent[0].as_u64() != Some(u64::from(pid))
                    && let Some((chain, _)) = lineage::chain_of(pid)
                {
                    req.params["pids"] = json!(chain);
                }
                if let Some(name) = req.params.get("name").and_then(Value::as_str) {
                    let taken = match &who {
                        _ if name == HUMAN => true,
                        Caller::Worker(w) => name != w,
                        // An agent session is attended by the person: any name but `human`.
                        Caller::Agent(_) | Caller::Free => false,
                    };
                    if taken {
                        return Err(refused(format!(
                            "{} may not register as {name}",
                            shown(&who)
                        )));
                    }
                }
            }
            "attach" => {
                let worker = req.params.get("worker").and_then(Value::as_str).unwrap_or("");
                // On a computer that joined this one, only its owner acts.
                let there = req.params.get("host").is_some_and(|h| !h.is_null());
                let held = self.held_named(worker).is_some();
                let allowed = match &who {
                    // A program in a held session that never said it is an agent may be one.
                    Caller::Free => !(held || there) || !self.under_held(peer),
                    // Only the person joins what they opened themselves.
                    _ if held => false,
                    _ if there => false,
                    Caller::Worker(w) => self.is_above(w, worker),
                    Caller::Agent(names) => names.iter().any(|n| self.is_above(n, worker)),
                };
                if !allowed && (held || matches!(who, Caller::Free)) {
                    return Err(refused(format!("only the person joins {worker}, from a terminal of their own")));
                }
                if !allowed {
                    return Err(refused(format!(
                        "{} is not above {worker}, so it may not join its terminal",
                        shown(&who)
                    )));
                }
            }
            _ => {}
        }
        if let Some(claim) = req.params.get("as").and_then(Value::as_str) {
            let name = who.resolve(claim).map_err(refused)?;
            req.params["as"] = json!(name);
        }
        Ok(())
    }

    /// Who the process `peer` is. Free when its pid or the process table cannot be read.
    pub(super) fn caller_of(&self, peer: Option<u32>) -> Caller {
        let Some((chain, pgid)) = peer.and_then(lineage::chain_of) else {
            if peer.is_some() {
                eprintln!("fleetosd: cannot read the process table; a caller's claim stands");
            }
            return Caller::Free;
        };
        let mut workers: HashMap<u32, String> = self
            .workers()
            .iter()
            .filter_map(|(name, w)| Some((w.pid?, name.clone())))
            .collect();
        workers.extend(self.delegated.lock().iter().map(|(p, w)| (*p, w.clone())));
        let agents = self.nudges.agents();
        classify(&chain, pgid, std::process::id(), &workers, &agents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map<T: Clone>(pairs: &[(u32, T)]) -> HashMap<u32, T> {
        pairs.iter().cloned().collect()
    }

    // spec: typed-prompt.AC-002
    #[test]
    fn only_the_persons_own_terminal_is_a_person_at_the_pane() {
        let daemon = 10;
        let workers = map(&[(20, "pi.repo.w1".to_owned())]);
        let agents = map(&[(30, vec!["claude.home.1".to_owned()])]);
        let who = |chain: &[u32], pgid| classify(chain, Some(pgid), daemon, &workers, &agents);
        // A worker's shell and an agent session's shell may join a terminal they are above.
        assert!(!who(&[40, 21, 20, 10, 5], 40).is_person());
        assert!(!who(&[50, 31, 30, 5], 50).is_person());
        // The person's own terminal.
        assert!(who(&[70, 5], 70).is_person());
    }

    #[test]
    fn a_process_is_the_worker_or_agent_it_runs_under() {
        let daemon = 10;
        let workers = map(&[(20, "pi.repo.w1".to_owned())]);
        let agents = map(&[(30, vec!["claude.home.1".to_owned()]), (21, vec!["pi.repo.w1".to_owned()])]);
        // A shell of the worker, even with an agent of its own between.
        assert_eq!(
            classify(&[40, 21, 20, 10, 5], Some(40), daemon, &workers, &agents),
            Caller::Worker("pi.repo.w1".into())
        );
        // Out of the tree but still in the worker's group.
        assert_eq!(
            classify(&[41], Some(20), daemon, &workers, &agents),
            Caller::Worker("pi.repo.w1".into())
        );
        // The agent session's shell.
        assert_eq!(
            classify(&[50, 31, 30, 5], Some(50), daemon, &workers, &agents),
            Caller::Agent(vec!["claude.home.1".into()])
        );
        // fleetosd's own children say nothing of who started fleetosd.
        assert_eq!(
            classify(&[60, 10, 30, 5], Some(60), daemon, &workers, &agents),
            Caller::Free
        );
        // The person's terminal.
        assert_eq!(classify(&[70, 5], Some(70), daemon, &workers, &agents), Caller::Free);
    }

    #[test]
    fn a_claim_stands_only_where_the_process_allows_it() {
        let w = Caller::Worker("pi.repo.w1".into());
        assert_eq!(w.resolve("human").as_deref(), Ok("pi.repo.w1"));
        assert_eq!(w.resolve("pi.repo.w1").as_deref(), Ok("pi.repo.w1"));
        assert!(w.resolve("claude.home.1").is_err());
        let a = Caller::Agent(vec!["claude.home.1".into(), "codex.home.1".into()]);
        assert_eq!(a.resolve("human").as_deref(), Ok("claude.home.1"));
        assert_eq!(a.resolve("codex.home.1").as_deref(), Ok("codex.home.1"));
        assert!(a.resolve("pi.repo.w1").is_err());
        assert_eq!(Caller::Free.resolve("pi.repo.w1").as_deref(), Ok("pi.repo.w1"));
    }
}
