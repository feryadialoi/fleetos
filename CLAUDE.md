# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

### Never stop a process you did not start, and never by name

Stop only the processes you started in this session, by the PID you recorded when you started them (for example `kill $(cat $H/daemon.pid)`). Never use `pkill`, `killall`, or `kill $(pgrep ...)` to match by name or command line.

When testing FleetOS, start the test daemon with `FLEETOS_HOME` set to a temp directory and save its PID at once. The real daemon (`~/.cargo/bin/fleetos daemon`), its workers, the user's Claude Code sessions, Rex panes and browser tabs are never yours to stop.

**Why:** on 2026-12-13 a `pkill -n -f "fleetos daemon"`, meant for a test daemon, stopped the real fleetosd. On restart its workers claude.worker-one, two and three could not resume and exited, which closed their Rex panes.

### Run `cargo clean` regularly

`target/` grows by gigabytes across branches and test runs. Run `cargo clean` when a branch is merged and released, and whenever `du -sh target` is over 5 GB. Never while a build or test you started is still running, and not in the middle of a fix loop where the next build needs the cache.

**Why:** an unchecked `target/` fills the disk of the Mac that also runs the user's daemon and agents.

### Formatting

The repo is not rustfmt-clean and CI has no fmt gate. Never run `cargo fmt` over a crate or the workspace: format only the lines you wrote.

## Commands

```sh
cargo build                                   # debug build of every crate; the binary is target/debug/fleetos
cargo test --workspace                        # full suite (about 440 tests)
cargo test -p fleetos --test schedules        # one integration test file in crates/cli/tests
cargo test -p fleetos --test schedules a_runs_worker_stays_up   # one test by name
cargo test -p fleetos-daemon --lib config     # unit tests of one crate, filtered
cargo clippy --workspace --all-targets        # the old large_enum_variant warning is known
specos check <spec>                           # requirements in specs/<spec>.md and their tagged tests
cargo install --path crates/cli               # install a local build as ~/.cargo/bin/fleetos
fleetos restart --when-idle                   # make the user's daemon load the installed build
```

`fleetos --version` prints `<describe> (local build)` for a checkout build; only the release workflow sets `FLEETOS_VERSION`.

## Releases

Every push to `main` is a release: `.github/workflows/release.yml` reserves the next `v*` tag, builds Linux (musl) and Mac binaries and publishes them. Nobody tags by hand. `fleetos update` (run with `env -u TZ`, because Claude's shell has `TZ=UTC` and the daemon would run schedules in UTC) installs the latest release and restarts the daemon; the VPS `feryadi.dev` is updated the same way over ssh.

## Architecture

One daemon per machine (`fleetosd`, the `fleetos daemon` subcommand) and one stdio MCP server per agent session (`fleetos mcp --kind <kind>`), talking JSON-RPC over a Unix socket in `$FLEETOS_HOME` (default `~/.fleetos`). `docs/DESIGN.md` is the design record: sections 1 to 15 are the design, section 16.x records each change as built. Code comments cite these section numbers.

Crates (`crates/*`, one binary `fleetos` from `crates/cli`):

- **proto**: wire types only, no IO (addresses like `codex`, `pi@@vps`, `claude.app.w1`; envelopes; agent kinds; tiers).
- **store**: SQLite for endpoints, messages, tasks, events, schedules. Reading mail marks it read in the same transaction.
- **daemon**: `server.rs` holds the `Daemon` state and the RPC dispatch; `server/*.rs` are `impl Daemon` blocks per area (`control.rs` workers and tasks, `exchange.rs` ask/reply/wait, `nudge.rs` hooks and push, `schedule.rs`, `policy.rs` approvals, `warm.rs`, `mesh.rs`, `script.rs` code mode). `config.rs` is every `config.toml` field with its default. `tools.rs` maps MCP tool calls to daemon methods, shared by the MCP server and scripts. `mailtext.rs` is the one text format for delivered mail.
- **mcp**: the `fleetos_*` tools for one session; registers the session and keeps it alive. With `FLEETOS_CHANNEL=1` (set by `fleetos claude`) it pushes mail to Claude Code as channel notifications.
- **adapters**: pure argv building and output parsing for one headless "wake" turn of each CLI.
- **workers**: persistent workers over each CLI's own control protocol (claude stream-json or a terminal TUI held in a PTY, codex app-server, agy and opencode ACP, pi RPC), normalized to one `Command`/`Event` model.
- **mesh**: daemon to daemon over QUIC with pinned self-signed certificates.
- **night**: the night shift (DESIGN.md 16.39): a backlog worked by many agents, checked by others and landed on one tested line. A process of its own, `fleetos night serve`; all its state is an append-only journal.
- **rex** (`fleetos-rex-api`): Rex as the screen (DESIGN.md 16.35): worker panes, labels that follow the worker, the floating console, through `rex api call`.
- **cli**: subcommands, the console TUI (`top/`) and web console (`web.rs`), and agent hooks (`hook.rs`).

How mail reaches an agent: a message to a live session is stored and either woken by a hook at a turn boundary, pushed (Claude channels), or, for a FleetOS worker, steered into its running task or handed to it as a new task (`deliver_to_worker` in `control.rs`); an ask to an agent with no live session starts a headless wake turn whose final text is the reply.

## Specs and tests

Behavior changes start as a SpecOS spec in `specs/` (requirements `R-001`, acceptance criteria `AC-001`). A test proves one with a `// spec: <spec>.<id>` comment. Integration tests in `crates/cli/tests` start a real daemon in a temp `FLEETOS_HOME` through `common::DaemonGuard` and stand in for agent CLIs with small shell scripts that speak their protocol, configured under `[programs]` in the test's `config.toml`. They never use the user's daemon or real models.
