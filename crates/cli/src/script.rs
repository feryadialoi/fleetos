//! `fleetos run-script <file>` and `fleetos scripts` (DESIGN.md 16.34): run a plan as one
//! JavaScript program in fleetosd, follow what it does, and list the runs.

use std::io::{IsTerminal, Read};
use std::process::ExitCode;

use fleetos_daemon::Client;
use serde_json::{Value, json};

/// Run the script in `file` (`-` reads stdin) as the caller. With `detach` it only starts it;
/// else it prints each step as it comes and the return value, and exits 1 unless it ended done.
pub async fn run(client: Client, file: String, detach: bool, json_out: bool) -> ExitCode {
    let code = if file == "-" {
        let mut s = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut s) {
            return crate::fail(format!("cannot read the script from stdin: {e}"));
        }
        s
    } else {
        match std::fs::read_to_string(&file) {
            Ok(s) => s,
            Err(e) => return crate::fail(format!("cannot read {file}: {e}")),
        }
    };
    let words = !json_out && std::io::stdout().is_terminal();
    let started = match client.call("script_run", json!({ "as": crate::caller(), "code": code })).await {
        Ok(v) => v,
        Err(e) => return crate::fail(e),
    };
    let Some(run) = started["run"].as_str().map(str::to_owned) else {
        return crate::print(Ok(started));
    };
    if detach {
        if !words {
            return crate::print(Ok(started));
        }
        println!("script {run} started");
        println!("  follow it: fleetos scripts {run}");
        println!("  stop it:   fleetos cancel {run}");
        return ExitCode::SUCCESS;
    }
    if words {
        println!("script {run} started (Ctrl-C leaves it running; fleetos cancel {run} stops it)");
    }
    let mut after: Option<i64> = None;
    loop {
        let p = json!({ "run": run, "wait_s": 50, "after": after });
        let v = match client.call("scripts", p).await {
            Ok(v) => v,
            Err(e) => return crate::fail(e),
        };
        for step in v["steps"].as_array().into_iter().flatten() {
            let seq = step["seq"].as_i64().unwrap_or(0);
            if after.is_some_and(|a| seq <= a) {
                continue;
            }
            after = Some(seq);
            if words && step["kind"] != json!("end") {
                let mark = if step["kind"] == json!("log") { "log " } else { "call" };
                println!("  {mark}  {}", step["text"].as_str().unwrap_or_default());
            }
        }
        if v["state"] != json!("running") {
            let ok = v["state"] == json!("done");
            if !words {
                let _ = crate::print(Ok(v));
            } else {
                print!("{}", said_end(&v));
            }
            return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
    }
}

fn said_end(v: &Value) -> String {
    let state = v["state"].as_str().unwrap_or("?");
    let mut out = format!(
        "{state} after {} fleetos calls, {} ms of CPU\n",
        v["calls"].as_u64().unwrap_or(0),
        v["cpu_ms"].as_u64().unwrap_or(0)
    );
    if let Some(e) = v["error"].as_str() {
        out.push_str(&format!("error: {e}\n"));
    }
    if let Some(r) = v.get("result").filter(|r| !r.is_null()) {
        let shown = serde_json::to_string_pretty(r).unwrap_or_else(|_| r.to_string());
        out.push_str(&format!("returned:\n{shown}\n"));
    }
    out
}

/// `fleetos scripts [run]`: the last runs, or one run with its code and every step.
pub async fn list(client: Client, run: Option<String>, limit: u32, json_out: bool) -> ExitCode {
    let words = !json_out && std::io::stdout().is_terminal();
    let p = match &run {
        Some(r) => json!({ "run": r }),
        None => json!({ "limit": limit }),
    };
    let v = match client.call("scripts", p).await {
        Ok(v) => v,
        Err(e) => return crate::fail(e),
    };
    if !words {
        return crate::print(Ok(v));
    }
    if run.is_some() {
        println!("script {} by {}: {}", v["run"].as_str().unwrap_or("?"), v["caller"].as_str().unwrap_or("?"), v["state"].as_str().unwrap_or("?"));
        println!("code:");
        for line in v["code"].as_str().unwrap_or_default().lines() {
            println!("  {line}");
        }
        println!("steps:");
        for step in v["steps"].as_array().into_iter().flatten() {
            println!("  {:<4}  {}", step["kind"].as_str().unwrap_or(""), step["text"].as_str().unwrap_or_default());
        }
        return ExitCode::SUCCESS;
    }
    let runs = v["runs"].as_array().cloned().unwrap_or_default();
    if runs.is_empty() {
        println!("no scripts yet: fleetos run-script plan.js");
        return ExitCode::SUCCESS;
    }
    for r in &runs {
        let when = crate::local_minute(r["created_at"].as_str().unwrap_or_default());
        println!(
            "{when}  {:<11}  {:<20}  {:>3} calls  {}  {}",
            r["state"].as_str().unwrap_or("?"),
            r["caller"].as_str().unwrap_or("?"),
            r["calls"].as_u64().unwrap_or(0),
            r["run"].as_str().unwrap_or("?"),
            r["code_head"].as_str().unwrap_or_default(),
        );
    }
    println!("one run's steps: fleetos scripts <run>");
    ExitCode::SUCCESS
}
