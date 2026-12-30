//! `fleetos shell install`: one function in the person's shell start file, so that the `claude`
//! they type is held (specs/held-sessions.md R-001). A function and not a program earlier in
//! `PATH`: scripts and editors that call `claude` keep the real one.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const BEGIN: &str = "# >>> fleetos shell >>>";
const END: &str = "# <<< fleetos shell <<<";

/// The lines for `shell`. `function` keeps an alias of the same name from being expanded here.
fn block(shell: &str) -> String {
    let body = if shell == "fish" {
        "function claude --wraps claude\n    if type -q fleetos\n        fleetos hold claude $argv\n    \
         else\n        command claude $argv\n    end\nend"
    } else {
        "function claude {\n    if command -v fleetos >/dev/null 2>&1; then\n        \
         fleetos hold claude \"$@\"\n    else\n        command claude \"$@\"\n    fi\n}"
    };
    format!("{BEGIN}\n# `claude` can be joined from another terminal (fleetos held) and outlives its window.\n# Without FleetOS: command claude\n{body}\n{END}\n")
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

pub fn install() -> ExitCode {
    let done = start_file().and_then(|(shell, file)| {
        let (text, block) = (read(&file)?, block(&shell));
        println!("Adding to {}:\n\n{block}", file.display());
        write(&file, &with(&text, &block)).map_err(|e| format!("{}: {e}", file.display()))?;
        println!("Open a new terminal and run claude as always. `fleetos held` lists what can be joined.");
        println!("To undo: fleetos shell remove");
        Ok(())
    });
    done.map_or_else(crate::fail, |()| ExitCode::SUCCESS)
}

pub fn remove() -> ExitCode {
    let done = start_file().and_then(|(_, file)| {
        let text = read(&file)?;
        let left = without(&text);
        if left == text {
            println!("{} has nothing of FleetOS", file.display());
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
                let twice = with(&with(text, &block(shell)), &block(shell));
                assert_eq!(twice.matches(BEGIN).count(), 1);
                assert_eq!(without(&twice), text);
            }
        }
        // What was added after it stays.
        let later = format!("{}export B=2\n", with("a\n", &block("zsh")));
        assert_eq!(without(&later), "a\nexport B=2\n");
    }
}
