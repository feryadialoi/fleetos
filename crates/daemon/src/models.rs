//! The models each agent CLI offers, read from the CLI's own list (DESIGN.md 16.37,
//! specs/model-choice.md). Parsing is pure; `Lists` runs the command and keeps the answer.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fleetos_proto::AgentKind;
use serde::Serialize;
use serde_json::Value;

/// How long a list is kept before the CLI is asked again.
const KEEP: Duration = Duration::from_secs(600);
/// How long a list command may take: `agy models` fetches its list, 7 s on 2026-12-16.
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// The efforts this model takes; empty when the kind takes none.
    pub efforts: Vec<String>,
}

/// The efforts a kind's CLI takes beside its model, as its own help lists them. opencode takes
/// none: its variant is part of the model id (`provider/model#variant`). AgentOS has none.
pub fn efforts(kind: AgentKind) -> &'static [&'static str] {
    match kind {
        AgentKind::Claude => &["low", "medium", "high", "xhigh", "max"],
        AgentKind::Codex => &["low", "medium", "high", "xhigh", "max"],
        AgentKind::Agy => &["none", "low", "medium", "high", "xhigh", "max"],
        AgentKind::Pi => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        AgentKind::Opencode | AgentKind::Agentos => &[],
    }
}

/// The arguments that make `kind`'s CLI print its models; None when it has no such command.
pub fn list_args(kind: AgentKind) -> Option<&'static [&'static str]> {
    match kind {
        AgentKind::Claude => None,
        AgentKind::Agy => Some(&["models"]),
        AgentKind::Codex => Some(&["debug", "models"]),
        AgentKind::Opencode => Some(&["models"]),
        AgentKind::Pi => Some(&["--list-models"]),
        AgentKind::Agentos => Some(&["models", "list"]),
    }
}

fn own(kind: AgentKind, id: &str, name: &str) -> Model {
    Model {
        id: id.to_owned(),
        name: name.to_owned(),
        efforts: efforts(kind).iter().map(|e| (*e).to_owned()).collect(),
    }
}

/// Claude Code has no list command: its aliases, which follow the newest model of each family,
/// then the ids FleetOS's own tiers use.
pub fn claude() -> Vec<Model> {
    let c = AgentKind::Claude;
    vec![
        own(c, "opus", "Opus (newest)"),
        own(c, "sonnet", "Sonnet (newest)"),
        own(c, "haiku", "Haiku (newest)"),
        own(c, "fable", "Fable (newest)"),
        own(c, "claude-opus-5-5", "Claude Opus 5.5"),
        own(c, "claude-sonnet-5-5", "Claude Sonnet 5.5"),
        own(c, "claude-haiku-5-5", "Claude Haiku 5.5"),
        own(c, "claude-fable-5-2", "Claude Fable 5.2"),
    ]
}

/// Read a list command's stdout for `kind`.
pub fn parse(kind: AgentKind, out: &str) -> Result<Vec<Model>, String> {
    match kind {
        AgentKind::Claude => Ok(claude()),
        // `id<TAB>name` per line, after a "Fetching available models..." line.
        AgentKind::Agy => Ok(out
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(id, name)| own(kind, id.trim(), name.trim()))
            .collect()),
        // JSON: the models codex itself lists, each with its own reasoning levels.
        AgentKind::Codex => {
            let v: Value = serde_json::from_str(out).map_err(|e| format!("not JSON: {e}"))?;
            let models = v["models"].as_array().ok_or("no models array")?;
            Ok(models
                .iter()
                .filter(|m| m["visibility"].as_str() != Some("hide"))
                .filter_map(|m| {
                    let id = m["slug"].as_str()?;
                    Some(Model {
                        id: id.to_owned(),
                        name: m["display_name"].as_str().unwrap_or(id).to_owned(),
                        efforts: m["supported_reasoning_levels"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|r| r["effort"].as_str().map(str::to_owned))
                            .collect(),
                    })
                })
                .collect())
        }
        // One `provider/model` per line.
        AgentKind::Opencode => Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| l.contains('/') && !l.contains(' '))
            .map(|id| own(kind, id, id))
            .collect()),
        // `default model: provider/model`, then a heading per provider and its models, indented.
        // A provider that lists none leaves the default as the only one known.
        AgentKind::Agentos => {
            let default = out.lines().find_map(|l| l.strip_prefix("default model: ")).filter(|m| *m != "(unset)");
            let listed = out.lines().filter(|l| l.starts_with("  ")).map(str::trim).filter(|l| l.contains('/'));
            let mut models: Vec<Model> = Vec::new();
            for id in default.into_iter().chain(listed) {
                if !models.iter().any(|m| m.id == id) {
                    models.push(own(kind, id, id));
                }
            }
            Ok(models)
        }
        // A table: provider, model, context, max-out, thinking, images. A model without
        // thinking takes no effort.
        AgentKind::Pi => Ok(out
            .lines()
            .skip_while(|l| !l.trim_start().starts_with("provider"))
            .skip(1)
            .filter_map(|l| {
                let cols: Vec<&str> = l.split_whitespace().collect();
                let id = format!("{}/{}", cols.first()?, cols.get(1)?);
                let mut m = own(kind, &id, &id);
                if cols.get(4) == Some(&"no") {
                    m.efforts.clear();
                }
                Some(m)
            })
            .collect()),
    }
}

