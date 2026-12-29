//! Which of the user's own MCP servers a worker starts (DESIGN.md section 9.9): none, besides
//! those `[workers] mcp` names. Every other server costs each spawn its start and each turn its
//! tool definitions. Each kind has its own config and its own way to leave a server out.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use fleetos_proto::AgentKind;
use fleetos_workers::UserMcp;
use serde_json::{Map, Value, json};

/// Where the CLIs keep their configs: the daemon's environment, which the workers get too.
pub(super) struct Env<'a> {
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
}

impl Env<'_> {
    fn home(&self) -> PathBuf {
        PathBuf::from((self.var)("HOME").unwrap_or_default())
    }

    /// The directory `var` names, else `fallback` under the home directory.
    fn dir(&self, var: &str, fallback: &str) -> PathBuf {
        match (self.var)(var).filter(|v| !v.is_empty()) {
            Some(dir) => dir.into(),
            None => self.home().join(fallback),
        }
    }
}

/// What a worker of `kind` in `cwd` is to be told, and messages for the spawn reply: why each
/// name in `keep` that its config does not have is left out, and, for claude, how the kept
/// servers' tools get allowed. Claude's definitions of the kept servers go to `file`, which
/// only the user can read, as they may hold tokens that must not show in a process list. With
/// `allow` (`[workers] mcp_allow`), claude is also told to allow every tool of those servers.
pub(super) fn plan(
    env: &Env,
    kind: AgentKind,
    cwd: &Path,
    keep: &[String],
    allow: bool,
    file: &Path,
) -> std::io::Result<(UserMcp, Vec<String>)> {
    // fleetos is attached apart from these, or comes with the kind's own config.
    let keep: BTreeSet<&str> = keep
        .iter()
        .map(String::as_str)
        .filter(|name| *name != "fleetos")
        .collect();
    let mut plan = UserMcp::default();
    let mut connectors = BTreeSet::new();
    let found: BTreeSet<String> = match kind {
        AgentKind::Claude => {
            let (servers, ever) = claude_servers(env, cwd);
            connectors = ever;
            let kept: Map<String, Value> = servers
                .iter()
                .filter(|(name, _)| keep.contains(name.as_str()))
                .map(|(name, server)| (name.clone(), server.clone()))
                .collect();
            if !kept.is_empty() {
                write_private(file, &json!({ "mcpServers": kept }))?;
                plan.config = Some(file.to_owned());
                if allow {
                    plan.allow = kept.keys().cloned().collect();
                }
            }
            servers.into_keys().collect()
        }
        AgentKind::Codex => codex_servers(env),
        AgentKind::Opencode => opencode_servers(env, cwd),
        AgentKind::Pi => {
            let (own, project) = pi_servers(env, cwd, &keep, &agent_dir(file), &mut plan)?;
            // Those of its own config that are left out are gone from its copy; a project's
            // can only have their tools hidden.
            plan.off = project
                .iter()
                .filter(|name| *name != "fleetos" && !keep.contains(name.as_str()))
                .cloned()
                .collect();
            let missing = keep
                .into_iter()
                .filter(|name| !own.contains(*name) && !project.contains(*name))
                .map(|name| why_missing(kind, name, &connectors))
                .collect();
            return Ok((plan, missing));
        }
        // `agy acp` and `agentos acp` have no way to leave a configured server out for one run.
        AgentKind::Agy | AgentKind::Agentos => return Ok((plan, Vec::new())),
    };
    if kind != AgentKind::Claude {
        plan.off = found
            .iter()
            .filter(|name| *name != "fleetos" && !keep.contains(name.as_str()))
            .cloned()
            .collect();
    }
    let mut missing: Vec<String> = keep
        .iter()
        .filter(|name| !found.contains(**name))
        .map(|name| why_missing(kind, name, &connectors))
        .collect();
    if kind == AgentKind::Claude && plan.config.is_some() && !allow {
        let tools: Vec<String> = keep
            .iter()
            .filter(|name| found.contains(**name))
            .map(|name| format!("mcp__{name}__..."))
            .collect();
        missing.push(format!(
            "tool calls of the kept MCP servers arrive as approval requests named {}; allow \
             them with `[policy] allow_tools` (exact names) or `[workers] mcp_allow = true` \
             in config.toml",
            tools.join(", ")
        ));
    }
    Ok((plan, missing))
}

