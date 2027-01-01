//! `$FLEETOS_HOME/config.toml`. Every field is optional; DESIGN.md sections 9.5, 9.8 and 10.
//!
//! ```toml
//! [daemon]              # DESIGN.md section 9.8
//! idle_exit_s = 600     # stop an auto-started daemon after this many idle seconds (0 disables)
//! restart_wait_s = 60   # longest to wait for a restart under way before starting a daemon
//!
//! [wake]
//! enabled = true        # wake an idle agent for an `ask` (never for a `tell`)
//! attach_mcp = true     # give woken claude/codex/opencode turns the fleetos tools
//! registered = ["agy", "pi"]  # kinds whose own MCP config has `fleetos mcp` (agy/pi mcp add)
//! warm_s = 300          # keep a woken claude up this long for the next ask (0: one-shot only)
//!
//! [limits]
//! max_concurrent_wakes = 2
//! wake_wall_s = 900
//! max_depth = 3                  # DESIGN.md section 10: workers supervising workers
//! max_workers_per_supervisor = 6 # live ones
//! max_workers = 10               # live ones on this machine
//! subtree_token_budget = 2000000 # tokens a day per root supervisor; unset by default: off
//! budget_window = "day"          # or "total": all the tokens ever, which never resets
//! script_cpu_ms = 10000          # DESIGN.md 16.34: a script's CPU time; awaiting workers is free
//! script_calls = 200             # fleetos calls one script may make
//! script_wall_s = 14400          # how long a script may run, waits included
//! script_runs = 3                # scripts one caller may have running at once
//!
//! [programs]            # absolute paths, when the daemon's PATH lacks a CLI
//! codex = "/opt/homebrew/bin/codex"
//!
//! [tiers]
//! allow_default_model = false  # true: a tier with no model runs the CLI's own default model
//!                              # (often its costliest) instead of refusing the spawn
//!
//! [tiers.pi]
//! fast = { model = "opencode-go/claude-haiku-5-5" }
//!
//! [defaults]
//! tier = "standard"
//!
//! [mesh]                # DESIGN.md section 12.1
//! listen = "0.0.0.0:7443"   # accept paired hosts here; no listener until a host is paired
//! workdir = "/home/me/work" # cwd for a bare kind woken by a remote ask (default $FLEETOS_HOME/work)
//!
//! [notify]              # DESIGN.md section 9.6: reach the human
//! # Run for each event of a `human` approvals task or a human-supervised (CLI) worker: a task
//! # ends, needs approval, or such a worker exits. The event is one JSON object on stdin:
//! # worker, task, kind (approval_needed, turn_ended, exited), text, and request_id or outcome
//! # when there is one. Killed after 30 s.
//! command = ["/home/me/bin/fleetos-notify"]
//!
//! [metrics]             # DESIGN.md section 16.6
//! keep_days = 30        # drop measures older than this, at start and once a day (0 keeps all)
//!
//! [workers]             # DESIGN.md section 9.9
//! # Workers start none of the MCP servers in the CLI's own config but these (and fleetos).
//! mcp = ["memoryos"]
//! mcp_allow = false     # true: claude may call every tool of those servers without asking
//! close_idle_s = 86400          # close a worker that had nothing to do for a day (0: never)
//! # These kinds run their real TUI, joinable with `fleetos attach`.
//! terminal = ["claude", "agy", "agentos"]
//!
//! [policy]              # DESIGN.md section 9.7: approval policy hold rules
//! # Permission mode of a spawn that names none: "ask" (the default), "worktree" or "auto".
//! # "bypass" is only ever an explicit choice of a spawn, so it is refused here.
//! default = "ask"
//! # Requests held for the supervisor under "worktree" and "auto". Three kinds of rule:
//! #   "cmd:<glob>"                    a shell command, words joined by spaces: "cmd:git push * main"
//! #   "mcp:<server-glob>:<tool-glob>" an MCP tool call: "mcp:*:*merge_pull_request*"
//! #   anything else                   a REGEX over the shell commands: "\\bsudo\\b"
//! # In a glob `*` is any text. A rule that does not compile holds every request until fixed.
//! # Setting hold replaces the built-in rules. [limits] and [policy] are read again on each
//! # spawn and approval request, so edits apply without a daemon restart.
//! hold = ["\\bgit\\s+push\\b", "cmd:kubectl *", "mcp:*:*merge_pull_request*"]
//! # Tool names allowed without asking, exactly or by a `*` glob. Default none.
//! allow_tools = ["mcp__memoryos__*", "mcp__plan__plan_read"]
//! ```

