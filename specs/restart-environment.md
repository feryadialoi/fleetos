# Restart environment

A restart of fleetosd must not change what its workers find (`PATH`) or when its schedules run
(`TZ`), and nothing may start the new daemon but the restart itself.

Seen on 2026-12-26 while installing v0.1.38, traced on the user's Mac: four Rex panes ran
`fleetos attach <worker>`. `fleetos update` stopped the old daemon. Before it could start the new
one, an attached pane that was reconnecting (`attach.rs`, `start_daemon`) started it first. A Rex
pane is started through `login ... bash --noprofile --norc` and has a short `PATH`, so the new
daemon and all 8 resumed workers lost node, gh, memoryos and planos (`/bin/sh: node: command not
found` in every hook). A second restart, from a full login shell, lost the same race. The parent
of the new daemon was the attach process both times. The daemon also takes `TZ` from whoever
starts it: with `TZ=UTC` inherited, every schedule moved to UTC and a daily one ran an extra time.

## How the race is closed

`<FLEETOS_HOME>/restart.lock` is a lock file. The restarting command (`fleetos update`,
`fleetos restart`, manual path) takes an exclusive `flock` on it before it stops the old daemon and
holds it until the new daemon answers. Any other process that finds no daemon (`ensure_running`:
attach, MCP servers, hooks, console, spawn, schedule) first asks for a shared lock on the same
file, and starts a daemon only after it gets the lock or the bound passes.

Why a lock and not a flag file or a timer: the kernel gives the lock back the moment the restarter
dies, whatever the cause, so a dead restarter never leaves a stale marker and never needs a
timeout to be noticed. A waiter is woken by that release, not by a poll. The bound
(`[daemon] restart_wait_s`, default 60) only covers a restarter that is alive and stuck.

## How PATH and TZ are chosen

- Restart: the previous daemon's own `PATH` and `TZ`, including `TZ` not being set. Each daemon
  writes them to `<FLEETOS_HOME>/fleetosd.env` when it starts, with its pid. The restarter reads
  the file before it stops the daemon and uses it only when the pid in it is the pid it is
  stopping. Otherwise (an older daemon wrote no file, or an older one's file is left) the new
  daemon gets the restarting command's own `PATH` and `TZ`, as before.
- Autostart (no previous daemon): `TZ` is the starter's, as before. `PATH` is the starter's, then
  the entries of the user's login shell `PATH` that it lacks, appended after. The login shell is
  `$SHELL -l -c`, run with no input, with a 3 second bound, then killed with its process group; a
  `SHELL` that is not an absolute path, fails, prints nothing usable or takes too long leaves the
  starter's `PATH` as it is. The starter's entries stay first, so a full shell or a nix shell
  keeps the order it chose; a Rex pane's short `PATH` gains the tools it lacks. Limit: the login
  shell reads `.zprofile` or `.profile`, not `.zshrc`, so a `PATH` set only there is not found.
  Why not an interactive shell: it needs a terminal, runs prompt code and can hang or print.

Only `PATH` and `TZ` are ever written to disk. The file is made with mode 0600 and the lock file
with mode 0600, in a home that is 0700.

## Requirements

- R-001: While a restart runs, a process that finds no daemon waits for the restart and does not
  start a daemon; the new daemon is started by the restarting command.
  Why: a pane that wins the race hands its short environment to the daemon and every worker.
  - AC-001: Given several processes that behave like attached panes (a short `PATH` and
    `TZ=UTC`) looping on a command that starts a daemon when none answers, when a restart runs,
    repeated 20 times, then the new daemon has the `PATH` and `TZ` of the old one every time.
  - AC-002: Given a restart holds the lock, when a process that needs a daemon runs, then it
    does not return before the restart lets go of the lock.
- R-002: A restart that dies midway does not leave the others waiting.
  - AC-003: Given the lock holder is gone (the lock is released), when a process needs a daemon,
    then it starts one at once, without waiting for the bound.
  - AC-004: Given the holder is alive and never lets go and `restart_wait_s` is 2, when a
    process needs a daemon, then it starts one after the bound, not before it.
- R-003: A restart keeps the `PATH` and `TZ` of the previous daemon, including a `TZ` that was not
  set.
  - AC-005: Given a daemon with its own `PATH` and `TZ=Asia/Jakarta`, when `fleetos restart` runs
    from a shell with another `PATH` and `TZ=UTC`, then the new daemon has the old `PATH` and
    `TZ=Asia/Jakarta`.
  - AC-006: Given a daemon with no `TZ`, when `fleetos restart` runs with `TZ=UTC`, then the new
    daemon has no `TZ`.
  - AC-007: Given the daemon wrote no `fleetosd.env` (an older one), when `fleetos restart` runs,
    then the new daemon has the restarting command's `PATH` and `TZ`.
  - AC-008: Given `fleetosd.env` names another pid than the daemon being stopped, when
    `fleetos restart` runs, then the file is not used.
- R-004: A daemon started with no previous one gets the tools of the user's login shell when the
  starter's `PATH` is short, and never fewer than the starter's `PATH`.
  - AC-009: Given a starter with `PATH=/usr/bin:/bin` and a login shell whose `PATH` adds
    `/opt/tools/bin`, when it starts the daemon, then the daemon's `PATH` is
    `/usr/bin:/bin:/opt/tools/bin`.
  - AC-010: Given a login shell that never exits, when a daemon is started, then it starts within
    the bound with the starter's `PATH`.
  - AC-011: Given a login shell that fails, prints nothing or is not an absolute path, when a
    daemon is started, then it has the starter's `PATH`.
  - AC-012: Given a login shell that prints text before the `PATH`, when a daemon is started,
    then only the `PATH` is used.
- R-005: Nothing but `PATH` and `TZ` is written to disk, and what is written is the owner's only.
  - AC-013: Given a starter with `FLEETOS_SECRET_PROBE=hunter2` in its environment, when a daemon
    is started and restarted, then no file in the home holds `hunter2`, and `fleetosd.env` has
    only `pid`, `path` and `tz`.
  - AC-014: Given a restart, then `fleetosd.env` and `restart.lock` have mode 0600.
- R-006: The systemd restart (`restart_systemd`) is unchanged: it takes no lock and records
  nothing, and systemd starts the daemon.
  - AC-015: Given a systemd unit is active, when the restart action is decided, then it is
    `Systemd`, as before.
- R-007: Two restarts at once do not both run.
  - AC-016: Given a restart holds the lock, when a second restart takes it, then it fails at
    once and says another restart is running.

## Assumptions

Taken as true; never tested.

- AS-001: `flock` is released by the kernel when its holder dies, on macOS and Linux.
- AS-002: The user's login shell can print its `PATH` with `printf` (bash, zsh, sh, fish).
