//! FleetOS in Rex (specs/rex.md): worker panes placed beside the caller, labels that follow the
//! worker's state, and the console in a floating layer. Rex is reached only through its
//! documented CLI, `rex api call <method> -` with the arguments as JSON on stdin, since the
//! socket protocol under it is not documented. Rex has no way to add native widgets, so every
//! FleetOS view is a terminal block.
//!
//! The request builders are pure; [`Rex::call`] is the one place that runs `rex`.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// What every FleetOS pane's label starts with; also how the next worker pane finds the last.
pub const MARK: &str = "\u{25a3} ";

/// The label of the floating console's block.
pub const CONSOLE_LABEL: &str = "\u{25a3} fleetos console";

/// The flavor of a Rex terminal block.
const TERMINAL: &str = "com.superlogical.terminal.shell";

/// A Rex server, reached with the `rex` command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rex {
    /// `REX_SERVER`: which server, when not the default one.
    pub server: Option<String>,
}

/// Where a terminal runs in Rex: its block, and the server holding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Here {
    pub block: String,
    pub rex: Rex,
}

impl Here {
    /// The Rex terminal this process runs in, from `REX_BLOCK` and `REX_SERVER`.
    pub fn from_env() -> Option<Here> {
        let block = std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty())?;
        let server = std::env::var("REX_SERVER").ok().filter(|s| !s.is_empty());
        Some(Here {
            block,
            rex: Rex { server },
        })
    }
}

