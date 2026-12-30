//! `fleetos schedule`: work on a timetable, shown with what, how, when and why
//! (DESIGN.md section 16.20).

use std::process::ExitCode;

use clap::Subcommand;
use fleetos_daemon::{Client, Paths};
use fleetos_proto::AgentKind;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

#[derive(Subcommand)]
pub enum ScheduleCmd {
    /// Add a schedule. A run either runs a command (--run: no agent, no tokens) or spawns a new
    /// worker named after it with the prompt, ended when its task ends. Nobody approves a run's
    /// requests: what its permissions do not allow is denied. In an agent's shell it is only
    /// proposed.
    Add {
        /// What it is for, at most 4 words: also its workers' name.
        name: String,
        /// When, in words ("weekdays 09:00", "monday 9am", "weekends 10:00", "every day 07:30",
        /// "1st of the month 08:00", "every hour") or as cron ("0 2 * * 1-5").
        #[arg(long, required_unless_present = "on", conflicts_with = "on", default_value = "", hide_default_value = true)]
        cron: String,
        /// What starts a run, instead of a time: ci_failed or pr_opened (GitHub, told to the
        /// server this computer joined), commit or files (told by this computer).
        #[arg(long, value_parser = ["ci_failed", "pr_opened", "commit", "files"])]
        on: Option<String>,
        /// With --on files: only files that match, such as "*.md, docs/**".
        #[arg(long, requires = "on")]
        files: Option<String>,
        /// With --on ci_failed or pr_opened: only this branch.
        #[arg(long, requires = "on")]
        branch: Option<String>,
        /// Why it exists. Required: it is shown with every run.
        #[arg(long)]
        why: String,
        /// The agent of a run: with --prompt, or with --on-fail.
        #[arg(long)]
        kind: Option<AgentKind>,
        /// The task each run's agent gets.
        #[arg(long, required_unless_present_any = ["run", "script"], conflicts_with_all = ["run", "script"])]
        prompt: Option<String>,
        /// A shell command each run runs in --cwd instead of an agent: its pass or fail and
        /// output are kept, and it spends no tokens.
        #[arg(long)]
        run: Option<String>,
        /// With --run: when the command fails, an agent (--kind) gets this prompt with what the
        /// command printed.
        #[arg(long, requires = "run")]
        on_fail: Option<String>,
        /// A file with a script each run runs as you (DESIGN.md 16.34): it spawns what it
        /// needs, its workers are headless and denied every approval, and stop when it ends.
        #[arg(long, conflicts_with = "run")]
        script: Option<String>,
        /// Where its workers run; this directory without it.
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// A shell command that must exit 0 for a run to count as done.
        #[arg(long)]
        check: Option<String>,
        /// worktree, auto, bypass or ask. Without it: [policy] default, or worktree when that is
        /// ask or unset. With ask every request is denied, since nobody answers a run.
        #[arg(long)]
        permissions: Option<String>,
        /// Which MCP servers a run's agent starts: config (only [workers] mcp, the default) or
        /// all (every one your own claude session has, claude.ai connectors such as Slack too).
        #[arg(long, value_parser = ["config", "all"])]
        mcp: Option<String>,
    },
    /// Every schedule: what, how, when, why, who made it, and its last runs.
    List {
        /// Runs shown for each.
        #[arg(long, default_value_t = 5)]
        runs: u32,
        #[arg(long)]
        json: bool,
    },
    /// Let an agent's proposed schedule run.
    Approve { name: String },
    /// Run it again on its timetable.
    On { name: String },
    /// Stop running it; it stays listed.
    Off { name: String },
    /// Delete it. Its runs stay in history.
    Remove { name: String },
    /// Start one run now, whatever its state.
    Run { name: String },
    /// Which MCP servers its runs' agents start from now on: all (every one your own claude
    /// session has, claude.ai connectors such as Slack too) or config (only [workers] mcp).
    Mcp {
        name: String,
        #[arg(value_parser = ["all", "config"])]
        servers: String,
    },
}

