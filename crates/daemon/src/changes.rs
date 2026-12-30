//! What a task changed in its files, as git tells it, for the console's Changes tab.

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

/// Files and lines of one file shown; more is said, not shown.
const FILES: usize = 40;
const LINES: usize = 600;

/// Git in `cwd`, without anything a repository's config could make it run.
fn git(cwd: &str, args: &[&str]) -> Option<(bool, String)> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "-C", cwd])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// The files of `paths` under `cwd` that differ from the commit that was there at `since`, also
/// when the task committed them, each with its changed lines.
pub fn of(cwd: &str, since: &str, paths: &[String]) -> Result<Vec<Value>, String> {
    if paths.is_empty() {
        return Err("It changed no files with its editing tools.".into());
    }
    if !Path::new(cwd).is_dir() {
        return Err("The folder it worked in is gone.".into());
    }
    let before = format!("--before={since}");
    let base = match git(cwd, &["rev-list", "-1", &before, "HEAD"]) {
        Some((true, id)) if !id.trim().is_empty() => id.trim().to_owned(),
        Some((true, _)) | Some((false, _)) => {
            return Err("This folder has no git history to compare with.".into());
        }
        None => return Err("git is not installed.".into()),
    };
    let mut out = Vec::new();
    for path in paths.iter().take(FILES) {
        let known = matches!(git(cwd, &["cat-file", "-e", &format!("{base}:./{}", relative(cwd, path))]), Some((true, _)));
        let diff = ["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        // A file git does not know yet is all new; that form ends with 1 when it differs.
        let text = if known || matches!(git(cwd, &["ls-files", "--error-unmatch", "--", path]), Some((true, _))) {
            git(cwd, &[&diff[..], &[&base, "--", path]].concat())
        } else {
            git(cwd, &[&diff[..], &["--no-index", "--", "/dev/null", path]].concat())
        };
        let Some((_, text)) = text else { continue };
        let lines: Vec<&str> = body(&text);
        if lines.is_empty() {
            continue;
        }
        out.push(json!({
            "path": relative(cwd, path),
            "lines": lines.iter().take(LINES).collect::<Vec<_>>(),
            "more": lines.len().saturating_sub(LINES),
        }));
    }
    if out.is_empty() {
        return Err("Its files are as they were before: the change was undone or is on another branch.".into());
    }
    Ok(out)
}

/// What `to` has that `from` has not, by file (specs/plans.md R-018).
pub fn between(root: &str, from: &str, to: &str) -> Result<Vec<Value>, String> {
    if !Path::new(root).is_dir() {
        return Err("The folder it worked in is gone.".into());
    }
    let names = match git(root, &["diff", "--name-only", "--no-renames", "-z", from, to]) {
        Some((true, names)) => names,
        Some((false, _)) => return Err("Its branch is gone.".into()),
        None => return Err("git is not installed.".into()),
    };
    let names: Vec<&str> = names.split('\0').filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        return Err("It changed no files.".into());
    }
    let mut out = Vec::new();
    for path in names.iter().take(FILES) {
        let args = ["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames", from, to, "--", path];
        let Some((true, text)) = git(root, &args) else { continue };
        let lines: Vec<&str> = body(&text);
        // A file git has no lines for, such as a picture, still counts as changed.
        let shown: Vec<&str> =
            if lines.is_empty() { vec!["(no text to show)"] } else { lines.iter().take(LINES).copied().collect() };
        out.push(json!({ "path": path, "lines": shown, "more": lines.len().saturating_sub(LINES) }));
    }
    if names.len() > FILES {
        out.push(json!({ "path": format!("and {} more files", names.len() - FILES), "lines": [], "more": 0 }));
    }
    Ok(out)
}

fn relative<'a>(cwd: &str, path: &'a str) -> &'a str {
    path.strip_prefix(cwd)
        .map(|p| p.trim_start_matches('/'))
        .filter(|p| !p.is_empty())
        .unwrap_or(path)
}

/// The lines of a diff from its first hunk on.
fn body(diff: &str) -> Vec<&str> {
    diff.lines().skip_while(|l| !l.starts_with("@@")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_committed_uncommitted_and_new_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().to_str().expect("path");
        let run = |args: &[&str], date: &str| {
            let ok = Command::new("git")
                .args(["-C", cwd, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_COMMITTER_DATE", date)
                .status()
                .expect("git")
                .success();
            assert!(ok, "{args:?}");
        };
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).expect("write");
        let early = "2026-12-29T01:00:00Z";
        run(&["init", "-q"], early);
        write("a.txt", "one\n");
        write("b.txt", "one\n");
        run(&["add", "."], early);
        run(&["commit", "-qm", "before"], early);
        write("a.txt", "two\n");
        run(&["commit", "-qam", "by the task"], "2026-12-29T03:00:00Z");
        write("new.txt", "fresh\n");
        let paths = ["a.txt", "b.txt", "new.txt"].map(|n| format!("{cwd}/{n}"));
        let got = of(cwd, "2026-12-29T02:00:00Z", &paths).expect("changes");
        let names: Vec<&str> = got.iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(names, ["a.txt", "new.txt"], "b.txt is unchanged");
        assert_eq!(got[0]["lines"], json!(["@@ -1 +1 @@", "-one", "+two"]));
        assert_eq!(got[1]["lines"], json!(["@@ -0,0 +1 @@", "+fresh"]));
        assert!(of(cwd, "2026-12-29T02:00:00Z", &[]).is_err());
    }
}