use std::collections::HashMap;
use std::path::Path;

use fleetos_proto::{AgentKind, Limits, ModelChoice, Permissions, Tier};
use serde::Deserialize;

/// A table by agent. A person's own agent whose file is broken does not make the config wrong.
fn by_agent<'de, D: serde::Deserializer<'de>, V: Deserialize<'de>>(d: D) -> Result<HashMap<AgentKind, V>, D::Error> {
    let by_id = HashMap::<String, V>::deserialize(d)?;
    let named = |(id, v): (String, V)| Ok((AgentKind::configured(&id).map_err(serde::de::Error::custom)?, v));
    by_id.into_iter().map(named).collect()
}

fn agents<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<AgentKind>, D::Error> {
    let ids = Vec::<String>::deserialize(d)?;
    ids.iter().map(|id| AgentKind::configured(id).map_err(serde::de::Error::custom)).collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WakeConfig {
    pub enabled: bool,
    pub attach_mcp: bool,
    /// Kinds the user registered `fleetos mcp` for in their own MCP config.
    #[serde(deserialize_with = "agents")]
    pub registered: Vec<AgentKind>,
    /// Seconds a woken agent's process is kept after its last turn, so the next ask to it
    /// skips the cold start (DESIGN.md section 16.9). 0 turns it off.
    pub warm_s: u64,
}

impl Default for WakeConfig {
    fn default() -> Self {
        WakeConfig {
            enabled: true,
            attach_mcp: true,
            registered: Vec::new(),
            warm_s: 300,
        }
    }
}

impl WakeConfig {
    /// Whether a woken turn of `kind` gets the fleetos tools.
    pub fn attaches(&self, kind: AgentKind) -> bool {
        self.attach_mcp
            && (fleetos_adapters::supports_mcp_attach(kind) || self.registered.contains(&kind))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TierModel {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub tier: Tier,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeshConfig {
    pub listen: Option<std::net::SocketAddr>,
    pub workdir: Option<std::path::PathBuf>,
}

/// The console page with a sign-in, for a server (specs/console-access.md). On when all of it is
/// set. `FLEETOS_GOOGLE_CLIENT_ID` and `FLEETOS_GOOGLE_CLIENT_SECRET` stand in for the two keys
/// when they are not in the file.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoginConfig {
    /// Where the page is reached, such as `https://fleetos.example.com`. A reverse proxy there
    /// passes requests on to `127.0.0.1:<port>`.
    pub url: String,
    pub google_client_id: String,
    pub google_client_secret: String,
    /// The Google addresses that may sign in. They run commands on every joined computer.
    pub owners: Vec<String>,
    pub port: u16,
    /// Where joined computers dial this one, `<host>:<port>`: the UDP address of `[mesh] listen`
    /// as they see it, not through an HTTP proxy.
    pub mesh_addr: Option<String>,
    /// Another OpenID Connect provider than Google, for tests.
    pub issuer: String,
}

impl Default for LoginConfig {
    fn default() -> Self {
        LoginConfig {
            url: String::new(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            owners: Vec::new(),
            port: 7480,
            mesh_addr: None,
            issuer: "https://accounts.google.com".into(),
        }
    }
}

impl std::fmt::Debug for LoginConfig {
    /// Without the secret, which must not reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginConfig").field("url", &self.url).finish_non_exhaustive()
    }
}

impl LoginConfig {
    /// The settings to serve the page with, none when no part is set, or what is missing or
    /// wrong (R-005). `env` reads the environment.
    pub fn ready(&self, env: impl Fn(&str) -> Option<String>) -> Result<Option<LoginConfig>, String> {
        let mut l = self.clone();
        for (value, name) in [
            (&mut l.google_client_id, "FLEETOS_GOOGLE_CLIENT_ID"),
            (&mut l.google_client_secret, "FLEETOS_GOOGLE_CLIENT_SECRET"),
        ] {
            if value.is_empty() {
                *value = env(name).unwrap_or_default();
            }
        }
        l.url = l.url.trim_end_matches('/').to_owned();
        for o in &mut l.owners {
            *o = o.trim().to_lowercase();
        }
        l.owners.retain(|o| !o.is_empty());
        let parts = [
            ("url", l.url.is_empty()),
            ("google_client_id", l.google_client_id.is_empty()),
            ("google_client_secret", l.google_client_secret.is_empty()),
            ("owners", l.owners.is_empty()),
        ];
        let missing: Vec<&str> = parts.iter().filter(|(_, m)| *m).map(|(n, _)| *n).collect();
        if missing.len() == parts.len() {
            return Ok(None);
        }
        if !missing.is_empty() {
            return Err(format!("[login] in config.toml is not complete, missing: {}", missing.join(", ")));
        }
        let host = l.url.strip_prefix("https://").or_else(|| {
            // Plain http only where nothing leaves this computer.
            let host = l.url.strip_prefix("http://")?;
            matches!(host.split(':').next(), Some("localhost" | "127.0.0.1")).then_some(host)
        });
        if host.is_none_or(|h| h.is_empty() || h.contains('/')) {
            return Err(format!(
                "[login] url must be https with no path, such as https://fleetos.example.com, not {}",
                l.url
            ));
        }
        Ok(Some(l))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    /// Program and arguments; empty means no notification.
    pub command: Vec<String>,
}

/// Approval policy settings (DESIGN.md section 9.7).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyConfig {
    /// The permission mode of a spawn that names none; unset means `ask`. Never `bypass`.
    #[serde(deserialize_with = "default_mode")]
    pub default: Option<Permissions>,
    /// Hold rules. An entry is a regex matched against what the shell runs, or `cmd:<glob>`
    /// over each command's argv, or `mcp:<server>:<tool-glob>`. Any match holds the request
    /// for the supervisor.
    pub hold: Vec<String>,
    /// Tool names the policy allows without asking, exactly or by a `*` glob.
    pub allow_tools: Vec<String>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        PolicyConfig {
            default: None,
            hold: default_hold_rules(),
            allow_tools: Vec::new(),
        }
    }
}

/// `[policy] default` as a mode that may be a default: bypass is a spawn's own choice.
fn default_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Permissions>, D::Error> {
    match Option::<Permissions>::deserialize(d)? {
        Some(Permissions::Bypass) => Err(serde::de::Error::custom(
            "[policy] default cannot be \"bypass\": bypass is chosen by a spawn, one worker at a time",
        )),
        mode => Ok(mode),
    }
}

/// The name of the built-in `gh` hold rule in the default `[policy] hold`: it holds every `gh`
/// command but five read-only ones (DESIGN.md section 16.39, specs/gh-read-only.md). Only an
/// entry spelled exactly so gives way to them; a user's own rule matching `gh` holds all it
/// matches.
pub const BUILTIN_GH: &str = "builtin:gh";

/// Default hold regexes for `[policy] hold` (DESIGN.md section 9.7).
pub fn default_hold_rules() -> Vec<String> {
    default_hold_rules_with_home(std::env::var("HOME").ok().as_deref())
}

pub(crate) fn default_hold_rules_with_home(home: Option<&str>) -> Vec<String> {
    let fleetos_rule = match home.filter(|h| !h.is_empty()) {
        Some(h) => {
            let escaped = regex::escape(h.trim_end_matches('/'));
            format!(
                r#"(?:^|[\s;|&(=:'"])(?:~|\$HOME|\$\{{HOME\}}|{escaped})/\.fleetos(?:/|$|[\s;|&)'":])"#
            )
        }
        None => {
            r#"(?:^|[\s;|&(=:'"])(?:~|\$HOME|\$\{HOME\})/\.fleetos(?:/|$|[\s;|&)'":])"#.to_owned()
        }
    };
    vec![
        r"\bgit\s+(?:-[Cc]\s+\S+\s+|--\S+(?:=\S+)?\s+)*push\b".into(),
        BUILTIN_GH.into(),
        r"\bsudo\b".into(),
        r"\b(?:curl|wget)\b[^;&\n]*\|\s*(?:\S*/)?(?:env\s+)?(?:ba|z|da|k|a)?sh\b".into(),
        r"\breset\b[^;\n]*--hard\b".into(),
        r#"\brm\s+(?:-[a-zA-Z0-9-]+\s+)*(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)(?:\s+-\S+)*\s+['"]?/"#
            .into(),
        r"\bkill\b".into(),
        r"\bpkill\b".into(),
        r"\bkillall\b".into(),
        r"\bssh\b".into(),
        r"\blaunchctl\b".into(),
        r"\bsystemctl\b".into(),
        fleetos_rule,
    ]
}

/// Daemon settings (DESIGN.md section 9.8).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    /// Seconds an auto-started daemon stays up with no connections, live workers, or running
    /// wakes. 0 disables idle exit.
    pub idle_exit_s: u64,
    /// Seconds a process that finds no daemon waits for a restart that is under way, before it
    /// starts one itself (specs/restart-environment.md). A restarter that died releases its lock
    /// at once; this only covers one that is alive and stuck.
    pub restart_wait_s: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig { idle_exit_s: 600, restart_wait_s: 60 }
    }
}

