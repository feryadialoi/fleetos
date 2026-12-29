//! FleetOS wire types. See `docs/DESIGN.md` sections 4, 5, 9.5 and 10.
//!
//! This crate does no IO. The daemon, adapters and MCP server all share these types.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// The coding agents FleetOS can talk to and control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Agy,
    Opencode,
    Pi,
    Agentos,
}

impl AgentKind {
    pub const ALL: [AgentKind; 6] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Agy,
        AgentKind::Opencode,
        AgentKind::Pi,
        AgentKind::Agentos,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Agy => "agy",
            AgentKind::Opencode => "opencode",
            AgentKind::Pi => "pi",
            AgentKind::Agentos => "agentos",
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentKind {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        AgentKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| ProtoError::UnknownKind(s.to_owned()))
    }
}

/// What kind of thinking a task needs. The daemon maps it to a model per agent kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Design, planning, review, hard debugging. Claude: Opus.
    Deep,
    /// Normal implementation. Claude: Sonnet.
    #[default]
    Standard,
    /// Search, summarize, format, run tests and report. Claude: Haiku.
    Fast,
}

/// How a worker's permission requests are answered (DESIGN.md section 9.7), set at spawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permissions {
    /// The CLI's own skip-permissions flag: nothing reaches fleetosd, unattended and unaudited.
    Bypass,
    /// fleetosd allows every request at once, except those a `[policy] hold` rule matches when
    /// hold is on.
    Auto,
    /// The worktree policy.
    Worktree,
    /// Every request goes to the approver.
    #[default]
    Ask,
}

impl Permissions {
    pub fn as_str(self) -> &'static str {
        match self {
            Permissions::Bypass => "bypass",
            Permissions::Auto => "auto",
            Permissions::Worktree => "worktree",
            Permissions::Ask => "ask",
        }
    }
}

impl fmt::Display for Permissions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Permissions {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [
            Permissions::Bypass,
            Permissions::Auto,
            Permissions::Worktree,
            Permissions::Ask,
        ]
        .into_iter()
        .find(|p| p.as_str() == s)
        .ok_or_else(|| ProtoError::UnknownPermissions(s.to_owned()))
    }
}

/// Model choice carried by a call: an explicit model or effort wins over the tier's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Where a message goes. Parsed from the forms in DESIGN.md section 4.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Address {
    /// `claude.fleetos.1` or `claude.fleetos.1@vps`: one exact session.
    Endpoint { name: String, host: Option<String> },
    /// `codex@fleetos` or `pi`: any live session of that kind, else wake one.
    /// `pi@fleetos@vps` or `pi@@vps`: the same on the paired host `vps`.
    Kind {
        kind: AgentKind,
        project: Option<String>,
        host: Option<String>,
    },
    /// `reviewer`: a user-defined alias, resolved by the daemon.
    Alias(String),
}

impl FromStr for Address {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(ProtoError::BadAddress(s.to_owned()));
        }
        let bad = || ProtoError::BadAddress(s.to_owned());
        let parts: Vec<&str> = s.split('@').collect();
        let (left, right, host) = match parts.as_slice() {
            [l] => (*l, None, None),
            [l, r] if !l.is_empty() && !r.is_empty() => (*l, Some(*r), None),
            // Only a kind takes three parts; the project may be empty: `pi@@vps`.
            [l, p, h] if !l.is_empty() && !h.is_empty() && !l.contains('.') => {
                (*l, (!p.is_empty()).then_some(*p), Some(*h))
            }
            _ => return Err(bad()),
        };
        if left.contains('.') {
            return Ok(Address::Endpoint {
                name: left.to_owned(),
                host: right.map(str::to_owned),
            });
        }
        match left.parse::<AgentKind>() {
            Ok(kind) => Ok(Address::Kind {
                kind,
                project: right.map(str::to_owned),
                host: host.map(str::to_owned),
            }),
            Err(_) if right.is_none() && host.is_none() => Ok(Address::Alias(left.to_owned())),
            Err(_) => Err(bad()),
        }
    }
}

