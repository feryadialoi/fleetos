//! `fleetos night`: hand over a backlog in the evening, read what shipped in the morning
//! (specs/night-shift.md). The night itself is `fleetos-night`; here are its words, its agents
//! and its build directories.

mod crew;
mod slot;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Subcommand;
use fleetos_daemon::{Client, Paths};
use fleetos_night::crew::{Crew, Stop};
use fleetos_night::engine::{self, Night};
use fleetos_night::suite::Runner;
use fleetos_night::{Item, Places, Plan, Role, Settings, State, SuiteFormat, backlog, git, journal, report};
use time::OffsetDateTime;

#[derive(Subcommand)]
pub enum NightCmd {
    /// Hand over a backlog: a file in any form, or `-` for stdin. Prints what it read and starts.
    Start {
        backlog: String,
        /// The repository to work on.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// The branch to start from, and the one `accept` moves.
        #[arg(long)]
        target: Option<String>,
        /// The full test command. Found for a Cargo workspace.
        #[arg(long)]
        suite: Option<String>,
        /// Items worked on at once.
        #[arg(long)]
        workers: Option<usize>,
        /// Checks going at once.
        #[arg(long)]
        checkers: Option<usize>,
        /// Warm build directories to share.
        #[arg(long)]
        slots: Option<usize>,
        /// Start nothing new once this much is spent, in US dollars.
        #[arg(long, value_name = "USD")]
        max_cost: Option<f64>,
        /// Start nothing new after this time of day, such as 07:00.
        #[arg(long, value_name = "HH:MM")]
        until: Option<String>,
        /// The agents: claude, codex, agy, opencode or pi.
        #[arg(long)]
        kind: Option<String>,
        /// Agents take turns from files under the night's `seats`, instead of FleetOS workers.
        #[arg(long)]
        seats: bool,
        /// Show what would be done, and start nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// How a night is going: the latest, or the one named.
    Status { id: Option<String> },
    /// What shipped, with proof of each, and what did not and why.
    Report {
        id: Option<String>,
        /// Write a page to this file instead of text to the terminal.
        #[arg(long)]
        html: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Move the target branch to what the night landed. Until then it is only on `night/<id>`.
    Accept { id: Option<String> },
    /// Stop a night where it is. `resume` goes on.
    Stop { id: Option<String> },
    /// Go on with a stopped night.
    Resume { id: Option<String> },
    /// Every night on this machine.
    List,
    /// Run a night in the foreground. fleetosd starts this.
    #[command(hide = true)]
    Serve { id: String },
    /// Run a build in one of the shared build directories, waiting for a free one.
    #[command(hide = true)]
    Slot(slot::SlotArgs),
}

const RUNNING: &str = "running";
const SEATS: &str = "seats";

pub async fn run(paths: Paths, cmd: NightCmd, zone: time::UtcOffset) -> ExitCode {
    // A worker of a night, or of anything else, has no business here but its own builds.
    let inside = std::env::var("FLEETOS_WORKER").is_ok_and(|w| !w.is_empty());
    if inside && !matches!(cmd, NightCmd::Slot(_) | NightCmd::Status { .. } | NightCmd::Report { .. } | NightCmd::List) {
        return crate::fail("a worker cannot start, stop or accept a night");
    }
    let done = match cmd {
        NightCmd::Start { .. } => start(&paths, cmd, zone).await,
        NightCmd::Status { id } => status(&paths, id),
        NightCmd::Report { id, html, json } => show(&paths, id, html, json),
        NightCmd::Accept { id } => accept(&paths, id),
        NightCmd::Stop { id } => stop(&paths, id),
        NightCmd::Resume { id } => resume(&paths, id).await,
        NightCmd::List => list(&paths),
        NightCmd::Serve { id } => return serve(paths, id, zone).await,
        NightCmd::Slot(args) => return slot::run(&args),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => crate::fail(e),
    }
}

/// The defaults of `[night]` in config.toml, else what the repository itself says.
fn settings(paths: &Paths, repo: &Path) -> Result<Settings, String> {
    let text = std::fs::read_to_string(paths.config()).unwrap_or_default();
    let all: toml::Table = toml::from_str(&text).map_err(|e| format!("{}: {e}", paths.config().display()))?;
    let mut set: Settings = match all.get("night") {
        Some(t) => t.clone().try_into().map_err(|e| format!("[night] in config.toml: {e}"))?,
        None => Settings::default(),
    };
    if repo.join("Cargo.toml").exists() {
        if set.suite.is_empty() {
            set.suite = "cargo test --workspace --no-fail-fast".into();
            set.rerun = "cargo test --workspace --no-fail-fast -- --exact {tests}".into();
            set.format = SuiteFormat::Cargo;
        }
        if set.slot_env.is_empty() {
            set.slot_env = vec!["CARGO_TARGET_DIR".into()];
            set.slot_commands = vec!["cargo".into()];
        }
    }
    Ok(set)
}

async fn start(paths: &Paths, cmd: NightCmd, zone: time::UtcOffset) -> Result<(), String> {
    let NightCmd::Start { backlog, repo, target, suite, workers, checkers, slots, max_cost, until, kind, seats, dry_run } = cmd else {
        return Ok(());
    };
    let text = if backlog == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| e.to_string())?;
        s
    } else {
        std::fs::read_to_string(&backlog).map_err(|e| format!("{backlog}: {e}"))?
    };
    let items: Vec<Item> = backlog::read(&text).map_err(|e| e.to_string())?;
    let root = git::git(&repo, &["rev-parse", "--show-toplevel"]).map_err(|e| e.to_string())?;
    let root = PathBuf::from(root);
    let mut set = settings(paths, &root)?;
    if let Some(s) = suite {
        set.format = if s.contains("cargo test") { SuiteFormat::Cargo } else { SuiteFormat::Exit };
        set.rerun = String::new();
        set.suite = s;
    }
    set.workers = workers.unwrap_or(set.workers);
    set.checkers = checkers.unwrap_or(set.checkers);
    set.slots = slots.unwrap_or(set.slots);
    set.max_cost_usd = max_cost.or(set.max_cost_usd);
    if let Some(k) = kind {
        k.parse::<fleetos_proto::AgentKind>().map_err(|e| format!("{k}: {e}"))?;
        set.worker_kind.clone_from(&k);
        set.checker_kind = k;
    }
    let now = OffsetDateTime::now_utc().to_offset(zone);
    if let Some(t) = until {
        set.until = Some(next(&t, now)?);
    }
    let target = match target {
        Some(t) => t,
        None => git::git(&root, &["symbolic-ref", "--short", "HEAD"]).map_err(|e| format!("which branch? give --target: {e}"))?,
    };
    if !git::holds(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{target}")]) {
        // `accept` moves this branch: a tag, a commit or a remote's branch is not one it can move.
        return Err(format!("{target} is not a local branch of {}", root.display()));
    }
    let id = name(paths, now);
    let plan = engine::plan(&id, &root, &target, items, set).map_err(|e| e.to_string())?;
    println!("{}", planned(&plan));
    if dry_run {
        return Ok(());
    }
    let (need, free) = (room(&plan), slot::free_gb(&paths.home));
    if free.is_some_and(|f| f < need) {
        return Err(format!(
            "this night needs about {need} GB of disk and {} has {} GB free: use fewer --slots",
            paths.home.display(),
            free.unwrap_or(0)
        ));
    }
    if !seats && plan.settings.max_cost_usd.is_none() {
        println!("No --max-cost: nothing but the accounts' own limits bounds what this spends.");
    }
    let places = Places::new(&paths.home, &id);
    engine::open(&places, &plan).map_err(|e| e.to_string())?;
    if seats {
        std::fs::create_dir_all(places.root.join(SEATS)).map_err(|e| e.to_string())?;
    }
    std::fs::write(places.root.join(RUNNING), "").map_err(|e| e.to_string())?;
    crate::start_daemon(paths).await?;
    println!("\nNight {id} has begun. It goes on without this terminal.\n  fleetos night status {id}\n  fleetos night report {id}");
    Ok(())
}

