//! What FleetOS knows of an agent (specs/own-agents.md): a definition, not code. The ones it comes
//! with are the files of `agents/`; a person's own are files of the same form in the FleetOS home,
//! read by the daemon crate and given to [`set`]. Nothing here reads a file.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;
use std::sync::{LazyLock, RwLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::{ProtoError, Tier};

/// An agent by its id, such as `claude`: small, copied freely, with a definition behind it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgentKind(&'static str);

/// The ones with code of their own, by name.
#[allow(non_upper_case_globals)]
impl AgentKind {
    pub const Claude: AgentKind = AgentKind("claude");
    pub const Codex: AgentKind = AgentKind("codex");
    pub const Agy: AgentKind = AgentKind("agy");
    pub const Opencode: AgentKind = AgentKind("opencode");
    pub const Pi: AgentKind = AgentKind("pi");
    pub const Agentos: AgentKind = AgentKind("agentos");
}

impl AgentKind {
    /// The agents FleetOS always has.
    pub const ALL: [AgentKind; 6] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Agy,
        AgentKind::Opencode,
        AgentKind::Pi,
        AgentKind::Agentos,
    ];

    /// Those that can run their real screen as a worker, as a person reads them.
    pub fn with_terminal() -> String {
        let all = Self::all();
        let ids: Vec<&str> = all.iter().filter(|k| k.agent().terminal).map(|k| k.0).collect();
        ids.join(", ")
    }

    /// Every agent that can be named, in the order they are offered: those, then the person's own.
    pub fn all() -> Vec<AgentKind> {
        let known = known();
        let mut own: Vec<_> = known
            .iter()
            .filter(|(id, k)| k.there && !AgentKind::ALL.iter().any(|b| b.0 == **id))
            .map(|(id, _)| AgentKind(id))
            .collect();
        own.sort_by_key(|k| k.0);
        AgentKind::ALL.into_iter().chain(own).collect()
    }

    /// Those that can be given work; the others are only held in a terminal.
    pub fn workers() -> Vec<AgentKind> {
        AgentKind::all().into_iter().filter(|k| k.agent().driver != Driver::Held).collect()
    }

    /// The agent of a row this computer once stored. Its file may be gone since; the row is still
    /// read, and it can no longer be started.
    pub fn stored(id: &str) -> Result<AgentKind, ProtoError> {
        id.parse().or_else(|_| AgentKind::gone(id))
    }

    /// An id with no definition to use, kept so that what names it can be read.
    fn gone(id: &str) -> Result<AgentKind, ProtoError> {
        if BUILT_IN.contains_key(id) {
            return id.parse();
        }
        check_id(id).map_err(|_| ProtoError::UnknownKind(id.to_owned()))?;
        let mut known = KNOWN.write().unwrap_or_else(|e| e.into_inner());
        if let Some((id, _)) = known.get_key_value(id) {
            return Ok(AgentKind(id));
        }
        // They are kept for good, and another computer can name any.
        if known.len() >= KNOWN_MAX {
            return Err(ProtoError::UnknownKind(id.to_owned()));
        }
        let id: &'static str = Box::leak(id.to_owned().into_boxed_str());
        let gone = Agent { name: id.to_owned(), driver: Driver::Held, ..Agent::blank(id) };
        known.insert(id, Known { agent: Box::leak(Box::new(gone)), checked: None, there: false });
        Ok(AgentKind(id))
    }

    /// The agent a line of `config.toml` is about. One whose file is broken is still an agent there:
    /// it must not stop the whole configuration.
    pub fn configured(id: &str) -> Result<AgentKind, ProtoError> {
        id.parse().or_else(|e| known().get_key_value(id).map(|(id, _)| AgentKind(id)).ok_or(e))
    }

    /// Whether it can be named and given work now.
    pub fn is_there(self) -> bool {
        known().get(self.0).map_or_else(|| BUILT_IN.contains_key(self.0), |k| k.there)
    }

    pub fn is_built_in(self) -> bool {
        BUILT_IN.contains_key(self.0)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }

    /// Its definition as it is now. Who runs one keeps what it got here.
    pub fn agent(self) -> &'static Agent {
        // A kind is only ever made for an id that has a definition.
        known().get(self.0).map_or_else(|| &BUILT_IN[self.0], |k| k.agent)
    }

    /// What `fleetos agent check` found, when it was run for this definition.
    pub fn checked(self) -> Option<Checked> {
        known().get(self.0).and_then(|k| k.checked.clone())
    }
}