impl Address {
    /// The paired host this address names, if any.
    pub fn host(&self) -> Option<&str> {
        match self {
            Address::Endpoint { host, .. } | Address::Kind { host, .. } => host.as_deref(),
            Address::Alias(_) => None,
        }
    }

    /// The same address with its host replaced (`None` makes it local).
    pub fn with_host(&self, h: Option<&str>) -> Address {
        let h = h.map(str::to_owned);
        match self.clone() {
            Address::Endpoint { name, .. } => Address::Endpoint { name, host: h },
            Address::Kind { kind, project, .. } => Address::Kind {
                kind,
                project,
                host: h,
            },
            a @ Address::Alias(_) => a,
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Endpoint { name, host: None } => f.write_str(name),
            Address::Endpoint {
                name,
                host: Some(h),
            } => write!(f, "{name}@{h}"),
            Address::Kind {
                kind,
                project,
                host,
            } => {
                write!(f, "{kind}")?;
                match (project, host) {
                    (None, None) => Ok(()),
                    (Some(p), None) => write!(f, "@{p}"),
                    (p, Some(h)) => write!(f, "@{}@{h}", p.as_deref().unwrap_or("")),
                }
            }
            Address::Alias(a) => f.write_str(a),
        }
    }
}

impl Serialize for Address {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageKind {
    Tell,
    Ask,
    Reply,
    Error,
}

/// Most refs one message carries.
pub const MAX_REFS: usize = 10;

/// A pointer to something the receiver can open instead of pasted content (DESIGN.md section
/// 5): exactly one of `path` (with optional `lines`), `commit` or `task`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A line or a range in `path`: `42` or `10-80`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// A file on the sender's host, which the receiver cannot open.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
}

impl Ref {
    pub fn validate(&self) -> Result<(), ProtoError> {
        let bad = |why: &str| Err(ProtoError::BadRef(why.to_owned()));
        let set = [&self.path, &self.commit, &self.task]
            .iter()
            .filter(|f| f.as_deref().is_some_and(|s| !s.trim().is_empty()))
            .count();
        if set != 1 {
            return bad("a ref has exactly one of path, commit or task");
        }
        if let Some(l) = &self.lines {
            if self.path.is_none() {
                return bad("lines go with a path");
            }
            let ok = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
            let valid = match l.split_once('-') {
                Some((a, b)) => ok(a) && ok(b),
                None => ok(l),
            };
            if !valid {
                return bad("lines is a line (42) or a range (10-80)");
            }
        }
        let long = [&self.path, &self.commit, &self.task]
            .iter()
            .any(|f| f.as_deref().is_some_and(|s| s.len() > 1024));
        if long {
            return bad("a ref is at most 1024 bytes");
        }
        Ok(())
    }

    /// One line for the receiver: `/repo/src/a.rs:10-80`, `commit 1a2b3c`, `task 0193...`.
    pub fn label(&self) -> String {
        let mut s = match (&self.path, &self.commit, &self.task) {
            (Some(p), _, _) => match &self.lines {
                Some(l) => format!("{p}:{l}"),
                None => p.clone(),
            },
            (None, Some(c), _) => format!("commit {c}"),
            (None, None, Some(t)) => format!("task {t}"),
            (None, None, None) => String::new(),
        };
        if self.remote {
            s.push_str(" (remote: not on this machine)");
        }
        s
    }
}

/// Refs as the short list shown under a message's text, or nothing.
pub fn refs_block(refs: &[Ref]) -> String {
    if refs.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = refs.iter().map(|r| format!("- {}", r.label())).collect();
    format!("\nRefs:\n{}", lines.join("\n"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<Ref>,
}

/// How an answer that is not plain `ok` is meant (DESIGN.md section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyStatus {
    /// The receiver will not do it; the text says why.
    Declined,
    /// The receiver cannot now; the text says when or who else.
    Busy,
}

impl ReplyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ReplyStatus::Declined => "declined",
            ReplyStatus::Busy => "busy",
        }
    }
}

