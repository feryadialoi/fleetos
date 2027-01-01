//! The person's own agents (specs/own-agents.md): the files `agents/<id>.toml` of the FleetOS home,
//! read into the definitions of `fleetos_proto::agent`. Also what is found on this computer, and
//! the values of the variables an agent names.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleetos_proto::{AgentKind, Permissions};
use fleetos_proto::agent::{self, Agent, Checked, Driver};
use fleetos_workers::probe::{Probed, probe};
use serde::Serialize;

use crate::{Paths, agentos_logo};

/// More than any definition needs; a bigger file is something else.
const FILE_MAX: u64 = 64 * 1024;
/// A picture is sent with the list of agents, so it stays small.
const PICTURE_MAX: u64 = 64 * 1024;
/// How long an agent may take to open a session when it is only asked whether it can.
const PROBE_BOUND: Duration = Duration::from_secs(30);
/// How long the answer of [`try_out`] is kept.
const KEEP: Duration = Duration::from_secs(600);

/// A file that cannot be used, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub id: String,
    pub file: String,
    pub why: String,
}

/// One agent as a person chooses it.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    pub id: String,
    pub name: String,
    /// The program, and whether this computer has it.
    pub run: String,
    pub found: bool,
    /// It can be chosen now.
    pub on: bool,
    /// Comes with FleetOS and is always there.
    pub built_in: bool,
    /// Can be given work; otherwise it is only held in a terminal.
    pub works: bool,
    /// Offered where the page lets a person choose.
    pub on_page: bool,
    pub efforts: Vec<String>,
    /// Turned on as FleetOS knows it: its file has no line of the person's, so it can go again.
    pub plain: bool,
    /// Without a model or tier it runs the one its own settings name.
    pub own_model: bool,
    /// The person's own picture of it, as a data URL.
    pub picture: Option<String>,
    pub checked: Option<Checked>,
}

pub fn folder(home: &Path) -> PathBuf {
    home.join("agents")
}

pub fn file_of(home: &Path, id: &str) -> PathBuf {
    folder(home).join(format!("{id}.toml"))
}

fn checked_file(home: &Path, id: &str) -> PathBuf {
    folder(home).join("checked").join(format!("{id}.json"))
}

/// Read the person's agents and make them known in this process. What cannot be used is returned
/// and stops nothing.
pub fn load(home: &Path) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut good = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder(home))
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        // An editor's own files start with a dot.
        .filter(|p| p.extension().is_some_and(|e| e == "toml") && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .collect();
    files.sort();
    for path in files {
        let id = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        match read(&path).and_then(|text| agent::parse(&id, &text)) {
            Ok(agent) => {
                let checked = std::fs::read(checked_file(home, &id)).ok().and_then(|b| serde_json::from_slice(&b).ok());
                good.push((id, agent, checked));
            }
            Err(why) => problems.push(Problem { file: path.display().to_string(), id, why }),
        }
    }
    let broken = problems.iter().map(|p| p.id.clone()).collect();
    agent::set(good, broken);
    problems
}

fn read(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > FILE_MAX {
        return Err("not a small text file".into());
    }
    std::fs::read_to_string(path).map_err(|e| e.to_string())
}

/// [`load`] for this process's own home, now and whenever an id is named that nobody knows yet.
pub fn start() {
    fn again() {
        if let Ok(paths) = Paths::from_env() {
            load(&paths.home);
        }
    }
    again();
    agent::reread_with(again);
}

/// Where `program` is, as a shell would find it.
pub fn find(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|p| runs(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| runs(p))
}

fn listed(id: &str, agent: &Agent, on: bool, built_in: bool, checked: Option<Checked>) -> Listed {
    Listed {
        id: id.to_owned(),
        name: agent.name.clone(),
        run: agent.run.clone(),
        found: find(&agent.run).is_some(),
        on,
        built_in,
        works: agent.driver != Driver::Held,
        on_page: agent.on_page,
        efforts: agent.efforts.clone(),
        plain: false,
        own_model: agent.own_model,
        picture: None,
        checked,
    }
}

/// Every agent that can be named here, then those FleetOS knows and this computer has, still off.
pub fn list() -> Vec<Listed> {
    let on = AgentKind::all().into_iter().map(|k| listed(k.as_str(), k.agent(), true, k.is_built_in(), k.checked()));
    let off = agent::more()
        .into_iter()
        .filter(|(id, _)| id.parse::<AgentKind>().is_err())
        .map(|(id, a)| listed(id, a, false, false, None))
        .filter(|l| l.found);
    on.chain(off).collect()
}

