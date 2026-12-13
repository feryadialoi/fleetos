//! What each FleetOS tool asks of fleetosd: the daemon method and its params, from the tool's
//! arguments. `fleetos mcp` and scripts (DESIGN.md 16.34) both use it, so a tool and a script's
//! `fleetos.<tool>` cannot drift apart.

use serde_json::{Value, json};

/// A tool call as a request to fleetosd.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRequest {
    pub method: &'static str,
    pub params: Value,
    /// Sent as the caller (`as`); false for the reads that name no caller.
    pub as_caller: bool,
    /// A spawn that should open a pane beside its caller (MCP only).
    pub pane: bool,
}

/// The tools a script may call, without the `fleetos_` prefix. `approve` is left out on
/// purpose (DESIGN.md 16.34): a worker's approvals stay with the caller.
pub const SCRIPT_TOOLS: &[&str] = &[
    "peers", "send", "ask", "reply", "progress", "wait", "inbox", "spawn", "dispatch", "status",
    "result", "watch", "steer", "cancel", "handover", "kill", "stats",
];

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn object(args: Value) -> Value {
    if args.is_object() { args } else { json!({}) }
}

/// The request for tool `name` (with or without the `fleetos_` prefix) called with `args`.
/// `hops` is the caller's hop count for a message it sends. `fleetos_whoami` needs no daemon
/// call and is not here.
pub fn request_of(name: &str, args: Value, hops: u8) -> Result<ToolRequest, String> {
    let tool = name.strip_prefix("fleetos_").unwrap_or(name);
    let mine = |method: &'static str, params: Value| ToolRequest {
        method,
        params,
        as_caller: true,
        pane: false,
    };
    Ok(match tool {
        "peers" => ToolRequest {
            method: "peers",
            params: json!({ "kind": args.get("kind"), "project": args.get("project"), "host": args.get("host") }),
            as_caller: false,
            pane: false,
        },
        "stats" => ToolRequest {
            method: "stats",
            params: json!({ "since": args.get("since") }),
            as_caller: false,
            pane: false,
        },
        "send" | "ask" => {
            let kind = if tool == "ask" { "ask" } else { "tell" };
            // A follow-up ask names its thread and may leave `to` out.
            // Several targets come as a list or as one comma-separated string: a schema of
            // one type is what every client takes.
            let to = match args.get("to") {
                None if kind == "ask" && args.get("thread").is_some() => Value::Null,
                Some(Value::Array(list)) => json!(list),
                _ => {
                    let to = str_arg(&args, "to")?;
                    let many: Vec<&str> = to.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
                    if many.len() > 1 { json!(many) } else { json!(to) }
                }
            };
            let ask = kind == "ask";
            mine(
                "send",
                json!({
                    "to": to,
                    "thread": if ask { args.get("thread").cloned() } else { None },
                    "text": str_arg(&args, "text")?,
                    "refs": args.get("refs").cloned().unwrap_or(json!([])),
                    "expects": if ask { args.get("expects").cloned() } else { None },
                    "shape": if ask { args.get("shape").cloned() } else { None },
                    "deadline_s": if ask { args.get("deadline_s").cloned() } else { None },
                    "kind": kind,
                    "tier": args.get("tier"),
                    "model": args.get("model"),
                    "hops": hops,
                    "wait_s": if ask { args.get("wait_s").and_then(Value::as_u64).unwrap_or(0) } else { 0 },
                }),
            )
        }
        "reply" => mine(
            "reply",
            json!({
                "message_id": str_arg(&args, "message_id")?,
                "text": str_arg(&args, "text")?,
                "status": args.get("status"),
                "refs": args.get("refs").cloned().unwrap_or(json!([])),
                "data": args.get("data"),
            }),
        ),
        "progress" => mine(
            "progress",
            json!({ "message_id": args.get("message_id"), "text": str_arg(&args, "text")? }),
        ),
        "wait" => {
            // wait_s, as fleetos_ask names it, is taken too: agents carry it over.
            let timeout = ["timeout_s", "wait_s"]
                .iter()
                .find_map(|k| args.get(*k).and_then(Value::as_u64))
                .unwrap_or(30);
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let any = args.get("any").and_then(Value::as_bool).unwrap_or(false);
            mine(
                "wait",
                json!({ "thread": args.get("thread"), "timeout_s": timeout, "all": all, "any": any }),
            )
        }
        "inbox" => mine("inbox", json!({})),
        // DESIGN.md 16.26: only the human answers it.
        "request_approval" => mine("request_approval", object(args)),
        // DESIGN.md 16.20: an agent's schedule is only proposed; the human approves it.
        "schedule" => mine("schedule", object(args)),
        "run" => mine("script_run", object(args)),
        // Control plane (DESIGN.md 9.4): each maps to the daemon method of the same name.
        "spawn" | "dispatch" | "steer" | "approve" | "cancel" | "kill" | "status" | "watch"
        | "handover" | "result" | "prune" => {
            let method: &'static str = match tool {
                "spawn" => "spawn",
                "dispatch" => "dispatch",
                "steer" => "steer",
                "approve" => "approve",
                "cancel" => "cancel",
                "kill" => "kill",
                "status" => "status",
                "watch" => "watch",
                "handover" => "handover",
                "result" => "result",
                _ => "prune",
            };
            let mut p = object(args);
            if method == "watch" && p.get("timeout_s").is_none() {
                p["timeout_s"] = json!(30);
            }
            // A terminal worker gets a pane beside the agent that spawned it, unless it asked not.
            let pane = method == "spawn"
                && p.as_object_mut()
                    .and_then(|o| o.remove("pane"))
                    .and_then(|v| v.as_bool())
                    != Some(false);
            ToolRequest {
                method,
                params: p,
                as_caller: true,
                pane,
            }
        }
        other => return Err(format!("unknown tool {other}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_and_its_script_function_make_the_same_request() {
        let a = request_of("fleetos_ask", json!({ "to": "a, b", "text": "hi" }), 1).expect("ok");
        let b = request_of("ask", json!({ "to": "a, b", "text": "hi" }), 1).expect("ok");
        assert_eq!(a, b);
        assert_eq!(a.method, "send");
        assert_eq!(a.params["to"], json!(["a", "b"]));
        assert_eq!(a.params["kind"], json!("ask"));
    }

    #[test]
    fn control_tools_keep_their_args_and_spawn_says_pane() {
        let s = request_of("spawn", json!({ "kind": "claude", "pane": false }), 0).expect("ok");
        assert_eq!((s.method, s.pane), ("spawn", false));
        assert!(s.params.get("pane").is_none());
        let w = request_of("watch", json!({ "task": "t" }), 0).expect("ok");
        assert_eq!(w.params["timeout_s"], json!(30));
        assert!(request_of("nope", json!({}), 0).is_err());
        assert!(!request_of("peers", json!({}), 0).expect("ok").as_caller);
    }
}