/// GB for the build directories: the shared ones, each up to its cap, and the line's own.
/// Work trees share their history with the mirror and are small beside these.
fn room(plan: &Plan) -> u64 {
    if plan.settings.slot_env.is_empty() {
        return 1;
    }
    (plan.settings.slots as u64 + 2) * plan.settings.slot_max_gb
}

fn planned(plan: &Plan) -> String {
    let set = &plan.settings;
    let mut out = format!("{} items for {} on {} ({}):\n", plan.items.len(), plan.repo.display(), plan.target, &plan.base[..plan.base.len().min(9)]);
    for i in &plan.items {
        let after = if i.after.is_empty() {
            String::new()
        } else {
            format!("  (after {})", i.after.iter().map(u32::to_string).collect::<Vec<_>>().join(", "))
        };
        out.push_str(&format!("  {:>3}. {}{after}\n", i.id, i.title));
    }
    out.push_str(&format!(
        "{} workers at once, {} checkers, tested by `{}`",
        set.workers.min(plan.items.len()),
        set.checkers,
        set.suite
    ));
    if let Some(c) = set.max_cost_usd {
        out.push_str(&format!(", at most ${c:.2}"));
    }
    out
}

/// `07:00` as the next time the clock here says so, unix seconds.
fn next(at: &str, now: OffsetDateTime) -> Result<i64, String> {
    let bad = || format!("{at:?} is not a time of day such as 07:00");
    let (h, m) = at.split_once(':').ok_or_else(bad)?;
    let t = time::Time::from_hms(h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?, 0).map_err(|_| bad())?;
    let mut then = now.replace_time(t);
    if then <= now {
        then += time::Duration::days(1);
    }
    Ok(then.unix_timestamp())
}