/// Whether the file of `id` says nothing of its own.
pub fn is_plain(home: &Path, id: &str) -> bool {
    let text = read(&file_of(home, id));
    text.is_ok_and(|t| t.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')))
}

/// The picture of `id` as the page can show it: the one its definition names, beside its file, or
/// the logo of AgentOS in the color the person chose there.
pub fn picture(home: &Path, id: &str, agent: &Agent) -> Option<String> {
    let Some(name) = agent.logo.as_deref() else {
        let svg = (id == AgentKind::Agentos.as_str()).then(agentos_logo::chosen)??;
        return Some(data_url("svg+xml", svg.as_bytes()));
    };
    let path = folder(home).join(name);
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= PICTURE_MAX) {
        return None;
    }
    let kind = if name.ends_with(".png") { "png" } else { "svg+xml" };
    Some(data_url(kind, &std::fs::read(path).ok()?))
}

fn data_url(kind: &str, picture: &[u8]) -> String {
    use base64::Engine;
    format!("data:image/{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(picture))
}

/// Write `text` as the definition of `id`, when it is a good one and the agent has none yet.
pub fn add(home: &Path, id: &str, text: &str) -> Result<PathBuf, String> {
    agent::parse(id, text)?;
    let path = file_of(home, id);
    std::fs::create_dir_all(folder(home)).map_err(|e| e.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => format!("{} is there already", path.display()),
            _ => format!("{}: {e}", path.display()),
        })?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Turn on an agent FleetOS knows and this computer has. Never takes a command (R-011).
pub fn turn_on(home: &Path, id: &str) -> Result<PathBuf, String> {
    let Some((_, agent)) = agent::more().into_iter().find(|(m, _)| *m == id) else {
        return Err(format!("FleetOS has no definition for {id}"));
    };
    if find(&agent.run).is_none() {
        return Err(format!("{} is not installed here: no `{}` in PATH", agent.name, agent.run));
    }
    add(home, id, &format!("# {}, as FleetOS knows it. A line here changes only that field.\n", agent.name))
}

/// Take the definition of `id` away. Refused while `config.toml` still has a line for it: the next
/// start would not know what that line is about.
pub fn remove(home: &Path, id: &str) -> Result<PathBuf, String> {
    agent::check_id(id)?;
    let path = file_of(home, id);
    if !path.exists() {
        return Err(format!("no file {}", path.display()));
    }
    let config = home.join("config.toml");
    let built_in = AgentKind::ALL.iter().any(|k| k.as_str() == id);
    if !built_in && std::fs::read_to_string(&config).is_ok_and(|t| names(&t, id)) {
        return Err(format!("{} still names {id}; take those lines out first", config.display()));
    }
    std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(checked_file(home, id));
    Ok(path)
}

/// Whether a config names the agent `id`: `[tiers.<id>]`, `[programs]`, or one of its lists.
fn names(config: &str, id: &str) -> bool {
    let Ok(t) = config.parse::<toml::Table>() else { return false };
    let has = |section: &str| t.get(section).and_then(|s| s.get(id)).is_some();
    let lists = |section: &str, key: &str| {
        let list = t.get(section).and_then(|s| s.get(key)).and_then(toml::Value::as_array);
        list.is_some_and(|l| l.iter().any(|v| v.as_str() == Some(id)))
    };
    has("tiers") || has("programs") || lists("workers", "terminal") || lists("wake", "registered")
}

/// Why `kind` cannot be given work with these permissions, in words for who asked for it.
pub fn no_work(kind: AgentKind, permissions: Permissions) -> Option<String> {
    let name = &kind.agent().name;
    if !kind.is_there() {
        return Some(format!("this computer has no agent {kind} any more; `fleetos agent list` shows which it has"));
    }
    if kind.agent().driver == Driver::Held {
        return Some(format!("{name} is only a terminal program here: its definition has no `acp` command, so it can be held and joined but not given work"));
    }
    let never_asks = kind.checked().is_some_and(|c| c.asks == Some(false));
    if never_asks && matches!(permissions, Permissions::Ask | Permissions::Worktree) {
        return Some(format!(
            "{name} ran a command without asking when it was checked, so FleetOS cannot hold it to \"{}\"; use auto or bypass, where commands need no approval",
            permissions.as_str()
        ));
    }
    None
}

/// What who starts a worker of `kind` should know: what its check found missing, for an agent of
/// the person's own, and the variables it has to have.
pub fn notes(kind: AgentKind) -> Vec<String> {
    let agent = kind.agent();
    let mut out = Vec::new();
    let (_, unset) = env_of(agent);
    if !unset.is_empty() {
        out.push(format!("{} needs {}, which fleetosd does not have", agent.name, unset.join(" and ")));
    }
    if kind.is_built_in() {
        return out;
    }
    let Some(c) = kind.checked() else {
        out.push(format!(
            "nobody checked what {} can do here, such as asking before it runs a command: `fleetos agent check {kind}` does",
            agent.name
        ));
        return out;
    };
    let lacks = [
        (c.asks, "it never asks before a command, so nothing it runs waits for approval"),
        (c.stops, "it cannot be stopped in the middle of a task, only killed"),
        (c.resumes, "it forgets what was said when it is started again"),
        (c.tools, "it takes no FleetOS tools, so it cannot message or start other agents"),
    ];
    let lacks: Vec<&str> = lacks.iter().filter(|(has, _)| *has == Some(false)).map(|(_, w)| *w).collect();
    if !lacks.is_empty() {
        out.push(format!("{}: {}", agent.name, lacks.join("; ")));
    }
    out
}

/// Keep what a check found.
pub fn save_checked(home: &Path, id: &str, checked: &Checked) -> std::io::Result<()> {
    let path = checked_file(home, id);
    std::fs::create_dir_all(folder(home).join("checked"))?;
    std::fs::write(path, serde_json::to_vec_pretty(checked)?)
}

/// The variables `agent` names that this process lacks, from the person's login shell. A value is
/// asked for once and kept in memory only. The second list has the names nobody has.
pub fn env_of(agent: &Agent) -> (Vec<(String, String)>, Vec<String>) {
    static FOUND: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let mut found = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    let found = found.get_or_insert_default();
    let (mut got, mut missing) = (Vec::new(), Vec::new());
    for name in agent.env.iter().filter(|n| std::env::var_os(n).is_none_or(|v| v.is_empty())) {
        if !found.contains_key(name)
            && let Some(value) = crate::restart::login_shell_var(name)
        {
            found.insert(name.clone(), value);
        }
        match found.get(name) {
            Some(v) => got.push((name.clone(), v.clone())),
            None => missing.push(name.clone()),
        }
    }
    (got, missing)
}

/// Ask an agent to open a session, which uses no model: the models it offers, or why it cannot
/// (it is not signed in). Kept for a while, as some take seconds.
pub async fn try_out(id: &str, agent: &Agent, program: &str) -> Result<Probed, String> {
    type Kept = HashMap<String, (Instant, String, Result<Probed, String>)>;
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let command = format!("{program} {}", agent.worker_command());
    if let Some(kept) = KEPT.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_default().get(id)
        && kept.0.elapsed() < KEEP
        && kept.1 == command
        // A person who was told to sign in does it now, and looks again.
        && kept.2.is_ok()
    {
        return kept.2.clone();
    }
    let owned = agent.clone();
    let (env, _) = tokio::task::spawn_blocking(move || env_of(&owned)).await.map_err(|e| e.to_string())?;
    let got = probe(agent, program, &env, PROBE_BOUND).await.map_err(|why| match &agent.sign_in {
        Some(how) => format!("{why}. It may need its sign-in: {how}"),
        None => why,
    });
    KEPT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_default()
        .insert(id.to_owned(), (Instant::now(), command, got.clone()));
    got
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_that_names_an_agent_is_seen() {
        for text in ["[tiers.x]\nfast = { model = \"m\" }", "[programs]\nx = \"/bin/x\"", "[workers]\nterminal = [\"x\"]", "[wake]\nregistered = [\"x\"]"] {
            assert!(names(text, "x") && !names(text, "y"), "{text}");
        }
        assert!(!names("[policy]\nallow_tools = [\"x\"]", "x"));
    }

    #[test]
    fn an_agent_is_added_once_and_only_when_it_is_good() {
        let home = tempfile::tempdir().expect("home");
        assert!(add(home.path(), "x", "name = \"X\"").expect_err("no run").contains("run is missing"));
        assert!(!file_of(home.path(), "x").exists());
        add(home.path(), "x", "run = \"x\"").expect("added");
        assert!(add(home.path(), "x", "run = \"y\"").expect_err("twice").contains("is there already"));
        assert!(add(home.path(), "../x", "run = \"x\"").is_err());
        assert!(remove(home.path(), "../x").is_err());
        std::fs::write(home.path().join("config.toml"), "[programs]\nx = \"/bin/x\"\n").expect("config");
        assert!(remove(home.path(), "x").expect_err("named").contains("still names x"));
        std::fs::write(home.path().join("config.toml"), "").expect("config");
        remove(home.path(), "x").expect("removed");
        assert!(turn_on(home.path(), "no-such").expect_err("unknown").contains("no definition"));
    }
}