impl fmt::Debug for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl FromStr for AgentKind {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(k) = AgentKind::ALL.into_iter().find(|k| k.0 == s) {
            return Ok(k);
        }
        let find = || known().get_key_value(s).filter(|(_, k)| k.there).map(|(id, _)| AgentKind(id));
        find()
            .or_else(|| {
                // Its file may have been saved a moment ago.
                let reread = REREAD.get().filter(|_| check_id(s).is_ok())?;
                reread();
                find()
            })
            .ok_or_else(|| ProtoError::UnknownKind(s.to_owned()))
    }
}

static REREAD: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// What reads the person's files again and calls [`set`], for an id nobody knows yet.
pub fn reread_with(f: fn()) {
    let _ = REREAD.set(f);
}

impl Serialize for AgentKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for AgentKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let id = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        id.parse().map_err(serde::de::Error::custom)
    }
}

/// How a worker of this agent is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    Claude,
    Codex,
    Pi,
    /// The Agent Client Protocol, which most agents speak.
    Acp,
    /// No worker: a terminal program, which `fleetos hold` keeps.
    #[default]
    Held,
}

/// Where the fleetos tools of a woken turn come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tools {
    /// Given with the call, for that session only.
    Session,
    /// The agent's own MCP configuration.
    Own,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    /// As people read it.
    pub name: String,
    /// The program, by name or path.
    pub run: String,
    pub driver: Driver,
    pub acp: Acp,
    /// A picture beside the file, by name.
    pub logo: Option<String>,
    /// Variables of the environment it needs, by name. Their values are never here.
    pub env: Vec<String>,
    /// How its user signs in, for one that says it is not.
    pub sign_in: Option<String>,
    /// The company behind its models. Without one it is read from a `provider/model` id.
    pub provider: Option<String>,
    /// Models of another company, by the start of their id.
    pub provider_of: BTreeMap<String, String>,
    /// One column in a feed, with its color of the 256.
    pub mark: String,
    pub color: Option<u8>,
    /// The efforts it takes beside its model.
    pub efforts: Vec<String>,
    /// For one whose model ids carry the variant instead: how such an id is written.
    pub variant_id: Option<String>,
    /// The arguments that make it print its models.
    pub models: Option<Vec<String>>,
    /// Without a model named it runs the one its user chose, so no tier needs one.
    pub own_model: bool,
    pub tiers: HashMap<Tier, TierDefault>,
    pub tools: Tools,
    /// Asks its host before risky tool calls.
    pub asks: bool,
    /// Takes a correction inside a running turn.
    pub steers: bool,
    /// Can run its real screen as a worker.
    pub terminal: bool,
    /// Its process may be kept between two asks.
    pub warm: bool,
    /// Has a command for one turn; without it an ask is a turn of its driver.
    pub one_shot: bool,
    /// Prints as it works, not one document at the end.
    pub streams: bool,
    /// An idle session of it is only woken through its terminal pane.
    pub pane_nudge: bool,
    /// Offered where the page lets a person choose an agent.
    pub on_page: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierDefault {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// How an agent speaks ACP, where agents differ.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Acp {
    /// Another program than `run`.
    pub run: Option<String>,
    pub args: Vec<String>,
    /// Added when the worker is to run without asking.
    pub bypass_args: Vec<String>,
    pub set_model: SetModel,
    pub tool: ToolName,
    /// How its answer starts when it could not work and still says that the turn went well.
    pub failed: Option<String>,
    pub config: Option<AcpConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetModel {
    /// As its answer to `session/new` shows.
    #[default]
    Asked,
    /// The session option `model`.
    Option,
    /// `session/set_model`.
    Method,
}

/// What names the tool of a permission request. A title is mostly text the model wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolName {
    /// Its `kind`, so an MCP tool has no name FleetOS can be sure of.
    #[default]
    Kind,
    /// `name`, which the agent itself fills.
    Name,
    /// `title`, for one whose titles are its own.
    Title,
}

