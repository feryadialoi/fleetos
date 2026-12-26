//! The agents of a night: FleetOS workers, or seats that anyone may take.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use fleetos_daemon::Client;
use fleetos_daemon::client::ClientError;
use fleetos_night::crew::{Crew, Outcome, Stop, Turn, TurnEnd};
use fleetos_night::engine::Jails;
use fleetos_night::jail::{Jail, Seat};
use fleetos_night::{NightError, Places, Plan, Role, Settings, Usage};
use serde_json::{Value, json};
use time::OffsetDateTime;

pub struct AgentJails {
    pub places: Places,
    /// `$FLEETOS_HOME`.
    pub home: PathBuf,
    /// The user's home directory.
    pub user: PathBuf,
    pub set: Settings,
}

impl AgentJails {
    fn seat<'a>(&'a self, kind: &'a str, dir: &'a Path) -> Seat<'a> {
        Seat { kind, dir, night: &self.places, home: &self.home, user: &self.user }
    }
}

impl Jails for AgentJails {
    fn worker(&self, dir: &Path) -> Result<Jail, NightError> {
        let mut jail = Jail::for_worker(&self.seat(&self.set.worker_kind, dir), &self.set.checker_kind, self.set.checkers)?;
        jail.hide.push(self.places.vault());
        Ok(jail)
    }
    fn checker(&self, dir: &Path) -> Result<Jail, NightError> {
        let mut jail = Jail::for_checker(&self.seat(&self.set.checker_kind, dir), &self.places.vault().join("slots"))?;
        jail.keep.push(self.places.vault().join("bin"));
        Ok(jail)
    }
}

/// How long a turn waits for fleetosd to come back, or for room in the night, before its agent
/// counts as broken.
const GONE: Duration = Duration::from_secs(300);
/// How long to wait for a stopped agent's process to end.
const ENDING: Duration = Duration::from_secs(30);
/// Times one turn is begun again because fleetosd or its agent went away under it.
const LOST: u32 = 10;

/// Agents that are workers of fleetosd.
pub struct Fleet {
    client: Client,
    rt: tokio::runtime::Handle,
    plan: Plan,
    zone: time::UtcOffset,
    /// Seats with a turn under way. The idle agent of any other may have to make room.
    at_work: Mutex<BTreeSet<String>>,
}

/// A live worker of this night, as fleetosd lists it.
struct Agent {
    name: String,
    seat: String,
    role: Role,
    cwd: PathBuf,
    /// It has no task and will take one.
    free: bool,
    /// Told to end, and not gone yet.
    ending: bool,
}

impl Fleet {
    pub fn new(client: Client, rt: tokio::runtime::Handle, plan: Plan, zone: time::UtcOffset) -> Fleet {
        Fleet { client, rt, plan, zone, at_work: Mutex::default() }
    }

    fn once(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        self.rt.block_on(self.client.call(method, params))
    }