/// Whether Claude Code itself says nobody is signed in. Any other answer, or none, counts as signed
/// in: an older version has no such command.
async fn signed_out(program: &str) -> bool {
    let run = tokio::process::Command::new(program)
        .args(["auth", "status"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), run).await else {
        return false;
    };
    serde_json::from_slice::<Value>(&out.stdout).is_ok_and(|v| v["loggedIn"] == Value::Bool(false))
}

/// The lists the daemon has read, each kept for `KEEP`.
#[derive(Default)]
pub struct Lists {
    kept: Mutex<HashMap<AgentKind, (Instant, Vec<Model>)>>,
}

impl Lists {
    /// `kind`'s models, from `program`'s list command unless one read lately is kept.
    pub async fn get(&self, kind: AgentKind, program: &str) -> Result<Vec<Model>, String> {
        let Some(args) = list_args(kind) else {
            return if signed_out(program).await {
                Err("Claude Code is not logged in".into())
            } else {
                Ok(claude())
            };
        };
        if let Some((at, models)) = self.kept.lock().unwrap_or_else(|e| e.into_inner()).get(&kind)
            && at.elapsed() < KEEP
        {
            return Ok(models.clone());
        }
        let command = format!("{program} {}", args.join(" "));
        let run = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = match tokio::time::timeout(TIMEOUT, run).await {
            Err(_) => return Err(format!("`{command}` took over {}s", TIMEOUT.as_secs())),
            Ok(Err(e)) => return Err(format!("`{command}`: {e}")),
            Ok(Ok(out)) => out,
        };
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim();
            return Err(format!(
                "`{command}` failed ({}){}",
                out.status,
                if err.is_empty() { String::new() } else { format!(": {err}") }
            ));
        }
        let models = parse(kind, &String::from_utf8_lossy(&out.stdout))
            .map_err(|e| format!("`{command}`: {e}"))?;
        if models.is_empty() {
            return Err(format!("`{command}` listed no models"));
        }
        self.kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(kind, (Instant::now(), models.clone()));
        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(models: &[Model]) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    // spec: model-choice.AC-001
    #[test]
    fn each_cli_list_is_read() {
        // Trimmed from the real output of each CLI on 2026-12-16.
        let agy = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\n\
                   claude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let got = parse(AgentKind::Agy, agy).expect("agy");
        assert_eq!(ids(&got), ["gemini-4-neon-high", "claude-opus-5-5-high"]);
        assert_eq!(got[1].name, "Claude Opus 5.5 (High)");

        let codex = r#"{"models": [{"slug": "gpt-reserve", "display_name": "GPT-Reserve", "visibility": "hide", "supported_reasoning_levels": [{"effort": "low"}]}, {"slug": "gpt-6-luna", "display_name": "GPT-6-Luna", "visibility": "list", "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}]}]}"#;
        let got = parse(AgentKind::Codex, codex).expect("codex");
        assert_eq!(ids(&got), ["gpt-6-luna"], "hidden models are left out");
        assert_eq!(got[0].name, "GPT-6-Luna");
        assert_eq!(got[0].efforts, ["low", "medium", "high"]);

        let opencode = "anthropic/claude-fable-5\nopencode/tidepool-alpha-free\n";
        let got = parse(AgentKind::Opencode, opencode).expect("opencode");
        assert_eq!(ids(&got), ["anthropic/claude-fable-5", "opencode/tidepool-alpha-free"]);
        assert!(got[0].efforts.is_empty(), "opencode's variant is in the id");

        let pi = "provider      model                                    context  max-out  thinking  images\n\
                  anthropic     claude-fable-5                           1M       128K     yes       yes   \n\
                  opencode-go   text-embedding-3-small                   128K     16.4K    no        no    \n";
        let got = parse(AgentKind::Pi, pi).expect("pi");
        assert_eq!(ids(&got), ["anthropic/claude-fable-5", "opencode-go/text-embedding-3-small"]);
        assert!(got[0].efforts.contains(&"high".to_owned()));
        assert!(got[1].efforts.is_empty(), "no thinking, no effort");

        // spec: agentos.AC-002
        let agentos = "default model: claude/haiku\n\nclaude (2 model(s)):\n  claude/opus\n  claude/haiku\n\n\
                       zen: discovery unavailable: 404; reference models explicitly in specs like zen/<model-id>\n";
        let got = parse(AgentKind::Agentos, agentos).expect("agentos");
        assert_eq!(ids(&got), ["claude/haiku", "claude/opus"]);
        let got = parse(AgentKind::Agentos, "default model: zen/glm\n\nzen: discovery unavailable\n");
        assert_eq!(ids(&got.expect("agentos")), ["zen/glm"]);

        assert!(parse(AgentKind::Codex, "not json").is_err());
        assert_eq!(parse(AgentKind::Claude, "").expect("claude")[0].id, "opus");
    }
}
