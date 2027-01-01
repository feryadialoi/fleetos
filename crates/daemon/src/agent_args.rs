//! Options of an agent's own program, given at a spawn or in `[workers] args` and
//! `terminal_args` (specs/agent-args.md): what may be given, and in which order a worker gets
//! them.

use fleetos_proto::AgentKind;
use serde_json::Value;

use crate::config::WorkersConfig;
use crate::rpc::RpcError;

const MOST: usize = 40;
const LONGEST: usize = 4096;

/// The method of a spawn that has options. A fleetosd from before them knows only `spawn`,
/// where it would start the agent without them, so it is asked by a name it refuses.
pub(crate) const SPAWN: &str = "spawn_args";

/// Whether the params of a `spawn` have options.
pub(crate) fn given_in(params: &Value) -> bool {
    match &params["args"] {
        Value::Null => false,
        Value::Array(list) => !list.is_empty(),
        _ => true,
    }
}

/// What to say when the other side answered `message` because it is from before options.
pub(crate) fn older(message: &str, host: Option<&str>) -> Option<String> {
    (message == format!("unknown method {SPAWN}")).then(|| match host {
        Some(host) => format!(
            "{host} runs an older FleetOS that cannot give an agent options of its program. \
             Update FleetOS there (`fleetos update`), or start it without them."
        ),
        None => "the fleetosd running here is older than this FleetOS and cannot give an agent \
                 options of its program: run `fleetos restart --when-idle` first"
            .to_owned(),
    })
}

/// Why `option` is not for a person to give to `kind`: FleetOS sets it, or it takes the asking
/// away. `value` is the word after it.
fn taken(kind: AgentKind, option: &str, value: Option<&str>) -> Option<&'static str> {
    const MODEL: &str = "choose the model with `model` (--model of `fleetos spawn`) or `tier`";
    const EFFORT: &str = "choose the effort with `effort` (--effort of `fleetos spawn`)";
    const SKIPS: &str = "it takes away the asking before tool calls: choose that with \
                         `permissions` (--permissions of `fleetos spawn`), where it is recorded";
    const SESSION: &str = "FleetOS sets the session, so that the worker goes on with its own";
    const SETTINGS: &str = "FleetOS sets the settings and MCP configuration of its workers \
                            ([workers] mcp, or `mcp` of the spawn)";
    const FORMAT: &str = "FleetOS sets how it talks to the program, its input and output format";

    let claude = kind == AgentKind::Claude;
    let codex = kind == AgentKind::Codex;
    // `--name=value` is `--name`.
    let name = match option.split_once('=') {
        Some((name, _)) if name.starts_with('-') => name,
        _ => option,
    };
    // `-mopus` is `-m opus`. A word such as pi's `-nc` is matched whole, by its own letters.
    let short = |letter: char| {
        name.strip_prefix('-').is_some_and(|rest| rest.starts_with(letter))
    };
    let why = match name {
        "--model" => MODEL,
        "--effort" | "--thinking" => EFFORT,
        "--dangerously-skip-permissions"
        | "--allow-dangerously-skip-permissions"
        | "--dangerously-bypass-approvals-and-sandbox"
        | "--dangerously-bypass-hook-trust"
        | "--yolo"
        | "--permission-mode"
        | "--permission-prompt-tool"
        | "--permission-prompts"
        | "--allowedTools"
        | "--allowed-tools"
        | "--ask-for-approval"
        | "--approve-for-me"
        | "--full-auto" => SKIPS,
        "--mode" if kind == AgentKind::Agy => SKIPS,
        "--resume" | "--continue" | "--session" | "--session-id" | "--session-dir"
        | "--no-session" | "--no-session-persistence" | "--fork" | "--fork-session"
        | "--conversation" | "--from-pr" | "--teleport" | "--cloud" | "--bg" | "--background" => {
            SESSION
        }
        "--settings" | "--setting-sources" | "--mcp-config" | "--strict-mcp-config"
        | "--no-mcp" | "--bare" | "--safe-mode" => SETTINGS,
        "--profile" | "--sandbox" if codex => SETTINGS,
        "--output-format" | "--input-format" | "--print" | "--prompt" | "--prompt-interactive"
        | "--listen" => FORMAT,
        "--mode" if kind == AgentKind::Pi => FORMAT,
        _ if name.starts_with("--") => return None,
        _ if codex && short('m') => MODEL,
        _ if codex && (short('a') || short('s')) => SKIPS,
        _ if codex && short('p') => SETTINGS,
        // `-c key=value`, `-ckey=value` and `-c=key=value`.
        _ if codex && short('c') => {
            let joined = option.get(2..).map(|v| v.trim_start_matches('=')).filter(|v| !v.is_empty());
            return codex_key(joined.or(value));
        }
        _ if !codex && short('m') => MODEL,
        _ if !codex && (short('r') || short('c')) => SESSION,
        _ if (claude || matches!(kind, AgentKind::Agy | AgentKind::Pi)) && short('p') => FORMAT,
        _ if kind == AgentKind::Agy && short('i') => FORMAT,
        _ => return None,
    };
    Some(why)
}

