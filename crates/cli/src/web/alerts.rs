//! Alerts to the person's phones and computers (specs/alerts.md). This page server follows the
//! board, which holds the entries of all computers that joined, so it finds what is new in
//! "needs you" and tells fleetosd, which alerts each entry once. It runs with no page open,
//! and is woken by the events it follows and by the deadline of one held back request, never
//! by a timer that asks.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::time::Instant;

use super::Web;

/// How long the lead of an agent has to answer its request first. The same as `LEAD_FIRST` in app.js.
const LEAD_FIRST_MS: i64 = 60_000;

/// [`LEAD_FIRST_MS`], or what a test sets so that it need not wait a minute.
fn lead_first_ms() -> i64 {
    std::env::var("FLEETOS_TEST_LEAD_FIRST_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(LEAD_FIRST_MS)
}

/// When fleetosd does not answer, the next look. Nothing says that it is back: the feed of
/// events waits for an event first, so there is no sooner word than asking.
const RETRY: Duration = Duration::from_secs(3);

/// Events that come together are one look at the board: at most one a second.
const TOGETHER: Duration = Duration::from_secs(1);

/// The longest body of an alert, in letters: a locked screen shows a few lines.
const BODY_MAX: usize = 140;

/// Follow the board from now on, for as long as this server runs.
pub(super) fn start(web: Arc<Web>) {
    tokio::spawn(async move {
        let mut events = web.changed.subscribe();
        // What may be there already: an entry that came while this was not running.
        let mut held_until = look(&web).await;
        loop {
            let deadline = async {
                match held_until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                got = events.recv() => {
                    if matches!(got, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return;
                    }
                }
                () = deadline => {}
            }
            tokio::time::sleep(TOGETHER).await;
            // Whatever came meanwhile is in the look that follows.
            while !matches!(events.try_recv(), Err(TryRecvError::Empty | TryRecvError::Closed)) {}
            held_until = look(&web).await;
        }
    });
}

/// Read the board and tell fleetosd what it holds. The moment of the next look: that of the next
/// held back request, or soon when fleetosd could not be asked.
async fn look(web: &Web) -> Option<Instant> {
    let Ok(devices) = web.client.call("alerts", json!({ "as": "human", "op": "list" })).await else {
        // An older fleetosd has no alerts, and one that is down is asked again.
        return web.client.call("ping", json!(null)).await.is_err().then(|| Instant::now() + RETRY);
    };
    // Nobody to tell: nothing to read. The first device to sign up starts from what is there.
    if devices.as_array().is_none_or(Vec::is_empty) {
        return None;
    }
    let Ok(read) = crate::board::read(&web.client, web.zone).await else {
        return Some(Instant::now() + RETRY);
    };
    let server = matches!(web.access, super::Access::Login(_));
    let board = match web.live.lock() {
        Ok(live) => read.board(&live.act, &web.host, web.zone, server),
        Err(_) => return None,
    };
    let round = round(&board);
    let call = json!({ "as": "human", "op": "notify", "entries": round.entries, "present": round.present, "away": round.away });
    if let Err(e) = web.client.call("alerts", call).await {
        eprintln!("fleetos: alerts: {e}");
        return Some(Instant::now() + RETRY);
    }
    round.due.map(|ms| Instant::now() + Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
}

/// What one look at the board finds.
#[derive(Debug, Default)]
struct Round {
    /// Those to alert if they are new.
    entries: Vec<Value>,
    /// The key of every entry there is, held back ones too.
    present: Vec<String>,
    /// The computers that joined and did not answer: their entries may be there still.
    away: Vec<String>,
    /// Milliseconds until the first held back request is due.
    due: Option<i64>,
}

/// Which entries are to be alerted now: the page's own rule of what it shows as needing the
/// person, which holds back a request that its lead may answer for the first minute.
fn round(board: &Value) -> Round {
    let now = board["now"].as_i64().unwrap_or(0);
    let lead_first = lead_first_ms();
    let agents = board["agents"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = Round::default();
    for n in board["needs"].as_array().into_iter().flatten() {
        let key = key_of(n);
        out.present.push(key.clone());
        if n["type"] == json!("approval") && n["mine"] != json!(true) {
            let left = n["asked"].as_i64().map(|asked| asked + lead_first - now).filter(|left| *left > 0);
            if let Some(left) = left {
                out.due = Some(out.due.map_or(left, |d| d.min(left)));
                continue;
            }
        }
        let (title, body) = words(n, agents);
        out.entries.push(json!({ "key": key, "title": title, "body": body, "at": place_of(n, agents) }));
    }
    for c in board["computers"].as_array().into_iter().flatten() {
        if c["away"] == json!(true) {
            out.away.extend(c["id"].as_str().map(str::to_owned));
        }
    }
    out
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").trim().to_owned()
}

/// What an entry is, so that a new one of the same kind and id is new, and the same one is not.
fn key_of(n: &Value) -> String {
    let mut key = format!("{}|{}", text(n, "type"), text(n, "id"));
    // A schedule fails again after it went well: the run says which time.
    if n["type"] == json!("failing") {
        key += &format!("|{}", text(n, "task"));
    }
    key
}

/// Where the page opens the work of an entry: the same place as `placeOf` in app.js.
fn place_of(n: &Value, agents: &[Value]) -> String {
    if let Some(plan) = n["plan"].as_str() {
        return format!("plan:{plan}");
    }
    if let Some(auto) = n["schedule"].as_str() {
        return format!("auto:{auto}");
    }
    let agent = text(n, "agent");
    if agents.iter().any(|a| a["id"] == json!(agent)) {
        return agent;
    }
    format!("task:{}", text(n, "task"))
}

/// The work an entry is for: what its agent is called, and where.
fn work_of(n: &Value, agents: &[Value]) -> String {
    let agent = text(n, "agent");
    let found = agents.iter().find(|a| a["id"] == json!(agent));
    let title = found.map(|a| text(a, "title")).filter(|t| !t.is_empty()).or_else(|| {
        let goal = text(n, "goal");
        (!goal.is_empty()).then_some(goal)
    });
    let project = found.map(|a| text(a, "project")).unwrap_or_default();
    match (title, project.is_empty()) {
        (Some(t), false) => format!("{t}, in {project}"),
        (Some(t), true) => t,
        (None, false) => format!("In {project}"),
        (None, true) => agent,
    }
}

/// The title and the body of an alert. Only the words of the entry and the work it is for: never a
/// command, a result or a file, because a locked screen shows it to everybody.
fn words(n: &Value, agents: &[Value]) -> (String, String) {
    let work = work_of(n, agents);
    let name = if text(n, "schedule").is_empty() { text(n, "agent") } else { text(n, "schedule") };
    let said = |s: String| match s {
        s if s.is_empty() => work.clone(),
        s if s.ends_with(['.', '?', '!']) => format!("{s} {work}"),
        s => format!("{s}. {work}"),
    };
    let (title, body) = match text(n, "type").as_str() {
        "approval" => {
            let question = n["question"] == json!(true);
            // Its own description, or the question it asks; a tool call says the command, and
            // the detail of a question may be one.
            let what = if question {
                first_line(text(n, "text").strip_prefix("request_approval").unwrap_or("").trim())
            } else if n["words"] == json!(true) {
                first_line(&text(n, "text"))
            } else {
                "It wants to use a tool".to_owned()
            };
            (if question { "Asks you" } else { "Wants your OK" }, said(what))
        }
        "says" => ("Asks you", said(first_line(&text(n, "text")))),
        "proposed" => ("New automation", format!("{name}. {}", first_line(&text(n, "text")))),
        "connect" => ("Not connected", format!("{name} does not hear from GitHub yet")),
        "failing" => {
            let times = n["count"].as_u64().unwrap_or(1);
            ("Failed", format!("{name} failed {times} {}", if times == 1 { "time" } else { "times" }))
        }
        "failed" => ("Failed", said(first_line(&text(n, "goal")))),
        "review" => ("Ready to review", said(first_line(&text(n, "goal")))),
        "plan_ready" => ("Plan to look at", said(first_line(&text(n, "goal")))),
        "plan_failed" => ("No plan", said(first_line(&text(n, "goal")))),
        "plan_stuck" => ("A step failed", said(first_line(&text(n, "goal")))),
        "plan_done" => ("Plan done", said(first_line(&text(n, "goal")))),
        _ => ("Needs you", work),
    };
    (title.to_owned(), cut(&body))
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_owned()
}

/// At most [`BODY_MAX`] letters, without control characters.
fn cut(s: &str) -> String {
    let plain: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if plain.chars().count() <= BODY_MAX {
        return plain;
    }
    let mut short: String = plain.chars().take(BODY_MAX - 3).collect();
    short.truncate(short.trim_end().len());
    short + "..."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approval(id: &str, asked: i64, mine: bool) -> Value {
        json!({ "type": "approval", "id": format!("ask:{id}"), "agent": "claude.shop.w1", "lead": "claude.lead.1", "mine": mine,
                "asked": asked, "words": true, "text": "Run the checkout tests", "tool": "Bash", "full": "rm -rf /secret" })
    }

    fn board(needs: Vec<Value>) -> Value {
        json!({ "now": 1_000_000, "needs": needs, "computers": [{ "id": "mac", "state": "here" }, { "id": "desk", "away": true }],
                "agents": [{ "id": "claude.shop.w1", "title": "Voucher codes", "project": "shop" }] })
    }

    // spec: alerts.R-001
    #[test]
    fn a_request_its_lead_may_answer_waits_for_its_minute_and_then_is_due() {
        let r = round(&board(vec![approval("a", 970_000, false), approval("b", 900_000, false), approval("c", 999_000, true)]));
        let keys: Vec<&str> = r.entries.iter().map(|e| e["key"].as_str().unwrap_or("")).collect();
        // The one asked 30 s ago is held, the one asked 100 s ago and the person's own are not.
        assert_eq!(keys, ["approval|ask:b", "approval|ask:c"]);
        assert_eq!(r.present.len(), 3);
        assert_eq!(r.due, Some(30_000));
        assert_eq!(r.away, ["desk"]);
    }

    // spec: alerts.AC-003
    #[test]
    fn an_alert_has_the_words_and_the_work_and_never_the_command() {
        let r = round(&board(vec![approval("a", 0, true)]));
        let e = &r.entries[0];
        assert_eq!(e["title"], "Wants your OK");
        assert_eq!(e["body"], "Run the checkout tests. Voucher codes, in shop");
        assert_eq!(e["at"], "claude.shop.w1");
        assert!(!e.to_string().contains("rm -rf"));
    }

    #[test]
    fn a_request_without_words_does_not_say_its_command() {
        let mut n = approval("a", 0, true);
        n["words"] = json!(false);
        n["text"] = json!("Bash rm -rf /secret");
        let r = round(&board(vec![n]));
        assert_eq!(r.entries[0]["body"], "It wants to use a tool. Voucher codes, in shop");
        assert!(!r.entries[0].to_string().contains("secret"));
    }

    // spec: alerts.AC-003
    #[test]
    fn a_question_says_the_question_and_not_its_detail() {
        let mut n = approval("a", 0, true);
        n["question"] = json!(true);
        n["words"] = json!(false);
        n["tool"] = json!("request_approval");
        n["text"] = json!("request_approval Deploy the shop to production?");
        n["full"] = json!("Deploy the shop to production?\n\nmake deploy --prod");
        let r = round(&board(vec![n]));
        assert_eq!((&r.entries[0]["title"], &r.entries[0]["body"]), (&json!("Asks you"), &json!("Deploy the shop to production? Voucher codes, in shop")));
        assert!(!r.entries[0].to_string().contains("make deploy"));
    }

    #[test]
    fn a_result_is_not_in_the_alert_and_a_long_line_is_cut() {
        let done = json!({ "type": "failed", "id": "task:t1", "agent": "claude.shop.w1", "task": "t1",
                           "goal": "Fix the voucher rounding", "text": "The whole result with a path /Users/me/secret.txt" });
        let run = json!({ "type": "failing", "id": "failing:nightly", "agent": "nightly", "schedule": "nightly", "count": 3,
                          "task": "t9", "text": "a long result" });
        let r = round(&board(vec![done, run]));
        assert_eq!(r.entries[0]["body"], "Fix the voucher rounding. Voucher codes, in shop");
        assert_eq!(r.entries[1]["body"], "nightly failed 3 times");
        assert_eq!(r.entries[1]["key"], "failing|failing:nightly|t9");
        assert_eq!(r.entries[1]["at"], "auto:nightly");
        assert!(!r.entries.iter().any(|e| e.to_string().contains("secret")));
        assert_eq!(cut(&"word ".repeat(100)).chars().count(), BODY_MAX);
    }
}