pub async fn run(paths: Paths, caller: String, cmd: ScheduleCmd, zone: UtcOffset) -> ExitCode {
    // A schedule needs fleetosd up at its due times; adding one starts it (DESIGN.md 16.30).
    if matches!(cmd, ScheduleCmd::Add { .. })
        && let Err(e) = crate::start_daemon(&paths).await
    {
        eprintln!("fleetos: {e}");
        return ExitCode::FAILURE;
    }
    let client = Client::new(paths);
    let (p, list) = match cmd {
        ScheduleCmd::Add {
            name,
            cron,
            on,
            files,
            branch,
            why,
            kind,
            prompt,
            run,
            on_fail,
            script,
            cwd,
            tier,
            model,
            check,
            permissions,
            mcp,
        } => {
            let script = match script.map(|f| std::fs::read_to_string(&f).map_err(|e| format!("cannot read {f}: {e}"))) {
                Some(Err(e)) => {
                    eprintln!("fleetos: {e}");
                    return ExitCode::FAILURE;
                }
                Some(Ok(code)) => Some(code),
                None => None,
            };
            let cwd = cwd.or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|c| c.display().to_string())
            });
            (
                json!({ "as": caller, "op": "add", "name": name, "cron": cron, "why": why,
                        "kind": kind, "prompt": prompt, "run": run, "on_fail": on_fail,
                        "script": script, "cwd": cwd, "tier": tier,
                        "model": model, "check": check, "permissions": permissions,
                        "on": on.map(|e| json!({ "event": e, "files": files, "branch": branch })),
                        "mcp": mcp }),
                None,
            )
        }
        ScheduleCmd::List { runs, json } => (
            json!({ "as": caller, "op": "list", "runs": runs }),
            Some(json),
        ),
        ScheduleCmd::Approve { name } => {
            (json!({ "as": caller, "op": "approve", "name": name }), None)
        }
        ScheduleCmd::On { name } => (json!({ "as": caller, "op": "on", "name": name }), None),
        ScheduleCmd::Off { name } => (json!({ "as": caller, "op": "off", "name": name }), None),
        ScheduleCmd::Remove { name } => {
            (json!({ "as": caller, "op": "remove", "name": name }), None)
        }
        ScheduleCmd::Run { name } => (json!({ "as": caller, "op": "run", "name": name }), None),
        ScheduleCmd::Mcp { name, servers } => (
            json!({ "as": caller, "op": "mcp", "name": name, "mcp": servers }),
            None,
        ),
    };
    match client.call("schedule", p).await {
        Ok(v) if list == Some(true) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Ok(v) if list == Some(false) => {
            let all = v.as_array().cloned().unwrap_or_default();
            if all.is_empty() {
                println!("no schedules (fleetos schedule add)");
            }
            let now = OffsetDateTime::now_utc().to_offset(zone);
            for (i, s) in all.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                print!("{}", render(s, now));
            }
            ExitCode::SUCCESS
        }
        Ok(v) if v.get("what").is_some() => {
            let now = OffsetDateTime::now_utc().to_offset(zone);
            print!("{}", render(&v, now));
            ExitCode::SUCCESS
        }
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fleetos: {e}");
            ExitCode::FAILURE
        }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn parse(v: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(v.as_str()?, &Rfc3339).ok()
}

/// "Tue 08 Dec 02:00", in the zone of `now`.
fn day_time(t: OffsetDateTime, now: OffsetDateTime) -> String {
    t.to_offset(now.offset())
        .format(format_description!(
            "[weekday repr:short] [day] [month repr:short] [hour]:[minute]"
        ))
        .unwrap_or_default()
}

/// "in 16h", "in 25m", "3d ago".
fn relative(t: OffsetDateTime, now: OffsetDateTime) -> String {
    let d = t - now;
    let secs = d.whole_seconds().abs();
    let amount = if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 2 * 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    };
    if d.is_negative() {
        format!("{amount} ago")
    } else {
        format!("in {amount}")
    }
}