/// Why codex may not be given this `-c key=value`.
fn codex_key(set: Option<&str>) -> Option<&'static str> {
    let key = set?.split('=').next().unwrap_or("").trim();
    let head = key.split('.').next().unwrap_or("").trim_matches(['"', '\'']);
    match head {
        "model" | "model_provider" => Some(
            "choose the model with `model` (--model of `fleetos spawn`) or `tier`",
        ),
        "model_reasoning_effort" => Some("choose the effort with `effort`"),
        "approval_policy" | "sandbox_mode" | "sandbox_permissions" | "sandbox_workspace_write"
        | "permissions" | "default_permissions" | "approvals_reviewer" => Some(
            "it takes away the asking before tool calls: choose that with `permissions`",
        ),
        "mcp_servers" | "profile" | "profiles" => {
            Some("FleetOS sets the settings and MCP configuration of its workers")
        }
        _ => None,
    }
}

/// Refuse a list that is no list a program can get, or one with an option that is FleetOS's.
pub(crate) fn check(kind: AgentKind, args: &[String]) -> Result<(), String> {
    if args.len() > MOST {
        return Err(format!("{} options, and at most {MOST} can be given", args.len()));
    }
    for (i, arg) in args.iter().enumerate() {
        if arg.len() > LONGEST {
            return Err(format!("option {} is longer than {LONGEST} bytes", i + 1));
        }
        if arg.contains('\0') {
            return Err(format!("option {} has a NUL byte, which no program can get", i + 1));
        }
        let value = args.get(i + 1).map(String::as_str);
        let why = match arg.as_str() {
            "--config" if kind == AgentKind::Codex => codex_key(value),
            a if kind == AgentKind::Codex && a.starts_with("--config=") => {
                codex_key(a.strip_prefix("--config="))
            }
            a => taken(kind, a, value),
        };
        let bypass = kind.agent().acp.bypass_args.iter().any(|b| b == arg);
        let why = why.or_else(|| {
            bypass.then_some("it takes away the asking before tool calls: choose `permissions`")
        });
        if let Some(why) = why {
            let shown = arg.split('=').next().unwrap_or(arg);
            return Err(format!("{shown} cannot be given: {why}"));
        }
    }
    Ok(())
}

/// The lists of config.toml that apply to a worker of `kind`, with the table each is from.
fn configured(
    cfg: &WorkersConfig,
    kind: AgentKind,
    in_terminal: bool,
) -> impl Iterator<Item = (&'static str, &Vec<String>)> {
    let all = cfg.args.get(&kind).map(|a| ("args", a));
    let shown = cfg.terminal_args.get(&kind).filter(|_| in_terminal).map(|a| ("terminal_args", a));
    all.into_iter().chain(shown)
}

/// Refuse a spawn of `kind` whose options, its own or those of config.toml, cannot be given.
pub(crate) fn check_spawn(
    cfg: &WorkersConfig,
    kind: AgentKind,
    in_terminal: bool,
    given: &[String],
) -> Result<(), RpcError> {
    check(kind, given).map_err(|why| RpcError::invalid_params(format!("args: {why}")))?;
    for (table, args) in configured(cfg, kind, in_terminal) {
        check(kind, args).map_err(|why| {
            RpcError::invalid_params(format!("config.toml [workers.{table}] {kind}: {why}"))
        })?;
    }
    Ok(())
}