/// What form an ask wants its answer in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Expects {
    /// A JSON value in the reply's `data`.
    Json,
}

/// Where an ask is (DESIGN.md section 5.1). It only moves forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AskState {
    Queued,
    Delivered,
    Read,
    Answered,
    Failed,
}

impl AskState {
    pub fn as_str(self) -> &'static str {
        match self {
            AskState::Queued => "queued",
            AskState::Delivered => "delivered",
            AskState::Read => "read",
            AskState::Answered => "answered",
            AskState::Failed => "failed",
        }
    }

    fn rank(self) -> u8 {
        match self {
            AskState::Queued => 0,
            AskState::Delivered => 1,
            AskState::Read => 2,
            AskState::Answered | AskState::Failed => 3,
        }
    }

    /// Whether going from `self` to `next` is a step forward. An ended ask stays as it ended.
    pub fn advances_to(self, next: AskState) -> bool {
        next.rank() > self.rank()
    }

    pub fn is_open(self) -> bool {
        self.rank() < 3
    }
}

impl FromStr for AskState {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [
            AskState::Queued,
            AskState::Delivered,
            AskState::Read,
            AskState::Answered,
            AskState::Failed,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
        .ok_or_else(|| ProtoError::BadState(s.to_owned()))
    }
}

/// The JSON value in an answer's text: the whole text, else its last fenced `json` block.
pub fn json_in(text: &str) -> Option<serde_json::Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str(t) {
        return Some(v);
    }
    let start = t.rfind("```json")?;
    let body = &t[start + "```json".len()..];
    let end = body.find("```")?;
    serde_json::from_str(body[..end].trim()).ok()
}

/// One message, local or remote. DESIGN.md section 5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: Uuid,
    pub thread: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Uuid>,
    pub from: Address,
    pub to: Address,
    pub kind: MessageKind,
    pub hops: u8,
    pub ttl_s: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(default, skip_serializing_if = "is_default_model")]
    pub model: ModelChoice,
    pub body: Body,
    /// An ask: the form the answer should take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expects: Option<Expects>,
    /// An ask expecting json: a short hint of the shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    /// An ask: seconds after `created_at` at which it fails with code `timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_s: Option<u32>,
    /// A reply that is not plain ok.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ReplyStatus>,
    /// A reply's structured answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    /// A reply: what the daemon found wrong with it, such as no valid data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// An error: its stable reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

fn is_default_model(m: &ModelChoice) -> bool {
    m.tier.is_none() && m.model.is_none()
}

impl Envelope {
    /// Start a new thread: the first message's id is the thread id.
    pub fn new(from: Address, to: Address, kind: MessageKind, text: impl Into<String>) -> Self {
        let id = Uuid::now_v7();
        Envelope {
            id,
            thread: id,
            reply_to: None,
            from,
            to,
            kind,
            hops: 0,
            ttl_s: Limits::default().ttl_s,
            created_at: OffsetDateTime::now_utc(),
            model: ModelChoice::default(),
            body: Body {
                text: text.into(),
                refs: Vec::new(),
            },
            expects: None,
            shape: None,
            deadline_s: None,
            status: None,
            data: None,
            note: None,
            code: None,
        }
    }

    /// A reply on the same thread, addressed back to the sender, one hop further.
    pub fn reply(&self, from: Address, text: impl Into<String>) -> Self {
        let mut r = Envelope::new(from, self.from.clone(), MessageKind::Reply, text);
        r.thread = self.thread;
        r.reply_to = Some(self.id);
        r.hops = self.hops.saturating_add(1);
        r.ttl_s = self.ttl_s;
        r
    }

