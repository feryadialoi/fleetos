//! `fleetos bench` on its own temp home: two real `fleetos mcp` processes and a real daemon.
//! The checks are on what was measured and on the byte counts, never on a timing.

use std::process::Command;

use serde_json::Value;

fn bench(rounds: &str) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["bench", "--json", "--rounds", rounds])
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos bench");
    assert!(
        out.status.success(),
        "fleetos bench: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json report")
}

fn check(r: &Value, rounds: u64) {
    assert_eq!(r["rounds"].as_u64(), Some(rounds), "{r}");
    let modes = r["round_trip"].as_object().expect("round trips");
    assert!(modes.contains_key("ask_then_wait"), "{r}");
    assert!(modes.contains_key("ask_wait_s"), "{r}");
    for (mode, p) in modes {
        let (p50, p95) = (p["p50_ms"].as_f64(), p["p95_ms"].as_f64());
        assert!(p50 > Some(0.0) && p95 >= p50, "{mode}: {p}");
    }
    let results = r["tool_results"].as_object().expect("tool results");
    for tool in [
        "fleetos_whoami",
        "fleetos_peers",
        "fleetos_send",
        "fleetos_ask",
        "fleetos_wait (pending)",
        "fleetos_wait (1 message)",
        "fleetos_inbox (1 message)",
        "fleetos_reply",
        "fleetos_spawn",
        "fleetos_dispatch",
        "fleetos_watch",
        "fleetos_status (1 worker)",
        "fleetos_cancel",
        "fleetos_kill",
    ] {
        assert!(results[tool]["bytes"].as_u64() > Some(0), "{tool}: {r}");
    }
    // The tool list is in every session's context: 8819 bytes and 5073 description
    // characters before it was tightened.
    let list = &r["tools_list"];
    assert_eq!(list["tools"].as_u64(), Some(24), "{r}");
    // fleetos_result and the dispatch's done_when, max_steps_without_change, expects and
    // shape (DESIGN.md 16.14) took 2712 description characters and 7714 bytes; spawn's
    // permissions, hold and allow_default_model and dispatch's hold (DESIGN.md 16.16) took
    // them to 2931 and 8206. fleetos_run (DESIGN.md 16.34) took them from 2992 to 3171: one
    // script in place of the many calls, and their results, of a supervisor's plan.
    // fleetos_publish (specs/pages.md) took them to 3269, the one way an agent shows a page, and
    // fleetos_spawn's args (specs/agent-args.md) to 3309.
    assert!(list["description_chars"].as_u64() < Some(3320), "{r}");
    // The bytes grew with the FleetOS protocol's parameters (DESIGN.md section 5); the
    // description characters above did not. fleetos_schedule (DESIGN.md 16.20) took them
    // from 8299 to 8946: an agent can only propose a schedule through a tool.
    // fleetos_request_approval (DESIGN.md 16.26) took them to 9295: the one channel an agent
    // can trust for its user's answer. fleetos_run (DESIGN.md 16.34) took them from 9388 to
    // 9752, and fleetos_schedule's script to 9779. fleetos_spawn's effort (DESIGN.md 16.37) took
    // them to 9836, and the kind agentos (DESIGN.md 16.43) to 9866.
    // fleetos_schedule's trigger (DESIGN.md 16.44) took them to 10068, fleetos_publish to 10319
    // and fleetos_spawn's args (specs/agent-args.md) to 10411.
    assert!(list["bytes"].as_u64() < Some(10430), "{r}");
    // Budgets (DESIGN.md section 16.8). Before the results were made lean, the same calls
    // took 7996 bytes in total and a waited-for message 763.
    let bytes = |tool: &str| results[tool]["bytes"].as_u64().expect("bytes");
    assert!(bytes("fleetos_wait (1 message)") < 400, "{r}");
    assert!(bytes("fleetos_ask (wait_s, reply)") < 480, "{r}");
    assert!(r["tool_results_total_bytes"].as_u64() < Some(3600), "{r}");
}

#[test]
fn bench_measures_round_trips_and_sizes() {
    check(&bench("5"), 5);
}

#[test]
#[ignore = "200 round trips, for the numbers: cargo test -p fleetos --test bench -- --ignored --nocapture"]
fn bench_200_round_trips() {
    let r = bench("200");
    check(&r, 200);
    eprintln!("{}", serde_json::to_string_pretty(&r).expect("json"));
}