impl Rex {
    /// Call `method` with `args` on the session that holds `block`, and return its result.
    pub fn call(&self, block: &str, method: &str, args: &Value) -> Result<Value, String> {
        let mut cmd = Command::new("rex");
        cmd.args(["api", "call", "-s", block, method, "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(server) = &self.server {
            cmd.env("REX_SERVER", server);
        }
        let mut child = cmd.spawn().map_err(|e| format!("rex: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(args.to_string().as_bytes())
                .map_err(|e| format!("rex: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("rex: {e}"))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(format!("rex {method}: {why}"));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("rex {method}: {e}"))
    }

    /// Open `argv` in a pane beside the caller at `here`, labeled `label`, without taking
    /// focus: right of the caller for the first FleetOS pane of its window, below the last one
    /// after that, so the caller keeps its size. Returns the new block.
    pub fn open_pane(&self, here: &str, label: &str, argv: &[String]) -> Result<String, String> {
        let view = self.call(here, "session.view", &json!({}))?;
        let req = match last_pane(&view, here) {
            Some(last) => split_request(&last, "vertical", label, argv),
            None => split_request(here, "horizontal", label, argv),
        };
        let made = self.call(here, "session.new_split", &req)?;
        made["block_ids"][0]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("rex session.new_split: no block in {made}"))
    }

    /// Set a block's label.
    pub fn set_label(&self, block: &str, label: &str) -> Result<(), String> {
        self.call(
            block,
            "session.set_block_label",
            &json!({ "block_id": block, "label": label }),
        )
        .map(|_| ())
    }

    /// Show the console in a floating layer of the caller's window, or hide it, or show it
    /// again: what was done.
    pub fn toggle_console(&self, here: &str, argv: &[String]) -> Result<&'static str, String> {
        let view = self.call(here, "session.view", &json!({}))?;
        match console_layer(&view, here) {
            None => {
                self.call(here, "session.new_layer", &layer_request(argv))?;
                Ok("shown")
            }
            Some((layer, minimized)) => {
                let state = if minimized { "normal" } else { "minimized" };
                // Shown again, it comes to the front with focus.
                self.call(
                    here,
                    "session.set_layer_state",
                    &json!({ "layer_id": layer, "state": state, "focus": minimized }),
                )?;
                Ok(if minimized { "shown" } else { "hidden" })
            }
        }
    }
}

/// A worker pane's label: the worker and its state, as `▣ claude.w1 · busy`.
pub fn label(worker: &str, state: &str) -> String {
    let state = match state {
        "awaiting_approval" => "approval",
        s => s,
    };
    format!("{MARK}{worker} \u{b7} {state}")
}

/// The `session.new_split` request for a terminal running `argv`, split off `anchor` in
/// `direction` (horizontal: to its right; vertical: below it), not focused.
pub fn split_request(anchor: &str, direction: &str, label: &str, argv: &[String]) -> Value {
    json!({
        "anchor_id": anchor,
        "direction": direction,
        "side": "after",
        "focus": false,
        "layout": { "block": terminal_block(label, argv) },
    })
}

/// The `session.new_layer` request for the floating console, focused.
pub fn layer_request(argv: &[String]) -> Value {
    json!({
        "bounds": [0.08, 0.08, 0.84, 0.8],
        "focus": true,
        "layout": { "block": terminal_block(CONSOLE_LABEL, argv) },
    })
}

/// A terminal block running `argv` directly, with no shell between. A Rex terminal starts
/// from the Rex server's environment, so `FLEETOS_HOME` is passed on: the pane reaches the
/// same fleetosd as its caller.
fn terminal_block(label: &str, argv: &[String]) -> Value {
    let mut env = serde_json::Map::new();
    if let Some(home) = std::env::var_os("FLEETOS_HOME") {
        env.insert("FLEETOS_HOME".into(), json!(home.to_string_lossy()));
    }
    json!({
        "flavor": TERMINAL,
        "label": label,
        "options": { "shell": "none", "command": argv, "env": env },
    })
}

/// The blocks of the window holding `block`, each with its layer, from a `session.view`.
fn window_of<'a>(view: &'a Value, block: &str) -> Option<&'a Value> {
    view["windows"].as_array()?.iter().find(|w| {
        w["layers"].as_array().is_some_and(|layers| {
            layers.iter().any(|l| {
                l["blocks"]
                    .as_array()
                    .is_some_and(|bs| bs.iter().any(|b| b["block_id"] == block))
            })
        })
    })
}

/// The last FleetOS pane in the tiled layout of the window holding `block`.
pub fn last_pane(view: &Value, block: &str) -> Option<String> {
    let window = window_of(view, block)?;
    let mut found = None;
    for layer in window["layers"].as_array()? {
        if layer["kind"] != "tiled" {
            continue;
        }
        for b in layer["blocks"].as_array().into_iter().flatten() {
            let label = b["label"].as_str().unwrap_or("");
            if label.starts_with(MARK)
                && label != CONSOLE_LABEL
                && let Some(id) = b["block_id"].as_str()
            {
                found = Some(id.to_owned());
            }
        }
    }
    found
}

/// The floating console's layer in the window holding `block`, and whether it is minimized.
pub fn console_layer(view: &Value, block: &str) -> Option<(String, bool)> {
    let window = window_of(view, block)?;
    window["layers"].as_array()?.iter().find_map(|layer| {
        let has = layer["blocks"]
            .as_array()?
            .iter()
            .any(|b| b["label"] == CONSOLE_LABEL);
        let id = layer["layer_id"].as_str()?;
        has.then(|| (id.to_owned(), layer["state"] == "minimized"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(id: &str, label: &str) -> Value {
        json!({ "block_id": id, "label": label })
    }

    fn view(tiled: Vec<Value>, floating: Option<(Vec<Value>, Option<&str>)>) -> Value {
        let mut layers = vec![json!({ "layer_id": "layer:t", "kind": "tiled", "blocks": tiled })];
        if let Some((blocks, state)) = floating {
            let mut l = json!({ "layer_id": "layer:f", "kind": "floating", "blocks": blocks });
            if let Some(s) = state {
                l["state"] = json!(s);
            }
            layers.push(l);
        }
        json!({ "windows": [
            { "window_id": "window:other", "layers": [
                { "layer_id": "layer:o", "kind": "tiled", "blocks": [block("block:x", "▣ elsewhere · idle")] } ] },
            { "window_id": "window:w", "layers": layers },
        ] })
    }

    // spec: rex.AC-001
    #[test]
    fn the_first_worker_pane_goes_right_and_the_next_below_the_last() {
        let argv = vec!["fleetos".to_owned(), "attach".to_owned(), "claude.w1".to_owned()];
        let lone = view(vec![block("block:me", "shell")], None);
        assert_eq!(last_pane(&lone, "block:me"), None);
        let req = split_request("block:me", "horizontal", &label("claude.w1", "starting"), &argv);
        assert_eq!(req["anchor_id"], "block:me");
        assert_eq!(req["direction"], "horizontal");
        assert_eq!(req["side"], "after");
        assert_eq!(req["focus"], false);
        assert_eq!(req["layout"]["block"]["options"]["command"], json!(argv));
        assert_eq!(req["layout"]["block"]["options"]["shell"], "none");
        assert_eq!(req["layout"]["block"]["label"], "▣ claude.w1 · starting");

        let two = view(
            vec![
                block("block:me", "shell"),
                block("block:w1", "▣ claude.w1 · busy"),
                block("block:w2", "▣ claude.w2 · idle"),
            ],
            Some((vec![block("block:c", CONSOLE_LABEL)], None)),
        );
        // Not the pane of another window, nor the floating console.
        assert_eq!(last_pane(&two, "block:me").as_deref(), Some("block:w2"));
    }

    // spec: rex.AC-002
    #[test]
    fn a_label_shows_the_worker_and_its_state() {
        assert_eq!(label("claude.w1", "busy"), "▣ claude.w1 · busy");
        assert_eq!(label("claude.w1", "awaiting_approval"), "▣ claude.w1 · approval");
        assert_eq!(label("claude.w1", "idle"), "▣ claude.w1 · idle");
    }

    // spec: rex.AC-003
    #[test]
    fn the_console_layer_is_found_with_its_state() {
        let none = view(vec![block("block:me", "shell")], None);
        assert_eq!(console_layer(&none, "block:me"), None);
        let shown = view(
            vec![block("block:me", "shell")],
            Some((vec![block("block:c", CONSOLE_LABEL)], None)),
        );
        assert_eq!(console_layer(&shown, "block:me"), Some(("layer:f".into(), false)));
        let hidden = view(
            vec![block("block:me", "shell")],
            Some((vec![block("block:c", CONSOLE_LABEL)], Some("minimized"))),
        );
        assert_eq!(console_layer(&hidden, "block:me"), Some(("layer:f".into(), true)));
        let req = layer_request(&["fleetos".into(), "console".into()]);
        assert_eq!(req["layout"]["block"]["label"], CONSOLE_LABEL);
    }
}