    /// An error on the same thread, back to the sender, with its stable `code`.
    pub fn error(&self, from: Address, code: &str, text: impl Into<String>) -> Self {
        let mut e = self.reply(from, text);
        e.kind = MessageKind::Error;
        e.code = Some(code.to_owned());
        e
    }

    pub fn is_expired(&self, now: OffsetDateTime) -> bool {
        now - self.created_at > time::Duration::seconds(i64::from(self.ttl_s))
    }

    /// When an ask with `deadline_s` fails with code `timeout`.
    pub fn deadline(&self) -> Option<OffsetDateTime> {
        self.deadline_s
            .map(|s| self.created_at + time::Duration::seconds(i64::from(s)))
    }
}

/// Hard limits from DESIGN.md section 10, enforced by the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_hops: u8,
    pub max_wakes_per_thread: u16,
    pub max_concurrent_wakes: u16,
    pub wake_wall_s: u32,
    pub ttl_s: u32,
    /// How deep workers may supervise workers: 1 is a worker whose supervisor is not one.
    pub max_depth: u16,
    /// Live workers one supervisor may have.
    pub max_workers_per_supervisor: u16,
    /// Live workers on this machine.
    pub max_workers: u16,
    /// Tokens the workers under one root supervisor may use before it gets no more spawns or
    /// dispatches. `None` is no budget.
    pub subtree_token_budget: Option<u64>,
    /// What the budget is of: a day's tokens, or all a root supervisor ever used.
    pub budget_window: BudgetWindow,
    /// A script's CPU time, in milliseconds; time spent awaiting workers does not count
    /// (DESIGN.md 16.34).
    pub script_cpu_ms: u32,
    /// `fleetos` calls one script may make.
    pub script_calls: u32,
    /// How long a script may run, waits included.
    pub script_wall_s: u32,
    /// Scripts one caller may have running at once.
    pub script_runs: u16,
}

/// The time `subtree_token_budget` covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetWindow {
    /// The turns that ended since local midnight: the budget is per day.
    #[default]
    Day,
    /// Every turn the store holds: the usage never resets.
    Total,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_hops: 6,
            max_wakes_per_thread: 10,
            max_concurrent_wakes: 2,
            wake_wall_s: 15 * 60,
            ttl_s: 60 * 60,
            max_depth: 3,
            max_workers_per_supervisor: 6,
            max_workers: 10,
            subtree_token_budget: None,
            budget_window: BudgetWindow::Day,
            script_cpu_ms: 10_000,
            script_calls: 200,
            script_wall_s: 4 * 60 * 60,
            script_runs: 3,
        }
    }
}