/// How long telemetry is kept (DESIGN.md section 16.6).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    /// Days of `metrics` rows to keep; 0 keeps every row.
    pub keep_days: u32,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        MetricsConfig { keep_days: 30 }
    }
}

/// What workers start with (DESIGN.md section 9.9), and how their tasks are kept going.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkersConfig {
    /// Names of servers in the CLI's own MCP config that workers keep.
    pub mcp: Vec<String>,
    /// Allow every tool of the servers in `mcp` without asking the supervisor (claude only,
    /// `--allowedTools mcp__<server>`). Default false: each call arrives as an approval
    /// request named `mcp__<server>__<tool>`, unless `[policy] allow_tools` lists it.
    pub mcp_allow: bool,
    /// A turn that failed on the API or the network for a moment is tried again after each of
    /// these pauses in turn; `[]` fails the task at once.
    pub retry_delays_s: Vec<u64>,
    /// A worker whose context is past this many tokens gets a warning with each dispatch:
    /// every turn pays to read all of it. `0` never warns.
    pub context_warn_tokens: u64,
    /// Steer a worker once it has taken this many tool calls in a task without changing a
    /// file, and mail its supervisor; mail again at twice as many. `0` is off. A dispatch's
    /// `max_steps_without_change` overrides it.
    pub max_steps_without_change: u32,
    /// A task whose final text has arrived but whose worker still waits on background jobs
    /// ends after this many seconds, and the jobs are stopped.
    pub background_wait_s: u64,
    /// A scheduled run's worker stays up this many seconds after its run ends, so a person can
    /// still attach, read or give it a follow-up, then exits; one busy then gets another full
    /// keep. `0` ends it at once (specs/schedule-keep.md).
    pub schedule_keep_s: u64,
    /// A worker that had nothing to do for this many seconds is closed; `0` never closes one
    /// (specs/web-console.md R-028). Read again when the file changes.
    pub close_idle_s: u64,
    /// Kinds whose workers run their real TUI in a terminal fleetosd holds, which a person can
    /// join with `fleetos attach`, rather than headless: `claude` and `agy` can.
    #[serde(deserialize_with = "agents")]
    pub terminal: Vec<AgentKind>,
    /// Options of the agent's own program for every worker of a kind (specs/agent-args.md).
    #[serde(deserialize_with = "by_agent")]
    pub args: HashMap<AgentKind, Vec<String>>,
    /// Those for a worker that runs its real screen in a terminal only.
    #[serde(deserialize_with = "by_agent")]
    pub terminal_args: HashMap<AgentKind, Vec<String>>,
}

