//! A pane beside the caller that shows a terminal worker: `fleetos attach <worker>` in a new
//! split of the terminal the caller runs in, when that terminal can split from the command line
//! (Rex or tmux). Elsewhere nothing opens and `fleetos attach` is how to look. The pane is only
//! a viewer: closing it, or Ctrl-] in it, leaves the worker running, and it closes by itself
//! when the worker ends.

use std::process::{Command, Stdio};

/// The label of a worker's pane in Rex; also how the next one finds where to go.
const MARK: &str = "\u{25a3} ";

/// Open a pane attached to `worker`: where it opened (`rex` or `tmux`), or why not.
pub fn open(worker: &str) -> Result<&'static str, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.display().to_string();
    if let Ok(block) = std::env::var("REX_BLOCK") {
        // The first worker pane goes right of the caller, the next ones under the last of them,
        // so the caller's own pane keeps its size.
        let (anchor, split) = match last_rex_pane(&block) {
            Some(b) => (b, "below"),
            None => (block, "right"),
        };
        let label = format!("{MARK}{worker}");
        let done = Command::new("rex")
            .args(["split", "-b", &anchor, "--split", split, "--ratio", "50", "--focus=false"])
            .args(["--label", &label, "--", &exe, "attach", worker])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("rex: {e}"))?;
        return if done.status.success() {
            Ok("rex")
        } else {
            Err(String::from_utf8_lossy(&done.stderr).trim().to_owned())
        };
    }
    if std::env::var_os("TMUX").is_some() {
        let done = Command::new("tmux")
            .args(["split-window", "-h", "-d", &exe, "attach", worker])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("tmux: {e}"))?;
        return if done.status.success() {
            Ok("tmux")
        } else {
            Err(String::from_utf8_lossy(&done.stderr).trim().to_owned())
        };
    }
    Err("this terminal cannot open a pane from the command line (Rex and tmux can)".into())
}

/// The last worker pane in the Rex session of `block`.
fn last_rex_pane(block: &str) -> Option<String> {
    let out = Command::new("rex")
        .args(["block", "ls", "-s", block, "--json"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut found = None;
    walk(&v, &mut |o| {
        let label = o.get("label").and_then(|l| l.as_str()).unwrap_or("");
        let id = o.get("id").or_else(|| o.get("block_id")).and_then(|i| i.as_str());
        if label.starts_with(MARK)
            && let Some(id) = id
        {
            found = Some(id.to_owned());
        }
    });
    found
}

fn walk(v: &serde_json::Value, f: &mut dyn FnMut(&serde_json::Map<String, serde_json::Value>)) {
    match v {
        serde_json::Value::Object(o) => {
            f(o);
            o.values().for_each(|x| walk(x, f));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, f)),
        _ => {}
    }
}
