//! `fleetos shell install`: one function for each agent in the person's shell start file, so that
//! the `claude` they type is held (specs/held-sessions.md R-001, specs/own-agents.md R-009). A
//! function and not a program earlier in `PATH`: scripts and editors that call `claude` keep the
//! real one.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const BEGIN: &str = "# >>> fleetos shell >>>";
const END: &str = "# <<< fleetos shell <<<";

/// The lines for `shell`. `function` keeps an alias of the same name from being expanded here.
fn block(shell: &str, programs: &[String]) -> String {
    let one = |p: &String| {
        if shell == "fish" {
            format!(
                "function {p} --wraps {p}\n    if type -q fleetos\n        fleetos hold {p} $argv\n    \
                 else\n        command {p} $argv\n    end\nend\n"
            )
        } else {
            format!(
                "function {p} {{\n    if command -v fleetos >/dev/null 2>&1; then\n        \
                 fleetos hold {p} \"$@\"\n    else\n        command {p} \"$@\"\n    fi\n}}\n"
            )
        }
    };
    let first = programs.first().map_or("", String::as_str);
    let functions: String = programs.iter().map(one).collect();
    format!("{BEGIN}\n# Can be joined from another terminal (fleetos held) and outlives its window.\n# Without FleetOS: command {first}\n{functions}{END}\n")
}

/// The programs the block in `text` holds.
fn held(text: &str) -> Vec<String> {
    let Some((_, rest)) = text.split_once(BEGIN) else { return Vec::new() };
    let block = rest.split_once(END).map_or("", |(b, _)| b);
    let name = |l: &str| Some(l.trim().strip_prefix("fleetos hold ")?.split(' ').next()?.to_owned());
    block.lines().filter_map(name).collect()
}

/// What the person types to start each of these agents, given by its id.
fn typed(ids: &[String]) -> Result<Vec<String>, String> {
    let of = |id: &String| {
        let known = fleetos_proto::AgentKind::all().into_iter().map(|k| (k.as_str(), k.agent()));
        let (_, agent) = known
            .chain(fleetos_proto::agent::more())
            .find(|(k, _)| k == id)
            .ok_or_else(|| format!("no agent {id} here; `fleetos agent list` shows them and `fleetos agent add` adds one"))?;
        let run = &agent.run;
        if run.is_empty() || run.starts_with('-') || !run.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            return Err(format!("{} is started by a path, which nobody types; use: fleetos hold {run}", agent.name));
        }
        Ok(run.clone())
    };
    ids.iter().map(of).collect()
}

/// `text` with the block at its end, in place of one that is there. The newline before the block
/// belongs to it, so taking it out leaves a file with no last newline as it was.
fn with(text: &str, block: &str) -> String {
    format!("{}\n{block}", without(text))
}

fn without(text: &str) -> String {
    let Some(from) = text.find(BEGIN) else {
        return text.to_owned();
    };
    let Some(to) = text[from..].find(END).map(|i| from + i + END.len()) else {
        return text.to_owned();
    };
    let before = &text[..from];
    let after = &text[to..];
    format!(
        "{}{}",
        before.strip_suffix('\n').unwrap_or(before),
        after.strip_prefix('\n').unwrap_or(after)
    )
}

/// The person's shell and the file it reads when a terminal opens.
fn start_file() -> Result<(String, PathBuf), String> {
    let set = |v: &str| std::env::var_os(v).filter(|s| !s.is_empty()).map(PathBuf::from);
    let home = set("HOME").ok_or("HOME is not set")?;
    let shell = set("SHELL")
        .and_then(|s| Some(s.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let file = match shell.as_str() {
        "zsh" => set("ZDOTDIR").unwrap_or(home).join(".zshrc"),
        // Terminals on a Mac open login shells, which read this one.
        "bash" if cfg!(target_os = "macos") => home.join(".bash_profile"),
        "bash" => home.join(".bashrc"),
        "fish" => set("XDG_CONFIG_HOME").unwrap_or(home.join(".config")).join("fish/config.fish"),
        other => return Err(format!("zsh, bash and fish are supported, and this shell is {other:?}")),
    };
    Ok((shell, file))
}

/// Replace the file whole, or leave it: a start file cut short would break every new terminal.
fn write(file: &Path, text: &str) -> std::io::Result<()> {
    // Through a link, as dotfiles often are.
    let real = file.canonicalize().unwrap_or(file.to_owned());
    if let Some(dir) = real.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut new = real.clone().into_os_string();
    new.push(".fleetos-new");
    std::fs::write(&new, text)?;
    if let Ok(m) = std::fs::metadata(&real) {
        std::fs::set_permissions(&new, m.permissions())?;
    }
    std::fs::rename(&new, &real)
}

fn read(file: &Path) -> Result<String, String> {
    match std::fs::read(file) {
        Ok(b) => String::from_utf8(b)
            .map_err(|_| format!("{} is not UTF-8, so it is left alone", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// Hold the agents `ids` as well as those that are held already.
pub fn install(ids: &[String]) -> ExitCode {
    let done = typed(ids).and_then(|new| {
        let (shell, file) = start_file()?;
        let text = read(&file)?;
        let mut programs = held(&text);
        programs.extend(new.iter().filter(|p| !programs.contains(p)).cloned().collect::<Vec<_>>());
        let block = block(&shell, &programs);
        println!("Adding to {}:\n\n{block}", file.display());
        write(&file, &with(&text, &block)).map_err(|e| format!("{}: {e}", file.display()))?;
        println!("Open a new terminal and run {} as always. `fleetos held` lists what can be joined.", new.join(" or "));
        println!("To undo: fleetos shell remove");
        Ok(())
    });
    done.map_or_else(crate::fail, |()| ExitCode::SUCCESS)
}

/// Hold the agents `ids` no more, or none at all when none is named.
pub fn remove(ids: &[String]) -> ExitCode {
    let done = typed(ids).and_then(|gone| {
        let (shell, file) = start_file()?;
        let text = read(&file)?;
        let before = held(&text);
        let stay: Vec<String> =
            before.iter().filter(|p| !gone.is_empty() && !gone.contains(p)).cloned().collect();
        let left = if stay.is_empty() { without(&text) } else { with(&text, &block(&shell, &stay)) };
        if stay.len() == before.len() || left == text {
            println!("{} has nothing of FleetOS{}", file.display(), if gone.is_empty() { String::new() } else { format!(" for {}", gone.join(", ")) });
            return Ok(());
        }
        write(&file, &left).map_err(|e| format!("{}: {e}", file.display()))?;
        println!("Removed from {}. Terminals that are open keep it until they close.", file.display());
        Ok(())
    });
    done.map_or_else(crate::fail, |()| ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: held-sessions.AC-001
    #[test]
    fn installed_twice_and_removed_once_leaves_the_file_as_it_was() {
        for text in ["", "a", "a\n", "a\n\n", "export A=1\nalias claude='claude --x'\n"] {
            for shell in ["zsh", "fish"] {
                let two = ["claude".to_owned(), "gemini".to_owned()];
                let twice = with(&with(text, &block(shell, &two[..1])), &block(shell, &two));
                assert_eq!(held(&twice), two);
                assert_eq!(twice.matches(BEGIN).count(), 1);
                assert_eq!(without(&twice), text);
            }
        }
        // What was added after it stays.
        let later = format!("{}export B=2\n", with("a\n", &block("zsh", &["claude".to_owned()])));
        assert_eq!(without(&later), "a\nexport B=2\n");
    }
}