impl Default for WorkersConfig {
    fn default() -> Self {
        WorkersConfig {
            mcp: Vec::new(),
            mcp_allow: false,
            retry_delays_s: vec![30, 60, 120],
            context_warn_tokens: 150_000,
            max_steps_without_change: 0,
            background_wait_s: 300,
            schedule_keep_s: 3600,
            close_idle_s: 0,
            terminal: Vec::new(),
            args: HashMap::new(),
            terminal_args: HashMap::new(),
        }
    }
}

/// `[tiers]`: which model each tier is, per kind, and what a tier with none does.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Tiers {
    /// Let a spawn whose tier has no model run the CLI's own default model, as the spawn's
    /// own `allow_default_model` does. Off: such a spawn is refused.
    #[serde(default)]
    pub allow_default_model: bool,
    #[serde(flatten, deserialize_with = "by_agent")]
    pub kinds: HashMap<AgentKind, HashMap<Tier, TierModel>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub daemon: DaemonConfig,
    pub metrics: MetricsConfig,
    pub workers: WorkersConfig,
    pub mesh: MeshConfig,
    pub login: LoginConfig,
    pub notify: NotifyConfig,
    pub policy: PolicyConfig,
    pub wake: WakeConfig,
    pub limits: Limits,
    #[serde(deserialize_with = "by_agent")]
    pub programs: HashMap<AgentKind, String>,
    /// kind -> tier -> model. Merged over the built-in tiers.
    pub tiers: Tiers,
    pub defaults: Defaults,
}