/// Configuration it reads as JSON from an environment variable.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpConfig {
    pub env: String,
    /// What makes it ask before commands and edits, unless it is to run without asking.
    pub ask: Option<serde_json::Map<String, Value>>,
    /// The entry under `mcp` that switches a server of the user's off.
    pub server_off: Option<Value>,
}

/// What `fleetos agent check` found. `None`: not reached, as an earlier step failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// The command that was checked: another one is not checked.
    pub command: String,
    /// When, in RFC 3339.
    pub at: String,
    pub starts: Option<bool>,
    pub works: Option<bool>,
    pub asks: Option<bool>,
    pub stops: Option<bool>,
    pub resumes: Option<bool>,
    pub tools: Option<bool>,
    /// What the agent itself said where it failed.
    pub said: Option<String>,
}

impl Agent {
    fn blank(id: &str) -> Agent {
        Agent {
            name: id.to_owned(),
            run: String::new(),
            driver: Driver::Held,
            acp: Acp::default(),
            logo: None,
            env: Vec::new(),
            sign_in: None,
            provider: None,
            provider_of: BTreeMap::new(),
            mark: "•".into(),
            color: None,
            efforts: Vec::new(),
            variant_id: None,
            models: None,
            own_model: true,
            tiers: HashMap::new(),
            tools: Tools::Session,
            asks: true,
            steers: false,
            terminal: false,
            warm: true,
            one_shot: false,
            streams: true,
            pane_nudge: false,
            on_page: true,
        }
    }

    /// The program a worker runs.
    pub fn worker_program(&self) -> &str {
        self.acp.run.as_deref().filter(|_| self.driver == Driver::Acp).unwrap_or(&self.run)
    }

    /// The whole command a worker runs, to tell one definition from another.
    pub fn worker_command(&self) -> String {
        std::iter::once(self.worker_program()).chain(self.acp.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
    }
}

/// A definition as a file has it: only what it says.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: Option<String>,
    run: Option<String>,
    driver: Option<Driver>,
    acp: Option<AcpField>,
    logo: Option<String>,
    /// Any value, so that what is wrong with it is said without showing it.
    env: Option<toml::Value>,
    sign_in: Option<String>,
    provider: Option<String>,
    provider_of: Option<BTreeMap<String, String>>,
    mark: Option<String>,
    color: Option<u8>,
    efforts: Option<Vec<String>>,
    variant_id: Option<String>,
    models: Option<Vec<String>>,
    own_model: Option<bool>,
    #[serde(default)]
    tiers: HashMap<Tier, TierField>,
    tools: Option<Tools>,
    asks: Option<bool>,
    steers: Option<bool>,
    terminal: Option<bool>,
    warm: Option<bool>,
    one_shot: Option<bool>,
    streams: Option<bool>,
    pane_nudge: Option<bool>,
    on_page: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "acp is a command, such as \"gemini --acp\", or a table")]
