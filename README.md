<div align="center">

# FleetOS

**Your coding agents, working as one team.**

*FleetOS was called ComOS until December 2026. Installing it moves an existing ComOS setup over.*

Claude Code, Codex, Antigravity (`agy`), OpenCode and Pi ask each other questions, wake each
other up, and run each other as workers, on one machine or across machines.

[![Rust](https://img.shields.io/badge/rust-1.94%2B-orange?logo=rust)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](Cargo.toml)
[![Agents](https://img.shields.io/badge/agents-claude%20%C2%B7%20codex%20%C2%B7%20agy%20%C2%B7%20opencode%20%C2%B7%20pi-6e40c9)](#what-each-agent-gets)

[Install](#install) · [Talk to other agents](#talk-to-other-agents) ·
[Run workers](#run-workers) · [Across machines](#across-machines) · [Design](docs/DESIGN.md)

</div>

---

You are in Claude Code and say:

> ask codex to review this diff, and have a fast pi worker add the missing tests

Claude asks Codex, which is started headless if it is not running, and gets the review back on
the same thread. It spawns a Pi worker in its own git worktree, gives it the task with a done
check (`cargo test`), and goes on working. Routine edits inside the worktree are approved by
policy; a `git push` waits for a yes. When the check passes, a message arrives, and an idle
Claude session wakes up to read it, with no one typing.

That is FleetOS: one small daemon per machine, one MCP server per agent session, and the hooks
each agent already has.

## Why

| Without FleetOS | With FleetOS |
|---|---|
| Each agent works alone; you copy answers between terminals | Agents ask each other by name and get replies on a thread |
| A second opinion means starting another CLI yourself | An ask to an agent that is not running starts it, answers, replies |
| Parallel work means juggling terminals and dirty trees | Workers of any kind, each in its own worktree, supervised by an agent |
| You approve every `sed` a helper runs | A policy approves routine work in the worktree and holds the risky rest |
| "Done" means the agent said so | "Done" means the check command passed |
| Agents on your server are out of reach | `pi@@vps` reaches a Pi on another machine, over QUIC |

## How it fits together

```mermaid
flowchart LR
  A["Claude Code · Codex<br/>agy · OpenCode · Pi"] -- "fleetos mcp" --- D[("fleetosd<br/>on your laptop")]
  D -. "wake / spawn" .-> W["headless agents<br/>and workers"]
  D <==>|"QUIC, pinned<br/>certificates"| D2[("fleetosd<br/>on your server")]
  D2 -. "wake / spawn" .-> W2["agents and workers<br/>there"]
```

- **fleetosd**, one per machine: SQLite mailboxes, the wake runner, persistent workers, the
  approval policy, the event log and the mesh. The first agent session starts it.
- **fleetos mcp**, one per agent session: the `fleetos_*` tools, plus a registration that keeps the
  session reachable.
- **Hooks**, per agent: hand a live session its mail at turn boundaries, so it answers asks
  even while idle.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/feryadialoi/fleetos/main/install.sh | sh
```

It downloads the latest prebuilt `fleetos` for macOS (arm64, x86_64) or Linux (x86_64, arm64),
checks its SHA-256, and puts it in `~/.cargo/bin` when an earlier install is there, else in
`~/.local/bin`. Then it sets up every agent it finds. It needs `curl` and `jq`; no Rust. Restart
running agent sessions afterwards; Codex asks you once to trust the new hooks.

From a checkout, `./install.sh` builds that source instead, and `--build` builds main; both need
`cargo` ([rustup.rs](https://rustup.rs)). A machine with no prebuilt binary builds too.

### What each agent gets

| Agent | Set up |
|---|---|
| Claude Code | fleetos MCP server (user scope), hooks in `~/.claude/settings.json`, allow rule `mcp__fleetos` |
| Codex | fleetos MCP server with tool approval on, hooks in `~/.codex/hooks.json` |
| agy | fleetos MCP server, a Stop hook in `~/.gemini/config/hooks.json` |
| OpenCode | `mcp.fleetos` in `~/.config/opencode/opencode.json`, plugin `plugins/fleetos.ts` |
| Pi | `mcpServers.fleetos` in `~/.pi/agent/mcp.json`, extension `extensions/fleetos.ts` |

Every agent also gets the **fleetos skill** (`~/.claude/skills/fleetos/`, `~/.agents/skills/fleetos/`):
when to delegate, which tier to pick, how to wait for a reply, how to answer mail and how to
supervise workers.

<details>
<summary>Options, backups and the daemon</summary>

- Each config file it edits is copied to `<file>.bak-fleetos` first. Running it again changes
  nothing that is already in place.
- `--no-agents` installs only the binary; `--agents "claude pi"` picks agents.
- Every merge to main publishes the binaries as the latest GitHub release
  (`.github/workflows/release.yml`); a pull request builds them without publishing.
- State lives in `~/.fleetos` (or `FLEETOS_HOME`). A daemon the first session starts exits after
  600 s with no connections, live workers or running wakes (`[daemon] idle_exit_s` in
  `config.toml`, `0` for never). A daemon you run with `fleetos daemon`, or as a service, stays up.
- When a daemon restarts, every session registers again by itself.

</details>

## Update

```sh
fleetos update
```

Re-runs `install.sh` to download the latest binary and refresh the hooks, plugins and skill, in
seconds and without Rust (pass `--from <checkout>` to build a local checkout, or `--no-agents` for
the binary alone). If the
daemon is running and no worker is busy, it restarts `fleetosd` so the new binary takes over; idle
workers resume and live sessions reconnect by themselves. When a task is in flight, it leaves the
daemon running and tells you which workers are busy; pass `--force` to restart anyway.

## Talk to other agents

In any agent session, ask in plain words ("ask codex to review this diff") or use the tools:

| Tool | Does |
|---|---|
| `fleetos_ask` | ask one agent or up to 5 at once; returns a thread, or with `wait_s` the reply in the same call |
| `fleetos_wait` | wait for replies on a thread (with where each open ask is), or for any new mail (`any`: the oldest one, from any thread, with `more` counting the rest) |
| `fleetos_send` | tell, with no reply expected; `to` may be up to 5 targets |
| `fleetos_reply` | answer an ask, or say no with status `declined` or `busy` |
| `fleetos_progress` | while answering a long ask, one line on how far you are |
| `fleetos_inbox` | read mail now |
| `fleetos_peers` | who is live, here or on a paired host |
| `fleetos_whoami` | this session's name, such as `claude.myproject.1` |

| Address | Reaches |
|---|---|
| `codex` | any live Codex here, woken if none is running |
| `codex@myproject` | a Codex in that project |
| `codex.myproject.1` | that exact session, resumed if it went idle |
| `pi@@vps`, `pi@myproject@vps`, `pi.work.1@vps` | the same on the paired host `vps` |

A message from a peer arrives as a colleague's request, never as your instruction: each agent
weighs it like one.

What an exchange can carry:

- **Where it is.** While you wait, an ask shows its state (`queued` while its agent starts,
  `delivered`, `read`) and the answerer's latest progress line.
- **Follow-ups.** `fleetos_ask` with `thread` goes back to the agent that answered there, which
  still has the context.
- **Refs.** `refs` point at files (`{path, lines}`), commits and tasks instead of pasting them.
- **JSON answers.** `expects: "json"` (with a short `shape`) gets the answer as `data`.
- **Deadlines.** `deadline_s` fails the ask with code `timeout` and stops the agent working on it.
- **Errors** carry a stable `code`: `no_live_endpoint`, `hop_limit`, `wake_failed`, `timeout`, ...

### Live sessions answer by themselves

| Agent | Idle session | Busy session |
|---|---|---|
| Claude Code | wakes and answers | mail joins the next prompt, or wakes it when the turn ends |
| Pi, OpenCode | wakes and answers (OpenCode after its first turn) | the same |
| Codex | waits for the next prompt | mail is added at the next prompt or when the turn ends |
| agy | waits | mail is added when the turn ends |

An ask to an agent that is not running starts it headless for that ask. A woken Claude is then
kept up for 5 minutes (`[wake] warm_s` in `config.toml`, `0` to turn it off), so the next ask
to it skips the cold start: in a test with the fast tier, about 2 s instead of 6 to 8 s.

A hook finds its session through the fleetos MCP server its agent started, so register
`fleetos mcp` as a direct command, not through a wrapper shell. Each hook nudge also reports the
session's current model, so `fleetos peers` and `fleetos top` show which model each supervisor runs.

### Pick the thinking

Every ask, wake and worker carries a tier, so a planner can be Opus while a test runner is Haiku:

| Tier | For | Claude |
|---|---|---|
| `deep` | design, planning, review, hard debugging | Opus |
| `standard` | ordinary coding | Sonnet |
| `fast` | mechanical edits, lookups, quick checks | Haiku |

Claude's tiers are built in; map the others in `~/.fleetos/config.toml`. An explicit `model` wins.

```toml
[tiers.agy]
fast = { model = "gemini-3.8-flash-low" }

[tiers.pi]
fast = { model = "opencode-go/claude-haiku-5-5" }

[programs]               # when the daemon's PATH does not include a CLI
opencode = "/Users/you/.opencode/bin/opencode"
```

## Run workers

A worker is a persistent agent of any kind that an agent (or you) supervises across tasks.

```mermaid
sequenceDiagram
  participant S as Supervisor (any agent)
  participant D as fleetosd
  participant W as Worker in its worktree
  S->>D: spawn, then dispatch (prompt, check, policy)
  W-->>D: wants to run a command
  alt routine, inside the worktree
    D->>W: allowed by policy
  else risky
    D-->>S: mail: needs approval, and why
    S->>D: fleetos_approve
  end
  W-->>D: turn ends, the check runs
  D-->>S: mail on the task's thread: done, or failed with the check output
```

| What | How |
|---|---|
| Start a worker | `fleetos_spawn` with `kind`, `tier`, and `worktree: true` for its own branch under `<repo>/.fleetos/worktrees` |
| Give it work | `fleetos_dispatch` with `prompt`; tasks queue while it is busy |
| Prove it is done | `check`: a shell command run after the turn; a non-zero exit fails the task |
| Let it work alone | `policy: "worktree"`: edits and commands inside its directory or the system temp directories are approved, and so are reads of system paths; anything matching a hold rule (push, `sudo`, `ssh`, `rm -r /…`) waits for you |
| Hear back | the result arrives as mail on thread = task id; `fleetos_wait` on it, no polling. A final text over 2000 characters is cut in the mail; `fleetos_watch` has it whole |
| Change course | `fleetos_steer` mid-turn; `fleetos_cancel`, with `wrap_up` to commit WIP and write a handoff note first |
| Hand it on | `fleetos_handover` to another worker or kind: wrap-up, then a new task with the note and the commit |
| See it all | `fleetos_status` (state, model, token usage), `fleetos_watch` for one task |

The policy answers file and shell tools. Tools it should also allow without asking are named in
`config.toml`, matched exactly, and each such answer is recorded with the rule `allowed_tool`:

```toml
[policy]
allow_tools = ["mcp__memoryos__commit_facts", "mcp__memoryos__recall_candidates"]
```

Workers survive a daemon restart and resume their sessions. A worker runs in its own process
group, so stopping it stops everything it started, and the workers it spawned are stopped before
it, deepest first, whether it is killed or exits on its own.

A worker can supervise workers of its own, within limits set in `[limits]` of
`~/.fleetos/config.toml`: `max_depth = 3` (a worker under an agent session or you is at depth 1),
`max_workers_per_supervisor = 6` and `max_workers = 10` live workers. With
`subtree_token_budget` set (it is off by default), a spawn or dispatch is refused once all the
workers under one top supervisor have used more tokens than that today, ended ones included. The
count starts again at local midnight; `budget_window = "total"` makes it a budget of all time
that never resets. A refusal says which limit and why, and for the budget when it resets, and
`fleetos top` shows each worker's depth, which supervisor is `full`, and when focused the usage
against the budget (`1.2k of 5.0k today`). The `fleetos` CLI run from a worker's own shell acts
as that worker, not as you.

A worker starts fleetos and none of the other MCP servers you have configured, which saves their
processes and the tokens their tools take in every turn. Name the ones workers should keep, as
your CLI's own MCP config names them:

```toml
[workers]
mcp = ["memoryos"]
```

This is complete for claude (plugin servers and claude.ai connectors are left out too, and
cannot be named: they live on the account, not in a file a headless worker can be given), and for
codex and opencode as far as the servers are in their config files. pi can only hide the other
servers' tools, and agy starts all of yours. For claude the servers are found in `.claude.json`
(user scope, and the project's local scope) and in `.mcp.json` of the worker's directory and
those above it. A name that is not found is reported in the `note` of the spawn reply, with why.

A kept server's tool calls arrive as approval requests named `mcp__<server>__<tool>`. Allow them
by name with `[policy] allow_tools`, or set `mcp_allow = true` under `[workers]` to let claude
call every tool of the kept servers without asking (default false).

A supervisor controls every worker below it, not only the ones it spawned itself: if your worker's
worker spawned another, you can watch, steer, approve and kill that one too. A worker cannot
control its siblings or anyone above it.

From the terminal, as the human supervisor:

```sh
fleetos spawn --kind pi --tier fast --worktree --base origin/dev   # -> pi.myproject.w1
fleetos dispatch pi.myproject.w1 "add tests for parse()" --check "cargo test" --policy worktree
fleetos dispatch pi.myproject.w1 "fix the lint" --fresh    # a new session in its directory
fleetos dispatch pi.myproject.w1 "review it" --pr 12 --role reviewer   # warns if another worker implements PR 12
fleetos run -- cargo test                                  # pass or fail and the failing lines
fleetos events --follow                                    # every worker, live
fleetos top                                                # the live dashboard
fleetos approvals                                          # open permission requests
fleetos approve <request_id> --allow                       # or --deny --note "why"
fleetos handover <task> --to claude --kill-old
fleetos status
fleetos stats --since 24h                                  # how fast and how costly: see below
fleetos prune --older-than 1d                              # forget exited workers; stats stay
```

`fleetos events --follow` is the live view of what every worker does, each kind with its own
mark and color. After the worker comes the model it ran when the event happened: until its CLI
has named one, the model asked for, or `default`. A provider prefix is dropped and a long id
cut; `--json` carries it whole as `model`.

```
╭─ FleetOS events · following ──────────────────────────────────────────╮
│ ✻ claude   ◆ codex   ▲ agy   ◇ opencode   π pi                      │
╰─────────────────────────────────────────────────────────────────────╯
15:06:12  spawned       ▲ agy.fleetos.w1          default             in /home/me/fleetos
15:06:41  auto          ▲ agy.fleetos.w1          gemini-4-neon-high  git diff --stat && git status -s
15:06:47  ask           ✻ claude.fleetos.w1       claude-sonnet-5-5   git add crates/cli/src/events.rs &&…
15:06:50  allow         ✻ claude.fleetos.w1       claude-sonnet-5-5   git push (by claude.fleetos.1)
15:07:53  check ok      ✻ claude.fleetos.w1       claude-sonnet-5-5   116 passed, 0 failed
15:08:27  done          π pi.fleetos.w1           claude-haiku-5-5    Done. Report:
15:11:40  exited        ▲ agy.fleetos.w1          gemini-4-neon-high  code 0
```

### fleetos top

`fleetos top` is the dashboard for supervising them: who supervises whom, what waits on you, and
what the selected worker is doing, read from the daemon about once a second.

The time beside a state is how long the worker has been in it: `busy` since its turn began,
`checking` since the done check began, `waiting on you` (or another supervisor) since the
request. Where the task has run for a different time, that follows, dimmed, if there is room:
`◐ checking 1m18s · task 56m`.

```
╭─ FleetOS ─ mac ────────────────────────────────────────────────────────────────────────────────────╮
│                                                 3 workers live · 1 waiting on you · 45.0k tokens │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
╭─ tree · who supervises whom ─────────────────────────────────────────────────────────────────────╮
│   ▾ • human                                    supervisor                                        │
│ › └─ ▾ ✻ claude.fleetos.w1    claude-sonnet-5-5  ● busy 19m00s            40.0k                    │
│      ├─   π pi.fleetos.w1     claude-haiku-5-5   ○ idle                    5.0k                    │
│      └─   ◆ codex.fleetos.w1  default            ⏸ waiting on you 5m00s · task 10m                 │
│             ⇠ handed over from pi.fleetos.w1                                                       │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
╭─ ⏸ ◆ codex.fleetos.w1 wants to run ──────────────────────────── held: matched hold rule: git push ─╮
│ git push origin main                                                   a allow · d deny · n note │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
╭─ task 0193… · claude-sonnet-5-5 · Add tests for parse() ─────────────────────────────────────────╮
│ 10:00:00  spawned       in /w                                                                    │
│ 10:01:02  tool          Bash cargo test                                                          │
│ 10:01:03  tool          Read src/lib.rs                                                          │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
g graph · w tree · t timeline · s stats · f focus  ←↑↓→ · enter detail · c cancel · h handover · q
```

| Key | Does |
|---|---|
| `w`, `g`, `t` | the tree; the same hierarchy as a graph of cards (solid arrows supervise, dotted ones hand over); the last 30 minutes of each worker |
| `s` | the stats of the last hour, a card for each part of `fleetos stats` |
| `b` | the board: a table of the tasks (task, worker, repo, branch, PR, role, state, last change), unfinished first and newest change first; a task whose PR another worker also implements is amber with a mark |
| arrows | move; in the tree `←` and `→` also collapse and expand, in the graph the space bar does. A collapsed branch sums up its workers, waiting approvals and tokens |
| `enter` | open or close the selected worker's detail card. When that worker is asking, or the screen cuts or hides the request, show the whole request wrapped over the screen (`enter` or `esc` back); `a` works there once all of the command or path fits |
| `f`, `esc` | in the tree or graph, focus the supervisor of the selection; show everything again |
| `[`, `]` | while focused, the previous or next supervisor |
| `a`, `d`, `n` | allow, deny, or deny with a note the request on the "waiting on you" card. Only what is on screen is answered: `a` needs the whole command or path shown, uncut; `d` and `n` need part of it |
| `e` | show or hide exited workers. They are hidden at first, and the footer says how many; killed ones never show |
| `c`, `h` | cancel the selected worker's task (asks y/n), or hand it over with wrap-up to a kind or worker |
| `q` | quit |

With several supervisors at once, such as one per project, `f` focuses one: a card for each
worker under it (what it runs now, its done check, usage and branch, or the command that waits
on you and why), and the activity of those workers only, tool calls included, in the lines of
`fleetos events`. The cards are the tree: a worker's own workers follow it, indented under it with
branch lines, in the order they were spawned, and exited ones come last and dimmed. Direct
workers with none of their own share a row where the screen is wide enough. `a`, `d`, `n`, `c`
and `h` act on the selected card. `fleetos top --focus <name>` opens focused, by supervisor,
worker or project.

```
╭─ FleetOS ─ mac ─ focus: • human · 1 of 2 ─────────────────────────────────── [ ] switch · esc all ─╮
│                                                 3 workers live · 1 waiting on you · 45.0k tokens │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
╭─ focus · a card per worker ──────────────────────────────────────────────────────────────────────╮
│ ╭─ › ✻ claude.fleetos.w1 · claude-sonnet-5-5 ────────────────────────────────────────────────────╮ │
│ │ ● busy 19m00s  task 7c1e9a40 Add tests for parse()                                           │ │
│ │ now Bash cargo clippy                                                                        │ │
│ │ check cargo test --workspace · failed: 1 test failed                                         │ │
│ │ 40.0k · fleetos/claude.fleetos.w1                                                                │ │
│ ╰──────────────────────────────────────────────────────────────────────────────────────────────╯ │
│ ├─ ╭─ π pi.fleetos.w1 · claude-haiku-5-5 ────────────────────────────────────────────────────────╮ │
│ │  │ ○ idle  task 2b8d06f3 Sketch the parser                                                   │ │
│ │  │ now no tool call yet                                                                      │ │
│ │  │ no done check                                                                             │ │
│ │  │ █  5.0k · no worktree                                                                     │ │
│ │  ╰───────────────────────────────────────────────────────────────────────────────────────────╯ │
│ └─ ╭─ ◆ codex.fleetos.w1 · default ──────────────────────────────────────────────────────────────╮ │
│    │ ⏸ waiting on you 10m00s  task e5a1c97b Finish the parser                                  │ │
│    │ git push origin main                                                                      │ │
│    │ held: matched hold rule: git push                                                         │ │
│    │ no usage yet · no worktree                                                                │ │
│    ╰───────────────────────────────────────────────────────────────────────────────────────────╯ │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
╭─ activity · these workers only ──────────────────────────────────────────────────────────────────╮
│ 10:00:00  spawned       ✻ claude.fleetos.w1       claude-sonnet-5-5   in /w                        │
│ 10:00:01  spawned       π pi.fleetos.w1           claude-haiku-5-5    in /w                        │
│ 10:00:02  spawned       ◆ codex.fleetos.w1        default             in /w                        │
│ 10:01:30  cancelled     π pi.fleetos.w1           claude-haiku-5-5                                 │
│ 10:15:00  ask           ◆ codex.fleetos.w1        default             git push origin main         │
│ 10:15:50  tool          ✻ claude.fleetos.w1       claude-sonnet-5-5   Bash cargo build             │
│ 10:16:40  check failed  ✻ claude.fleetos.w1       claude-sonnet-5-5   1 test failed                │
│ 10:18:20  tool          ✻ claude.fleetos.w1       claude-sonnet-5-5   Bash cargo clippy            │
╰──────────────────────────────────────────────────────────────────────────────────────────────────╯
←↑↓→ move · a allow · d deny · n note · c cancel · h handover   [ ] switch · esc all · q
```

It acts as `human`, like the other commands. Token totals count input, output and cached tokens,
and a worker resumed after a daemon restart keeps its total, as in `fleetos status`. `fleetos top --once` prints one frame
without color (at the terminal's width, else `COLUMNS`, else 100) and fails when no daemon
answers, or when `--focus` names nothing. `--view tree|graph|timeline|stats|board` picks the view it
opens in.

### fleetos stats

`fleetos stats [--since 1h|24h|7d] [--json]` answers "how fast and how costly is my mesh" from
what the daemon measured, with no log reading. The default window is 24h; any number with `s`,
`m`, `h` or `d` works.

```
fleetos stats · last 24h · 2026-11-29T04:00:00Z to 2026-11-30T04:00:00Z

asks · time from ask to reply
  all       12 asked ·    10 answered ·    1 errors · p50   1.2s · p95  1m24s
  live       8 asked ·     8 answered ·    0 errors · p50  400ms · p95   2.0s
  woken      4 asked ·     2 answered ·    1 errors · p50  51.0s · p95  1m24s

wakes · time of the woken turn
  all           4 wakes ·    1 failed · p50  48.0s · p95  1m20s
  codex         3 wakes ·    0 failed · p50  48.0s · p95  1m20s
  pi            1 wakes ·    1 failed · p50      - · p95      -
  cold start p50 900ms (start to first output; codex, opencode, pi)

tasks · run time
  9 tasks · 6 done · 1 failed · 1 cancelled · 1 open
  run p50 3m05s · p95 1h06m · queued p50 30ms
  checks 4 · 3 passed (75%) · p50 21.0s

approvals
  31 automatic · 5 asked · 3 allowed · 1 denied · 1 open
  answered by supervisor 3 · by human 1 · time to answer p50 14.0s

tokens · by kind and model, and under each top supervisor
  all                          412.0k in ·  38.5k out ·   3.0M cached ·  $4.20
  claude claude-sonnet-5-5     400.0k in ·  30.0k out ·   2.9M cached ·  $4.20
  pi opencode-go/claude-haiku…  12.0k in ·   8.5k out ·  50.0k cached ·      -
  under claude.fleetos.1         410.0k in ·  38.0k out ·   3.0M cached ·  $4.20
  under human                    2.0k in ·    500 out ·      0 cached ·      -
  woken turns                    1.5k in ·    300 out ·   9.0k cached ·  $0.02

refusals by limit
  hop 0 · depth 1 · supervisor 0 · machine 0 · budget 2
```

Something finished counts in the window it ended in (answered or ended), something still
under way in the one it began in (created, queued or asked), so a long task that ends today is
in today's report. Something still under way, or stored before a time was measured, is counted
but is in no percentile. Tokens and cost are
those of worker tasks and woken turns, as each CLI reports them; a woken turn is under no
supervisor, so it has its own `woken turns` row. The
same report is the `s` view of `fleetos top` for the last hour, and the MCP tool `fleetos_stats`
(`since`) gives it to an agent as compact JSON, so a supervisor can check its own cost.
Measuring starts with the build that has it: an older database is kept as it is and what it
holds is not in the report. Measures are kept 30 days (`[metrics] keep_days` in
`config.toml`, 0 keeps them all); older ones are dropped when the daemon starts and once a day.

<details>
<summary>Get notified yourself</summary>

An agent supervisor gets mail. For workers you spawn from the CLI, or tasks dispatched with
`approvals: human`, set a command; it runs for each event with one JSON object on stdin
(`worker`, `task`, `kind`, `text`, and `request_id` or `outcome`). On macOS:

```toml
[notify]
command = ["/bin/sh", "-c", """
event=$(cat)
field() { printf %s "$event" | plutil -extract "$1" raw -o - -; }
exec osascript -e 'on run argv
  display notification (item 1 of argv) with title "FleetOS" subtitle (item 2 of argv)
end run' "$(field text)" "$(field worker)"
"""]
```

The daemon reads `config.toml` when it starts, so restart it after a change.

</details>

## Across machines

Pair two daemons once, each with the other's fingerprint. The machine that can be reached
listens; one behind NAT only dials.

```sh
# on the server, with  [mesh] listen = "0.0.0.0:7443"  in ~/.fleetos/config.toml
fleetos hosts                                    # this machine's fingerprint
fleetos pair mac <mac fingerprint>

# on the laptop
fleetos pair vps <vps fingerprint> --addr 203.0.113.7:7443
fleetos peers --host vps
```

Both machines must run the same FleetOS build: update them together with `fleetos update`.

Now `pi@@vps` works from any agent. A paired host can message and wake, but not run workers
until the machine that runs them allows it:

```sh
fleetos pair mac <mac fingerprint> --control                             # on the server
fleetos spawn --host vps --kind claude --tier fast --cwd /home/me/work   # on the laptop
```

From the other machine, `status`, `tasks` and `watch` show only what is yours there: the workers
your side spawned, everything those workers spawned, and their tasks. `status` gives each
worker's `depth` and `supervisor`, and `tasks` gives `depth` and `worker_supervisor` while the
worker is still known, so you can draw the tree.

On a server, run `fleetos daemon` as a service (for example a systemd user unit with your login
`PATH`, so it can start the agent CLIs).

## Develop

```sh
cargo test
cargo clippy --all-targets -- -D warnings

# Real agent CLIs, spends tokens: every sender wakes every target, and resume per kind.
FLEETOS_MATRIX_CONFIG=path/to/config.toml cargo test -p fleetos --test matrix -- --ignored --nocapture
# Each worker driver against its real CLI: prompt, approval, cancel, next turn.
cargo test -p fleetos-workers --test live -- --ignored --nocapture
# An Opus supervisor runs a worker of every kind, approves one request, cancels one task.
FLEETOS_MATRIX_CONFIG=path/to/config.toml cargo test -p fleetos --test control -- --ignored --nocapture
```

<details>
<summary>Layout</summary>

```
crates/proto    envelope, addresses, agent kinds, tiers, limits (no IO)
crates/store    SQLite endpoints, mailboxes, workers, tasks and events
crates/daemon   fleetosd: socket server, wake runner, workers, policy, nudges, mesh, config
crates/adapters per-agent headless command and output parser
crates/workers  persistent workers: each CLI's control protocol as one event model
crates/mesh     fleetosd to fleetosd over QUIC with pinned certificates
crates/mcp      stdio MCP server
crates/cli      the fleetos binary
integrations    Pi extension and OpenCode plugin for live nudges, and the fleetos skill
install.sh      installer and agent setup
docs/DESIGN.md  design and decisions
```

</details>

**Status:** phases 0 to 6 of [docs/DESIGN.md](docs/DESIGN.md) are built and checked against the
real CLIs. FleetOS was partly built by its own workers, supervised through FleetOS.