/// The tiers an agent's own definition names; one without them has none unless config.toml maps
/// the tier.
fn builtin(kind: AgentKind, tier: Tier) -> TierModel {
    let own = kind.agent().tiers.get(&tier).cloned().unwrap_or_default();
    TierModel { model: own.model, effort: own.effort }
}

impl Config {
    /// Missing file means defaults; a malformed file is an error, never silently ignored.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn model_for(&self, kind: AgentKind, choice: &ModelChoice) -> TierModel {
        let tier = choice.tier.unwrap_or(self.defaults.tier);
        let mapped = self
            .tiers
            .kinds
            .get(&kind)
            .and_then(|t| t.get(&tier))
            .cloned()
            .unwrap_or_else(|| builtin(kind, tier));
        TierModel {
            model: choice.model.clone().or(mapped.model),
            effort: choice.effort.clone().or(mapped.effort),
        }
    }

    pub fn program(&self, kind: AgentKind) -> String {
        self.programs
            .get(&kind)
            .cloned()
            .unwrap_or_else(|| kind.agent().worker_program().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: schedule-keep.AC-003
    // spec: console-access.AC-005
    #[test]
    fn a_login_is_on_only_when_all_of_it_is_set() {
        let login = |s: &str| toml::from_str::<Config>(s).expect("parse").login;
        let none = |_: &str| None;
        assert!(login("").ready(none).expect("nothing set").is_none());
        let e = login("[login]\ngoogle_client_id = \"x\"\n").ready(none).expect_err("a part");
        assert!(e.contains("url") && e.contains("google_client_secret") && e.contains("owners"), "{e}");
        assert!(!e.contains("google_client_id"), "{e}");
        let whole = |url: &str| {
            login(&format!(
                "[login]\nurl = \"{url}\"\ngoogle_client_id = \"x\"\nowners = [\"Ada@Example.com \"]\n"
            ))
        };
        let env = |n: &str| (n == "FLEETOS_GOOGLE_CLIENT_SECRET").then(|| "s3cret".to_owned());
        let l = whole("https://f.example.com/").ready(env).expect("whole").expect("on");
        assert_eq!((l.url.as_str(), l.google_client_secret.as_str()), ("https://f.example.com", "s3cret"));
        assert_eq!(l.owners, ["ada@example.com"]);
        assert!(!format!("{l:?}").contains("s3cret"));
        for bad in ["http://f.example.com", "https://f.example.com/x", "https://"] {
            assert!(whole(bad).ready(env).expect_err(bad).contains("https"), "{bad}");
        }
        assert!(whole("http://localhost:7480").ready(env).is_ok());
    }

    #[test]
    fn a_scheduled_runs_worker_is_kept_an_hour_by_default() {
        let cfg: Config = toml::from_str("").expect("parse");
        assert_eq!(cfg.workers.schedule_keep_s, 3600);
        let cfg: Config = toml::from_str("[workers]\nschedule_keep_s = 0\n").expect("parse");
        assert_eq!(cfg.workers.schedule_keep_s, 0);
    }

    #[test]
    fn tier_resolution_order() {
        let cfg: Config = toml::from_str(
            r#"
            [tiers.pi]
            fast = { model = "opencode-go/claude-haiku-5-5" }
            [tiers.claude]
            fast = { model = "claude-haiku-5-5" }
            [defaults]
            tier = "fast"
            "#,
        )
        .expect("parse");
        let none = ModelChoice::default();
        assert_eq!(
            cfg.model_for(AgentKind::Pi, &none).model.as_deref(),
            Some("opencode-go/claude-haiku-5-5")
        );
        // Config replaces the builtin entry whole, effort included.
        assert_eq!(cfg.model_for(AgentKind::Claude, &none).effort, None);
        let deep = ModelChoice {
            tier: Some(Tier::Deep),
            ..ModelChoice::default()
        };
        assert_eq!(
            cfg.model_for(AgentKind::Claude, &deep).model.as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(cfg.model_for(AgentKind::Codex, &deep), TierModel::default());
        let explicit = ModelChoice {
            tier: Some(Tier::Deep),
            model: Some("x".into()),
            effort: None,
        };
        let got = cfg.model_for(AgentKind::Claude, &explicit);
        assert_eq!(
            (got.model.as_deref(), got.effort.as_deref()),
            (Some("x"), Some("high"))
        );
        // spec: model-choice.R-002
        let effort = ModelChoice {
            tier: Some(Tier::Deep),
            model: None,
            effort: Some("max".into()),
        };
        let got = cfg.model_for(AgentKind::Claude, &effort);
        assert_eq!(
            (got.model.as_deref(), got.effort.as_deref()),
            (Some("claude-opus-5-5"), Some("max")),
            "the effort given wins over the tier's, the tier's model stays"
        );
    }

    #[test]
    fn tiers_allow_default_model_and_agy_builtins() {
        assert!(!Config::default().tiers.allow_default_model);
        let cfg: Config = toml::from_str(
            "[tiers]\nallow_default_model = true\n[tiers.pi]\nfast = { model = \"m\" }\n",
        )
        .expect("parse");
        assert!(cfg.tiers.allow_default_model);
        let fast = ModelChoice {
            tier: Some(Tier::Fast),
            ..ModelChoice::default()
        };
        assert_eq!(
            cfg.model_for(AgentKind::Pi, &fast).model.as_deref(),
            Some("m")
        );
        let agy = |tier| ModelChoice {
            tier: Some(tier),
            ..ModelChoice::default()
        };
        let got = |tier| {
            Config::default()
                .model_for(AgentKind::Agy, &agy(tier))
                .model
        };
        assert_eq!(got(Tier::Fast).as_deref(), Some("gemini-4-hydrogen-low"));
        assert_eq!(
            got(Tier::Standard).as_deref(),
            Some("gemini-4-carbon-medium")
        );
        assert_eq!(got(Tier::Deep).as_deref(), Some("gemini-4-neon-high"));
        assert!(toml::from_str::<Config>("[tiers]\nallow_default_model = 1\n").is_err());
    }

    #[test]
    fn policy_default_mode_is_never_bypass() {
        assert_eq!(Config::default().policy.default, None);
        let auto: Config = toml::from_str("[policy]\ndefault = \"auto\"\n").expect("parse");
        assert_eq!(auto.policy.default, Some(Permissions::Auto));
        assert!(toml::from_str::<Config>("[policy]\ndefault = \"bypass\"\n").is_err());
        assert!(toml::from_str::<Config>("[policy]\ndefault = \"nope\"\n").is_err());
    }

    #[test]
    fn defaults_without_a_file() {
        let cfg = Config::load(Path::new("/nonexistent/fleetos/config.toml")).expect("defaults");
        assert!(cfg.wake.enabled);
        assert_eq!(cfg.limits, Limits::default());
        assert_eq!(cfg.program(AgentKind::Agy), "agy");
        let std = cfg.model_for(AgentKind::Claude, &ModelChoice::default());
        assert_eq!(std.model.as_deref(), Some("claude-sonnet-5-5"));
    }

    #[test]
    fn supervision_limits_defaults_and_override() {
        let def = Config::default().limits;
        assert_eq!(
            (
                def.max_depth,
                def.max_workers_per_supervisor,
                def.max_workers
            ),
            (3, 6, 10)
        );
        assert_eq!(def.subtree_token_budget, None);
        assert_eq!(def.budget_window, fleetos_proto::BudgetWindow::Day);
        let total: Config = toml::from_str("[limits]\nbudget_window = \"total\"\n").expect("parse");
        assert_eq!(total.limits.budget_window, fleetos_proto::BudgetWindow::Total);
        assert!(toml::from_str::<Config>("[limits]\nbudget_window = \"week\"\n").is_err());
        let one: Config = toml::from_str("[limits]\nmax_depth = 5\n").expect("parse");
        assert_eq!(
            one.limits,
            Limits {
                max_depth: 5,
                ..Limits::default()
            }
        );
        let all: Config = toml::from_str(
            "[limits]\nmax_depth = 1\nmax_workers_per_supervisor = 2\nmax_workers = 4\n\
             subtree_token_budget = 5000\n",
        )
        .expect("parse");
        assert_eq!(
            all.limits,
            Limits {
                max_depth: 1,
                max_workers_per_supervisor: 2,
                max_workers: 4,
                subtree_token_budget: Some(5000),
                ..Limits::default()
            }
        );
        assert!(toml::from_str::<Config>("[limits]\nmax_workers = -1\n").is_err());
    }

    #[test]
    fn registered_kinds_get_the_fleetos_tools() {
        let cfg: Config = toml::from_str("[wake]\nregistered = [\"pi\"]\n").expect("parse");
        assert!(cfg.wake.attaches(AgentKind::Claude));
        assert!(cfg.wake.attaches(AgentKind::Pi));
        assert!(!cfg.wake.attaches(AgentKind::Agy));
        let off: Config = toml::from_str("[wake]\nattach_mcp = false\n").expect("parse");
        assert!(!off.wake.attaches(AgentKind::Claude));
    }

    #[test]
    fn workers_mcp_allow_defaults_off() {
        assert!(!Config::default().workers.mcp_allow);
        let cfg: Config =
            toml::from_str("[workers]\nmcp = [\"jira\"]\nmcp_allow = true\n").expect("parse");
        assert!(cfg.workers.mcp_allow);
        assert_eq!(cfg.workers.mcp, ["jira"]);
    }

    #[test]
    fn mesh_config() {
        let cfg: Config = toml::from_str("[mesh]\nlisten = \"0.0.0.0:7443\"\n").expect("parse");
        assert_eq!(cfg.mesh.listen.map(|a| a.port()), Some(7443));
        assert!(Config::default().mesh.listen.is_none());
        assert!(toml::from_str::<Config>("[mesh]\nlisten = \"nope\"\n").is_err());
    }

    #[test]
    fn rejects_unknown_kinds_and_tiers() {
        assert!(toml::from_str::<Config>("[tiers.gpt]\nfast = {}\n").is_err());
        assert!(toml::from_str::<Config>("[tiers.claude]\nturbo = {}\n").is_err());
    }

    #[test]
    fn policy_config_defaults_and_override() {
        let def = Config::default();
        assert!(!def.policy.hold.is_empty());
        let custom: Config = toml::from_str("[policy]\nhold = [\"custom-rule\"]\n").expect("parse");
        assert_eq!(custom.policy.hold, vec!["custom-rule"]);
        assert!(def.policy.allow_tools.is_empty() && custom.policy.allow_tools.is_empty());
        let tools: Config =
            toml::from_str("[policy]\nallow_tools = [\"mcp__memoryos__commit_facts\"]\n")
                .expect("parse");
        assert_eq!(
            tools.policy.allow_tools,
            vec!["mcp__memoryos__commit_facts"]
        );
        assert!(!tools.policy.hold.is_empty(), "the default hold rules stay");
        assert!(toml::from_str::<Config>("[policy]\nunknown = []\n").is_err());
    }

    #[test]
    fn daemon_config_defaults_and_override() {
        assert_eq!(Config::default().daemon.idle_exit_s, 600);
        let custom: Config = toml::from_str("[daemon]\nidle_exit_s = 15\n").expect("parse");
        assert_eq!(custom.daemon.idle_exit_s, 15);
        let disabled: Config = toml::from_str("[daemon]\nidle_exit_s = 0\n").expect("parse");
        assert_eq!(disabled.daemon.idle_exit_s, 0);
        assert!(toml::from_str::<Config>("[daemon]\nunknown = 1\n").is_err());
    }

    #[test]
    fn metrics_config_defaults_and_override() {
        assert_eq!(Config::default().metrics.keep_days, 30);
        let all: Config = toml::from_str("[metrics]\nkeep_days = 0\n").expect("parse");
        assert_eq!(all.metrics.keep_days, 0);
        assert!(toml::from_str::<Config>("[metrics]\nkeep = 1\n").is_err());
    }
}