/// The date of the evening, with a letter for a second one.
fn name(paths: &Paths, now: OffsetDateTime) -> String {
    let day = format!("{:04}-{:02}-{:02}", now.year(), u8::from(now.month()), now.day());
    let free = |id: &String| !Places::new(&paths.home, id).root.exists();
    if free(&day) {
        return day;
    }
    ('b'..='z').map(|c| format!("{day}{c}")).find(free).unwrap_or_else(|| format!("{day}-{}", now.unix_timestamp()))
}

fn nights(paths: &Paths) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(paths.home.join("night")) else { return Vec::new() };
    let mut all: Vec<String> = dir
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| Places::new(&paths.home, id).journal().exists())
        .collect();
    all.sort();
    all
}

fn places(paths: &Paths, id: Option<String>) -> Result<(String, Places), String> {
    let all = nights(paths);
    let id = match id {
        Some(id) if all.contains(&id) => id,
        Some(id) => return Err(format!("no night {id}; there are: {}", all.join(", "))),
        None => all.last().cloned().ok_or("no night yet: fleetos night start <backlog>")?,
    };
    let places = Places::new(&paths.home, &id);
    Ok((id, places))
}

fn state(places: &Places) -> Result<State, String> {
    let entries = journal::read(&places.journal()).map_err(|e| e.to_string())?;
    Ok(State::fold(&entries))
}

fn status(paths: &Paths, id: Option<String>) -> Result<(), String> {
    let (_, places) = places(paths, id)?;
    let s = state(&places)?;
    print!("{}", report::progress(&s, journal::now_ms()));
    if s.closed.is_none() && !places.root.join(RUNNING).exists() {
        println!("It is stopped: `fleetos night resume` goes on.");
    }
    if let Ok(why) = std::fs::read_to_string(places.root.join("trouble")) {
        println!("Its last start ended with: {why}");
    }
    Ok(())
}

fn show(paths: &Paths, id: Option<String>, html: Option<PathBuf>, json: bool) -> Result<(), String> {
    let (_, places) = places(paths, id)?;
    let m = report::morning(&state(&places)?);
    if let Some(to) = html {
        std::fs::write(&to, report::html(&m)).map_err(|e| format!("{}: {e}", to.display()))?;
        println!("{}", to.display());
    } else if json {
        println!("{}", serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?);
    } else {
        println!("{}", report::markdown(&m));
    }
    Ok(())
}

