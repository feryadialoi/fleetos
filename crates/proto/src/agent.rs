//! What FleetOS knows of an agent (specs/own-agents.md): a definition, not code. The ones it comes
//! with are the files of `agents/`, in the form a person's own will have.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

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
    /// The agents FleetOS comes with.
    pub const ALL: [AgentKind; 6] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Agy,
        AgentKind::Opencode,
        AgentKind::Pi,
        AgentKind::Agentos,
    ];

    /// Every agent that can be named, in the order they are offered.
    pub fn all() -> Vec<AgentKind> {
        AgentKind::ALL.to_vec()
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }

    pub fn agent(self) -> &'static Agent {
        // A kind is only ever made for an id that has a definition.
        &BUILT_IN[self.0]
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
        AgentKind::all()
            .into_iter()
            .find(|k| k.0 == s)
            .ok_or_else(|| ProtoError::UnknownKind(s.to_owned()))
    }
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
    #[default]
    Acp,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    /// As people read it.
    pub name: String,
    /// The program, by name or path.
    pub run: String,
    #[serde(default)]
    pub driver: Driver,
    #[serde(default)]
    pub acp: Acp,
    /// The company behind its models. Without one it is read from a `provider/model` id.
    pub provider: Option<String>,
    /// Models of another company, by the start of their id.
    #[serde(default)]
    pub provider_of: BTreeMap<String, String>,
    /// One column in a feed, with its color of the 256.
    #[serde(default = "dot")]
    pub mark: String,
    pub color: Option<u8>,
    /// The efforts it takes beside its model.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// For one whose model ids carry the variant instead: how such an id is written.
    pub variant_id: Option<String>,
    /// The arguments that make it print its models.
    pub models: Option<Vec<String>>,
    /// Without a model named it runs the one its user chose, so no tier needs one.
    #[serde(default)]
    pub own_model: bool,
    #[serde(default)]
    pub tiers: HashMap<Tier, TierDefault>,
    #[serde(default)]
    pub tools: Tools,
    /// Asks its host before risky tool calls.
    #[serde(default = "yes")]
    pub asks: bool,
    /// Takes a correction inside a running turn.
    #[serde(default)]
    pub steers: bool,
    /// Can run its real screen as a worker.
    #[serde(default)]
    pub terminal: bool,
    /// Its process may be kept between two asks.
    #[serde(default)]
    pub warm: bool,
    /// Prints as it works, not one document at the end.
    #[serde(default = "yes")]
    pub streams: bool,
    /// An idle session of it is only woken through its terminal pane.
    #[serde(default)]
    pub pane_nudge: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierDefault {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// How an agent speaks ACP, where agents differ.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Acp {
    pub args: Vec<String>,
    /// Added when the worker is to run without asking.
    pub bypass_args: Vec<String>,
    /// It has no such flag: FleetOS allows its requests itself.
    pub bypass_here: bool,
    pub set_model: SetModel,
    /// Its requests name the tool apart from the title, which is the model's own words.
    pub tool_names: bool,
    pub config: Option<AcpConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetModel {
    /// The session option `model`.
    #[default]
    Option,
    /// `session/set_model`.
    Method,
}

/// Configuration it reads as JSON from an environment variable.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpConfig {
    pub env: String,
    /// What makes it ask before commands and edits, unless it is to run without asking.
    pub ask: Option<serde_json::Map<String, Value>>,
    /// The entry under `mcp` that switches a server of the user's off.
    pub server_off: Option<Value>,
}

fn yes() -> bool {
    true
}

fn dot() -> String {
    "•".into()
}

static BUILT_IN: LazyLock<HashMap<&'static str, Agent>> = LazyLock::new(|| {
    [
        ("claude", include_str!("../agents/claude.toml")),
        ("codex", include_str!("../agents/codex.toml")),
        ("agy", include_str!("../agents/agy.toml")),
        ("opencode", include_str!("../agents/opencode.toml")),
        ("pi", include_str!("../agents/pi.toml")),
        ("agentos", include_str!("../agents/agentos.toml")),
    ]
    .into_iter()
    .map(|(id, text)| (id, toml::from_str(text).unwrap_or_else(|e| panic!("agents/{id}.toml: {e}"))))
    .collect()
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_agent_fleetos_comes_with_has_a_definition() {
        for kind in AgentKind::ALL {
            let a = kind.agent();
            assert_eq!(a.run, kind.as_str());
            assert_eq!(a.mark.chars().count(), 1);
            assert_eq!(a.driver == Driver::Acp, !a.acp.args.is_empty(), "{kind}");
            assert_eq!(kind.as_str().parse::<AgentKind>().ok(), Some(kind));
            let json = serde_json::to_string(&kind).expect("json");
            assert_eq!(json, format!("\"{kind}\""));
            assert_eq!(serde_json::from_str::<AgentKind>(&json).ok(), Some(kind));
        }
        assert!("goose".parse::<AgentKind>().is_err());
        assert!(serde_json::from_str::<AgentKind>("\"Claude\"").is_err());
    }

    #[test]
    fn a_field_with_a_typo_is_no_definition() {
        let e = toml::from_str::<Agent>("name = \"X\"\nrun = \"x\"\nmodel = [\"list\"]").expect_err("typo");
        assert!(e.to_string().contains("unknown field `model`"), "{e}");
    }
}
