//! `fleetos agent`: the agents of this computer (specs/own-agents.md). They are files, so this works
//! with fleetosd down; one that runs sees a change by itself.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use fleetos_daemon::agents::{self, Listed};
use fleetos_daemon::{Config, Paths, agent_check};
use fleetos_proto::AgentKind;
use fleetos_proto::agent::{self, Checked, Driver};

use crate::fail;

#[derive(clap::Subcommand)]
pub enum AgentCmd {
    /// The agents this computer has, and any file that cannot be used, with its line.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Turn on an agent FleetOS knows, or bring your own. Without a name: show what was found.
    Add {
        /// Its id, in small letters: the first part of its workers' names.
        name: Option<String>,
        /// The program, for an agent FleetOS does not know.
        #[arg(long, requires = "name")]
        run: Option<String>,
        /// The command that makes it speak ACP, such as "gemini --acp". Without one it is only
        /// held in a terminal and gets no work.
        #[arg(long, requires = "run")]
        acp: Option<String>,
    },
    /// Take an agent you added away.
    Remove { name: String },
    /// Try an agent in an empty folder and say what works. Uses its model for a few short turns.
    Check {
        name: String,
        /// Use this model instead of the one it runs by default.
        #[arg(long)]
        model: Option<String>,
    },
}

pub async fn run(cmd: AgentCmd) -> ExitCode {
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    match cmd {
        AgentCmd::List { json } => list(&paths, json),
        AgentCmd::Add { name: None, .. } => find(&paths).await,
        AgentCmd::Add { name: Some(name), run: None, .. } => turn_on(&paths, &name),
        AgentCmd::Add { name: Some(name), run: Some(run), acp } => bring(&paths, &name, &run, acp.as_deref()),
        AgentCmd::Remove { name } => match agents::remove(&paths.home, &name) {
            Ok(path) => {
                println!("Removed {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        AgentCmd::Check { name, model } => check(&paths, &name, model).await,
    }
}

/// What a person needs to know of one agent, in a few words.
fn state(a: &Listed) -> String {
    if !a.on {
        return format!("off: fleetos agent add {}", a.id);
    }
    if !a.found {
        return format!("not installed: no `{}` in PATH", a.run);
    }
    if !a.works {
        return "only held in a terminal".into();
    }
    match &a.checked {
        _ if a.built_in => "ready".into(),
        None => format!("on, not checked yet: fleetos agent check {}", a.id),
        Some(c) => match lacks(c).as_slice() {
            [] => "ready, checked".into(),
            lacks => format!("checked: {}", lacks.join(", ")),
        },
    }
}

/// What a check found missing.
fn lacks(c: &Checked) -> Vec<&'static str> {
    [
        (c.starts, "it does not start"),
        (c.works, "it could not do a task"),
        (c.asks, "never asks before a command"),
        (c.stops, "cannot be stopped"),
        (c.resumes, "forgets after a restart"),
        (c.tools, "has no FleetOS tools"),
    ]
    .into_iter()
    .filter(|(works, _)| *works == Some(false))
    .map(|(_, what)| what)
    .collect()
}

fn table(rows: &[[String; 3]]) {
    let wide = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let (a, b) = (wide(0), wide(1));
    for [x, y, z] in rows {
        println!("  {x:a$}  {y:b$}  {z}");
    }
}

fn list(paths: &Paths, json: bool) -> ExitCode {
    let problems = agents::load(&paths.home);
    let all = agents::list();
    if json {
        println!("{}", serde_json::json!({ "agents": all, "problems": problems }));
        return ExitCode::SUCCESS;
    }
    table(&all.iter().map(|a| [a.name.clone(), a.id.clone(), state(a)]).collect::<Vec<_>>());
    for p in &problems {
        println!("\nCannot be used: {}\n  {}", p.file, p.why);
    }
    ExitCode::SUCCESS
}

/// Show what this computer has and FleetOS does not use yet, and let a person choose.
async fn find(paths: &Paths) -> ExitCode {
    let found: Vec<Listed> = agents::list().into_iter().filter(|a| !a.on).collect();
    let own = "Your own: fleetos agent add <name> --run <command> [--acp <command>]";
    if found.is_empty() {
        println!("Nothing new found: every agent FleetOS knows and this computer has is on.\n{own}");
        return ExitCode::SUCCESS;
    }
    let tries: Vec<_> = found
        .iter()
        .map(|a| {
            let id = a.id.clone();
            tokio::spawn(async move {
                let known = agent::more().into_iter().find(|(m, _)| *m == id);
                let (_, agent) = known.ok_or("not known")?;
                agents::try_out(&id, agent, agent.worker_program()).await.map_err(|e| match &agent.sign_in {
                    Some(how) => format!("needs its sign-in: {how}"),
                    None => e,
                })
            })
        })
        .collect();
    let mut rows = Vec::new();
    for (i, (a, tried)) in found.iter().zip(tries).enumerate() {
        let note = match tried.await {
            Ok(Err(why)) => why,
            _ => "opens a session".into(),
        };
        rows.push([format!("{}  {}", i + 1, a.name), a.id.clone(), note]);
    }
    println!("Found on this computer:");
    table(&rows);
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        println!("Turn one on: fleetos agent add <id>\n{own}");
        return ExitCode::SUCCESS;
    }
    println!("{own}");
    print!("Which one? A number, or Enter for none: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if let Err(e) = std::io::stdin().read_line(&mut line) {
        return fail(e);
    }
    let line = line.trim();
    if line.is_empty() {
        return ExitCode::SUCCESS;
    }
    let by_number = line.parse::<usize>().ok().and_then(|n| found.get(n.checked_sub(1)?));
    match by_number.or_else(|| found.iter().find(|a| a.id == line)) {
        Some(a) => turn_on(paths, &a.id),
        None => fail(format!("there is no {line} in the list")),
    }
}

fn turn_on(paths: &Paths, id: &str) -> ExitCode {
    if AgentKind::ALL.iter().any(|k| k.as_str() == id) {
        println!("{id} comes with FleetOS and is always on.");
        return ExitCode::SUCCESS;
    }
    if !agent::more().iter().any(|(m, _)| *m == id) {
        return fail(format!("FleetOS does not know {id}: fleetos agent add {id} --run <command> [--acp <command>]"));
    }
    added(agents::turn_on(&paths.home, id), id, true)
}

fn bring(paths: &Paths, id: &str, run: &str, acp: Option<&str>) -> ExitCode {
    let line = |key: &str, value: &str| format!("{key} = {}\n", toml_text(value));
    let mut text = line("run", run);
    if let Some(acp) = acp {
        text.push_str(&line("acp", acp));
    }
    if agents::find(run).is_none() {
        return fail(format!("there is no program {run} in PATH"));
    }
    added(agents::add(&paths.home, id, &text), id, acp.is_some())
}

/// A TOML string. JSON's form is one, but for a control character no command has.
fn toml_text(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn added(got: Result<std::path::PathBuf, String>, id: &str, works: bool) -> ExitCode {
    match got {
        Ok(path) => {
            println!("Added {id}: {}", path.display());
            println!("{}", if works { format!("See what works: fleetos agent check {id}") } else { format!("Hold it: fleetos hold {id}, or each one you type: fleetos shell install {id}") });
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

async fn check(paths: &Paths, name: &str, model: Option<String>) -> ExitCode {
    let kind = match name.parse::<AgentKind>() {
        Ok(k) => k,
        Err(_) => {
            // A broken file is no agent: say what is wrong with it, not that there is none.
            let broken = agents::load(&paths.home).into_iter().find(|p| p.id == name);
            return fail(broken.map_or_else(|| format!("no agent {name}: fleetos agent list"), |p| format!("{}: {}", p.file, p.why)));
        }
    };
    if kind.agent().driver == Driver::Held {
        return fail(format!("{name} has no acp command, so it is only held in a terminal and there is nothing to check"));
    }
    let cfg = match Config::load(&paths.config()) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let dir = std::env::temp_dir().join(format!("fleetos-check-{name}-{}", std::process::id()));
    println!("Checking {} in an empty folder. This uses {} for up to five short turns.", kind.agent().name, model.as_deref().unwrap_or("its model"));
    let say = |step: &str, works: Option<bool>| {
        let word = match works {
            Some(true) => "yes",
            Some(false) => "no",
            None => "not tried",
        };
        println!("  {step:<32} {word}");
    };
    let got = agent_check::check(kind, &cfg, &dir, model, &say).await;
    let _ = std::fs::remove_dir_all(&dir);
    let found = match got {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    if let Err(e) = agents::save_checked(&paths.home, name, &found) {
        eprintln!("fleetos: what was found could not be saved: {e}");
    }
    if let Some(said) = &found.said {
        println!("\nWhy: {said}");
    }
    if found.asks == Some(false) {
        println!("\nIt ran a command without asking, so FleetOS gives it work only with --permissions auto or bypass.");
    }
    if found.works == Some(true) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: own-agents.AC-005
    #[test]
    fn only_what_failed_is_named() {
        let all = Checked { starts: Some(true), works: Some(true), asks: Some(true), stops: Some(true), resumes: Some(true), tools: Some(true), ..Checked::default() };
        assert!(lacks(&all).is_empty());
        assert_eq!(lacks(&Checked { stops: Some(false), ..all }), ["cannot be stopped"]);
    }

    #[test]
    fn a_command_is_written_as_toml() {
        let text = toml_text(r#"x --say "a b" \d"#);
        assert_eq!(text, r#""x --say \"a b\" \\d""#);
    }
}