/// The owner's yes. Moves the target only forward, and only to a tip whose last look was green.
fn accept(paths: &Paths, id: Option<String>) -> Result<(), String> {
    let (id, places) = places(paths, id)?;
    let s = state(&places)?;
    let plan = s.plan.as_ref().ok_or("no plan")?;
    let (run, _) = s.closed.as_ref().ok_or(format!("night {id} has not ended"))?;
    if !run.green {
        return Err(format!("the last run of the suite on night/{id} was not green: see fleetos night report {id}"));
    }
    let err = |e: fleetos_night::NightError| e.to_string();
    let target = git::commit_of(&plan.repo, &plan.target).map_err(err)?;
    if !git::holds(&plan.repo, &["merge-base", "--is-ancestor", &target, &s.tip]) {
        return Err(format!(
            "{0} has moved since the night began, so what was tested is not what would be there. Merge {0} into night/{id}, run the suite, and merge that",
            plan.target
        ));
    }
    let here = git::git(&plan.repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default();
    if here == plan.target {
        // The branch is checked out: its files move with it, or git refuses.
        git::git(&plan.repo, &["merge", "--ff-only", "--quiet", &s.tip]).map_err(err)?;
    } else {
        git::git(&plan.repo, &["update-ref", &format!("refs/heads/{}", plan.target), &s.tip, &target]).map_err(err)?;
    }
    println!("{} is now at {} with what night {id} landed. Nothing was pushed.", plan.target, &s.tip[..9]);
    Ok(())
}

fn stop(paths: &Paths, id: Option<String>) -> Result<(), String> {
    let (id, places) = places(paths, id)?;
    // The engine looks for this file, and ends when it is gone.
    match std::fs::remove_file(places.root.join(RUNNING)) {
        Ok(()) => println!("Night {id} stops; nothing is lost. `fleetos night resume {id}` goes on."),
        Err(_) => println!("Night {id} is not running."),
    }
    Ok(())
}

async fn resume(paths: &Paths, id: Option<String>) -> Result<(), String> {
    let (id, places) = places(paths, id)?;
    if state(&places)?.closed.is_some() {
        return Err(format!("night {id} has ended"));
    }
    std::fs::write(places.root.join(RUNNING), "").map_err(|e| e.to_string())?;
    crate::start_daemon(paths).await?;
    println!("Night {id} goes on.");
    Ok(())
}

fn list(paths: &Paths) -> Result<(), String> {
    for id in nights(paths) {
        let s = state(&Places::new(&paths.home, &id))?;
        let landed = s.items.values().filter(|i| i.stage == fleetos_night::Stage::Landed).count();
        let how = if s.closed.is_some() { "ended" } else { "open" };
        println!("{id}  {how}  {landed} of {} landed", s.items.len());
    }
    Ok(())
}

/// The engine's process: one per night, held by a lock, started by fleetosd.
async fn serve(paths: Paths, id: String, zone: time::UtcOffset) -> ExitCode {
    let places = Places::new(&paths.home, &id);
    let lock = match std::fs::File::options().create(true).truncate(false).write(true).open(places.root.join("lock")) {
        Ok(f) => f,
        Err(e) => return crate::fail(e),
    };
    // fleetosd takes it for a moment every few seconds to see whether an engine is there: held
    // for longer than that, another engine has it.
    let mut held = lock.try_lock().is_ok();
    for _ in 0..10 {
        if held {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        held = lock.try_lock().is_ok();
    }
    if !held {
        eprintln!("fleetos night: {id} is being run already");
        return ExitCode::SUCCESS;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return crate::fail(e),
    };
    let stop: Arc<Stop> = Arc::default();
    let trouble = places.root.join("trouble");
    let rt = tokio::runtime::Handle::current();
    let Some(plan) = state(&places).ok().and_then(|s| s.plan) else { return crate::fail(format!("no night {id}")) };
    let seats = places.root.join(SEATS);
    let fleet = (!seats.is_dir()).then(|| Arc::new(crew::Fleet::new(Client::new(paths.clone()), rt, plan.clone(), zone)));
    let crew: Arc<dyn Crew> = match &fleet {
        Some(f) => f.clone(),
        None => Arc::new(crew::Seats { dir: seats }),
    };
    let Some(user) = std::env::var_os("HOME").map(PathBuf::from) else { return crate::fail("HOME is not set") };
    let runner = Runner::Jailed { exe: exe.clone(), home: paths.home.clone(), user: user.clone() };
    let jails = Arc::new(crew::AgentJails { places: places.clone(), home: paths.home.clone(), user, set: plan.settings.clone() });
    let watch = (stop.clone(), places.root.join(RUNNING));
    std::thread::spawn(move || {
        while watch.1.exists() {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        watch.0.set();
    });
    let ran = tokio::task::spawn_blocking(move || {
        let night = Night::load(places.clone(), crew, jails, runner, stop.clone())?;
        slot::write_shims(&night.shims(Role::Worker), &exe, &places.slots(), &night.plan.settings)?;
        slot::write_shims(&night.shims(Role::Checker), &exe, &places.vault().join("slots"), &night.plan.settings)?;
        if let Some(f) = &fleet {
            f.begin(&stop).map_err(fleetos_night::NightError::Other)?;
        }
        night.run()?;
        let over = night.state().closed.is_some();
        if let Some(f) = &fleet {
            // Before their directories go.
            if over { f.end() } else { f.rest() }
        }
        if over {
            // Its clones and builds are of no more use; the journal, the probes and git stay.
            for dir in [places.root.join("work"), places.runs(), places.slots(), places.vault().join("slots"), places.vault().join("check")] {
                let _ = std::fs::remove_dir_all(dir);
            }
            let _ = std::fs::remove_file(places.root.join(RUNNING));
            let m = report::morning(&night.state());
            std::fs::write(places.root.join("report.md"), report::markdown(&m))?;
            std::fs::write(places.root.join("report.html"), report::html(&m))?;
        }
        Ok::<(), fleetos_night::NightError>(())
    })
    .await;
    match ran {
        Ok(Ok(())) => {
            let _ = std::fs::remove_file(trouble);
            ExitCode::SUCCESS
        }
        Ok(Err(e)) => {
            let _ = std::fs::write(&trouble, e.to_string());
            crate::fail(e)
        }
        Err(e) => crate::fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn until_is_the_next_time_the_clock_says_so() {
        let now = time::macros::datetime!(2026-12-26 22:30 +7);
        let at = |t| OffsetDateTime::from_unix_timestamp(next(t, now).expect(t)).expect("time").to_offset(now.offset());
        assert_eq!(at("07:00"), time::macros::datetime!(2026-12-27 07:00 +7));
        assert_eq!(at("23:00"), time::macros::datetime!(2026-12-26 23:00 +7));
        assert!(next("7", now).is_err() && next("25:00", now).is_err());
    }
}