/// One schedule, as `list` prints it.
pub fn render(v: &Value, now: OffsetDateTime) -> String {
    let mut out = String::new();
    let state = s(&v["state"]);
    let mark = match state {
        "on" => "● on",
        "off" => "○ off",
        "proposed" => "◌ proposed: it runs only once you approve it (fleetos schedule approve)",
        other => other,
    };
    out.push_str(&format!("{}   {mark}\n", s(&v["name"])));
    let what = &v["what"];
    let model = [&what["model"], &what["tier"]]
        .into_iter()
        .find_map(|m| m.as_str())
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = s(&what["cwd"]);
    let cwd = match cwd.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => cwd.to_owned(),
    };
    let how = &v["how"];
    if let Some(code) = what["script"].as_str() {
        let head = code.trim().lines().next().unwrap_or_default();
        out.push_str(&format!("  what   runs a script in {cwd} as you: {head}\n"));
        out.push_str(&format!("  how    {}\n", s(&how["spawns"])));
    } else {
        match what["run"].as_str() {
            Some(command) => {
                out.push_str(&format!("  what   runs `{command}` in {cwd}, no agent\n"));
                match what["on_fail"].as_str() {
                    Some(p) => out.push_str(&format!(
                        "  how    pass or fail and output kept · when it fails, {}{model} gets {p:?} (worker {}, permissions {})\n",
                        s(&what["kind"]),
                        s(&how["worker_name"]),
                        s(&how["permissions"])
                    )),
                    None => out.push_str("  how    pass or fail and output kept · no tokens\n"),
                }
            }
            None => {
                out.push_str(&format!(
                    "  what   {}{model} in {cwd}: {:?}\n",
                    s(&what["kind"]),
                    s(&what["prompt"])
                ));
                let check = match how["check"].as_str() {
                    Some(c) => format!("check: {c}"),
                    None => "no check".to_owned(),
                };
                out.push_str(&format!(
                    "  how    a new worker each run ({}), ended when its task ends · permissions {} · {check} · never waits: what they do not allow is denied\n",
                    s(&how["worker_name"]),
                    s(&how["permissions"])
                ));
                out.push_str(&format!("  mcp    {}\n", s(&how["mcp"])));
            }
        }
    }
    let when = &v["when"];
    let next = when["next"]
        .as_array()
        .and_then(|n| n.first())
        .and_then(parse)
        // In the schedule's own zone, which the line names, not the viewer's.
        .map(|t| format!(" · next {} ({})", day_time(t, t), relative(t, now)))
        .unwrap_or_else(|| match state {
            "on" if when["on"].is_object() => String::new(),
            "on" => " · never due again".to_owned(),
            _ => format!(" · not running while {state}"),
        });
    if when["on"].is_object() {
        let told = if when["on"]["connected"] == json!(false) {
            " · GitHub does not tell FleetOS yet: connect it on your server's page"
        } else {
            ""
        };
        out.push_str(&format!("  when   {}{next}{told}\n", when["words"].as_str().unwrap_or("?")));
    } else {
        out.push_str(&format!(
            "  when   {}, UTC{} (cron {}){next}\n",
            when["words"].as_str().unwrap_or("?"),
            s(&when["zone"]),
            s(&when["cron"])
        ));
    }
    out.push_str(&format!("  why    {}\n", s(&v["why"])));
    let by = match parse(&v["created_at"]) {
        Some(t) => format!("{}, {}", s(&v["by"]), day_time(t, now)),
        None => s(&v["by"]).to_owned(),
    };
    let approved = parse(&v["approved_at"])
        .map(|t| format!(" · approved {}", day_time(t, now)))
        .unwrap_or_default();
    out.push_str(&format!("  by     {by}{approved}\n"));
    let runs = v["runs"].as_array().cloned().unwrap_or_default();
    if runs.is_empty() {
        out.push_str("  runs   none yet\n");
    }
    for (i, r) in runs.iter().enumerate() {
        let label = if i == 0 { "  runs  " } else { "        " };
        let due = parse(&r["due_at"])
            .map(|t| day_time(t, now))
            .unwrap_or_default();
        let worker = r["worker"]
            .as_str()
            .map(|w| format!(" · {w}"))
            .unwrap_or_default();
        let note = r["note"]
            .as_str()
            .map(|n| format!(" · {n}"))
            .unwrap_or_default();
        // A run from before runs stopped waiting can still sit on an approval: say so.
        let outcome = match (s(&r["outcome"]), s(&r["task_state"])) {
            ("running", "awaiting_approval") => "waiting on you (fleetos console, Approvals)",
            (o, _) => o,
        };
        out.push_str(&format!("{label} {due} → {outcome}{worker}{note}\n"));
        out.push_str(&run_detail(r));
    }
    out
}

