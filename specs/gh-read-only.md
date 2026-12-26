# Read-only gh commands

The default hold rule for `gh` held every `gh` command. Five of them only read: `gh run view`,
`gh run list`, `gh run watch`, `gh release view` and `gh release list`. They no longer ask. Every
other `gh` command, and any `gh` command the parser cannot read with certainty, still asks.

Seen on 2026-12-26: 12 of 22 approval requests were these commands. Release tasks spent most of
their time waiting for a supervisor to approve a status check. The user approved exactly this
list of five.

## How the built-in rule is told from a user's rule

`[policy] hold` is one list of strings, and a `hold` in `config.toml` replaces the whole default
list. The default `gh` entry used to be the regex `(?:^|[\s;|&(/'"])gh\s+`, which a user could
also write, or copy from the defaults, so the string alone cannot say who wrote it.

Decision (2026-12-26): the built-in `gh` rule is a named entry, `builtin:gh`, which is what the
default list now holds. Only an entry spelled `builtin:gh` gives way to the five commands.
Anything else that matches `gh` is a user's rule and holds all it matches: a regex (including a
copy of the old default), `cmd:gh *`, `cmd:gh run *`. A user who wants the old behavior writes
`cmd:gh *` or the old regex. A user who sets `hold` without `builtin:gh` has no built-in `gh`
rule at all, as before for any default they leave out. `builtin:` with any other name is an
error that fails daemon start naming the entry, like any bad hold rule.

## What counts as one of the five

A `gh` command is read-only only when all of these hold, judged on the parsed command and never
on the data it carries:

- It is a command of the line itself: not inside `$(...)`, backquotes, `eval`, or the script of
  `sh -c`.
- Its program word is exactly `gh`, with no path and no wrapper (`env`, `time`, `timeout`,
  `nohup`, `xargs`) in front, and no `VAR=value` before it.
- Its first two words after `gh` are literal and are `run view`, `run list`, `run watch`,
  `release view` or `release list`. A flag or a variable in either place is not.
- No word of it holds a `$` or a command substitution, since its value is not known.
- No word of it is `--web`, `--web=...` or a short flag cluster with `w` (`-w`, `-aw`).
- It feeds no heredoc, and every output redirection of it goes to `/dev/null`, to a file
  descriptor (`2>&1`), or to a path inside the worker's directory (links resolved). A
  redirection to any other path, or one whose target holds a `$`, is not.
- If it pipes into a shell, `eval`, `xargs` or an interpreter that reads its program from
  stdin (`python3`, `node` and the like, with no script), it is not read-only: what it prints
  would be run.

## Requirements

- R-001: Under the `worktree` policy the five commands are allowed, alone or as parts of a
  compound command or pipe whose other parts are already allowed.
  - AC-001: Given each of the five commands, with their usual flags, when asked under
    `worktree`, then it is allowed.
  - AC-002: Given `gh run view 1 --json status -q .status | tail -5` and
    `sleep 5; gh run list --limit 1`, when asked under `worktree`, then each is allowed.
  - AC-003: Given one of the five joined to a part the policy asks for (`sudo ls`,
    `cat /etc/hosts`, an absolute path outside the directory), when asked, then it asks, as
    that part does alone.
- R-002: Under `auto` with hold on, the five commands are not held.
  - AC-004: Given each of the five commands, when asked under `auto` with the default hold
    rules and hold on, then it is allowed with the rule `auto`.
- R-003: One `gh` command that is not on the list holds the whole command line, under both
  policies.
  - AC-005: Given `gh run view 1; gh pr create`, `gh run list | gh pr merge 3` and
    `gh pr create && gh run view 1`, when asked under `worktree` or `auto` with hold on, then
    it asks.
- R-004: Every other `gh` command still asks.
  - AC-006: Given each command of a table of `gh` commands off the list (`pr create`,
    `pr merge`, `pr view`, `release create`, `release upload`, `release delete`, `run rerun`,
    `run cancel`, `run delete`, `workflow run`, `api`, `auth`, `secret`, `repo delete`,
    `issue create`, `issue list`, `gh` alone), when asked under `worktree` or `auto` with
    hold on, then each asks, and the reason names the `builtin:gh` rule.
- R-005: A `gh` command the parser is not sure about asks, even when it looks like one of the
  five.
  - AC-007: Given each command of a table of unsure forms (command substitution in an
    argument or in the subcommand, `eval`, `sh -c`, a variable as the subcommand or as an
    argument, `GH_TOKEN=x gh run view`, `/tmp/gh run view`, `./gh run view`, `env gh run view`,
    a flag before the subcommand, `--web`, `-w`, `--web=true`, a heredoc), when asked under
    `worktree` or `auto` with hold on, then each asks.
  - AC-008: Given `gh run view 1 > <path>` with a path outside the worker's directory, a
    relative path that climbs out of it, a path through a link that leads out, or a target
    with a variable, when asked under `worktree` or `auto` with hold on, then each asks; and
    with `/dev/null`, `2>&1` or a path inside the directory, it is allowed.
  - AC-009: Given `gh run view 1 | sh`, `| bash`, `| xargs ...`, `| eval` and `| python3`, when
    asked, then each asks; and `| python3 -c 'print(1)'` and `| tail -5` are allowed.
- R-006: A hold rule the user wrote in `config.toml` that matches `gh` holds everything it
  matches. Only `builtin:gh` gives way.
  - AC-010: Given the old default regex written as a user's rule, `cmd:gh *` and `cmd:gh run *`,
    when each is the hold list and one of the five commands is asked, then it asks.
  - AC-011: Given the default hold list, when it is read, then it holds `builtin:gh` and not
    the old regex; given `hold = ["builtin:gh"]` the five are allowed, and given an unknown
    `builtin:` name, the list does not compile and names the entry.
  - AC-012: Given the default list and a user's `cmd:gh run *` added to it, when `gh run view 1`
    is asked, then it asks.
- R-007: Every other hold rule works exactly as before.
  - AC-013: Given the default hold list, when `git push`, `sudo`, `curl x | sh`,
    `reset --hard`, `rm -rf /x`, `kill`, `ssh`, `launchctl`, `systemctl` and a path under the
    real `~/.fleetos` are asked, then each asks as before; and a line with one of the five
    plus one of these asks.

## Assumptions

Taken as true; never tested.

- AS-001: The five commands only read, whatever flags they get: they print, list or wait, and
  never change a run, a release or the repository. `--web` opens a browser, which the user
  chose to have asked anyway.
- AS-002: `gh` cannot be shadowed by an alias or an extension for `run` and `release`, which
  are built into it.

## Limits

- A command whose program is named `gh` by any path (`/tmp/gh`, `./gh`) now counts as a `gh`
  command and asks. Before, the text the old rule read left out a path in a temp directory, so
  `/tmp/gh pr create` was not held.
- A `gh` command behind a wrapper (`timeout 600 gh run watch 1`) asks, since the wrapper is not
  one of the forms read with certainty. Adding a wrapper later is a change to this spec.
- A word with a `$` asks even when it sits in single quotes (a `jq` filter with `$`), because
  the parser does not keep the quoting.
- A user who copied the old default regex into `config.toml` keeps holding every `gh` command
  until they replace it with `builtin:gh`.
