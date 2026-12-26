//! The agents of a night: FleetOS workers, or seats that anyone may take.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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

/// How long a turn waits for fleetosd to come back before its agent counts as broken.
const GONE: Duration = Duration::from_secs(300);

/// Agents that are workers of fleetosd.
pub struct Fleet {
    client: Client,
    rt: tokio::runtime::Handle,
    plan: Plan,
    zone: time::UtcOffset,
    /// Seat to the worker that has it.
    seats: Mutex<HashMap<String, String>>,
}

impl Fleet {
    pub fn new(client: Client, rt: tokio::runtime::Handle, plan: Plan, zone: time::UtcOffset) -> Fleet {
        Fleet { client, rt, plan, zone, seats: Mutex::default() }
    }

    /// Call fleetosd, waiting for it while it restarts.
    fn call(&self, method: &str, params: Value, stop: &Stop) -> Result<Value, String> {
        let from = Instant::now();
        loop {
            match self.rt.block_on(self.client.call(method, params.clone())) {
                Ok(v) => return Ok(v),
                Err(ClientError::Rpc(e)) => return Err(e.to_string()),
                Err(e) if stop.is_set() || from.elapsed() > GONE => return Err(e.to_string()),
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    /// The live worker of this turn's seat, or a new one.
    fn worker(&self, t: &Turn<'_>, stop: &Stop) -> Result<String, String> {
        let had = self.seats.lock().unwrap_or_else(|p| p.into_inner()).get(&t.seat).cloned();
        let name = format!("night-{}-{}", self.plan.id, t.seat);
        let status = self.call("status", json!({}), stop)?;
        let live = status.as_array().cloned().or_else(|| status["workers"].as_array().cloned()).unwrap_or_default().into_iter().find_map(|w| {
            let n = w["name"].as_str()?.to_owned();
            let ours = Some(&n) == had.as_ref() || n.split_once('.').is_some_and(|(_, rest)| rest == name);
            (ours && w["state"] == json!("idle") && w["cwd"].as_str() == t.dir.to_str()).then_some(n)
        });
        if let Some(n) = live {
            return Ok(n);
        }
        let set = &self.plan.settings;
        let (kind, tier, role) = match t.role {
            Role::Worker => (&set.worker_kind, &set.worker_tier, "worker"),
            Role::Checker => (&set.checker_kind, &set.checker_tier, "checker"),
        };
        let spawned = self.call(
            "spawn",
            json!({
                "as": "human", "kind": kind, "tier": tier, "cwd": t.dir, "name": name,
                "permissions": "auto", "mcp": "config", "interactive": false,
                "night": { "id": self.plan.id, "item": t.item, "role": role, "limit": set.workers + set.checkers + 4 },
                "jail": t.jail, "env": t.env,
            }),
            stop,
        )?;
        let n = spawned["name"].as_str().ok_or("spawn gave no name")?.to_owned();
        self.seats.lock().unwrap_or_else(|p| p.into_inner()).insert(t.seat.clone(), n.clone());
        Ok(n)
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
                (None, None) => Outcome::Broken(text.chars().take(500).collect()),
            },
        };
        TurnEnd { outcome, text, usage }
    }

    fn try_turn(&self, t: &Turn<'_>, stop: &Stop) -> Result<TurnEnd, String> {
        let stopped = TurnEnd { outcome: Outcome::Stopped, text: String::new(), usage: Usage::default() };
        if let Some((_, task)) = &t.resume {
            match self.wait(task, stop) {
                Ok(None) => return Ok(stopped),
                // Ended by the restart itself: begun again below, over what it left.
                Ok(Some(v)) if v["result"].as_str().is_some_and(|r| r.contains("restarted")) => {}
                Ok(Some(v)) => return Ok(self.end_of(&v)),
                Err(_) => {}
            }
        }
        let worker = self.worker(t, stop)?;
        let sent = self.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": t.prompt, "wall_s": t.wall_s, "max_steps_without_change": 0 }), stop)?;
        let task = sent["task"].as_str().or_else(|| sent["id"].as_str()).ok_or("dispatch gave no task")?.to_owned();
        (t.begun)(&worker, &task);
        Ok(match self.wait(&task, stop)? {
            Some(v) => self.end_of(&v),
            None => stopped,
        })
    }
}

impl Crew for Fleet {
    fn turn(&self, t: &Turn<'_>, stop: &Stop) -> TurnEnd {
        self.try_turn(t, stop).unwrap_or_else(|why| {
            let outcome = if stop.is_set() { Outcome::Stopped } else { Outcome::Broken(why) };
            TurnEnd { outcome, text: String::new(), usage: Usage::default() }
        })
    }

    fn release(&self, seat: &str) {
        let had = self.seats.lock().unwrap_or_else(|p| p.into_inner()).remove(seat);
        // After a restart the seat is known by its name only.
        let set = &self.plan.settings;
        let kind = if seat.starts_with('w') { &set.worker_kind } else { &set.checker_kind };
        let names = had.map_or_else(|| vec![format!("{kind}.night-{}-{seat}", self.plan.id)], |n| vec![n]);
        for worker in names {
            let _ = self.rt.block_on(self.client.call("kill", json!({ "as": "human", "worker": worker })));
        }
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