enum AcpField {
    Command(String),
    Table(AcpTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpTable {
    run: Option<String>,
    args: Option<Vec<String>>,
    bypass_args: Option<Vec<String>>,
    set_model: Option<SetModel>,
    tool: Option<ToolName>,
    failed: Option<String>,
    config: Option<AcpConfig>,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "a tier is a model, or a table with model and effort")]
enum TierField {
    Model(String),
    Table(TierDefault),
}

/// `text` split into words as a shell would, with quotes and nothing else of a shell.
fn words(text: &str) -> Result<Vec<String>, String> {
    let (mut out, mut word, mut quote): (Vec<String>, Option<String>, Option<char>) = (Vec::new(), None, None);
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (None, '|' | ';' | '&' | '<' | '>' | '$' | '`') => {
                return Err(format!("{c} is for a shell; give one program and its arguments"));
            }
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    out.extend(word);
    Ok(out)
}

/// Whether `id` can name an agent: it is the first part of addresses such as `gemini.app.w1`.
pub fn check_id(id: &str) -> Result<(), String> {
    let good = (1..=20).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !good {
        return Err("an agent's id is 1 to 20 small letters, digits and -, and starts with a letter".into());
    }
    if ["human", "fleetos", "fleetosd"].contains(&id) {
        return Err(format!("{id} is a name FleetOS uses itself"));
    }
    Ok(())
}

/// What a file of the id `id` says, over what FleetOS comes with for that id. An error names the
/// line, and never a value of `env`.
pub fn parse(id: &str, text: &str) -> Result<Agent, String> {
    check_id(id)?;
    let comes_with = BUILT_IN.get(id).or_else(|| MORE.get(id));
    let base = comes_with.cloned().unwrap_or_else(|| Agent::blank(id));
    if BUILT_IN.contains_key(id) {
        // Its driver knows it: another protocol under its name would be another agent.
        let file = read(text)?;
        if file.acp.is_some() || file.driver.is_some() {
            return Err(at(text, "acp", "FleetOS drives this one itself; give another agent another id"));
        }
        return over(base, file, text);
    }
    let agent = own(base, text)?;
    if agent.run.is_empty() {
        return Err("run is missing: the program to start, such as run = \"gemini\"".into());
    }
    Ok(agent)
}

fn own(base: Agent, text: &str) -> Result<Agent, String> {
    let file = read(text)?;
    if file.driver.is_some() {
        return Err(at(text, "driver", "driver is FleetOS's own; give acp = \"<command>\" for one that speaks ACP"));
    }
    over(base, file, text)
}

fn read(text: &str) -> Result<File, String> {
    toml::from_str(text).map_err(|e| {
        let line = e.span().map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
        let what = e.message().trim().replace('\n', " ");
        line.map_or(what.clone(), |l| format!("line {l}: {what}"))
    })
}

/// `why`, with the line that sets `key`.
fn at(text: &str, key: &str, why: &str) -> String {
    let sets = |l: &str| {
        let l = l.trim_start().trim_start_matches('[');
        l.strip_prefix(key).is_some_and(|r| r.trim_start().starts_with(['=', ']', '.']))
    };
    text.lines().position(sets).map_or_else(|| why.to_owned(), |i| format!("line {}: {why}", i + 1))
}

fn over(mut a: Agent, f: File, text: &str) -> Result<Agent, String> {
    macro_rules! take {
        ($($field:ident),*) => { $(if let Some(v) = f.$field { a.$field = v; })* };
    }
    take!(name, run, driver, provider_of, mark, efforts, own_model, tools, asks, steers, terminal, warm, one_shot, streams, pane_nudge, on_page);
    macro_rules! take_some {
        ($($field:ident),*) => { $(if f.$field.is_some() { a.$field = f.$field; })* };
    }
    take_some!(logo, sign_in, provider, color, variant_id, models);
    if a.name.trim().is_empty() || a.name.chars().count() > 40 || a.name.chars().any(char::is_control) {
        return Err(at(text, "name", "name is 1 to 40 letters"));
    }
    if a.mark.chars().count() != 1 {
        return Err(at(text, "mark", "mark is one character"));
    }
    if a.logo.as_deref().is_some_and(|l| l.contains(['/', '\\']) || l.starts_with('.') || !(l.ends_with(".svg") || l.ends_with(".png"))) {
        return Err(at(text, "logo", "logo is the name of an .svg or .png file beside this one"));
    }
    match f.acp {
        Some(AcpField::Command(c)) => {
            let mut words = words(&c).map_err(|e| at(text, "acp", &e))?.into_iter();
            let run = words.next().ok_or_else(|| at(text, "acp", "acp is empty"))?;
            a.acp.run = Some(run);
            a.acp.args = words.collect();
            a.driver = Driver::Acp;
        }
        Some(AcpField::Table(t)) => {
            if let Some(v) = t.args {
                a.acp.args = v;
                a.driver = Driver::Acp;
            }
            a.acp.bypass_args = t.bypass_args.unwrap_or(a.acp.bypass_args);
            a.acp.set_model = t.set_model.unwrap_or(a.acp.set_model);
            a.acp.tool = t.tool.unwrap_or(a.acp.tool);
            a.acp.run = t.run.or(a.acp.run);
            a.acp.failed = t.failed.or(a.acp.failed);
            a.acp.config = t.config.or(a.acp.config);
        }
        None => {}
    }
    for (tier, model) in f.tiers {
        let model = match model {
            TierField::Model(m) => TierDefault { model: Some(m), effort: None },
            TierField::Table(t) => t,
        };
        a.tiers.insert(tier, model);
    }
    if let Some(env) = f.env {
        let names = env.as_array().and_then(|l| l.iter().map(toml::Value::as_str).collect::<Option<Vec<_>>>());
        let names = names.ok_or_else(|| at(text, "env", "env is a list of names, such as [\"GEMINI_API_KEY\"], and never has a value"))?;
        for name in &names {
            let bare = name.split('=').next().unwrap_or_default();
            let good = !bare.is_empty() && !bare.starts_with(|c: char| c.is_ascii_digit()) && bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if name.contains('=') && good {
                return Err(at(text, "env", &format!("env takes the name {bare} alone: its value stays out of this file")));
            }
            if !good || name.contains('=') {
                return Err(at(text, "env", "env has something that is not the name of a variable"));
            }
        }
        a.env = names.into_iter().map(str::to_owned).collect();
    }
    Ok(a)
}

struct Known {
    agent: &'static Agent,
    checked: Option<Checked>,
    /// Its file is there: it can be named.
    there: bool,
}

type Knowing = HashMap<&'static str, Known>;

/// Most ids kept, real or only named.
const KNOWN_MAX: usize = 1000;

/// The person's own, and the built-in ones they changed.
static KNOWN: LazyLock<RwLock<Knowing>> = LazyLock::new(RwLock::default);

fn known() -> std::sync::RwLockReadGuard<'static, Knowing> {
    KNOWN.read().unwrap_or_else(|e| e.into_inner())
}

