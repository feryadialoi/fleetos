//! A pane beside the caller that shows a terminal worker: `fleetos attach <worker>` in a new
//! split of the terminal the caller runs in, when that terminal can split from the command line
//! (Rex or tmux). Elsewhere nothing opens and `fleetos attach` is how to look. The pane is only
//! a viewer: closing it, or Ctrl-] in it, leaves the worker running, and it closes by itself
//! when the worker ends. In Rex the pane is made through Rex's server API and its label follows
//! the worker's state (specs/rex.md).

use std::process::{Command, Stdio};

/// Open a pane attached to `worker`: where it opened (`rex` or `tmux`), or why not.
pub fn open(worker: &str) -> Result<&'static str, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.display().to_string();
    if let Some(here) = rex_api::Here::from_env() {
        let argv = [exe, "attach".to_owned(), worker.to_owned()];
        here.rex
            .open_pane(&here.block, &rex_api::label(worker, "starting"), &argv)?;
        return Ok("rex");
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