/// What a worker of `kind` is told when it is to start every MCP server of the user's own
/// session (spawn `mcp: "all"`, DESIGN.md 16.32): nothing is left out, and a claude worker
/// starts without `--strict-mcp-config`, so it gets plugins' and claude.ai's servers too. With
/// `allow` (`[workers] mcp_allow`), every tool of each server it knows of is allowed, so an
/// unattended run is not denied them.
pub(super) fn all(
    env: &Env,
    kind: AgentKind,
    cwd: &Path,
    allow: bool,
) -> std::io::Result<(UserMcp, Vec<String>)> {
    let mut plan = UserMcp::default();
    if kind == AgentKind::Claude && allow {
        let (servers, connectors) = claude_servers(env, cwd);
        let mut tools: BTreeSet<String> = servers.into_keys().filter(|n| n != "fleetos").collect();
        // A claude.ai connector's tools are named mcp__claude_ai_<name, spaces as _>.
        tools.extend(connectors.iter().map(|c| format!("claude_ai_{}", connector_tool_name(c))));
        plan.allow = tools.into_iter().collect();
    }
    Ok((plan, Vec::new()))
}

/// `google calendar` as claude names its tools: `Google_Calendar`, from the name as the user's
/// config spells it, lowercased here, so each word's first letter goes up again.
fn connector_tool_name(lower: &str) -> String {
    lower
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("_")
}

/// Why `name` of `[workers] mcp` is not given to a worker of `kind`. Names only: nothing of a
/// server's definition goes into a message.
fn why_missing(kind: AgentKind, name: &str, connectors: &BTreeSet<String>) -> String {
    if kind != AgentKind::Claude {
        return format!("{name} (not in {}'s MCP config)", kind.as_str());
    }
    let lower = name.to_lowercase();
    let bare = lower.strip_prefix("claude.ai ").unwrap_or(&lower);
    if connectors.contains(bare) {
        format!("{name} (claude.ai connector, account side, cannot be passed to a headless worker)")
    } else if name.starts_with("plugin:") || name.starts_with("plugin_") {
        format!("{name} (plugin server, account side, cannot be passed to a headless worker)")
    } else {
        format!("{name} (not in .claude.json user or project scope, nor .mcp.json)")
    }
}

/// The config directory of its own a pi worker gets, beside its file of kept servers. Removed,
/// with that file, when the worker exits.
pub(super) fn agent_dir(file: &Path) -> PathBuf {
    file.with_extension("pi")
}

/// A file of mode 0600 in a directory of mode 0700.
fn write_private(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    // A new file, so the mode is the one asked for.
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(value.to_string().as_bytes())
}

/// A JSON file, which may have comments and trailing commas. `Null` when it cannot be read.
fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str(&plain_json(&text)).unwrap_or(Value::Null)
}

/// JSON with comments, as opencode writes its configs, made plain.
fn plain_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if quoted {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => while chars.next_if(|c| *c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut star = false;
                for c in chars.by_ref() {
                    if star && c == '/' {
                        break;
                    }
                    star = c == '*';
                }
            }
            ('}' | ']', _) => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.remove(kept - 1);
                }
                out.push(c);
            }
            _ => {
                quoted = c == '"';
                out.push(c);
            }
        }
    }
    out
}