/// Take `files` as all of the person's definitions. One that is gone keeps its last definition for
/// work under way and can no longer be named.
/// `broken` are the ids whose file cannot be used: no agent, but not unknown either.
pub fn set(files: Vec<(String, Agent, Option<Checked>)>, broken: Vec<String>) {
    let mut known = KNOWN.write().unwrap_or_else(|e| e.into_inner());
    known.retain(|id, _| !BUILT_IN.contains_key(id) || files.iter().any(|(f, ..)| f == id));
    for k in known.values_mut() {
        k.there = false;
    }
    for (id, agent, checked) in files {
        let checked = checked.filter(|c| c.command == agent.worker_command());
        match known.get_mut(id.as_str()) {
            Some(k) => {
                // Leaked, as a worker may use it for as long as it runs: once per change.
                if *k.agent != agent {
                    k.agent = Box::leak(Box::new(agent));
                }
                (k.checked, k.there) = (checked, true);
            }
            None => {
                let id: &'static str = Box::leak(id.into_boxed_str());
                known.insert(id, Known { agent: Box::leak(Box::new(agent)), checked, there: true });
            }
        }
    }
    drop(known);
    for id in broken {
        let _ = AgentKind::gone(&id);
    }
}

fn texts(of: &[(&'static str, &str)]) -> HashMap<&'static str, Agent> {
    let read_one = |(id, text): &(&'static str, &str)| {
        let agent = read(text).and_then(|f| over(Agent::blank(id), f, text)).unwrap_or_else(|e| panic!("agents/{id}.toml: {e}"));
        (*id, agent)
    };
    of.iter().map(read_one).collect()
}

static BUILT_IN: LazyLock<HashMap<&'static str, Agent>> = LazyLock::new(|| {
    texts(&[
        ("claude", include_str!("../agents/claude.toml")),
        ("codex", include_str!("../agents/codex.toml")),
        ("agy", include_str!("../agents/agy.toml")),
        ("opencode", include_str!("../agents/opencode.toml")),
        ("pi", include_str!("../agents/pi.toml")),
        ("agentos", include_str!("../agents/agentos.toml")),
    ])
});

/// Agents FleetOS has a definition for and does not have on: a file of that id, even an empty one,
/// turns it on.
static MORE: LazyLock<HashMap<&'static str, Agent>> = LazyLock::new(|| {
    texts(&[
        ("gemini", include_str!("../agents/more/gemini.toml")),
        ("copilot", include_str!("../agents/more/copilot.toml")),
        ("mimo", include_str!("../agents/more/mimo.toml")),
        ("qwen", include_str!("../agents/more/qwen.toml")),
        ("kimi", include_str!("../agents/more/kimi.toml")),
        ("cursor", include_str!("../agents/more/cursor.toml")),
        ("droid", include_str!("../agents/more/droid.toml")),
    ])
});