impl Limits {
    pub fn check_hops(&self, env: &Envelope) -> Result<(), ProtoError> {
        if env.hops > self.max_hops {
            return Err(ProtoError::HopLimit {
                hops: env.hops,
                max: self.max_hops,
            });
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("unknown agent kind: {0}")]
    UnknownKind(String),
    #[error("unknown permissions mode: {0}")]
    UnknownPermissions(String),
    #[error("bad address: {0:?}")]
    BadAddress(String),
    #[error("hop limit: {hops} > {max}")]
    HopLimit { hops: u8, max: u8 },
    #[error("bad ref: {0}")]
    BadRef(String),
    #[error("unknown ask state: {0}")]
    BadState(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_round_trip_and_default_to_ask() {
        assert_eq!(Permissions::default(), Permissions::Ask);
        for p in [
            Permissions::Bypass,
            Permissions::Auto,
            Permissions::Worktree,
            Permissions::Ask,
        ] {
            assert_eq!(p.to_string().parse::<Permissions>(), Ok(p));
        }
        assert_eq!(
            "nope".parse::<Permissions>(),
            Err(ProtoError::UnknownPermissions("nope".into()))
        );
    }

    fn addr(s: &str) -> Address {
        s.parse().expect("valid address")
    }

    #[test]
    fn parses_every_address_form() {
        assert_eq!(
            addr("claude.fleetos.1"),
            Address::Endpoint {
                name: "claude.fleetos.1".into(),
                host: None
            }
        );
        assert_eq!(
            addr("opencode.x.2@vps"),
            Address::Endpoint {
                name: "opencode.x.2".into(),
                host: Some("vps".into())
            }
        );
        assert_eq!(
            addr("codex@fleetos"),
            Address::Kind {
                kind: AgentKind::Codex,
                project: Some("fleetos".into()),
                host: None
            }
        );
        assert_eq!(
            addr("pi"),
            Address::Kind {
                kind: AgentKind::Pi,
                project: None,
                host: None
            }
        );
        assert_eq!(
            addr("pi@@vps"),
            Address::Kind {
                kind: AgentKind::Pi,
                project: None,
                host: Some("vps".into())
            }
        );
        assert_eq!(addr("pi@fleetos@vps").host(), Some("vps"));
        assert_eq!(addr("reviewer"), Address::Alias("reviewer".into()));
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in [
            "",
            "@x",
            "pi@",
            "a@b@c",
            "reviewer@fleetos",
            "pi@x@",
            "a.b@c@d",
            "pi@a@b@c",
        ] {
            assert!(bad.parse::<Address>().is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn address_display_round_trips() {
        for s in [
            "claude.fleetos.1",
            "opencode.x.2@vps",
            "codex@fleetos",
            "pi",
            "pi@@vps",
            "pi@fleetos@vps",
            "reviewer",
        ] {
            assert_eq!(addr(s).to_string(), s);
        }
    }

    #[test]
    fn envelope_json_round_trips() {
        let mut env = Envelope::new(
            addr("claude.fleetos.1"),
            addr("codex@fleetos"),
            MessageKind::Ask,
            "review",
        );
        env.model.tier = Some(Tier::Fast);
        let json = serde_json::to_string(&env).expect("serialize");
        assert!(json.contains(r#""to":"codex@fleetos""#), "{json}");
        assert!(json.contains(r#""tier":"fast""#), "{json}");
        let back: Envelope = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, env);
    }

    #[test]
    fn reply_stays_on_thread_and_counts_a_hop() {
        let ask = Envelope::new(addr("claude.fleetos.1"), addr("pi"), MessageKind::Ask, "q");
        let rep = ask.reply(addr("pi.fleetos.1"), "a");
        assert_eq!(rep.thread, ask.thread);
        assert_eq!(rep.reply_to, Some(ask.id));
        assert_eq!(rep.to, ask.from);
        assert_eq!(rep.hops, 1);
        assert_eq!(rep.kind, MessageKind::Reply);
    }

    #[test]
    fn hop_limit_rejects_runaway_threads() {
        let limits = Limits::default();
        let mut env = Envelope::new(addr("pi"), addr("claude"), MessageKind::Ask, "q");
        env.hops = limits.max_hops;
        assert!(limits.check_hops(&env).is_ok());
        env.hops += 1;
        assert_eq!(
            limits.check_hops(&env),
            Err(ProtoError::HopLimit { hops: 7, max: 6 })
        );
    }

    #[test]
    fn ask_state_only_moves_forward() {
        use AskState::*;
        assert!(Queued.advances_to(Delivered));
        assert!(Queued.advances_to(Read));
        assert!(Read.advances_to(Answered));
        assert!(Delivered.advances_to(Failed));
        assert!(!Read.advances_to(Delivered));
        assert!(!Answered.advances_to(Failed));
        assert!(!Failed.advances_to(Answered));
        assert!(Read.is_open() && !Answered.is_open() && !Failed.is_open());
        for s in [Queued, Delivered, Read, Answered, Failed] {
            assert_eq!(s.as_str().parse::<AskState>(), Ok(s));
        }
        assert!("lost".parse::<AskState>().is_err());
    }

    #[test]
    fn a_ref_names_one_thing_and_reads_as_one_line() {
        let path = Ref {
            path: Some("/r/a.rs".into()),
            lines: Some("10-80".into()),
            ..Ref::default()
        };
        assert_eq!(path.validate(), Ok(()));
        assert_eq!(path.label(), "/r/a.rs:10-80");
        let commit = Ref {
            commit: Some("1a2b3c".into()),
            ..Ref::default()
        };
        assert_eq!(commit.label(), "commit 1a2b3c");
        let remote = Ref {
            remote: true,
            ..path.clone()
        };
        assert_eq!(
            remote.label(),
            "/r/a.rs:10-80 (remote: not on this machine)"
        );
        for bad in [
            Ref::default(),
            Ref {
                commit: Some("c".into()),
                task: Some("t".into()),
                ..Ref::default()
            },
            Ref {
                commit: Some("c".into()),
                lines: Some("3".into()),
                ..Ref::default()
            },
            Ref {
                lines: Some("a-b".into()),
                ..path.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        assert_eq!(
            refs_block(&[path, commit]),
            "\nRefs:\n- /r/a.rs:10-80\n- commit 1a2b3c"
        );
        assert_eq!(refs_block(&[]), "");
    }

    #[test]
    fn json_is_read_from_the_whole_text_or_its_last_json_block() {
        assert_eq!(json_in(" {\"a\":1} "), Some(serde_json::json!({"a": 1})));
        assert_eq!(
            json_in("Here:\n```json\n[1]\n```\nand\n```json\n{\"ok\":true}\n```\ndone"),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(json_in("no data here"), None);
        assert_eq!(json_in("```json\n{broken\n```"), None);
    }

    #[test]
    fn new_fields_round_trip_and_unset_ones_stay_out() {
        let ask = Envelope::new(addr("pi.w.1"), addr("claude"), MessageKind::Ask, "q");
        let json = serde_json::to_string(&ask).expect("serialize");
        for absent in [
            "expects",
            "deadline_s",
            "status",
            "data",
            "note",
            "code",
            "refs",
        ] {
            assert!(!json.contains(absent), "{absent} in {json}");
        }
        let mut rep = ask.reply(addr("claude.w.1"), "no");
        rep.status = Some(ReplyStatus::Declined);
        rep.data = Some(serde_json::json!({"ok": false}));
        let back: Envelope =
            serde_json::from_str(&serde_json::to_string(&rep).expect("ser")).expect("de");
        assert_eq!(back, rep);
        let err = ask.error(addr("claude.w.1"), "timeout", "too late");
        assert_eq!(err.kind, MessageKind::Error);
        assert_eq!(err.code.as_deref(), Some("timeout"));
        assert_eq!(err.reply_to, Some(ask.id));
    }

    #[test]
    fn an_ask_with_expects_refs_and_a_deadline_round_trips() {
        let mut ask = Envelope::new(addr("pi.w.1"), addr("claude"), MessageKind::Ask, "check it");
        ask.expects = Some(Expects::Json);
        ask.shape = Some("{ok: bool}".into());
        ask.body.refs.push(Ref {
            commit: Some("abc".into()),
            ..Ref::default()
        });
        ask.deadline_s = Some(5);
        let json = serde_json::to_string(&ask).expect("ser");
        assert!(json.contains(r#""expects":"json""#), "{json}");
        assert!(json.contains(r#""refs":[{"commit":"abc"}]"#), "{json}");
        let back: Envelope = serde_json::from_str(&json).expect("de");
        assert_eq!(back, ask);
        assert_eq!(
            ask.deadline(),
            Some(ask.created_at + time::Duration::seconds(5))
        );
    }

    #[test]
    fn expiry_uses_ttl() {
        let env = Envelope::new(addr("pi"), addr("claude"), MessageKind::Tell, "x");
        assert!(!env.is_expired(env.created_at));
        let later = env.created_at + time::Duration::seconds(i64::from(env.ttl_s) + 1);
        assert!(env.is_expired(later));
    }
}
