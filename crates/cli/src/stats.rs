//! `fleetos stats`: the daemon's `stats` report (DESIGN.md section 16.4) as lines to read. The
//! same lines fill the cards of the `fleetos top` stats view.

use std::process::ExitCode;

use fleetos_daemon::Client;
use serde_json::{Value, json};

use crate::top::layout::tokens;

/// One part of the report: a title and its lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub lines: Vec<String>,
}

/// A duration in a few columns: `850ms`, `4.2s`, `3m12s`, `1h04m`, and `-` for none.
fn time(ms: &Value) -> String {
    let Some(ms) = ms.as_i64() else {
        return "-".into();
    };
    match ms {
        ..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => crate::top::layout::age(ms),
    }
}

fn count(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn cost(v: &Value) -> String {
    match v.as_f64() {
        Some(usd) => format!("${usd:.2}"),
        None => "-".into(),
    }
}

/// A name in `width` columns, cut with `…` when it is longer.
fn name(text: &str, width: usize) -> String {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= width {
        return format!("{text:<width$}");
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

fn asks_line(label: &str, asks: &Value) -> String {
    format!(
        "{label:<7}{:>5} asked · {:>5} answered · {:>4} errors · p50 {:>6} · p95 {:>6}",
        count(&asks["count"]),
        count(&asks["answered"]),
        count(&asks["errors"]),
        time(&asks["p50_ms"]),
        time(&asks["p95_ms"]),
    )
}

fn wakes_line(label: &str, wakes: &Value) -> String {
    format!(
        "{}{:>5} wakes · {:>4} failed · p50 {:>6} · p95 {:>6}",
        name(label, 10),
        count(&wakes["count"]),
        count(&wakes["failures"]),
        time(&wakes["p50_ms"]),
        time(&wakes["p95_ms"]),
    )
}

fn tokens_line(label: &str, row: &Value) -> String {
    format!(
        "{} {:>6} in · {:>6} out · {:>6} cached · {:>6}",
        name(label, 28),
        tokens(count(&row["input"])),
        tokens(count(&row["output"])),
        tokens(count(&row["cached"])),
        cost(&row["cost_usd"]),
    )
}

/// The report as sections, every line at most 76 columns: what a card of an 80 column screen
/// holds.
pub fn sections(report: &Value) -> Vec<Section> {
    let asks = &report["asks"];
    let mut ask_lines = vec![
        asks_line("all", asks),
        asks_line("live", &asks["live"]),
        asks_line("woken", &asks["woken"]),
    ];
    if count(&asks["remote"]["count"]) > 0 {
        ask_lines.push(asks_line("remote", &asks["remote"]));
    }

    let wakes = &report["wakes"];
    let mut wake_lines = vec![wakes_line("all", wakes)];
    for (kind, of_kind) in wakes["by_kind"].as_object().into_iter().flatten() {
        wake_lines.push(wakes_line(kind, of_kind));
    }
    if !wakes["cold_start_p50_ms"].is_null() {
        wake_lines.push(format!(
            "cold start p50 {} (start to first output; codex, opencode, pi)",
            time(&wakes["cold_start_p50_ms"])
        ));
    }

    let tasks = &report["tasks"];
    let outcome = |key: &str| count(&tasks["by_outcome"][key]);
    let checks = match tasks["check_pass_rate"].as_f64() {
        Some(rate) => format!(
            "checks {} · {} passed ({:.0}%) · p50 {}",
            count(&tasks["checks"]),
            count(&tasks["checks_passed"]),
            rate * 100.0,
            time(&tasks["check_p50_ms"]),
        ),
        None => "no done checks".into(),
    };
    let task_lines = vec![
        format!(
            "{} tasks · {} done · {} failed · {} cancelled · {} open",
            count(&tasks["count"]),
            outcome("done"),
            outcome("failed"),
            outcome("cancelled"),
            outcome("open"),
        ),
        format!(
            "run p50 {} · p95 {} · queued p50 {}",
            time(&tasks["p50_ms"]),
            time(&tasks["p95_ms"]),
            time(&tasks["queue_p50_ms"]),
        ),
        checks,
    ];

    let approvals = &report["approvals"];
    let approval_lines = vec![
        format!(
            "{} automatic · {} asked · {} allowed · {} denied · {} open",
            count(&approvals["automatic"]),
            count(&approvals["asked"]),
            count(&approvals["allowed"]),
            count(&approvals["denied"]),
            count(&approvals["open"]),
        ),
        format!(
            "answered by supervisor {} · by human {} · time to answer p50 {}",
            count(&approvals["by_supervisor"]),
            count(&approvals["by_human"]),
            time(&approvals["p50_ms"]),
        ),
    ];

    let used = &report["tokens"];
    let mut token_lines = vec![tokens_line("all", used)];
    for row in used["by_model"].as_array().into_iter().flatten() {
        let kind = row["kind"].as_str().filter(|k| !k.is_empty());
        let model = row["model"].as_str().filter(|m| !m.is_empty());
        let label = format!("{} {}", kind.unwrap_or("?"), model.unwrap_or("default"));
        token_lines.push(tokens_line(&label, row));
    }
    for row in used["by_supervisor"].as_array().into_iter().flatten() {
        let root = row["supervisor"].as_str().filter(|r| !r.is_empty());
        let label = format!("under {}", root.unwrap_or("?"));
        token_lines.push(tokens_line(&label, row));
    }
    // Woken turns are under no supervisor.
    if count(&used["woken"]["wakes"]) > 0 {
        token_lines.push(tokens_line("woken turns", &used["woken"]));
    }

    let refusals = &report["refusals"];
    let refusal = |limit: &str| count(&refusals[limit]);
    let refusal_lines = vec![format!(
        "hop {} · depth {} · supervisor {} · machine {} · budget {}",
        refusal("hop_limit"),
        refusal("depth_limit"),
        refusal("supervisor_limit"),
        refusal("machine_limit"),
        refusal("budget_exceeded"),
    )];

    vec![
        Section {
            title: "asks · time from ask to reply",
            lines: ask_lines,
        },
        Section {
            title: "wakes · time of the woken turn",
            lines: wake_lines,
        },
        Section {
            title: "tasks · run time",
            lines: task_lines,
        },
        Section {
            title: "approvals",
            lines: approval_lines,
        },
        Section {
            title: "tokens · by kind and model, and under each top supervisor",
            lines: token_lines,
        },
        Section {
            title: "refusals by limit",
            lines: refusal_lines,
        },
    ]
}

/// The report as text.
pub fn text(report: &Value) -> String {
    let mut out = format!(
        "fleetos stats · last {} · {} to {}\n",
        report["since"].as_str().unwrap_or("?"),
        report["from"].as_str().unwrap_or("?"),
        report["to"].as_str().unwrap_or("?"),
    );
    for section in sections(report) {
        out.push_str(&format!("\n{}\n", section.title));
        for line in section.lines {
            out.push_str(&format!("  {}\n", line.trim_end()));
        }
    }
    out
}

/// `fleetos stats`: print the report of the last `since`, as text or as the daemon's JSON.
pub async fn run(client: Client, since: Option<String>, as_json: bool) -> ExitCode {
    let report = match client.call("stats", json!({ "since": since })).await {
        Ok(report) => report,
        Err(e) => return crate::fail(e),
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
        );
    } else {
        print!("{}", text(&report));
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A report with every part filled, as fleetosd answers `stats`.
    pub(crate) fn report() -> Value {
        json!({
            "since": "1h", "window_s": 3600,
            "from": "2026-11-30T03:00:00Z", "to": "2026-11-30T04:00:00Z",
            "asks": {
                "count": 12, "answered": 10, "errors": 1, "p50_ms": 1200, "p95_ms": 84_000,
                "live": { "count": 8, "answered": 8, "errors": 0, "p50_ms": 400, "p95_ms": 2000 },
                "woken": { "count": 4, "answered": 2, "errors": 1, "p50_ms": 51_000, "p95_ms": 84_000 },
                "remote": { "count": 0, "answered": 0, "errors": 0, "p50_ms": null, "p95_ms": null },
            },
            "wakes": {
                "count": 4, "failures": 1, "p50_ms": 48_000, "p95_ms": 80_000,
                "cold_start_p50_ms": 900,
                "by_kind": {
                    "codex": { "count": 3, "failures": 0, "p50_ms": 48_000, "p95_ms": 80_000 },
                    "pi": { "count": 1, "failures": 1, "p50_ms": null, "p95_ms": null },
                },
            },
            "tasks": {
                "count": 9, "by_outcome": { "done": 6, "failed": 1, "cancelled": 1, "open": 1 },
                "p50_ms": 185_000, "p95_ms": 4_000_000, "queue_p50_ms": 30,
                "checks": 4, "checks_passed": 3, "check_pass_rate": 0.75, "check_p50_ms": 21_000,
            },
            "approvals": {
                "automatic": 31, "asked": 5, "allowed": 3, "denied": 1, "open": 1,
                "by_supervisor": 3, "by_human": 1, "p50_ms": 14_000,
            },
            "tokens": {
                "tasks": 8, "input": 412_000, "output": 38_500, "cached": 2_950_000, "cost_usd": 4.2,
                "by_model": [
                    { "kind": "claude", "model": "claude-sonnet-5-5", "tasks": 5, "input": 400_000, "output": 30_000, "cached": 2_900_000, "cost_usd": 4.2 },
                    { "kind": "pi", "model": "opencode-go/claude-haiku-5-5-with-a-long-name", "tasks": 3, "input": 12_000, "output": 8_500, "cached": 50_000, "cost_usd": null },
                ],
                "by_supervisor": [
                    { "supervisor": "claude.fleetos.1", "tasks": 7, "input": 410_000, "output": 38_000, "cached": 2_950_000, "cost_usd": 4.2 },
                    { "supervisor": "human", "tasks": 1, "input": 2_000, "output": 500, "cached": 0, "cost_usd": null },
                ],
                "woken": { "tasks": 0, "wakes": 2, "input": 1_500, "output": 300, "cached": 9_000, "cost_usd": 0.02 },
            },
            "refusals": {
                "hop_limit": 0, "depth_limit": 1, "supervisor_limit": 0, "machine_limit": 0,
                "budget_exceeded": 2,
            },
        })
    }

    #[test]
    fn the_report_reads_as_text_within_an_80_column_card() {
        let text = text(&report());
        println!("{text}");
        for line in [
            "fleetos stats · last 1h · 2026-11-30T03:00:00Z to 2026-11-30T04:00:00Z",
            "asks · time from ask to reply",
            "  all       12 asked ·    10 answered ·    1 errors · p50   1.2s · p95  1m24s",
            "  live       8 asked ·     8 answered ·    0 errors · p50  400ms · p95   2.0s",
            "  woken      4 asked ·     2 answered ·    1 errors · p50  51.0s · p95  1m24s",
            "  all           4 wakes ·    1 failed · p50  48.0s · p95  1m20s",
            "  pi            1 wakes ·    1 failed · p50      - · p95      -",
            "  cold start p50 900ms (start to first output; codex, opencode, pi)",
            "  9 tasks · 6 done · 1 failed · 1 cancelled · 1 open",
            "  run p50 3m05s · p95 1h06m · queued p50 30ms",
            "  checks 4 · 3 passed (75%) · p50 21.0s",
            "  31 automatic · 5 asked · 3 allowed · 1 denied · 1 open",
            "  answered by supervisor 3 · by human 1 · time to answer p50 14.0s",
            "  all                          412.0k in ·  38.5k out ·   3.0M cached ·  $4.20",
            "  claude claude-sonnet-5-5     400.0k in ·  30.0k out ·   2.9M cached ·  $4.20",
            "  pi opencode-go/claude-haiku…  12.0k in ·   8.5k out ·  50.0k cached ·      -",
            "  under claude.fleetos.1       410.0k in ·  38.0k out ·   3.0M cached ·  $4.20",
            "  under human                    2.0k in ·    500 out ·      0 cached ·      -",
            "  woken turns                    1.5k in ·    300 out ·   9.0k cached ·  $0.02",
            "  hop 0 · depth 1 · supervisor 0 · machine 0 · budget 2",
        ] {
            assert!(
                text.lines().any(|l| l == line),
                "no line {line:?} in\n{text}"
            );
        }
        assert!(!text.contains("remote"), "{text}");
        for section in sections(&report()) {
            for line in section.lines {
                assert!(line.chars().count() <= 76, "{line}");
            }
        }
    }

    #[test]
    fn an_empty_report_has_no_times_and_no_checks() {
        let text = text(&json!({ "since": "24h" }));
        for line in [
            "  all        0 asked ·     0 answered ·    0 errors · p50      - · p95      -",
            "  0 tasks · 0 done · 0 failed · 0 cancelled · 0 open",
            "  no done checks",
            "  hop 0 · depth 0 · supervisor 0 · machine 0 · budget 0",
        ] {
            assert!(
                text.lines().any(|l| l == line),
                "no line {line:?} in\n{text}"
            );
        }
    }
}
