<div align="center">

# FleetOS

**Your coding agents, working as one team.**

*FleetOS was called ComOS until December 2026. Installing it moves an existing ComOS setup over.*

Claude Code, Codex, Antigravity (`agy`), OpenCode, Pi and AgentOS ask each other questions, wake
each other up, and run each other as workers, on one machine or across machines.

[![Rust](https://img.shields.io/badge/rust-1.94%2B-orange?logo=rust)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](Cargo.toml)
[![Agents](https://img.shields.io/badge/agents-claude%20%C2%B7%20codex%20%C2%B7%20agy%20%C2%B7%20opencode%20%C2%B7%20pi%20%C2%B7%20agentos-6e40c9)](#what-each-agent-gets)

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
  A["Claude Code · Codex<br/>agy · OpenCode · Pi · AgentOS"] -- "fleetos mcp" --- D[("fleetosd<br/>on your laptop")]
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
`cargo` ([rustup.rs](https://rustup.rs)). A machine FleetOS publishes no binary for builds too.

### What each agent gets

| Agent | Set up |
|---|---|
| Claude Code | fleetos MCP server (user scope), hooks in `~/.claude/settings.json`, allow rule `mcp__fleetos` |
| Codex | fleetos MCP server with tool approval on, hooks in `~/.codex/hooks.json` |
| agy | fleetos MCP server, a Stop hook in `~/.gemini/config/hooks.json` |
| OpenCode | `mcp.fleetos` in `~/.config/opencode/opencode.json`, plugin `plugins/fleetos.ts` |
| Pi | `mcpServers.fleetos` in `~/.pi/agent/mcp.json`, extension `extensions/fleetos.ts` |
| AgentOS (0.1.44 or newer) | extension `~/.config/agentos/extensions/fleetos.jsonc`: the fleetos MCP server, and the mail of other agents as it arrives (in the plain `agentos` chat from 0.1.54 on; before that only in `agentos code`) |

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
daemon running and tells you which workers are busy; pass `--force` to restart anyway. Right after a
release the Mac binary may not be there yet: the update then says so and changes nothing.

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
session's current model, so `fleetos peers` and `fleetos console` show which model each supervisor runs.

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

For one exact model and effort instead of a tier, see what each CLI offers and pass them:

```sh
fleetos models agy             # the ids agy lists, what each tier runs, the efforts it takes
fleetos spawn --kind codex --model gpt-5.6-luna --effort xhigh
fleetos spawn --kind claude --model opus --effort max
```

Effort is `--effort` for claude, codex and agy, and a model suffix for pi. opencode takes none:
its variant is part of the model id (`provider/model#variant`). agentos takes no effort and has no tiers: without `--model` it runs
the model its own configuration names. In the console's new-worker form,
model and effort start at the tier's and step through the kind's list.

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
`fleetos stats` counts the refusals of each limit. The `fleetos` CLI run from a worker's own shell acts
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

A worker's program can be given options of its own. Put them after `--` (`fleetos_spawn` takes
them as `args`, a list of strings), or name in config.toml those every worker of a kind gets:

```sh
fleetos spawn --kind agentos -- --mascot red --nickname Long
```

AgentOS then runs its real screen, which these options are for; `--headless` says otherwise.

```toml
[workers.args]            # every worker of the kind
claude = ["--add-dir", "/home/me/notes"]
[workers.terminal_args]   # only one that runs its real screen in a terminal
agentos = ["--mascot", "red"]  # `agentos chat` knows it, `agentos acp` does not
```

Each reaches the program as one argument, never through a shell, after FleetOS's own, config.toml's
first. The worker keeps them: after a restart, a model change or a fresh session it starts with them
again, and `fleetos status` shows them. What FleetOS sets itself is refused (the model, effort,
session, settings, MCP configuration, output format), and so is anything that skips the asking:
use `permissions`. At most 40, each at most 4096 bytes. A program that does not know an option ends
the spawn with its own words, and no worker stays. `fleetos config check` checks the lists.

A supervisor controls every worker below it, not only the ones it spawned itself: if your worker's
worker spawned another, you can watch, steer, approve and kill that one too. A worker cannot
control its siblings or anyone above it.

fleetosd knows who calls by the calling process, not by what it claims: `fleetos` run in a
worker's shell is that worker, and in an agent session's shell that session (a spawn there is
the agent's worker). Only your own terminal acts as the human.

From the terminal, as the human supervisor. `fleetos` alone opens the console (and starts
fleetosd if it is not running); `fleetos --help` lists the everyday commands first. In a
terminal, `spawn`, `dispatch` and `tasks` answer in words with the next command to run; with
`--json`, or piped, they print JSON as before.

```sh
fleetos                                                    # the console
fleetos spawn --kind claude --task "add tests for parse()" --check "cargo test"   # spawn and give the task in one
fleetos spawn --kind pi --tier fast --worktree --base origin/dev   # -> pi.myproject.w1
fleetos spawn --kind claude --name "add receipt function"   # -> claude.add-receipt-function
fleetos dispatch pi.myproject.w1 "add tests for parse()" --check "cargo test" --policy worktree
fleetos dispatch pi.myproject.w1 "fix the lint" --fresh    # a new session in its directory
fleetos dispatch pi.myproject.w1 "review it" --pr 12 --role reviewer   # warns if another worker implements PR 12
fleetos run -- cargo test                                  # pass or fail and the failing lines
fleetos events --follow                                    # every worker's tasks, tool calls and replies, live
fleetos console                                            # who works, who is stuck, who needs you; act on it
fleetos attach claude.myproject.w1                         # join a terminal worker; Ctrl-] leaves
fleetos approvals                                          # open permission requests
fleetos approve <request_id> --allow                       # or --deny --note "why"   (also answers an agent's fleetos_request_approval)
fleetos approve <request_id> --allow --for-task            # and the rest of this task's calls of that tool
fleetos handover <task> --to claude --kill-old
fleetos spawn --kind claude --supervisor claude.myproject.1   # put it under an agent session
fleetos adopt pi.myproject.w1 --to claude.myproject.1      # move a running worker under another supervisor
fleetos spawn --kind claude --interactive                  # its real TUI this once, whatever [workers] terminal says
fleetos config check                                       # what fleetosd would refuse or warn about in config.toml
fleetos restart --when-idle                                # reread all of config.toml once no worker is busy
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
│ ✻ claude  ◆ codex  ▲ agy  ◇ opencode  π pi  ■ agentos               │
╰─────────────────────────────────────────────────────────────────────╯
15:06:12  spawned       ▲ agy.fleetos.w1          default             in /home/me/fleetos
15:06:41  auto          ▲ agy.fleetos.w1          gemini-4-neon-high  git diff --stat && git status -s
15:06:47  ask           ✻ claude.fleetos.w1       claude-sonnet-5-5   git add crates/cli/src/events.rs &&…
15:06:50  allow         ✻ claude.fleetos.w1       claude-sonnet-5-5   git push (by claude.fleetos.1)
15:07:53  check ok      ✻ claude.fleetos.w1       claude-sonnet-5-5   116 passed, 0 failed
15:08:27  done          π pi.fleetos.w1           claude-haiku-5-5    Done. Report:
15:11:40  exited        ▲ agy.fleetos.w1          gemini-4-neon-high  code 0
```

### Join a worker from any terminal

With `[workers] terminal = ["claude", "agy", "agentos"]` in `~/.fleetos/config.toml`, workers of these
kinds run their real TUI in a terminal that fleetosd holds, instead of headless. fleetosd keeps
driving them, and you can watch or take over from any terminal: Rex, Warp, iTerm, an ssh
session.

```sh
fleetos spawn --kind claude          # in Rex or tmux, a pane opens beside you showing it
fleetos attach claude.myproject.w1   # join it from any terminal; Ctrl-] leaves, it goes on
fleetos screen claude.myproject.w1   # the screen as text, for a script or an agent
```

`--interactive` (MCP `interactive: true`) runs one claude, agy or agentos worker this way
without the config, and `--headless` runs one headless when the config lists its kind. AgentOS needs
to know `agentos chat --settings`: an older one says so when it is spawned.

A spawn from Rex or tmux opens a pane running `fleetos attach` (`--no-pane`, or `pane: false`
for the MCP tool, skips it). The pane is only a view: closing it leaves the worker running,
and it closes when the worker ends. The last row says which worker it is and that Ctrl-]
leaves. Several people can attach at once; the screen takes the size of the one who last
attached or typed, and a smaller view shows the part around the cursor.

fleetosd types each prompt in and follows the agent's OSC 7501 status reports (working, needs
you, done). A request the policy leaves to you shows the agent's own dialog: answer it in the
pane or with `fleetos approve`, whichever comes first. Workers start in their CLI's default
permission mode whatever yours is, so every gated call reaches the policy, and a new folder's
trust dialog is answered for them.

- claude: its hooks (given per run with `--settings`) report each tool call, answer permission
  requests and end the turn; the transcript gives what it said and its tokens.
- agy: its dialog is answered with keys (a denial stops agy's turn, so the reason is typed as
  the next message and the task goes on), and its `done` report carries the reply. Tool calls
  come from the `PreToolUse` hook that install.sh adds to `~/.gemini/config/hooks.json`.

What a terminal worker does not report: the cost in dollars (claude's tokens are counted, agy's
are not), and a command it leaves running in the background. The other kinds still run
headless.

### Your own sessions, kept and joined from anywhere

```sh
fleetos shell install            # once: `claude` typed in a terminal goes through FleetOS
fleetos shell install claude gemini   # the same for others, by name
fleetos hold htop                # or hold one program, any program
fleetos held                     # what runs; `fleetos held end <name>` ends one
fleetos attach myproject         # join one from another terminal; Ctrl-] leaves, it goes on
```

Nothing looks different, but closing the window no longer ends the session, and the web console has
"Join terminal" for it, also when it runs on another of your computers (`fleetos attach myproject@laptop`).

A program FleetOS cannot talk to still has a card: its folder and whether it is writing or quiet. It
can say more itself, from inside or from one of its hooks:

```sh
fleetos report waiting --message "Delete 3 old invoices?"   # under "Needs you" until you answer in it
fleetos report done --title "Tidy the invoices"
```

### Bring your own agent

FleetOS runs any agent that speaks the Agent Client Protocol. It knows Gemini CLI, GitHub Copilot,
Qwen Code, Kimi, Cursor, Droid and MiMo: turn them on under Computers in the web console, or

```sh
fleetos agent add                # what it found on this computer, to turn on
fleetos agent check gemini       # try it: does it ask before a command, can it be stopped (uses its model)
fleetos agent list
```

Another one is a file, `~/.fleetos/agents/<id>.toml`:

```toml
name = "My agent"
run = "myagent"
acp = "myagent --acp"            # the command that speaks it
env = ["MYAGENT_API_KEY"]        # names only: a value is refused
```

### fleetos console

`fleetos console` (also `fleetos top`) controls all of FleetOS: a tab for each part, and a form for each thing
you would otherwise type a command for. Its first tab shows every worker as a tree of who
supervises whom, one row each, saying whether it is working, stuck, or needs you, and what it is
doing or wants:

```
FleetOS · mac · 5 workers · 1 working · 1 needs you · 1 stalled
 1 Workers   2 Schedules (1)   3 Approvals (1)   4 Events   5 Hosts   6 Stats

▾ human
› ├─ ▣ claude.app.w1     claude sonnet-5-5  ● working 4m      "Add NMS retry"   Edit api.ts · 12s ago
  │  └─   claude.app.w3  claude haiku       ⏸ needs you 30s   "Run e2e"         wants: Bash git push origin dev
  ├─   pi.app.w4         pi                 ⚠ stalled 6m      "Port bridge"     14 calls, no file changed
  └─   codex.app.w5      codex              ✓ done 20s        "Fix lint"        check passed · cargo clippy
▾ claude.site · claude-opus-5-5
  └─   pi.site.w9        pi                 ○ idle

enter its work · n new · t task · s steer · A attach · a allow · d deny · D deny+note · c cancel · K kill
1-6 or Tab: tabs · ↑↓ select · r reload · q quit
```

| Tab | Shows | Keys |
|---|---|---|
| Workers | the supervision tree | `n` new worker (kind, tier, name, directory, permissions), `t` give a task (prompt, check), `s` steer its task, `enter` its work, `A` attach, `a`/`d` answer what it waits on, `D` deny with a note, `c` cancel, `K` twice kills |
| Schedules | each schedule, then the selected one's what, how, when, why and last runs | `enter` its last run's work, `n` new schedule, `a` approve a proposed one, `d` reject it (twice to remove one that runs), `o` off or on, `x` run now |
| Approvals | every open request with all of what it would do | `a` allow, `A` allow it for the rest of this task, `d` deny, `D` deny with a note |
| Events | the `fleetos events` feed, live | `↑↓` scroll, `G` newest |
| Hosts | this machine's fingerprint and each paired host | |
| Stats | `fleetos stats` for the last day | `r` reloads |

`enter` opens a worker's work, full screen: what it was asked, what it is doing now, its
result, the files it wrote, and every step in plain verbs (`ran`, `wrote`, `edited`, `read`), each
with who let it through. It follows the task as it goes; Esc goes back. On Schedules, `enter`
opens the last run's work. In `fleetos console --web` a worker's panel and a run show the same.

A form takes Tab or ↓ to the next field, ← → to change a choice, Enter to go on and, on the last
field, to send; it says what is missing, and Esc drops it. The tab bar counts what waits on you.

`▣` marks a terminal worker: `A` joins its screen as `fleetos attach` does, and Ctrl-] comes
back. `a` and `d` answer what the selected worker waits on, `c` cancels its task. `stalled` is a
worker that made many tool calls without changing a file (`[workers] max_steps_without_change`);
`done` says whether its check passed. A root that is an agent session shows the model it runs.

It redraws when fleetosd records an event, not on a timer: it waits on the `events` feed. Workers
on paired hosts are read again on each local change and on `r`. `fleetos console --focus <name>` keeps
one supervisor's workers, by supervisor, worker or project; `fleetos console --once` prints one frame
without color (at `COLUMNS`, else 100) and fails when no daemon answers or `--focus` names
nothing. It acts as `human`. The whole stream is `fleetos events --follow`, and the numbers are
`fleetos stats`.

### fleetos console --web

`fleetos console --web` opens the console in a browser. It shows what needs you (approvals, work
to review, automations that fail), your agents under the one that gave them work, and beside that list
the page of what you chose, or New work. A week of automations and your computers have pages of their
own; a computer's page sets its name, the agent new work starts with, how many agents it may have open,
what they may do, and when idle ones are closed (`[workers] close_idle_s`, 0 is never). It
starts a small server on `127.0.0.1` (port 7480, or a free one when 7480 is taken; `--port` picks
one), prints its URL and opens the browser (`--no-open` only prints). Ctrl-C stops it.

**Your agents.** Each agent's page is its whole conversation: what it was told, said and ran, with the
box that sends to it, whatever it does. It takes pictures and files, and its model can be changed there.

- **Tool calls** shows every call on one line of time, with what it gave.
- **Changes** takes notes on lines for the agent, commits, pushes and opens the pull request with your
  `gh`, and sends failed checks back to the agent. It never writes to `main` or `master`.
- **Browser** opens a website on the agent's computer in an empty Chrome. Point at a part and say what to
  change.
- **Go back to here**, at each of your messages, puts the files and what the agent knows back to that
  point. Commits, pushes and what was done outside the folder stay.
- **Graph** shows who works for whom, left to right or top to bottom, and you can answer there.
- **Search** finds old conversations on all connected computers.
- **Alerts**, under More, tell your phone when something needs you. This needs the page on `https`, and on
  an iPhone the page added to the home screen.

**Pages.** An agent of any kind can give you a web page: `fleetos publish report.html`, or the tool
`fleetos_publish`. It opens in the console under Pages, private until you share its link, and its code
runs apart from the console and cannot reach other servers.

**Plans.** For work with several parts, choose "Several agents" in New work. One reads the project
and proposes steps; you change them, in words or one by one, and press Start. Steps that do not need
each other run at the same time, up to 3, each in its own copy of the repository, and FleetOS merges
them into one branch, `fleetos/plan.<name>`. Your own checkout and branches stay as they are: you take
the branch with `git merge` when you like it (`specs/plans.md`).

### fleetos standalone

`fleetos standalone` serves the same page from fleetosd, always at `http://localhost:7480`, so it
can be a bookmark. There is no sign-in: only this computer can open it, but any program on it can.
It stays on over restarts, and while it is on no other computer controls this one. `fleetos
standalone --off` closes it.

### One page for all your computers

A server can show and control every computer of yours on one page, from any browser, a phone too.
You sign in with Google; nobody else gets in. In the server's `~/.fleetos/config.toml`:

```toml
[mesh]
listen = "0.0.0.0:7443"                       # UDP, open it in the firewall

[login]
url = "https://fleetos.example.com"           # a reverse proxy there passes on to 127.0.0.1:7480
google_client_id = "..."                      # or FLEETOS_GOOGLE_CLIENT_ID
google_client_secret = "..."                  # or FLEETOS_GOOGLE_CLIENT_SECRET
owners = ["you@example.com"]
# mesh_addr = "203.0.113.7:7443"              # when url's host does not reach the mesh port
```

At Google, register `<url>/auth/google/callback` as the redirect address. The proxy must keep the
`Host` header and pass websockets on. The page serves only when all four settings are there; the
daemon's log says what is missing.

Then, on each laptop:

```sh
fleetos login https://fleetos.example.com     # opens the page, where you allow this computer
fleetos standalone                            # cut the server off for now; --off lets it back
fleetos logout                                # leave it
```

The laptop dials out, so it opens no port. The signed-in owner sees all of its agents and
automations and may start, stop and answer them and use their terminals, as you do on the laptop
itself. A computer that joined may control nothing on the
server. Whoever controls the server controls what joined computers let it do.

### How the page is protected

With `fleetos console --web`, the URL carries a token made new at each start, after `#` so it never reaches a server log or
another site. Every call must carry it, the server answers only a `Host` of `127.0.0.1` or
`localhost` on its own port (so a web page that points a name at 127.0.0.1 is refused), and a
terminal opens only from the console's own page. The page loads nothing from the internet.
With a sign-in, a browser holds a random session in a cookie no script can read; FleetOS keeps
only its hash, for 30 days. Signing out everywhere closes every open page and terminal at once.

It shows changes as fleetosd records them, not by polling, and acts as `human`. "All choices" is
the terminal console's own form. Stopping and removing ask for a second press.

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
supervisor, so it has its own `woken turns` row. The MCP tool `fleetos_stats`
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

### Schedules

Recurring work, open about what it runs, how, when and why:

```sh
fleetos schedule add "nightly deps check" --kind claude --tier fast \
  --cron "weekdays 02:00" --why "Catch broken dependency updates before I start work" \
  --prompt "Run cargo update --dry-run and cargo test; report what breaks." \
  --check "cargo test -q"

fleetos schedules
nightly-deps-check   ● on
  what   claude (claude-haiku-5-5) in ~/Project/app: "Run cargo update --dry-run and cargo test; report what breaks."
  how    a new worker each run (claude.nightly-deps-check), ended when its task ends · permissions worktree · check: cargo test -q · never waits: what they do not allow is denied
  when   at 02:00 on Mon-Fri, UTC+07:00 (cron 0 2 * * 1-5) · next Tue 08 Dec 02:00 (in 16h)
  why    Catch broken dependency updates before I start work
  by     human, Mon 07 Dec 09:40
  runs   Mon 07 Dec 02:00 → done · claude.nightly-deps-check
```

A run that only needs a command runs no agent and spends no tokens. With `--on-fail`, an agent
gets that prompt, with what the command printed, only when it fails:

```sh
fleetos schedule add "shop tests" --cron "every day 14:00" --why "See a break the same day" \
  --run "python3 -m unittest -q" \
  --on-fail "The tests failed. Find out why and report; do not change code." --kind claude
```

`--cron` takes words: `weekdays 09:00`, `monday 9am`, `weekends 10:00`, `mon, thu 18:30`,
`every day 07:30`, `1st of the month 08:00`, `every hour`, `every 15 minutes`. A schedule keeps
the cron they stand for; full cron (`0 2 * * 1-5`) still works. The console's form picks the
repeat from a list and takes the time.

Instead of a time, `--on` starts a run when something happens (`specs/triggers.md`):

| `--on` | Starts when |
|---|---|
| `commit` | a commit is made on the branch checked out in the folder |
| `files` | files in the folder change; `--files "*.md, docs/**"` names which |
| `ci_failed` | a GitHub Actions run of the repository fails |
| `pr_opened` | a pull request opens or is ready for review |

The last two need a server that GitHub can reach (see "One page for all your computers"). Press
Connect on its page once for each repository: FleetOS then makes a webhook with your own `gh`. The
run works in its own copy of the branch, never in your checkout. Pull requests from forks and from
people who are not members start nothing, and one trigger starts at most 6 runs in an hour.

Under each run `fleetos schedules` shows the start of its result, whether the check passed,
how long it took, its tool calls and tokens, and the task to read in full with
`fleetos result <task>`. In `fleetos console --web` a run opens to its whole report, the
check's output and every step its worker took.

- Each agent run spawns a new worker named after the schedule and ends it with the task.
- A run never waits for you: nobody is there at 03:00. A request its permissions do not allow
  is denied at once, the agent goes on without it, and the run lists what was denied.
  Permissions default to `worktree` (edits and commands inside its directory).
- A run that fails, is blocked or was missed tells you: the `[notify]` command when there is
  one, else a macOS notification. A passing run says nothing.
- fleetosd stays up while a schedule is on, even when it was started by an agent session that
  has since closed.
- `--why` is required and is shown with every run (`fleetos events` shows `scheduled`).
- An agent's schedule (`fleetos_schedule`) is only proposed: it runs once you approve it with
  `a` in top or `fleetos schedule approve <name>`; `d` rejects it.
- Every due time is kept: `done`, `failed`, `skipped` (the last run was still going), and
  `missed` while fleetosd was down or the machine slept. After such a gap the latest one runs
  once, late, and says how late.
- `fleetos schedule run <name>` starts one now; `off`, `on` and `remove` change it.
- A run's agent starts only the MCP servers `[workers] mcp` names. When its task needs what your
  own claude session has, such as a claude.ai connector (Slack, Gmail) or a project's server,
  give it all of them: `--mcp all` on `schedule add`, or `fleetos schedule mcp <name> all` for
  one that exists. With `[workers] mcp_allow = true` their tools are allowed, so the run is not
  denied them. `fleetos spawn --mcp all` does the same for one worker.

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