/// The entries of the object at `pointer`.
fn entries(value: &Value, pointer: &str) -> Vec<(String, Value)> {
    let found = value.pointer(pointer).and_then(Value::as_object);
    let found = found.into_iter().flatten();
    found.map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Claude's servers: those of the user scope, over them the project scope (`.mcp.json` of
/// `cwd` and each directory above it, the nearest winning), over them the local scope of
/// `cwd` or the nearest directory above it in `.claude.json`, which is where claude keeps the
/// ones added for one project. Entries stay as written. Also the lowercase names of the
/// claude.ai connectors the account has used, which a headless worker cannot be given.
fn claude_servers(env: &Env, cwd: &Path) -> (BTreeMap<String, Value>, BTreeSet<String>) {
    let file = match (env.var)("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(".claude.json"),
        None => env.home().join(".claude.json"),
    };
    let config = read_json(&file);
    let mut servers: BTreeMap<String, Value> =
        entries(&config, "/mcpServers").into_iter().collect();
    let dirs: Vec<&Path> = cwd.ancestors().collect();
    for dir in dirs.into_iter().rev() {
        servers.extend(entries(&read_json(&dir.join(".mcp.json")), "/mcpServers"));
    }
    let projects = config.get("projects");
    let local = cwd.ancestors().find_map(|dir| {
        let project = projects?.get(dir.to_str()?)?;
        Some(entries(project, "/mcpServers"))
    });
    servers.extend(local.into_iter().flatten());
    let ever: Vec<String> = match config.get("claudeAiMcpEverConnected") {
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::Object(names)) => names.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let connectors = ever
        .iter()
        .map(|name| name.to_lowercase())
        .map(|name| {
            name.strip_prefix("claude.ai ")
                .map_or(name.clone(), str::to_owned)
        })
        .collect();
    (servers, connectors)
}

fn codex_servers(env: &Env) -> BTreeSet<String> {
    let file = env.dir("CODEX_HOME", ".codex").join("config.toml");
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let config: toml::Table = text.parse().unwrap_or_default();
    let servers = config.get("mcp_servers").and_then(toml::Value::as_table);
    let names = servers.into_iter().flat_map(|t| t.keys().cloned());
    // The name goes into a dotted `-c` key, which takes no quoting.
    names
        .filter(|n| {
            n.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
        })
        .collect()
}

fn opencode_servers(env: &Env, cwd: &Path) -> BTreeSet<String> {
    let dir = env.dir("XDG_CONFIG_HOME", ".config").join("opencode");
    let own = ["opencode.json", "opencode.jsonc", "config.json"].map(|f| dir.join(f));
    let project = ["opencode.json", "opencode.jsonc"].map(|f| cwd.join(f));
    own.iter()
        .chain(&project)
        .flat_map(|file| entries(&read_json(file), "/mcp"))
        .map(|(name, _)| name)
        .collect()
}

/// The names in pi's own `mcp.json` and in the project's. When its own has servers that are
/// not kept, `dir` becomes a copy of its config directory without them, set in `plan`: a link
/// to each entry (auth, settings, sessions, extensions) and an `mcp.json` of only those kept.
/// pi has no way to leave a server out of one run, and hiding its tools still starts it.
fn pi_servers(
    env: &Env,
    cwd: &Path,
    keep: &BTreeSet<&str>,
    dir: &Path,
    plan: &mut UserMcp,
) -> std::io::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let own_dir = env.dir("PI_CODING_AGENT_DIR", ".pi/agent");
    let mut own_config = read_json(&own_dir.join("mcp.json"));
    let own: BTreeSet<String> = entries(&own_config, "/mcpServers")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let project = entries(&read_json(&cwd.join(".pi/mcp.json")), "/mcpServers");
    let project = project.into_iter().map(|(name, _)| name).collect();
    let dropped = own
        .iter()
        .any(|n| n != "fleetos" && !keep.contains(n.as_str()));
    if dropped
        && let Some(servers) = own_config
            .get_mut("mcpServers")
            .and_then(Value::as_object_mut)
    {
        servers.retain(|name, _| name == "fleetos" || keep.contains(name.as_str()));
        if dir.symlink_metadata().is_ok() {
            // Links and one file of the last run: removing it follows none of the links.
            std::fs::remove_dir_all(dir)?;
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        for entry in std::fs::read_dir(&own_dir)? {
            let name = entry?.file_name();
            if name != "mcp.json" {
                std::os::unix::fs::symlink(own_dir.join(&name), dir.join(&name))?;
            }
        }
        write_private(&dir.join("mcp.json"), &own_config)?;
        plan.agent_dir = Some(dir.to_owned());
    }
    Ok((own, project))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A home with `files` in it, and the plan for a worker of `kind` in its `work/sub`.
    fn planned(
        files: &[(&str, &str)],
        kind: AgentKind,
        keep: &[&str],
    ) -> (UserMcp, Vec<String>, tempfile::TempDir) {
        planned_allowing(files, kind, keep, false)
    }

    fn planned_allowing(
        files: &[(&str, &str)],
        kind: AgentKind,
        keep: &[&str],
        allow: bool,
    ) -> (UserMcp, Vec<String>, tempfile::TempDir) {
        let home = tempfile::tempdir().expect("tempdir");
        let at = home.path().display().to_string();
        for (name, text) in files {
            let path = home.path().join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text.replace("$HOME", &at)).expect("write");
        }
        let var = |name: &str| (name == "HOME").then(|| OsString::from(&at));
        let keep: Vec<String> = keep.iter().map(|k| (*k).to_owned()).collect();
        let (plan, missing) = plan(
            &Env { var: &var },
            kind,
            &home.path().join("work/sub"),
            &keep,
            allow,
            &home.path().join("c/mcp/w.json"),
        )
        .expect("plan");
        (plan, missing, home)
    }

    const CLAUDE: &str = r#"{
      "mcpServers": { "memoryos": { "command": "m", "env": { "TOKEN": "t" } },
        "discord": { "command": "d" }, "fleetos": { "command": "c" } },
      "projects": { "$HOME/work": { "mcpServers": { "jira": { "url": "u" } } },
        "/elsewhere": { "mcpServers": { "other": { "command": "o" } } } }
    }"#;

    #[test]
    fn all_leaves_nothing_out_and_allows_every_server_and_connector() {
        let home = tempfile::tempdir().expect("home");
        let at = home.path().display().to_string();
        let config = CLAUDE.replace("$HOME", &at).replacen(
            "{\n",
            "{ \"claudeAiMcpEverConnected\": [\"claude.ai Slack\", \"claude.ai Google Calendar\"],\n",
            1,
        );
        std::fs::write(home.path().join(".claude.json"), config).expect("write");
        std::fs::create_dir_all(home.path().join("work/sub")).expect("dir");
        let var = |name: &str| (name == "HOME").then(|| OsString::from(&at));
        let cwd = home.path().join("work/sub");
        let (plan, missing) = all(&Env { var: &var }, AgentKind::Claude, &cwd, true).expect("all");
        assert!(missing.is_empty());
        assert_eq!(plan.config, None, "no file of kept servers: it starts its own");
        assert_eq!(
            plan.allow,
            ["claude_ai_Google_Calendar", "claude_ai_Slack", "discord", "jira", "memoryos"]
        );
        let (plan, _) = all(&Env { var: &var }, AgentKind::Claude, &cwd, false).expect("all");
        assert_eq!(plan, UserMcp::default(), "without mcp_allow its tools are asked");
        let (plan, _) = all(&Env { var: &var }, AgentKind::Codex, &cwd, true).expect("all");
        assert_eq!(plan.off, Vec::<String>::new(), "another kind keeps every server");
    }

    #[test]
    fn claude_gets_only_the_named_servers_in_a_private_file() {
        let (plan, missing, _home) = planned(&[(".claude.json", CLAUDE)], AgentKind::Claude, &[]);
        assert_eq!((plan, missing), (UserMcp::default(), Vec::new()));

        let keep = ["memoryos", "jira", "fleetos", "other", "nope"];
        let (plan, missing, _home) = planned(&[(".claude.json", CLAUDE)], AgentKind::Claude, &keep);
        // `other` is another project's.
        let unknown = "(not in .claude.json user or project scope, nor .mcp.json)";
        assert_eq!(
            missing[..2],
            [format!("nope {unknown}"), format!("other {unknown}")]
        );
        assert_eq!(missing.len(), 3, "and how to allow the kept servers' tools");
        assert!(
            missing[2].contains("mcp__jira__..., mcp__memoryos__..."),
            "{missing:?}"
        );
        assert!(missing[2].contains("mcp_allow"));
        assert_eq!(plan.allow, Vec::<String>::new());
        assert_eq!(plan.off, Vec::<String>::new());
        let file = plan.config.expect("a file");
        let mode = std::fs::metadata(&file).expect("file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            read_json(&file),
            json!({ "mcpServers": {
                "memoryos": { "command": "m", "env": { "TOKEN": "t" } },
                "jira": { "url": "u" },
            }})
        );
    }

    #[test]
    fn the_other_kinds_turn_off_what_is_not_named() {
        let files = [
            (
                ".codex/config.toml",
                "[mcp_servers.a]\ncommand = \"x\"\n[mcp_servers.b]\ncommand = \"x\"\n\
                 [mcp_servers.fleetos]\ncommand = \"x\"\n",
            ),
            (
                ".config/opencode/opencode.jsonc",
                "{ // servers\n \"mcp\": { \"a\": {}, /* b */ \"b\": {}, \"fleetos\": {}, }, }",
            ),
        ];
        for kind in [AgentKind::Codex, AgentKind::Opencode] {
            let (plan, missing, _home) = planned(&files, kind, &["b", "c"]);
            assert_eq!(plan.off, ["a"], "{kind:?}");
            assert_eq!(plan.config, None);
            assert_eq!(
                missing,
                [format!("c (not in {}'s MCP config)", kind.as_str())],
                "{kind:?}"
            );
        }
        let (plan, missing, _home) = planned(&files, AgentKind::Agy, &["c"]);
        assert_eq!((plan, missing), (UserMcp::default(), Vec::new()));
    }

    /// Measured 2026-11-30: a pi worker started all 33 servers of the user's `mcp.json`, as
    /// `--exclude-tools` only hides their tools.
    #[test]
    fn pi_gets_a_config_directory_whose_mcp_json_has_only_the_servers_kept() {
        let own = r#"{"autoEnableCodemode": false,
            "mcpServers": {"a": {"command": "a"}, "b": {"env": {"T": "t"}}, "fleetos": {"command": "c"}}}"#;
        let files = [
            (".pi/agent/mcp.json", own),
            (".pi/agent/settings.json", "{}"),
            (".pi/agent/extensions/fleetos.ts", "//"),
            ("work/sub/.pi/mcp.json", r#"{"mcpServers":{"p":{},"b":{}}}"#),
        ];
        let (plan, missing, home) = planned(&files, AgentKind::Pi, &["b", "c"]);
        assert_eq!(missing, ["c (not in pi's MCP config)"]);
        // A project's server can only be hidden.
        assert_eq!(plan.off, ["p"]);
        assert_eq!(plan.config, None);
        let dir = plan.agent_dir.expect("a directory of its own");
        assert_eq!(dir, home.path().join("c/mcp/w.pi"));
        let mode = std::fs::metadata(&dir).expect("dir").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(
            read_json(&dir.join("mcp.json")),
            json!({ "autoEnableCodemode": false,
                "mcpServers": { "b": { "env": { "T": "t" } }, "fleetos": { "command": "c" } } })
        );
        let mode = std::fs::metadata(dir.join("mcp.json"))
            .expect("file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // The rest is the user's own, linked, so a write there lands in the user's config.
        let own_dir = home.path().join(".pi/agent");
        for name in ["settings.json", "extensions"] {
            assert_eq!(
                std::fs::read_link(dir.join(name)).expect("a link"),
                own_dir.join(name)
            );
        }
        // The user's own mcp.json is untouched.
        assert_eq!(
            std::fs::read_to_string(own_dir.join("mcp.json")).expect("read"),
            own
        );

        // Keeping every server needs no directory.
        let (plan, _, _home) = planned(&files, AgentKind::Pi, &["a", "b"]);
        assert_eq!(plan.agent_dir, None);
    }

    #[test]
    fn claude_reads_project_mcp_json_between_user_and_local_scope() {
        let files = [
            (
                ".claude.json",
                r#"{"mcpServers": {"a": {"url": "user"}, "b": {"url": "user"}, "c": {"url": "user"}},
                    "projects": {"$HOME/work": {"mcpServers": {"c": {"url": "local"}}}}}"#,
            ),
            (
                ".mcp.json",
                r#"{"mcpServers": {"b": {"url": "home"}, "d": {"url": "home"}}}"#,
            ),
            (
                "work/.mcp.json",
                r#"{"mcpServers": {"b": {"url": "work"}, "c": {"url": "work"}}}"#,
            ),
            (
                "work/sub/.mcp.json",
                r#"{"mcpServers": {"e": {"url": "sub"}, "d": {"url": "sub"}}}"#,
            ),
        ];
        let (plan, missing, _home) = planned(&files, AgentKind::Claude, &["a", "b", "c", "d", "e"]);
        assert_eq!(missing.len(), 1, "only how to allow the tools: {missing:?}");
        assert_eq!(
            read_json(&plan.config.expect("a file")),
            json!({ "mcpServers": {
                "a": { "url": "user" }, "b": { "url": "work" }, "c": { "url": "local" },
                "d": { "url": "sub" }, "e": { "url": "sub" } } })
        );
    }

    #[test]
    fn missing_says_why_for_connectors_plugins_and_unknown_names_without_secrets() {
        let files = [(
            ".claude.json",
            r#"{"mcpServers": {"kept": {"env": {"TOKEN": "s3cret-value"}}},
                "claudeAiMcpEverConnected": ["claude.ai Atlassian", "Slack"]}"#,
        )];
        let keep = [
            "Atlassian",
            "claude.ai slack",
            "plugin:figma:figma",
            "bitbucket",
            "kept",
        ];
        let (_, missing, _home) = planned(&files, AgentKind::Claude, &keep);
        let account = "cannot be passed to a headless worker)";
        assert_eq!(
            missing[..4],
            [
                format!("Atlassian (claude.ai connector, account side, {account}"),
                "bitbucket (not in .claude.json user or project scope, nor .mcp.json)".to_owned(),
                format!("claude.ai slack (claude.ai connector, account side, {account}"),
                format!("plugin:figma:figma (plugin server, account side, {account}"),
            ]
        );
        assert!(!missing.join("\n").contains("s3cret-value"));
    }

    #[test]
    fn mcp_allow_lists_the_kept_servers_for_claude_and_drops_the_hint() {
        let keep = ["memoryos", "jira", "nope"];
        let (plan, missing, _home) =
            planned_allowing(&[(".claude.json", CLAUDE)], AgentKind::Claude, &keep, true);
        assert_eq!(plan.allow, ["jira", "memoryos"]);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].starts_with("nope ("));
    }

    #[test]
    fn comments_and_trailing_commas_are_taken_out_but_not_from_text() {
        let text = "{\"u\": \"http://x/*y*/\\\"//\", // gone\n \"l\": [1, 2,\n ], }";
        let value: Value = serde_json::from_str(&plain_json(text)).expect("json");
        assert_eq!(value, json!({ "u": "http://x/*y*/\"//", "l": [1, 2] }));
    }
}