/// What the program of a worker gets after FleetOS's own arguments: config.toml's, then the
/// `given` ones. A list of config.toml that cannot be given is left out and said in the second
/// part: it was changed since the worker started.
pub(crate) fn of_worker(
    cfg: &WorkersConfig,
    kind: AgentKind,
    in_terminal: bool,
    given: &[String],
) -> (Vec<String>, Vec<String>) {
    let (mut all, mut left_out) = (Vec::new(), Vec::new());
    for (table, args) in configured(cfg, kind, in_terminal) {
        match check(kind, args) {
            Ok(()) => all.extend(args.iter().cloned()),
            Err(why) => left_out.push(format!("[workers.{table}] {kind} is left out: {why}")),
        }
    }
    all.extend(given.iter().cloned());
    (all, left_out)
}

/// What `fleetos config check` says of the lists in config.toml.
pub(crate) fn warnings(cfg: &WorkersConfig) -> Vec<String> {
    let mut found: Vec<String> = [("args", &cfg.args), ("terminal_args", &cfg.terminal_args)]
        .into_iter()
        .flat_map(|(table, lists)| {
            lists.iter().filter_map(move |(kind, args)| {
                let why = check(*kind, args).err()?;
                Some(format!("[workers.{table}] {kind}: {why}"))
            })
        })
        .collect();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn refused(kind: AgentKind, list: &[&str]) -> String {
        check(kind, &words(list)).expect_err(&format!("{list:?}"))
    }

    // spec: agent-args.AC-004
    #[test]
    fn what_fleetos_sets_is_refused_in_every_form() {
        let claude = AgentKind::Claude;
        for list in [
            &["--dangerously-skip-permissions"][..],
            &["--permission-mode=bypassPermissions"],
            &["--allowedTools", "Bash"],
        ] {
            assert!(refused(claude, list).contains("permissions"), "{list:?}");
        }
        for list in [&["--model=x"][..], &["--model", "x"], &["-m", "x"], &["-mx"], &["--", "--model=x"]] {
            assert!(refused(claude, list).contains("`model`"), "{list:?}");
        }
        for list in [&["--settings"][..], &["--mcp-config=a.json"], &["--resume", "s"], &["-r"],
                     &["-c"], &["-p"], &["--output-format=json"]] {
            assert!(refused(claude, list).contains("FleetOS sets"), "{list:?}");
        }
        let codex = AgentKind::Codex;
        assert!(refused(codex, &["-c", "model=\"x\""]).contains("`model`"));
        assert!(refused(codex, &["-capproval_policy=never"]).contains("permissions"));
        assert!(refused(codex, &["--config", "sandbox_mode=danger-full-access"]).contains("permissions"));
        assert!(refused(codex, &["--config=mcp_servers.x.command=y"]).contains("FleetOS sets"));
        assert!(refused(codex, &["--yolo"]).contains("permissions"));
        assert!(refused(AgentKind::Agy, &["--mode", "accept-edits"]).contains("permissions"));
        assert!(refused(AgentKind::Agentos, &["--session=1"]).contains("session"));
    }

    // spec: agent-args.AC-001
    #[test]
    fn what_is_the_programs_own_passes() {
        for (kind, list) in [
            (AgentKind::Claude, &["--add-dir", "/a b", "", "--", "é \"q\" '", "--verbose"][..]),
            (AgentKind::Codex, &["-c", "shell_environment_policy.inherit=all", "--enable", "x"]),
            (AgentKind::Pi, &["-nc", "-ne", "--exclude-tools", "bash"]),
            (AgentKind::Agentos, &["--mascot", "red", "--nickname", "Long Wei"]),
        ] {
            assert_eq!(check(kind, &words(list)), Ok(()), "{kind} {list:?}");
        }
        assert_eq!(check(AgentKind::Claude, &[]), Ok(()));
    }

    #[test]
    fn a_list_no_program_can_get_is_refused() {
        let claude = AgentKind::Claude;
        assert_eq!(check(claude, &vec!["x".to_owned(); 40]), Ok(()));
        assert!(check(claude, &vec!["x".to_owned(); 41]).expect_err("41").contains("at most 40"));
        assert_eq!(check(claude, &["x".repeat(4096)]), Ok(()));
        assert!(check(claude, &["é".repeat(2049)]).expect_err("long").contains("4096"));
        assert!(check(claude, &words(&["a\0b"])).expect_err("nul").contains("NUL"));
    }
}