    /// Call fleetosd, waiting for it while it restarts. For what may be asked twice.
    fn call(&self, method: &str, params: Value, stop: &Stop) -> Result<Value, String> {
        let from = Instant::now();
        loop {
            match self.once(method, params.clone()) {
                Ok(v) => return Ok(v),
                Err(ClientError::Rpc(e)) => return Err(e.to_string()),
                Err(e) if stop.is_set() || from.elapsed() > GONE => return Err(e.to_string()),
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    /// The night's live agents. fleetosd knows them also when another engine started them.
    fn agents(&self, status: &Value) -> Vec<Agent> {
        let prefix = format!("night-{}-", self.plan.id);
        let read = |w: &Value| {
            let name = w["name"].as_str()?;
            // A name still taken gets a number behind it: `claude.night-<id>-w1-2`.
            let seat = name.split_once('.')?.1.strip_prefix(&prefix)?.split('-').next()?;
            let state = w["state"].as_str()?;
            if w["night"]["id"].as_str() != Some(&self.plan.id) || state == "exited" {
                return None;
            }
            let ending = w["killed"] == json!(true);
            Some(Agent {
                name: name.to_owned(),
                seat: seat.to_owned(),
                role: serde_json::from_value(w["night"]["role"].clone()).ok()?,
                cwd: w["cwd"].as_str()?.into(),
                free: !ending && matches!(state, "idle" | "starting") && w["current_task"].is_null() && w["queued"] == json!(0),
                ending,
            })
        };
        status.as_array().into_iter().flatten().filter_map(read).collect()
    }

    fn dismiss(&self, a: &Agent) {
        if !a.ending {
            let _ = self.once("kill", json!({ "as": "human", "worker": a.name }));
        }
    }

    /// End the night's agents that `which` picks, and see them gone.
    fn sweep(&self, which: impl Fn(&Agent) -> bool, stop: &Stop) -> Result<(), String> {
        let from = Instant::now();
        loop {
            let mut left = self.agents(&self.call("status", json!({}), stop)?);
            left.retain(&which);
            if left.is_empty() || from.elapsed() > ENDING {
                return Ok(());
            }
            left.iter().for_each(|a| self.dismiss(a));
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Before an engine's first turn: the checks an engine before it had under way are made
    /// anew, in the same directories, so nobody may be at work in those.
    pub fn begin(&self, stop: &Stop) -> Result<(), String> {
        self.sweep(|a| a.role == Role::Checker, stop)
    }

    /// The night was stopped: only a worker in the middle of its turn is waited for later.
    pub fn rest(&self) {
        let _ = self.sweep(|a| a.free || a.role == Role::Checker, &Stop::default());
    }

    /// The night is over: none of its agents stays.
    pub fn end(&self) {
        let _ = self.sweep(|_| true, &Stop::default());
    }

    fn at_work(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.at_work.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The live worker of this turn's seat, or a new one.
    fn worker(&self, t: &Turn<'_>, stop: &Stop) -> Result<String, String> {
        let from = Instant::now();
        let set = &self.plan.settings;
        let (kind, tier, role) = match t.role {
            Role::Worker => (&set.worker_kind, &set.worker_tier, "worker"),
            Role::Checker => (&set.checker_kind, &set.checker_tier, "checker"),
        };
        loop {
            let all = self.agents(&self.call("status", json!({}), stop)?);
            if let Some(a) = all.iter().find(|a| a.seat == t.seat && a.free && a.cwd == t.dir) {
                return Ok(a.name.clone());
            }
            // At something this engine never heard of, in the very directory: it goes first.
            if all.iter().any(|a| a.seat == t.seat) {
                self.sweep(|a| a.seat == t.seat, stop)?;
            }
            let spawned = self.once(
                "spawn",
                json!({
                    "as": "human", "kind": kind, "tier": tier, "cwd": t.dir, "name": format!("night-{}-{}", self.plan.id, t.seat),
                    "permissions": "auto", "mcp": "config", "interactive": false,
                    "night": { "id": self.plan.id, "item": t.item, "role": role, "limit": set.workers + set.checkers + 4 },
                    "jail": t.jail, "env": t.env,
                }),
            );
            let full = match spawned {
                Ok(v) => return Ok(v["name"].as_str().ok_or("spawn gave no name")?.to_owned()),
                Err(ClientError::Rpc(e)) if e.reason() == Some("night_limit") => e.to_string(),
                Err(ClientError::Rpc(e)) => return Err(e.to_string()),
                // It may have started one all the same: look again.
                Err(e) => e.to_string(),
            };
            if stop.is_set() || from.elapsed() > GONE {
                return Err(full);
            }
            // Agents kept in case their items come back take places too: one of them goes.
            if !all.iter().any(|a| a.ending) {
                let at_work = self.at_work().clone();
                if let Some(a) = all.iter().find(|a| a.free && !at_work.contains(&a.seat)) {
                    self.dismiss(a);
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Wait for a task to end. `None`: the stop was set.
    fn wait(&self, task: &str, stop: &Stop) -> Result<Option<Value>, String> {
        let mut since = 0;
        while !stop.is_set() {
            let w = self.call("watch", json!({ "task": task, "since": since, "timeout_s": 10 }), stop)?;
            since = w["cursor"].as_i64().unwrap_or(since);
            if matches!(w["task"]["state"].as_str(), Some("done" | "failed" | "cancelled")) {
                return Ok(Some(w["task"].clone()));
            }
        }
        Ok(None)
    }

    fn end_of(&self, task: &Value) -> TurnEnd {
        let text = task["result"].as_str().unwrap_or_default().to_owned();
        let usage: Usage = serde_json::from_value(task["usage"].clone()).unwrap_or_default();
        let outcome = match task["state"].as_str() {
            Some("done") => Outcome::Done,
            _ => match (limit(&text, OffsetDateTime::now_utc().to_offset(self.zone)), not_done(&text)) {
                (Some(resets), _) => Outcome::Limit(resets),
                (None, Some(why)) => Outcome::NotDone(why),
                (None, None) if text.is_empty() => Outcome::Broken(format!("its turn was {}", task["state"].as_str().unwrap_or("lost"))),
                (None, None) => Outcome::Broken(text.chars().take(500).collect()),
            },
        };
        TurnEnd { outcome, text, usage }
    }

    fn try_turn(&self, t: &Turn<'_>, stop: &Stop) -> Result<TurnEnd, String> {
        let mut under_way = t.resume.as_ref().map(|(_, task)| task.clone());
        let mut lost = 0;
        loop {
            let ended = match under_way.take() {
                // A task fleetosd no longer knows is begun again.
                Some(task) => self.wait(&task, stop).or_else(|e| if stop.is_set() { Ok(None) } else { Err(e) }),
                None => {
                    let worker = self.worker(t, stop)?;
                    let sent = self.once("dispatch", json!({ "as": "human", "worker": worker, "prompt": t.prompt, "wall_s": t.wall_s, "max_steps_without_change": 0 }));
                    match sent {
                        Ok(v) => {
                            let task = v["task"].as_str().ok_or("dispatch gave no task")?.to_owned();
                            (t.begun)(&worker, &task);
                            self.wait(&task, stop)
                        }
                        // Gone since it was looked up, or fleetosd is: it may have the task or not.
                        Err(e) => Err(e.to_string()),
                    }
                }
            };
            match ended {
                Ok(None) => return Ok(TurnEnd { outcome: Outcome::Stopped, text: String::new(), usage: Usage::default() }),
                // Ended by the restart itself: begun again, over what it left.
                Ok(Some(v)) if v["state"] == json!("failed") && v["result"] == json!("fleetosd restarted") => {}
                Ok(Some(v)) => return Ok(self.end_of(&v)),
                Err(why) if stop.is_set() || lost >= LOST => return Err(why),
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
            lost += 1;
        }
    }
}

impl Crew for Fleet {
    fn turn(&self, t: &Turn<'_>, stop: &Stop) -> TurnEnd {
        self.at_work().insert(t.seat.clone());
        let end = self.try_turn(t, stop);
        self.at_work().remove(&t.seat);
        end.unwrap_or_else(|why| {
            let outcome = if stop.is_set() { Outcome::Stopped } else { Outcome::Broken(why) };
            TurnEnd { outcome, text: String::new(), usage: Usage::default() }
        })
    }

    /// Asked for once: one that fleetosd could not be told of now makes room when it has to, and
    /// goes with the night.
    fn release(&self, seat: &str) {
        let Ok(status) = self.once("status", json!({})) else { return };
        self.agents(&status).iter().filter(|a| a.seat == seat).for_each(|a| self.dismiss(a));
    }
}

/// Why a worker said it could not: as fleetosd reads it (DESIGN.md 16.33).
fn not_done(text: &str) -> Option<String> {
    let bare = |l: &str| l.trim().trim_matches(['*', '`', '_', '>', ' ']).strip_prefix("NOT DONE:").map(|w| w.trim().to_owned());
    text.lines().rev().filter(|l| !l.trim().is_empty()).take(3).find_map(bare)
}

/// Whether a turn ended on a usage limit, and when that resets: `resets 11pm (Asia/Jakarta)`,
/// taken in this machine's zone.
fn limit(text: &str, now: OffsetDateTime) -> Option<Option<i64>> {
    let lower = text.to_lowercase();
    if !(lower.contains("hit your") && lower.contains("limit") || lower.contains("usage limit reached")) {
        return None;
    }
    let at = lower.split_once("resets ").and_then(|(_, r)| {
        let word = r.split_whitespace().next()?;
        let (clock, pm) = word.strip_suffix("pm").map(|c| (c, true)).or_else(|| word.strip_suffix("am").map(|c| (c, false)))?;
        let (h, m) = clock.split_once(':').unwrap_or((clock, "0"));
        let (h, m): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
        let t = time::Time::from_hms(h % 12 + if pm { 12 } else { 0 }, m, 0).ok()?;
        let then = now.replace_time(t);
        // A minute over, so the reset has happened.
        Some((if then <= now { then + time::Duration::days(1) } else { then }).unix_timestamp() + 60)
    });
    Some(at)
}

/// Agents that are not FleetOS's: each turn is a file `<seat>/turn.json`, and ends when someone
/// leaves `<seat>/done.json` beside it. For agents of another program, and for a person.
pub struct Seats {
    pub dir: PathBuf,
}

impl Crew for Seats {
    fn turn(&self, t: &Turn<'_>, stop: &Stop) -> TurnEnd {
        let seat = self.dir.join(&t.seat);
        let end = |outcome, text: &str| TurnEnd { outcome, text: text.to_owned(), usage: Usage::default() };
        let (turn, done) = (seat.join("turn.json"), seat.join("done.json"));
        let role = if t.role == Role::Worker { "worker" } else { "checker" };
        if t.resume.is_none() {
            let _ = std::fs::remove_file(&done);
            let env: HashMap<_, _> = t.env.iter().cloned().collect();
            let body = json!({ "item": t.item, "role": role, "dir": t.dir, "env": env, "prompt": t.prompt });
            let wrote = std::fs::create_dir_all(&seat).and_then(|()| std::fs::write(seat.join("part"), body.to_string())).and_then(|()| std::fs::rename(seat.join("part"), &turn));
            if let Err(e) = wrote {
                return end(Outcome::Broken(e.to_string()), "");
            }
            (t.begun)(&t.seat, "seat");
        }
        let from = Instant::now();
        loop {
            if stop.is_set() {
                return end(Outcome::Stopped, "");
            }
            if let Some(v) = std::fs::read(&done).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                let _ = std::fs::remove_file(&turn);
                let _ = std::fs::remove_file(&done);
                let text = v["text"].as_str().unwrap_or_default();
                let mut out = end(not_done(text).map_or(Outcome::Done, Outcome::NotDone), text);
                out.usage = serde_json::from_value(v["usage"].clone()).unwrap_or_default();
                return out;
            }
            if from.elapsed() > Duration::from_secs(t.wall_s) {
                let _ = std::fs::remove_file(&turn);
                return end(Outcome::Broken(format!("nobody finished it within {} s", t.wall_s)), "");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn release(&self, _: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_limit_says_when_to_go_on() {
        let now = time::macros::datetime!(2026-12-26 22:30 +7);
        let at = |t| limit(t, now).map(|u| u.map(|u| OffsetDateTime::from_unix_timestamp(u).expect("time").to_offset(now.offset())));
        let said = "You've hit your 5-hour limit · resets 11pm (Asia/Jakarta) · out of usage credits";
        assert_eq!(at(said), Some(Some(time::macros::datetime!(2026-12-26 23:01 +7))));
        assert_eq!(at("You've hit your limit · resets 3:30am"), Some(Some(time::macros::datetime!(2026-12-27 03:31 +7))));
        assert_eq!(at("Claude usage limit reached."), Some(None));
        assert_eq!(at("API Error: overloaded"), None);
    }
}