/// Under a run, what its task did: the first lines of its result, then the check, time,
/// tool calls, tokens and the task to read in full.
fn run_detail(r: &Value) -> String {
    let mut out = String::new();
    // A command's summary: its status line, failing lines and last lines.
    if let Some(output) = r["output"].as_str() {
        let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
        for l in lines.iter().take(6) {
            out.push_str(&format!("           │ {}\n", l.trim_end()));
        }
        if lines.len() > 6 {
            out.push_str(&format!("           │ … {} more lines\n", lines.len() - 6));
        }
    }
    let Some(task) = r["task"].as_str() else {
        return out;
    };
    let result = r["result"].as_str().unwrap_or("").trim();
    let lines: Vec<&str> = result.lines().filter(|l| !l.trim().is_empty()).collect();
    for l in lines.iter().take(3) {
        out.push_str(&format!("           │ {}\n", l.trim()));
    }
    if lines.len() > 3 {
        out.push_str(&format!("           │ … {} more lines\n", lines.len() - 3));
    }
    let mut meta = Vec::new();
    match r["check"]["passed"].as_bool() {
        Some(true) => meta.push("check passed".to_owned()),
        Some(false) => meta.push(format!("check failed (exit {})", r["check"]["code"])),
        None => {}
    }
    if let Some(t) = r["took_s"].as_i64() {
        meta.push(if t < 60 {
            format!("took {t}s")
        } else {
            format!("took {}m{:02}s", t / 60, t % 60)
        });
    }
    let blocked = r["blocked"].as_array().map_or(0, Vec::len);
    if blocked > 0 {
        meta.push(format!("{blocked} request{} denied", if blocked == 1 { "" } else { "s" }));
    }
    if let Some(n) = r["tools"].as_u64() {
        meta.push(format!("{n} tool call{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(n) = r["tokens"].as_u64().filter(|n| *n > 0) {
        meta.push(format!("{} tokens", crate::top::view::tokens(n)));
    }
    meta.push(format!("fleetos result {task} · fleetos watch {task}"));
    out.push_str(&format!("           └ {}\n", meta.join(" · ")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn shows_what_how_when_and_why() {
        let v = json!({
            "name": "nightly-deps-check", "state": "on",
            "what": { "kind": "claude", "tier": "fast", "model": null, "cwd": "/srv/app", "prompt": "Run the tests." },
            "how": { "worker_name": "claude.nightly-deps-check", "permissions": "ask", "check": "cargo test -q" },
            "when": { "cron": "0 2 * * 1-5", "words": "at 02:00 on Mon-Fri", "zone": "+07:00",
                      "next": ["2026-12-08T02:00:00+07:00"] },
            "why": "Catch broken dependency updates before I start work",
            "by": "human", "created_at": "2026-12-07T09:40:00+07:00", "approved_at": null,
            "runs": [{ "due_at": "2026-12-07T02:00:00+07:00", "outcome": "missed",
                       "note": "fleetosd was not running" }],
        });
        let text = render(&v, datetime!(2026-12-07 10:00 +7));
        assert!(text.starts_with("nightly-deps-check   ● on\n"), "{text}");
        assert!(
            text.contains("  what   claude (fast) in /srv/app: \"Run the tests.\""),
            "{text}"
        );
        assert!(text.contains("check: cargo test -q"), "{text}");
        assert!(
            text.contains(
                "at 02:00 on Mon-Fri, UTC+07:00 (cron 0 2 * * 1-5) · next Tue 08 Dec 02:00 (in 16h)"
            ),
            "{text}"
        );
        // A viewer in another zone sees the same time the line names.
        let elsewhere = render(&v, datetime!(2026-12-07 03:00 UTC));
        assert!(
            elsewhere.contains("UTC+07:00 (cron 0 2 * * 1-5) · next Tue 08 Dec 02:00 (in 16h)"),
            "{elsewhere}"
        );
        assert!(
            text.contains("  why    Catch broken dependency updates"),
            "{text}"
        );
        assert!(
            text.contains("Mon 07 Dec 02:00 → missed · fleetosd was not running"),
            "{text}"
        );
    }
}