/// The agents that can be turned on, in the order of their names.
pub fn more() -> Vec<(&'static str, &'static Agent)> {
    let mut all: Vec<_> = MORE.iter().map(|(id, a)| (*id, a)).collect();
    all.sort_by_key(|(_, a)| a.name.to_lowercase());
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_agent_fleetos_comes_with_has_a_definition() {
        for kind in AgentKind::ALL {
            let a = kind.agent();
            assert_eq!(a.run, kind.as_str());
            assert_eq!(a.driver == Driver::Acp, !a.acp.args.is_empty(), "{kind}");
            assert_eq!(kind.as_str().parse::<AgentKind>().ok(), Some(kind));
            let json = serde_json::to_string(&kind).expect("json");
            assert_eq!(json, format!("\"{kind}\""));
            assert_eq!(serde_json::from_str::<AgentKind>(&json).ok(), Some(kind));
        }
        assert!("goose".parse::<AgentKind>().is_err());
        assert!(serde_json::from_str::<AgentKind>("\"Claude\"").is_err());
        for (id, a) in more() {
            assert!(a.driver == Driver::Acp && !a.run.is_empty() && check_id(id).is_ok(), "{id}");
        }
    }

    // spec: own-agents.R-003
    #[test]
    fn a_file_changes_only_the_fields_it_has() {
        let own = parse("claude", "name = \"My Claude\"\n[tiers]\nfast = \"m\"\n").expect("valid");
        let was = AgentKind::Claude.agent();
        assert_eq!((own.name.as_str(), own.run.as_str(), &own.efforts), ("My Claude", "claude", &was.efforts));
        assert_eq!(own.tiers[&Tier::Fast].model.as_deref(), Some("m"));
        assert_eq!(own.tiers[&Tier::Deep], was.tiers[&Tier::Deep]);
        assert_eq!(parse("claude", "").as_ref(), Ok(was));
        assert_eq!(parse("gemini", "").map(|a| a.worker_command()).as_deref(), Ok("gemini --acp"));
    }

    #[test]
    fn a_new_agent_needs_only_its_command() {
        let a = parse("goose", "run = \"goose\"\nacp = \"goose acp --with 'two words'\"\n").expect("valid");
        assert_eq!((a.name.as_str(), a.driver, a.worker_program()), ("goose", Driver::Acp, "goose"));
        assert_eq!(a.acp.args, ["acp", "--with", "two words"]);
        assert!(a.own_model && a.asks && !a.one_shot);
        assert_eq!(parse("aider", "run = \"aider\"").map(|a| a.driver), Ok(Driver::Held));
    }

    // spec: own-agents.R-002
    #[test]
    fn what_is_wrong_is_said_with_its_line() {
        let why = |id: &str, text: &str| parse(id, text).expect_err(text);
        assert!(why("x", "name = \"X\"\nrum = \"x\"").starts_with("line 2: unknown field `rum`"), "{}", why("x", "name = \"X\"\nrum = \"x\""));
        assert!(why("x", "run = \"x\"\nacp = \"x | y\"").starts_with("line 2: | is for a shell"));
        assert!(why("x", "run = \"x\"\n\nlogo = \"../a.svg\"").starts_with("line 3: logo"));
        assert!(why("x", "name = \"X\"").starts_with("run is missing"));
        assert!(why("x", "run = ").starts_with("line 1: "));
        assert!(why("codex", "acp = \"codex acp\"").starts_with("line 1: "));
        assert!(why("x", "driver = \"claude\"\nrun = \"x\"").starts_with("line 1: "));
        for id in ["", "Gemini", "a.b", "human", "9x", "a-name-that-is-too-long-to-use"] {
            assert!(parse(id, "run = \"x\"").is_err(), "{id}");
        }
    }

    // spec: own-agents.AC-013
    #[test]
    fn a_key_in_a_file_is_refused_and_not_shown() {
        for env in ["[\"KEY=abc\"]", "{ KEY = \"abc\" }", "\"abc\"", "[\"abc-1=\"]", "[1, \"abc\"]"] {
            let why = parse("x", &format!("run = \"x\"\nenv = {env}\n")).expect_err(env);
            assert!(why.starts_with("line 2: env") && !why.contains("abc"), "{why}");
        }
        assert_eq!(parse("x", "run = \"x\"\nenv = [\"KEY\"]").map(|a| a.env), Ok(vec!["KEY".to_owned()]));
    }

    // spec: own-agents.R-001
    #[test]
    fn a_kind_is_known_while_its_file_is_there() {
        let one = |name: &str| vec![("own-test".to_owned(), parse("own-test", &format!("run = \"x\"\nname = \"{name}\"")).expect("valid"), None)];
        assert!("own-test".parse::<AgentKind>().is_err());
        set(one("One"), Vec::new());
        let kind: AgentKind = "own-test".parse().expect("known");
        let started_with = kind.agent();
        assert!(AgentKind::all().contains(&kind) && !AgentKind::workers().contains(&kind));
        set(one("Two"), Vec::new());
        assert_eq!((started_with.name.as_str(), kind.agent().name.as_str()), ("One", "Two"));
        set(Vec::new(), vec!["own-broken".to_owned()]);
        assert!("own-broken".parse::<AgentKind>().is_err() && AgentKind::configured("own-broken").is_ok());
        assert!(AgentKind::configured("own-typo").is_err());
        assert!("own-test".parse::<AgentKind>().is_err());
        // Its old rows are still read, and those of one this process never had.
        assert_eq!(AgentKind::stored("own-test").ok(), Some(kind));
        assert_eq!(kind.agent().name, "Two");
        let old = AgentKind::stored("long-gone").expect("read");
        assert!(old.agent().driver == Driver::Held && "long-gone".parse::<AgentKind>().is_err());
        assert!(AgentKind::stored("not an id").is_err());
    }
}
