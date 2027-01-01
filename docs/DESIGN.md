# FleetOS design

Status: draft, 2026-11-28. Phases 0 to 6 are built and verified: wire types, SQLite store, fleetosd, `fleetos mcp`, live delivery, waking idle agents of all five kinds, the control plane (persistent workers of all five kinds), the mesh between machines over QUIC, live nudges through each agent's hooks, and event-driven supervision (supervisor mail, worktrees, done checks, usage, restart survival, handover, an approval policy).

Name: Com for communication and command. OS because the control plane is OS-shaped: spawn is
fork/exec, dispatch is scheduling, mailboxes are IPC, steer/cancel/kill are signals, approve is
permissions.

## 1. Goal

An orchestration and control mesh for coding agents. Any agent can act as supervisor of any
other: spawn it, hand it a task, watch its progress, steer it mid-turn, answer its permission
prompts, and stop it. Plain messaging (send, ask, reply) is the base layer under that.
On one machine, and across paired machines (section 12.1).

Two planes:

| Plane | Verbs | Section |
|---|---|---|
| Message | `send`, `ask`, `reply`, `inbox`, `wait` | 5 to 8 |
| Control | `spawn`, `dispatch`, `status`, `watch`, `steer`, `approve`, `cancel`, `handover`, `kill` | 9 |

Agents in scope, every pair in both directions:

| Agent | Kind id | MCP client | Headless turn | Resume a session |
|---|---|---|---|---|
| Claude Code | `claude` | yes | `claude -p --output-format stream-json` | `--resume <id>` |
| Codex CLI | `codex` | yes (`~/.codex/config.toml`) | `codex exec --json` | `codex exec resume <id>` |
| Antigravity CLI | `agy` | yes (`agy mcp`) | `agy -p --output-format stream-json` | `--conversation <id>` |
| OpenCode | `opencode` | yes (`opencode mcp`) | `opencode run` | `--session <id>` |
| Pi | `pi` | yes (`pi mcp`) | `pi -p --mode json` | `--session-id <id>` |

Verified on this machine by reading each `--help`: claude, agy, opencode, pi, and codex-cli 0.172.0
(`exec --json`, `exec resume`, `-m`, `app-server`).

Non-goals for v0: a shared task planner, shared memory (MemoryOS covers that), a UI.

## 2. The core idea

Every agent already speaks MCP. So FleetOS needs exactly one integration per agent:

1. **Talk out**: a stdio MCP server, `fleetos mcp`, registered in each agent. It gives the agent
   tools to find peers, send, ask, and read its inbox.
2. **Get woken up**: an adapter per agent kind that the daemon uses to start or resume a
   headless turn when a message arrives for an agent that is not running.

Both talk to one local daemon, `fleetosd`, which owns the mailboxes.

```
  claude ──stdio──► fleetos mcp ─┐                        ┌─► adapter: claude -p --resume
  codex  ──stdio──► fleetos mcp ─┤                        ├─► adapter: codex exec resume
  agy    ──stdio──► fleetos mcp ─┼─unix sock─► fleetosd ────┼─► adapter: agy -p --conversation
  opencode ─stdio─► fleetos mcp ─┤            (SQLite)    ├─► adapter: opencode run --session
  pi     ──stdio──► fleetos mcp ─┘               │        └─► adapter: pi -p --session-id
                                               │
                                       QUIC (phase 4)
                                               │
                                       fleetosd on another host
```

## 3. Components

| Component | What it is | Owns |
|---|---|---|
| `fleetosd` | Per-machine daemon, tokio, `~/.fleetos/fleetosd.sock` (mode 0600) | Endpoint registry, mailboxes, threads, delivery, wake queue, workers, approval policy, event log, mesh |
| `fleetos mcp` | Stdio MCP server, one process per agent session | Registering the session as an endpoint (again by itself after a daemon restart), exposing tools |
| adapters | Rust trait `Adapter` with one impl per agent kind | Building the headless command for a wake, parsing its output into a reply |
| workers | One driver per CLI's control protocol (section 9.1) | Persistent workers as one `Command` in / `Event` out model |
| `fleetos` CLI | Same binary: `fleetos daemon`, `peers`, `log`, `spawn`, `dispatch`, `events`, `approve`, `pair` and the rest (`fleetos --help`) | Human inspection and supervision |
| hooks and integrations | `fleetos hook`, the Pi extension, the OpenCode plugin, the fleetos skill | Live nudges (section 8), teaching agents to use FleetOS |
| store | SQLite (WAL) under `~/.fleetos/fleetos.db` | Mailboxes, workers, tasks and events, so a daemon restart loses nothing |

One binary, `fleetos`, with subcommands. `fleetosd` is `fleetos daemon`.

## 4. Addressing

An **endpoint** is one agent session. It registers as:

```
<name>   = claude.fleetos.1          # kind.project.n, auto-assigned
kind     = claude
session  = 01a21b27-...            # the agent's own session id, used for resume
project  = /Users/feryadi/Project/fleetos
host     = mac                     # local daemon name
state    = live | idle
```

Address forms a sender can use:

| Address | Resolves to |
|---|---|
| `claude.fleetos.1` | that exact session |
| `codex@fleetos` | a live codex session in project fleetos, else wake a new one there |
| `pi` | any live pi session, else wake a new one in the sender's project |
| `reviewer` | an alias (planned, not built: `fleetos alias reviewer codex@fleetos`) |
| `opencode.x.2@vps` | that session on the paired host `vps` |
| `codex@fleetos@vps` | a live codex in project fleetos on `vps`, else wake one there |
| `pi@@vps` | any live pi on `vps`, else wake one in that host's mesh workdir |

A host label (`vps`) is this machine's own name for a paired host, chosen at `fleetos pair`.
Labels are local: the VPS may call this machine `mac`.

## 5. Envelope

One shape for every message, local or remote. Defined in `crates/proto`.

```json
{
  "id": "0193...",            // UUIDv7, also the dedupe key
  "thread": "0193...",        // first message's id
  "reply_to": null,           // id this answers (a follow-up ask: the reply it follows)
  "from": "claude.fleetos.1",
  "to": "codex@fleetos",
  "kind": "ask",              // tell | ask | reply | error
  "hops": 0,                  // +1 each time a woken agent sends on the same thread
  "ttl_s": 3600,
  "created_at": "2026-11-27T04:10:00Z",
  "body": { "text": "Review the parser", "refs": [{ "path": "/repo/src/parse.rs", "lines": "10-80" }] },
  // each optional and left out when unset:
  "expects": "json", "shape": "{ok: bool, issues: [string]}",   // ask: answer with data
  "deadline_s": 300,          // ask: fails with code timeout this long after created_at
  "status": "declined",       // reply: declined | busy (absent: ok)
  "data": { "ok": true },     // reply: a JSON value, for an ask that expects json
  "note": "...",              // reply: what the daemon found wrong with it (no valid data)
  "code": "wake_failed"       // error: stable reason
}
```

- `tell`: no reply expected.
- `ask`: sender wants a `reply` on the same thread.
- `reply`: the answer, with `status` ok (the default), `declined` or `busy`; the text says why.
- `error`: the daemon could not deliver, or the woken turn failed. `code` is one of
  `no_live_endpoint`, `unknown_endpoint`, `hop_limit`, `wake_limit`, `expired`, `wake_failed`,
  `timeout`, or a refusal reason from a paired host.
- A ref points at something instead of pasting it: `{path, lines?}` (a relative path is made
  absolute against the sender's cwd), `{commit}` or `{task}`, at most 10. A file ref that came
  from another host is marked `remote`: the receiver cannot open it. The receiver sees refs as a
  short list under the text. Cross-host file transfer is not built.

### 5.1 Ask state, progress, receipts

Each ask has a delivery state, kept with the stored message and moving forward only:
`queued` (stored, its target is being woken or it waits in the outbox for a host), `delivered`
(in a live inbox, or accepted by the host), `read` (taken by the target, or its woken turn
started), then `answered` (a reply came back) or `failed` (an error came back, or the deadline
passed). While an ask is open, `fleetos_wait` on its thread answers `pending: true` with `state`
and, if the answerer sent any, the latest `progress` line.

`fleetos_progress` (the ask's `message_id`, default the ask you are answering; short text) sets
that line. It is not mail: it is stored on the ask, wakes nobody and does not end a wait.

Across the mesh, state and progress go back to the asking host as a receipt, a mesh request
`{"op": "receipt", "id", "state"?, "progress"?}`: never stored as a message, sent only while
connected, and applied only to an ask that host was sent.

### 5.2 Follow-ups, fan-out, structured answers, deadlines

- **Follow-up.** `fleetos_ask` with `thread` (and no `to`) sends the next ask on that thread to
  the endpoint that answered there, with `reply_to` its last reply, so it is resumed (or still
  warm) with its context. With several answerers on the thread, `to` picks one. A `to` of a
  kind (`claude`, `codex@fleetos`) that one answerer there is goes to that answerer, so it too
  is resumed (found live on 2026-11-30: `claude@<project>` woke a new claude with no memory of
  the thread). Hop and wake limits count per thread, as before.
- **Fan-out.** `to` may be a list of up to 5: one thread, one ask per target. `fleetos_wait`
  there returns the replies so far and `waiting_on` (each open ask's target and state); `all:
  true` returns only when every ask is answered or failed (or at the timeout). `fleetos_ask` with
  `wait_s` and several targets waits for all. `fleetos_send` (a tell) takes the same list: one
  tell and one id per target, each on its own thread (`ids`, in `to` order); an unreachable
  target is in `failed`, and the call fails only if none was sent.
- **Structured answers.** An ask with `expects: "json"` (and an optional `shape` hint) tells the
  receiver to answer with `fleetos_reply` `data`. A woken turn's final text is read as JSON, or its
  last fenced `json` block. A reply with no valid data is still delivered, with `data: null` and
  a `note`.
- **Deadline.** `deadline_s` on an ask: when it passes with the ask open, the sender gets an
  `error` with code `timeout`, a woken or warm turn answering it is cancelled, and the target's
  unread copy is withdrawn (a late `fleetos_reply` is refused with `expired`). A warm turn is
  cancelled and its process stays warm; a headless turn is killed. Between hosts each daemon
  runs the timer: the sender's posts the error, the target's withdraws and cancels. Timers are
  armed again for the open asks when a daemon starts.

### 5.3 One protocol

There is one envelope and one mesh protocol, with no version negotiation. Paired hosts must run
the same build: both machines are updated together with `fleetos update`. A host on another
build is not supported.

## 6. Delivery

At-least-once, deduped by `id`, ordered per thread by `created_at` then `id`.

Two modes, chosen per message by the daemon:

**Live**: the target session has `fleetos mcp` attached right now.
The message sits in its inbox. The agent sees it when it calls `fleetos_inbox` or `fleetos_wait`,
or when a turn hook nudges it (section 8).

**Wake**: no live session matches.
The daemon runs the adapter: starts or resumes the target session headless, with the message as
the prompt, captures the final assistant text, and posts it back as a `reply`.
That woken turn also has `fleetos mcp` attached, so it can ask a third agent mid-turn.

```
claude                     fleetosd                        codex (not running)
  │ fleetos_ask(codex@fleetos)   │                                 │
  ├─────────────────────────►│ store, no live codex            │
  │◄──── {thread: T} ────────┤ wake: codex exec resume S "..." │
  │ fleetos_wait(T, 50s)       ├────────────────────────────────►│ works, ends turn
  │                          │◄──── final text ────────────────┤
  │◄──── reply ──────────────┤ store reply on T                │
```

### 6.1 Wake adapters as built (phase 2)

`crates/adapters` builds each CLI's argv and parses its output; fleetosd spawns it with stdin
closed, `PWD` set to the project dir, and a wall-clock limit. The final assistant text becomes the
reply; a failure becomes an `error` message on the thread with the CLI's own error text.

| Kind | Headless command | Resume | Final text | Session id | fleetos tools in the woken turn |
|---|---|---|---|---|---|
| claude | `claude -p --output-format json -- <prompt>` | `--resume <id>`, fresh gets `--session-id <uuid>` | `result` | `session_id` | `--mcp-config <json> --allowedTools mcp__fleetos` |
| codex | `codex exec --json --skip-git-repo-check -s read-only <prompt>` | `codex exec resume <id> ...` | last `agent_message` item | `thread.started.thread_id` | `-c mcp_servers.fleetos.*` with `default_tools_approval_mode="approve"` |
| agy | `agy -p <prompt> --output-format json` | `--conversation <id>` | `response` | `conversation_id` | `agy mcp add` once, plus `--settings` allowing `mcp(fleetos/*)` per run |
| opencode | `opencode run --format json <prompt>` | `--session <id>` | text parts of the last message | `sessionID` | `OPENCODE_CONFIG_CONTENT` plus `--standalone` |
| pi | `pi -p --mode json <prompt>` | `--session-id <id>` (also used for fresh) | last assistant `message_end` | `session` event `id` | `pi mcp add` once with `"exposure": "direct"`, plus `-e builtin:mcp` per run |

Found by running the real CLIs, not from docs:

- codex reads stdin even with a prompt argument, so stdin must be `/dev/null`.
- agy's `-p` takes the prompt as its value; `-p --output-format json` makes the flag the prompt.
- codex exec runs with approval policy `never`, which rejects every MCP tool call unless the
  server sets `default_tools_approval_mode="approve"`.
- `opencode run` talks to a shared background service that never sees `OPENCODE_CONFIG_CONTENT`;
  `--standalone` starts a private server that does. opencode starts MCP servers in `$PWD`, not
  in its own cwd, so `PWD` must match.
- agy and pi load MCP servers only from user config, so fleetos is registered there once and
  `[wake] registered = ["agy", "pi"]` tells fleetosd. Headless agy auto-denies the `mcp` permission;
  a per-session `--settings` allow rule `mcp(fleetos/*)` fixes it (`mcp(fleetos)` does not match).
  pi settings can disable MCP entirely (`"extensions": ["-builtin:mcp"]`); `-e builtin:mcp`
  enables it for one run. pi's default `codemode` exposure hides MCP tools behind a code tool
  that small models do not find; `"exposure": "direct"` lists them as normal tools.
- A woken turn told to answer in its final message may still call `fleetos_reply` (Claude did once).
  fleetosd refuses a plain `fleetos_reply` on an ask a wake is answering (`answered_by_wake`), so the
  sender gets one reply. Only a `declined` or `busy` reply may come that way; then the turn's
  final text is not sent as well. The wake prompt asks for a prefix first: a final message
  that starts with `declined:` or `busy:` (any case) is a reply of that status, the reason
  after it (since 2026-11-30: a woken codex once wrote its refusal as plain text, which reached
  the sender as an answer).
- MCP requires `structuredContent` to be an object. Claude and Codex accepted an array; opencode
  rejected it. Lists were wrapped as `{"items": [...]}` until section 16.8 dropped
  `structuredContent`: a result is now compact JSON in the text content only.
- A woken turn gets `FLEETOS_ENDPOINT` (it registers under the name fleetosd gave it, so it is the same
  endpoint) and `FLEETOS_HOPS` (every send it makes carries the hop count, so wake chains stay bounded).

`fleetos_ask` returns at once with the thread id, or with `wait_s` (up to 50) blocks for the reply
and returns it in the same call (`pending: true` with the thread when it did not come in time).
`fleetos_wait` blocks up to its timeout and can be called again. This keeps every tool call under
MCP client timeouts (Claude Code defaults to 60 s per tool call unless `MCP_TOOL_TIMEOUT` is
raised).

## 7. MCP tools exposed by `fleetos mcp`

Message plane (the control tools are in section 9.4):

| Tool | Args | Returns |
|---|---|---|
| `fleetos_whoami` | | own endpoint name, kind and project |
| `fleetos_peers` | `kind?`, `project?`, `host?` | live and wakeable endpoints, here or on a paired host |
| `fleetos_send` | `to` (one or up to 5), `text`, `refs?` | message id, or one per target (`tell`) |
| `fleetos_ask` | `to` (one or up to 5), `text`, `thread?`, `refs?`, `expects?`, `shape?`, `deadline_s?`, `tier?`, `model?`, `wait_s?` (max 50) | thread id; with `wait_s` the reply too, or `pending` with `state` |
| `fleetos_wait` | `thread?`, `timeout_s` (max 50), `all?`, `any?` | unread messages (on that thread), or `pending`; `any` returns only the oldest unread message on any thread (task mail of all workers included) with `more` = how many others wait, and cannot be combined with `thread` or `all`; on an ask thread `state`, `progress`, `waiting_on` |
| `fleetos_inbox` | | unread messages, marked read |
| `fleetos_reply` | `message_id`, `text`, `status?`, `data?`, `refs?` | message id |
| `fleetos_progress` | `message_id?`, `text` | nothing; the asker's `fleetos_wait` shows it |
| `fleetos_stats` | `since?` (`1h`, `24h`, `7d`) | the `stats` report as compact JSON (section 16.4) |

## 8. Live nudges

A live interactive session does not poll. Each agent's own hook or plugin system runs
`fleetos hook --kind <kind> <event>` at turn boundaries, and fleetosd hands the session its unread
mail in the form that agent reads. Mail a hook hands over is marked read.

Events (the `nudge` RPC):

- `busy`: a turn is starting (the user sent a prompt). Ends any idle watch, so a reply the turn
  waits for with `fleetos_wait` is not taken from under it, and returns the waiting mail, which is
  added to the turn.
- `stop`: the turn is ending. Returns the waiting mail, for a hook that can keep the turn going.
- `idle`: the session is idle. Blocks (up to a day) until mail arrives, then returns it, for a
  hook that can start a turn by itself. One watch per endpoint: a newer `idle` or a `busy` ends
  the older one.

`busy`, `stop` and `idle` return only mail that still needs a decision. An `approval_needed`
tell whose request is no longer open (answered, turn ended, cancelled, killed, restarted) is
stale: it is marked read and never returned, here or by `fleetos_inbox` and `fleetos_wait`. Info is
collapsed: a worker's `tell` to its own supervisor with no `data.mail` marker, and the
`resumed` notice, stay unread and come back as `collapsed: [{from, count}]` beside `messages`;
the hook adds one line per sender (`3 progress updates from <worker> (read with
fleetos_inbox)`). Info alone never returns mail, never keeps a `stop` turn going and never ends
an `idle` watch; `fleetos_inbox` and `fleetos_wait` still return it.

### 8.1 Per agent, as built and checked against each real CLI (phase 5)

| Agent | Where | Events | Idle session answers by itself |
|---|---|---|---|
| Claude Code | settings `hooks`: SessionStart and Stop run `idle` with `"async": true, "asyncRewake": true, "timeout": 86400`; UserPromptSubmit runs `busy` | idle: mail on stderr, exit 2 wakes the session. busy: mail on stdout, added to the prompt | yes |
| pi | extension `integrations/pi/fleetos.ts`: `idle` from `session_start` and `agent_settled`, `busy` from `before_agent_start` | mail arrives as `pi.sendMessage(..., { triggerTurn: true })` | yes |
| opencode 2.2 | plugin `integrations/opencode/fleetos.ts`: `idle` from `experimental.idle`, `busy` from the `prompt` hook | mail arrives as `ctx.session.synthetic`, which starts a turn; busy mail goes into that turn's context | yes, once the session has had one turn (the plugin learns its session id then) |
| Codex | `hooks.json`: UserPromptSubmit runs `busy`, Stop runs `stop` | `additionalContext`; `{"decision":"block","reason":...}` keeps the turn going | no: mail waits for the next prompt or turn end |
| agy | `hooks.json`: Stop runs `stop` | `{"decision":"continue","reason":...}` keeps the turn going | no: mail waits for the end of the next turn |

Which session a hook belongs to: a hook names no endpoint. Every `fleetos mcp` registers its
process ancestry; a hook sends its own, and fleetosd picks the endpoint whose `fleetos mcp` parent
(the agent process) is the hook's parent or grandparent (a shell may sit in between). Only the
parent counts: a terminal multiplexer that starts agents without a shell (Rex, tmux) is the
grandparent of every agent's MCP server, so matching on it would hand one session another's
mail. That happened in the first done-check run and is now a unit test. `fleetos mcp` must be
started by the agent directly, not through a wrapper shell.

Woken turns and workers run with `FLEETOS_MANAGED=1`: their hooks stay quiet, because their mail
is their prompt. A hook never fails the agent's turn: no daemon or no endpoint means no output.

Found by running the real CLIs:

- Claude's `asyncRewake` hook wakes an idle interactive session (exit 2, stderr delivered); a
  `timeout` of 3600 s was honored past the 600 s default. The rewake shows as "Stop hook
  feedback" in the transcript.
- Codex reads project `.codex/hooks.json` and asks the user to trust new or changed hooks once.
- agy reads project `.agents/hooks.json`; MCP servers come only from its global config or an
  installed plugin (a project `.agents/plugins/` folder was not loaded).
- opencode's `experimental.idle` event carries `background: []`, a list, so testing it as a flag
  skips every session. The plugin loads from `~/.config/opencode/plugins/` or the project's
  `.opencode/plugins/`; the Homebrew `opencode` 2.1.4 lacks these hooks, 2.2.5 has them.
- pi's extension runs `fleetos hook` as a direct child; pi's MCP needs `-e builtin:mcp` where
  settings disable it.

Not built: an idle wake for Codex (`codex queue` exists; whether it reaches a standalone TUI is
unverified) and for agy (no local push path found).

## 9. Control plane

Wake mode (section 6) is fire and forget: one headless turn, one reply. Control needs a
**persistent worker**: a long-lived agent process the daemon holds open and drives over a
structured protocol, so it can push a new prompt, interrupt, and route permission prompts.

### 9.1 Control protocol per agent

ACP's model is the normalized one inside FleetOS (prompt, update stream, cancel, permission
request). `crates/workers` drives each CLI's own protocol and maps it to one `Command` in /
`Event` out model; no third-party bridge packages. As built and checked against each real CLI
(2026-11-27):

| Agent | Process | Prompt / end of turn | Cancel | Steer | Permission requests |
|---|---|---|---|---|---|
| agy | `agy acp` | `session/prompt` / its `stopReason` | `session/cancel` | interrupt, then new prompt | `session/request_permission` |
| opencode | `opencode acp` | same as agy; model by `session/set_config_option` (no `session/set_model`) | `session/cancel` | interrupt, then new prompt | `session/request_permission` for shell and edit calls, which the driver asks for in `OPENCODE_CONFIG_CONTENT` (`permission: {bash: ask, edit: ask}`) unless the worker bypasses (section 16.18) |
| claude | `claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio` | user message / `result` | `interrupt` control request (the result comes back `is_error`, read as cancelled) | interrupt, then new prompt (a mid-turn message only queues) | `can_use_tool` control request |
| codex | `codex app-server` | `turn/start` / `turn/completed` | `turn/interrupt` with the live turn id | `turn/steer`, in place | `item/*/requestApproval`, with `approvalPolicy: "untrusted"` |
| pi | `pi --mode rpc` | `prompt` / `agent_settled` | `abort` | `steer`, in place | none: pi does not ask (its docs/security.md) |

Findings from the real runs:

- A `bypass` claude worker is launched with `--dangerously-skip-permissions` instead of
  `--permission-prompt-tool stdio` (section 16.16).
- `claude --permission-prompts host` alone denies gated tools without asking; the host only sees
  them with `--permission-prompt-tool stdio`.
- agy and opencode take the fleetos MCP server per ACP session (`session/new` `mcpServers`), so a
  worker has the fleetos tools without any user config. pi still needs `pi mcp add` (phase 2).
  agy starts the `fleetos` server of its own config instead when it has one (section 16).
- Workers are stored and resumed with their sessions after a daemon restart (section 9.6).

Built since this section was first written (sections 9.6 and 9.7): a worktree per worker, a done
check (`check`) in place of `done_when`, an approval policy, and handover. Dropped: the
`turns` budget (`wall_s` bounds a task). The worker's default approval mode is built as
`permissions` per worker (section 16.16), replacing the `worker_default` idea. Not built: the
rule that a supervisor cannot grant more than its own permission mode allows (fleetosd does not
know the supervisor's mode).

### 9.2 Worker lifecycle

```
            spawn                 dispatch(task)
  (none) ─────────► idle ─────────────────────► busy ──┐
                     ▲                            │  ▲  │ steer(text): extra input mid-turn
                     │   turn ends, check passes  │  └──┘
                     ├──────── or fails ──────────┤
                     │                            │ turn ends done, task has a check
                     │                            ▼
                     └──────────────────────── checking
                                                  ▲
                         busy ── needs permission ┴─► awaiting_approval ──approve/deny──► busy
                                                      (or answered by the policy at once)
  cancel: busy → idle (turn aborted, session kept); ignored for 30 s → the worker is killed
  kill:   any  → gone (process group ended; worktree and session kept)
  exit:   any  → exited (stays down after a daemon restart)
  daemon restart: idle and busy workers come back with their sessions; a running task fails,
                  queued tasks run again
```

Every transition is an event in the store, so a supervisor that reconnects can replay what it
missed (`fleetos_watch`, `fleetos events`).

### 9.3 Task

A dispatch is a task, not a bare message. As stored:

```json
{
  "id": "0193...",
  "worker": "codex.fleetos.w2",
  "supervisor": "claude.fleetos.1",
  "prompt": "Add rusqlite store crate per docs/DESIGN.md section 13",
  "approvals": "supervisor",          // supervisor | human
  "policy": "worktree",               // or null: every request goes to the approver
  "check": "cargo test -p fleetos-store",
  "done_when": "tests pass and the change is committed",  // or null: appended to the prompt
  "expects": "json",                  // or null: the worker ends with one JSON object
  "shape": "{prs:[url], left_out:[str]}",
  "max_steps": 12,                    // tool calls without a file change before a steer; 0 off
  "state": "done",                    // queued, running, awaiting_approval, checking, done, cancelled, failed
  "result": "final text, or the check's output when it failed",
  "result_json": null,                // the last JSON object of the final text, when expects is json
  "usage": { "input_tokens": 0, "output_tokens": 0, "cached_tokens": 0, "cost_usd": null },
  "handoff": null,                    // the note a cancel with wrap-up left
  "handed_from": null                 // the task this one took over
}
```

`wall_s` on the dispatch bounds the task. The worker's directory (a worktree when spawned with
`worktree: true`) belongs to the worker, not the task (section 9.6).

`approvals` decides who answers a worker's permission request the policy does not answer:

- `supervisor`: the request arrives in the supervisor's inbox as a `tell` on thread = task id,
  with the tool, the detail, why the policy held it, and a `request_id` for `fleetos_approve`.
  Default.
- `human`: only `fleetos approve` on the CLI can answer; the `[notify]` command tells the human.

### 9.4 Control tools in `fleetos mcp`

Each also takes `host` to act on a paired host that allows it (section 9.6).

| Tool | Args | Returns |
|---|---|---|
| `fleetos_spawn` | `kind`, `tier?`, `model?`, `cwd?`, `worktree?`, `permissions?`, `hold?`, `allow_default_model?` | the worker |
| `fleetos_dispatch` | `worker`, `prompt`, `check?`, `policy?` (worktree, auto or ask), `hold?`, `approvals?`, `wall_s?`, `done_when?`, `max_steps_without_change?`, `expects?`, `shape?` | task id; mail on thread = task id when it ends or needs approval |
| `fleetos_status` | `worker?` | state, current task (with `done_when`), queue, model, permission mode and hold, worktree and branch, summed usage |
| `fleetos_result` | `task` | the task without its prompt: state, whole `result`, `result_json`, `done_when`, `handoff`, `usage` |
| `fleetos_watch` | `task`, `since?`, `timeout_s` | events since cursor (tool calls, approvals, check, turn end) |
| `fleetos_steer` | `task`, `text` | ok; in place for codex and pi, by interrupt for the rest |
| `fleetos_approve` | `request_id`, `allow`, `note?` | ok |
| `fleetos_cancel` | `task`, `wrap_up?` | ok |
| `fleetos_handover` | `task`, `to`, `kill_old?` | the new worker and task |
| `fleetos_kill` | `worker` | ok, and `stopped`: the worker and those under it, deepest first |
| `fleetos_prune` | `older_than?` (`30m`, `24h`, `7d`) | `pruned` names, and how many `tasks` and `events` went. This machine only: it takes no `host` |

On the CLI: `fleetos spawn`, `dispatch`, `status`, `tasks`, `result`, `watch`, `events`, `approvals`,
`approve`, `cancel`, `handover`, `kill`, `prune [--older-than <dur>]`, acting as `human`, or in a worker's shell as that
worker (section 10).

### 9.5 Model selection

Every spawn, dispatch, ask and wake carries a **tier**. The daemon maps tier to a concrete model
and effort per agent kind, so a supervisor says what kind of thinking it needs, not which
vendor string each CLI wants.

| Tier | For | Claude | Example other kinds |
|---|---|---|---|
| `deep` | design, planning, review, hard debugging | `claude-opus-5-5`, effort high | codex `-m <top model>`, agy `--model ... --effort high` |
| `standard` | normal implementation | `claude-sonnet-5-5` | agy `gemini-4-carbon-medium`; others as configured |
| `fast` | search, summarize, format, run tests and report | `claude-haiku-5-5`, effort low | smallest model the kind offers |

Config, `~/.fleetos/config.toml`:

```toml
[tiers.claude]
deep     = { model = "claude-opus-5-5",   effort = "high" }
standard = { model = "claude-sonnet-5-5" }
fast     = { model = "claude-haiku-5-5",  effort = "low" }

[tiers.pi]
deep = { model = "anthropic/claude-opus-5-5:high" }
fast = { model = "anthropic/claude-haiku-5-5" }

[defaults]
tier = "standard"
```

Rules:

- agy has built-in tiers: fast `gemini-4-hydrogen-low`, standard `gemini-4-carbon-medium`, deep
  `gemini-4-neon-high` (names from `agy models`; the pricing order is unverified).
- A spawn whose tier resolves to no model for its kind is refused with an error, since the CLI's
  own default is often its most expensive model. `allow_default_model: true` on the spawn, or
  `[tiers] allow_default_model = true` in config, lets it run the CLI's default (section 16.16).
- An explicit `model` on the call wins over `tier`. `tier` wins over `[defaults]`.
- The adapter turns the result into that CLI's flags (`--model`, `--effort`, `-m`, `provider/id:thinking`).
  The flag names are from `--help` for claude, agy, pi and codex (`-m`); opencode's model flag is unverified.
- A worker keeps its model for its life. Changing tier means spawning a new worker, because not
  every CLI can switch model mid-session.
- `fleetos_status` reports the model each worker actually runs and its token use per task, so the
  cost of a `deep` choice is visible.
- A typical split: an Opus supervisor plans and reviews, dispatches mechanical subtasks to
  Haiku workers, and only escalates a failed fast task to `deep`.

Whether the daemon should also pick the tier itself from the prompt (for example by asking Jev
to classify it) is decision 6 below. v1 takes the tier from the caller.

### 9.6 Phase 6: event-driven supervision

Phase 3 left the supervisor polling: worker events went only to the event log, so it looped on
`fleetos_watch`. Phase 6 makes supervision event-driven and closes the task fields 9.3 promised.

**Supervisor mail.** When a task ends (`turn_ended`, any outcome), a worker asks for approval
(`approval_needed`) or a worker exits, the daemon puts a `tell` in the supervisor's inbox, from
the worker's name, on thread = the task id. So the phase 5 nudges wake an idle supervisor, and
`fleetos_wait` with `thread` set to the task id blocks until that task needs the supervisor. The
body is one line of state plus the detail (final text, the tool and `request_id`, or the exit
reason). The envelope's `data` says what the mail is: `{"mail": "turn_ended" | "approval_needed"
| "exited"}`, with `request_id` for an approval, and `{"mail": "resumed"}` for the notice that a
worker came back after a restart. At delivery, an `approval_needed` whose `request_id` is no
longer an open approval of this daemon is dropped as stale (mail from a paired host cannot be
checked and is delivered). See section 8. With several workers, `fleetos_wait` with `any: true` returns the first new message on any thread, one at a time (`more` counts the rest), so no worker's mail waits behind another's thread. A `human` supervisor (the CLI) gets no mail; it gets `[notify]` below.

**Worktree per worker.** `fleetos_spawn` takes `worktree: true`. The daemon runs
`git worktree add <repo>/.fleetos/worktrees/<worker> -b fleetos/<worker>` from the git repo that holds
`cwd` and starts the worker there, so parallel workers never share a dirty tree. Per worker, not
per task as 9.3 sketched: a worker is one long-lived process with one working directory, and its
session context belongs to that tree. `fleetos_status` shows the path and branch. `fleetos_kill`
leaves the worktree and branch in place so no work is lost; the supervisor merges or removes it.

**Usage and done check.** Every `turn_ended` carries `usage` when the CLI reports it (input,
output and cached tokens, cost in USD when given), stored on the task and summed per worker in
`fleetos_status`. `fleetos_dispatch` takes `check`, a shell command run in the worker's directory
after a turn that ends `done`, with the worker's `FLEETOS_WORKER` and `FLEETOS_MANAGED` (section
10); a non-zero exit makes the task `failed` with the command's output tail as the result, so done means the check passed, not only that the worker said so. The
`turns` budget from 9.3 is dropped: a task is one turn (plus steers), and `wall_s` bounds it.

**Workers survive a daemon restart.** Workers are rows in the store (kind, cwd, model, effort,
supervisor, session, worktree). On start the daemon spawns each one again, resuming its session
(claude `--resume`, codex `thread/resume`, ACP `session/load`, pi its session file), and the
supervisor gets a `tell` that it came back. A task that was running is `failed` ("daemon
restarted"); queued tasks run again. `fleetos_kill` removes the row. A worker that cannot be
started again takes the workers under it with it (section 10).

**Human approvals reach the human.** `[notify] command = ["..."]` in `config.toml` runs on every
event for a `human` approval or a human-supervised task, with the event as JSON on stdin (a
macOS notification, a Discord bridge such as AgentOS). `fleetos approvals` lists open requests.

**Control across machines, opt-in per host.** A paired host may use the control plane only if
the machine that hosts the workers marks it: `fleetos pair <label> <fingerprint> [--addr ...]
--control` there means "this host may control my workers". Pairing again without `--control`
takes that away, and `fleetos hosts` shows the flag. Then `fleetos_spawn` takes `host` (with a
`cwd` on that machine, which is required), worker names `<worker>@<host>` work in every control
tool, and the tools that name a task or a `request_id` take `host`; the CLI has the same
`--host`. The calls travel over the mesh and supervisor mail comes back as ordinary tells.
Without the flag the host is refused with `control_not_allowed`.

The receiving daemon names the caller `<endpoint>@<from-host>`, taking the host from the
certificate the connection proved, never from the params. So a remote supervisor controls only
its own workers and those under them (section 10), and cannot answer `human` approvals.
`status`, `tasks` and `watch` show a remote host the subtrees of its own callers (since
2026-11-30; before, `status` and `tasks` listed only what they supervised directly). `status`
lists every worker with one of those callers anywhere above it, with its `depth` and
`supervisor`; a supervisor that is a worker there is named `<worker>@<host>` too, so the entries
form a tree. `tasks` and `watch` cover a task that one of those callers dispatched, or that went
to a worker under one. That is judged from the root stored with the task, as a caller on another
host is always a root: the task stays visible when its worker is gone, and a later worker of the
same name does not reveal an earlier one's tasks. Each entry of a remote `tasks` also has the
worker's `depth` and `worker_supervisor` (`supervisor` stays who dispatched the task), except
once the daemon has forgotten the worker (its name reused, or ended before a restart). A control
call is not queued: if the host is not connected it fails with `host_unreachable`, and a call
whose answer was lost may have run.

### 9.7 Phase 6, part 2: lifecycle, handover and approval policy

Found while supervising the phase 6 workers with FleetOS itself.

**Kill the whole tree, gracefully.** A worker runs in its own process group (`process_group(0)`),
so a kill reaches what it started (test daemons, `cargo test`, their own workers), not only the
CLI. `fleetos_kill` interrupts a running turn, waits up to 10 s for it to end, then sends SIGTERM to
the group, and SIGKILL after 5 s more. The workers a worker spawned run in groups of their own,
so the daemon stops them itself, before it (section 10).

**A cancel the CLI ignores escalates.** If a cancelled turn has not ended 30 s after the
interrupt, the task fails with "cancel not honored" and the worker is killed as above.

**A crashed worker stays down.** The persisted worker row records `exited`; a restart resumes only
workers that were up. `fleetos_kill` still removes the row.

**Cancel with wrap-up, and handover.** `fleetos_cancel` takes `wrap_up: true`. The worker is first
steered with "stop now: commit your work in progress as a WIP commit and write a handoff note
(what is done, what you tried, what is next)", gets up to 120 s, and is then interrupted. Its
final text is stored on the task as `handoff`. `fleetos_handover { task, to, kill_old? }` does the
whole takeover in one call: cancel with wrap-up, then dispatch to `to` (a kind, which spawns a
worker in the same directory, or an existing worker name) a task with the original prompt, the
handoff note and the WIP commit, linked by `handed_from`, and kill the old worker when `kill_old`
is true.

**Approval policy.** A worker has a permission mode set at spawn (`ask`, `worktree`, `auto` or
`bypass`, section 16.16), and `fleetos_dispatch` takes `policy` (`worktree`, `auto` or `ask`) to
override it for one task. In `auto` the daemon allows every request at once, with the rule
`auto` in the `approval_auto` event; only `hold` matches still ask, unless `hold` is false. With
`policy: "worktree"` the daemon answers the
worker's approvals itself: it allows a file edit inside the worker's directory and a shell command
that matches no `hold` rule and names no path outside the directory (besides read-only system
paths); everything else goes to the supervisor as before. Entries of `[policy] hold = [...]`
are regexes (as before), `cmd:<glob>` or `mcp:<server>:<tool-glob>` (section 16.13). A hold rule
holds any request it matches, MCP calls too, and wins over `allow_tools`. The defaults cover
push, `gh`, `sudo`, `curl | sh`, `reset --hard`, `rm -r /...`, `kill`, `ssh` and the real
`~/.fleetos`. They are matched against what the shell runs, not the data it carries (sections
16.10 and 16.13). The system temp directories (`/tmp`,
`/private/tmp`, `/var/folders`) count as scratch space, like the read-only system paths
(decided 2026-11-28): workers keep test homes and notes there. File edits count the same as
commands (since 2026-11-30; before, a `Write` there still asked): an edit there is allowed
(`edit_in_temp`) when the path, normalized and with its links resolved, stays in one of them,
never under `~/.fleetos`; a link that leads out, or to nothing, is held. `[policy] allow_tools = [...]`
names tools allowed without asking, matched exactly (section 16). Each automatic answer is an
`approval_auto` event with the rule that decided it, so the supervisor can audit it.

**A remote human gets notified.** When a worker's supervisor is `human@<host>`, the `[notify]`
event travels over the mesh and that host runs its own `[notify]` command.

### 9.8 Found while checking phase 6 (built 2026-11-28)

- `fleetos events [--follow] [--worker W] [--json]`: one feed of every worker's events (approvals
  asked, answered and automatic, task ends, checks, exits), readable and cut to the terminal.
  With `--sessions` (2026-12-30, `specs/messaging.md` R-012) only sessions that open and close,
  for a program that says who comes and goes.
- A daemon that `fleetos mcp` starts gets `--idle-exit` (`[daemon] idle_exit_s`, default 600, 0 for
  never) and exits after that long with no connections, workers or wakes. A daemon run by hand or
  by a service has no flag and never exits by itself.
- `fleetos top [--once] [--focus <name>]`: since 2026-12-06 (section 16.19) a tree of who
  supervises whom, one row per worker saying whether it works, is stuck or needs you, redrawn
  when the `events` feed answers. Before that it was a ratatui dashboard with a graph, a
  timeline, cards, stats and a board, polled once a second; the notes below on its views are
  that version's.
- The time beside a worker's state in `fleetos top` (fixed 2026-11-30) counts from when it entered
  that state: busy since its turn began, an answered approval included; checking since the
  check began; waiting since the first of the requests it has waited on without a break. Before,
  every state showed the task's age, so a 78 s done check read as 56 min. The task's age follows
  as `· task 56m`, dimmed, when it differs and there is room: in the tree if the state column
  can grow without shrinking names or models, in a graph card within its widest size, in a focus
  card if the task's id still shows after it. The times come from the events; where those do not
  say when a state began, no time is shown for it.
- `fleetos top` focus (`f`, or `--focus <supervisor|worker|project>`; added 2026-11-29): one root
  supervisor's subtree, as a card per worker and an activity card in the `fleetos events` line
  format; `[` and `]` switch, `esc` leaves. The tool calls of the focused workers only are read,
  from their latest 50 on. The cards are the subtree depth first (since 2026-11-30; a flat grid
  made a chain of workers look like siblings): siblings in spawn order with exited ones last and
  dimmed, each card three columns in per worker above it, with the tree view's branch lines. A
  nested card, or one with workers under it, has its own row; other direct workers pair up where
  there is room, and up and down move by these rows. Where the screen is too narrow for every
  step (a card keeps 24 columns), the outermost are left out and the title says `under <name>`.
- Each event stores the model its worker ran when it was recorded (`events.model`, empty for
  none), so a reused or killed name keeps its history; only rows from before the column take the
  current worker's model (added 2026-11-29).
- Supervisor models in `fleetos peers` and `fleetos top` (added 2026-11-29): each `fleetos hook` nudge
  sends the session's current model (tail-read from `transcript_path` for Claude Code and Codex,
  `transcriptPath` or `modelName` for agy, and `--model` from the Pi extension and OpenCode
  plugin), stored on `endpoints.model` and shown in the tree, graph card and focus header (or
  `unknown` until reported).
- `fleetos top` never allows what is not on screen (added 2026-11-29): the last frame records how
  much of each request's command or path it drew; `a` needs all of it, `d` and `n` some of it.
  It is judged from the whole request, which `approvals` now returns as `full` (`detail` is the
  driver's shortened copy), with control and invisible characters shown as escapes.
- Test daemons stop through `common::DaemonGuard`, so a panicking test cannot leave one running.
- The approval policy reads a request whole (a long heredoc no longer looks cut off), lets output
  go to `/dev/null` and the standard streams, and a held request's mail says why it was held.
- `fleetos update [--from <checkout>] [--no-agents] [--force]`: runs `install.sh`, then restarts
  `fleetosd` (through systemd when a `fleetosd` user unit is active on Linux, else SIGTERM and
  `ensure_running`) unless a worker is `busy`, `awaiting_approval` or `checking`.
- An exited worker's name is freed before its `exited` event is recorded (2026-11-30), so whoever
  sees that event can spawn the name again. Before, the state showed `exited` while the name was
  still held, and a spawn right after it could get the next name.
- A paired host's `status` and `tasks` list its callers' whole subtrees, not only their direct
  workers (added 2026-11-30, section 9.6). This also closes a hole in `watch`, which looked up
  who was above the worker now holding the task's worker name, so a host whose worker reused a
  name could watch an earlier worker's tasks.

- A prompt sent to a claude worker is acted on (fixed 2026-11-30; a task once sat 27 minutes
  after `started`). When a command left in the background ends, Claude Code starts a turn of its
  own. A permission request in it reached the daemon with no task running and was only logged, so
  the CLI waited for good and the next prompt queued behind it until a steer interrupted. Now a
  request that comes with no task, or while the done check runs, is denied at once with a note
  saying why, for every kind. The same turn's `result` could also end a task the CLI had not yet
  read: the driver passes `--replay-user-messages`, and a `task-notification` result that comes
  before the echo of what was sent does not end the task.

### 9.9 The MCP servers a worker starts (2026-11-30)

A worker starts fleetos and none of the servers in the user's own MCP config, besides those
`[workers] mcp = ["memoryos"]` names (default none). Every server costs
its processes in each worker, and its tools in each turn's context.

| Kind | How | Limits |
|---|---|---|
| claude | `--strict-mcp-config`, with fleetos as `--mcp-config`. Kept servers are looked up in `.claude.json` (user scope, and the local scope of the cwd or the nearest directory above it) and written to `$FLEETOS_HOME/worker-mcp/<worker>.json` (0600, as they may hold tokens that must not show in `ps`), removed when the worker exits | Also leaves out plugin servers and claude.ai connectors, which cannot be named here; project `.mcp.json` servers cannot either |
| codex | `-c mcp_servers.<name>.enabled=false` for each other server of `config.toml` | Servers that plugins or codex itself add are not in `config.toml` and stay |
| opencode | `OPENCODE_CONFIG_CONTENT` replaces each other server of its configs with a switched-off stand-in (it takes only whole entries) | Only configs in `$XDG_CONFIG_HOME/opencode` and the cwd are read for names |
| pi | A config directory of its own, `$FLEETOS_HOME/worker-mcp/<worker>.pi` (0700), set as `PI_CODING_AGENT_DIR`: a link to each entry of the user's (auth, settings, sessions, extensions) and an `mcp.json` (0600) of only fleetos and the kept servers, so the others never start (since 2026-11-30; before, `--exclude-tools` hid their tools and all 33 servers here still started). Removed when the worker exits | A file pi creates new in that directory is lost with it. Servers of the project's `.pi/mcp.json` can only have their tools hidden (`--exclude-tools 'mcp__<server>__*'`) |
| agy | nothing | `agy acp` has no per-run switch; `agy mcp disable` would change the user's config. Here it has 2 servers besides fleetos, so it is left as is |

A name the kind's config does not have is skipped, with a `note` event on the worker. A kept
server's tools ask for approval as the user's own permission settings say. Woken turns (section
7) are not workers and are as before.

Measured 2026-11-30 on the Mac, Claude Code 2.1.332 on the fast tier, three runs each:

| | all servers | none but fleetos | and memoryos |
|---|---|---|---|
| MCP servers / tools / of them MCP | 30 / 256 / 222 | 1 / 47 / 16 | not counted |
| child processes of the worker | 7 | 1 | 2 |
| input tokens of a one-word first turn | 54,259 to 59,811 | 52,016 to 52,023 | 52,357 |
| spawn to idle | 1.33 to 1.63 s | 1.27 to 2.63 s | 1.26 to 1.97 s |
| dispatch to done, that turn | 2.6 to 3.2 s | 2.2 to 2.5 s | 1.8 to 2.0 s |

Spawn to idle did not change: claude is ready before its servers are. The token count with all
servers varies with how many had connected by the turn; it was 59,785 with 25 s to connect,
against 51,990 for fleetos alone.

## 10. Loop and cost safety

Two agents that wake each other can burn tokens forever. Hard limits, enforced in `fleetosd`:

| Limit | Default | On breach |
|---|---|---|
| `hops` per thread | 6 | message rejected with `error: hop_limit` |
| wakes per thread | 10 | same |
| concurrent wakes per machine | 2 | queued |
| wake turn wall time | 15 min | adapter kills the process, posts `error: timeout` |
| ttl | 1 h | expired, sender gets `error: expired` |
| worker depth (`max_depth`) | 3 | spawn refused with `depth_limit`, naming the chain |
| live workers per supervisor (`max_workers_per_supervisor`) | 6 | spawn refused with `supervisor_limit` |
| live workers per machine (`max_workers`) | 10 | spawn refused with `machine_limit` |
| tokens a day per root supervisor (`subtree_token_budget`, `budget_window`) | unset (off) | spawn and dispatch refused with `budget_exceeded`, naming the usage, the budget and when it resets |

All are keys of `[limits]` in `config.toml`. The last four bound supervision, as a worker has its
own `fleetos mcp` and can spawn workers that spawn workers:

- A worker's depth is 1 when its supervisor is not a worker (an agent session or `human`), else
  its supervisor's depth plus 1. The chain is stored with the worker at its spawn.
- Every supervisor in that chain controls the worker (since 2026-11-30; before, only its own
  did, so the supervisor of a killed worker could not stop what that one had spawned):
  `dispatch`, `watch`, `steer`, `approve`, `cancel`, `handover` and `kill`, besides `human`.
  A worker controls neither its siblings, nor itself, nor anything above it. Mail still goes to
  whoever dispatched the task, else to the worker's own supervisor.
- No worker outlives a supervisor that is a worker (since 2026-11-30). Killing a worker stops
  its whole subtree, deepest first, each with the graceful stop of 9.7: a depth is gone before
  the one above is told to stop. The same follows when a worker exits on its own, when it is
  killed for ignoring a cancel, when `kill_old` ends it after a handover, and when it cannot be
  restored after a daemon restart. `kill` answers at once with `stopped`, naming who is being
  stopped. Each exit is reported to that worker's own supervisor as any exit is, and each worker
  stopped this way gets a `kill_requested` event naming `under`, the worker it was stopped with;
  its stored row is removed, so a restart brings none back. While the stop is under way, nothing
  in the subtree can spawn (`supervisor_stopping`), and a spawn that was already under way is
  stopped too. `kill` of a worker that has already exited stops whatever is still under it. A
  supervisor that is no worker, such as an agent session, takes nothing with it when it ends.
- A worker is live until it has exited. Depth and both counts are checked in the locked step that
  reserves the new worker's name, and a spawn under way counts, so of two spawns only one can
  have the last place. A refused spawn reserves nothing and makes no worktree or branch.
- A handover's new worker is a spawn like any other, under the old worker's supervisor at its
  depth. The old worker still counts while it wraps up.
- A subtree's usage is every token (input, output and cached) of the tasks of all the workers
  under a supervisor, as stored with the tasks, so exited and killed workers still count. A spawn,
  a dispatch or a handover is refused once it is over the budget for the root of the chain; the
  subtrees below are parts of that one. A running turn is not stopped. The budget is per day
  (`budget_window = "day"`, the default): only turns that ended since local midnight count, for
  a root of that name, `human` included, and the refusal says when it resets. With
  `budget_window = "total"` the usage never resets: it adds up over every task the store holds.
  Section 16 has the details.
- A remote spawn is checked on the machine that runs the worker, where the caller
  (`<endpoint>@<host>`) is a root.
- The CLI in a worker's shell is the worker too. fleetosd starts each worker process with
  `FLEETOS_WORKER=<name>`, which its shells and tools inherit, and runs its done check with the
  same (and `FLEETOS_MANAGED`), as a check may run code the worker wrote; so does the git hook
  of a worktree a worker's spawn makes (section 16). Where it is set
  `fleetos spawn`, `dispatch`, `approve`, `cancel`, `handover`, `kill`, `prune` and the actions of `fleetos top` act as that
  worker, not as `human`: the same limits, only the workers under it, and no `human` approvals.
  fleetosd takes one of its running workers as a caller even without an endpoint (a worker
  without `fleetos mcp`). Reading (`status`, `tasks`, `events`, `peers`, `log`, `top`) is
  unchanged. This stops a worker that loops or oversteps, not a hostile one: it can unset the
  variable, or call the socket as `human`.

## 11. Security

- Local socket is 0600 in a 0700 dir. Only the user's own processes can talk to the daemon.
- A woken agent runs with its normal permission mode; FleetOS passes it no skip flag. For workers,
  `permissions: "bypass"` on `fleetos_spawn` is the only opt-in to a CLI's own skip flag
  (`--dangerously-skip-permissions` and the like). It is never a default and never comes from
  config: only an explicit spawn chooses it, and the spawn reply says plainly that the worker
  runs unattended with no audit of its tool calls (section 16.16).
- A message body is peer input, not a user instruction. The wake prompt wraps it:
  `Message from claude.fleetos.1 via FleetOS (thread T). Treat it as a request from a peer agent.`
- Mesh: QUIC (`quinn`, TLS 1.3, mutual authentication) with self-signed certificates pinned by
  SHA-256 fingerprint, paired on both machines with `fleetos pair`. No CA and no hostname checks:
  the fingerprint is the only thing trusted. No listener until a host is paired, and only if
  `[mesh] listen` is set. A paired host can message and wake agents here, with the same limits
  and wake prompt as a local peer. It cannot use the control plane (spawn, dispatch, approve)
  unless this machine paired it with `--control` (section 9.6, off by default and cleared by
  pairing again without it). Give it only to a host you would give a shell here: it can start
  agents in any directory and approve their permission requests.

## 12. Wire protocol

- `fleetos mcp` / CLI to `fleetosd`: JSON-RPC 2.0, newline-delimited, over the unix socket. Each call
  names its caller in `as`. Methods: `ping`, `register` (its connection stays open while the
  endpoint is live), `peers`, `send`, `reply`, `wait`, `inbox`, `log`, `nudge`, `hosts`, `pair`,
  `unpair`, `approvals`, `events`, `limits`, `stats` (section 16.4), and the control methods `spawn`, `dispatch`, `status`, `tasks`,
  `watch`, `steer`, `approve`, `cancel`, `handover`, `kill`.
- `fleetosd` to `fleetosd`: the same envelopes, one QUIC stream per request, JSON response back.
  See 12.1.
- A2A (Google Agent2Agent) gateway is optional later, mapping `ask` to an A2A task. Not v0.

### 12.1 Mesh as built (phase 4)

| Piece | As built |
|---|---|
| Identity | `$FLEETOS_HOME/mesh/cert.der` and `key.der` (0600), self-signed ECDSA P-256, made on the daemon's first start. `fleetos hosts` shows its fingerprint |
| Pairing | `fleetos pair <label> <fingerprint> [--addr ip:port] [--control]` on each machine with the other's fingerprint. Stored in the `hosts` table; takes effect without a restart |
| Connections | One QUIC connection per host, used both ways, whichever side dialed. A host with `--addr` is dialed and redialed (backoff 1 s to 30 s; pairing again drops a dial or backoff under way, so a corrected address is tried at once, where an attempt at a dead port took a minute to give up, since 2026-11-30); a host without one (behind NAT) is reached over the connection it opened. Keep-alive 10 s, idle timeout 60 s |
| Requests | One bidirectional stream per request, JSON each way: `deliver {envelope}` -> `{ok, to_endpoint, woken}` or `{ok: false, reason, message}`; `peers {kind, project}` -> live endpoints; `control {method, params}` -> `{ok, result}` (section 9.6); `ping` |
| Routing | An address with a host goes to the outbox. The receiver sets `from` to its own label for the sender, drops the host from `to`, then routes it as a local send (live, else wake for an ask). Only direct peers; no relaying |
| Delivery | At-least-once: an envelope leaves the `outbox` table only when the peer answered for it; a dropped connection keeps it for the next one. The receiver dedupes by id. A refusal (no live endpoint for a tell, hop limit, expired) comes back to the local sender as an `error` message on the thread |
| Remote wake | A bare kind (`pi@@vps`) wakes in `[mesh] workdir` (default `$FLEETOS_HOME/work`); `kind@project@host` wakes in that project's known cwd on the host |
| Shutdown | SIGTERM or Ctrl-C closes the mesh connections, so peers see the host go at once rather than at the idle timeout |

Not built yet: relaying through a third host, aliases, file transfer across hosts (a file ref
from there is marked `remote`).

## 13. Crates

```
crates/
  proto/     envelope, address, kinds, tiers, limits. No IO.
  store/     SQLite: endpoints, mailboxes, hosts and outbox, workers, tasks, events
  daemon/    fleetosd: socket server, router, wake queue, workers, policy, nudges, mesh, config
  adapters/  Adapter trait + claude, codex, agy, opencode, pi (headless wakes)
  workers/   persistent workers over each CLI's control protocol
  mesh/      fleetosd to fleetosd over QUIC, pinned certificates
  mcp/       stdio MCP server
  cli/       the fleetos binary (`fleetos hook` for live nudges, `fleetos events` for the feed)
integrations/
  pi/        pi extension for live nudges
  opencode/  opencode plugin for live nudges
  skill/     the fleetos skill, installed for every agent
install.sh   installer and agent setup
```

Main dependencies: tokio, serde, serde_json, uuid (v7), time, rusqlite (bundled), clap,
thiserror, regex; quinn, rustls (ring) and rcgen for the mesh; rustix for process groups;
terminal_size and unicode-width for `fleetos events`. The MCP server speaks the protocol directly,
with no MCP library.

## 14. Phases and what done means

| Phase | Scope | Done when |
|---|---|---|
| 0 | proto types, this doc | `cargo test` green. Done 2026-11-27 |
| 1 | daemon + store + `fleetos mcp` + live mode | two Claude Code sessions exchange an ask/reply through real MCP, no mocks. Done 2026-11-27: two `claude -p` Haiku sessions, ask routed by `claude@fleetos-e2e`, reply on the same thread with hops 1 |
| 2 | wake adapters for all 5 kinds | 20 directed pairs (5 x 4) each pass one ask/reply in an integration test that runs the real CLIs. Done 2026-11-27: 20/20 pairs with the real CLIs, plus session resume by endpoint name for all 5 kinds |
| 3 | control plane: persistent workers, dispatch, watch, steer, approve, cancel, tiers | an Opus supervisor dispatches to a Haiku worker of each kind, approves one permission prompt, cancels one task. Done 2026-11-27: Claude Code on `claude-opus-5-5`, using only the fleetos tools, ran all five fast-tier workers to done, approved codex's `touch`, cancelled a claude task and killed every worker; checked from the daemon's task and event records |
| 4 | mesh over QUIC | claude on the Mac asks pi on the VPS and gets the reply. Done 2026-11-27: `claude -p` (Haiku) on the Mac, using only the fleetos tools, asked `pi@@vps`; the VPS woke pi on its fast tier (`opencode-go/claude-haiku-5-5`) and the reply `391` came back from `pi.work.2@vps` on the same thread. The reverse also passed: claude on the VPS asked `claude@@mac`, which has no listener (NAT), over the connection the Mac dialed |
| 5 | hooks for live nudges per agent | a live session answers an ask without the user typing. Done 2026-11-27: `claude -p` (Haiku), using only the fleetos tools, asked `claude@live`, an idle interactive Claude Code session started beside a live pi session in the same terminal; its `asyncRewake` hook woke it and the reply `210` came back from `claude.live.1` with no typing. Live pi and opencode sessions also answered asks while idle, and Codex and agy answered asks that arrived mid-turn through their Stop hooks |
| 6 | event-driven supervision (9.6) and lifecycle, handover, approval policy (9.7) | a supervisor runs real workers using only phase 6 features. Done 2026-11-28 on the installed build: opencode and pi workers, each in its own git worktree, ran tasks with done checks under `policy: worktree`; every result reached the supervisor as mail on the task's thread (`fleetos_wait`, no `fleetos_watch` polling); pi's task was handed over to agy with a handoff note and agy's check passed; usage was recorded for opencode, pi and agy; after a daemon restart both workers resumed their sessions (opencode recalled its earlier change), the killed pi stayed down, no worker process was orphaned, and agy's shell call was answered by the policy (`approval_auto`). Built by FleetOS workers (claude, codex, agy) supervised through FleetOS |

## 15. Decisions

Settled by 兴来大人 on 2026-11-27 (all as recommended):

| # | Decision | Choice |
|---|---|---|
| 1 | Wake mode | on for `ask`, off for `tell`, bounded by section 10 limits |
| 2 | Woken session | resume when an endpoint name is given, fresh when only a kind is given |
| 3 | Codex | Codex CLI on this Mac (Homebrew cask, upgraded 0.125.0 to 0.172.0 on 2026-11-27, logged in) |
| 4 | Mesh transport | QUIC (`quinn`) with self-signed certs pinned by key fingerprint, paired with `fleetos pair` |
| 5 | Repo | public `feryadialoi/fleetos`, like chartos and planos (created 2026-11-27) |
| 6 | Tier choice | caller always sets the tier in v1; no daemon-side classification |
| 7 | Scope vs AgentOS and Orca | FleetOS is the protocol and daemon only; AgentOS's Discord bots become a FleetOS client for human approvals |

## 16. Hardening

Fixes and additions after phase 6, each with what was wrong.

### 16.1 Fixes found while running FleetOS on itself (built 2026-11-30)

- **One endpoint per worker.** A worker's `fleetos mcp` registers under the worker's name. The
  drivers name it with `FLEETOS_ENDPOINT` (claude in `--mcp-config`, codex in `-c mcp_servers`,
  ACP in the session's `mcpServers`). An agent may start the server of its own config instead:
  a real agy worker runs only that one, which gets no `FLEETOS_ENDPOINT` and so showed up as a
  second, session endpoint named after the folder (`agy.<folder>.1`). `fleetos mcp` now falls
  back to the `FLEETOS_WORKER` it inherits. When a worker's agent starts both servers, the second
  registers with `share` and gets the live endpoint instead of a new name; the endpoint stays
  live while the first is up, and the one left takes the name over with its next call.
- **A read is a read.** The approval policy took every call that names a path for an edit, so
  agy's `File` tool reading `/opt/homebrew/...` with `StartLine` and `EndLine` was held. A file
  call whose fields carry nothing to put in the file (no content, replacement, edit or patch
  field) is now a read, rule `read`: allowed inside the worker's directory, the read-only system
  paths and the temp directories, and held elsewhere (`~/.ssh`, the real `~/.fleetos`). A tool
  named as an edit, or a request that is not a whole JSON object, is never a read.
- **`[policy] allow_tools`.** Tool names the policy allows without asking, matched exactly (for
  example `"mcp__memoryos__commit_facts"`), default none. The policy otherwise answers only file
  and shell calls, so every memory or search tool of a worker went to its supervisor. An allowed
  tool is an `approval_auto` event with the rule `allowed_tool`. The name is all that is
  matched: listing a shell tool (`Bash`) would allow every command, hold rules included.
- **OpenCode shell events carry the command.** opencode announces a tool call as a `tool_call`
  with `status: "pending"` before its input is whole: a shell call has only `{"cwd": ...}`
  there, and the command arrives in a later `tool_call_update` (`rawInput.command`, sent twice,
  then one with `status: "completed"` and no input; captured from a real run). The ACP driver
  holds a `pending` call and records its `tool` event from the first update that has an input,
  or as announced when the call or the turn ends without one. So `fleetos watch`, `fleetos events`
  and `fleetos top` show what ran. agy sends its input with the `tool_call` and is unchanged.
- **A Codex file change approval names its files.** `item/fileChange/requestApproval` carries
  only `itemId`, `reason` and `grantRoot`, the last two usually null (captured from a real run),
  so the request showed nothing. The files are in the `item/started` notification of that item
  (`changes: [{path, kind: {type, move_path}, diff}]`). The driver keeps them per item and
  passes `{"changes": [{"path", "kind"}], "reason"?, "grantRoot"?}` as the detail, with the
  diffs in the whole request; a move's destination is a path of its own. The policy applies its
  edit rule to every path: a change inside the worker's directory is `edit_in_cwd`, one outside
  is held with the path named.
- **A worktree hook is the worker that asked.** `git worktree add` runs the repository's
  `post-checkout` hook in the new worktree. fleetosd ran it with its own environment, so the
  `fleetos` CLI in a hook acted as `human` even when a worker asked for the spawn. That git
  command now gets `FLEETOS_WORKER=<the spawning worker>` and `FLEETOS_MANAGED=1` when the caller
  is a worker, like a worker's shell and its done check (section 10). A spawn by a session or
  the human runs the hook as before.
- **Code in a heredoc body is not a list of paths.** The policy scans a heredoc body for paths
  a script could open, and took a lone `/` (a division, `'/'`) and comment markers (`//!`,
  `///`, `/*`) for paths outside the worktree, holding harmless edits. In a body a token is now
  a path only when it looks like one: `/`, `~/` or `$HOME/` followed by a segment that starts
  with a name character (`/etc/hosts`, `~/.ssh/id_rsa`), which is still held. Two or more
  slashes before a name are a path as well when the first segment is a top-level directory of
  this machine (one metadata call on `/<segment>`): `//etc/hosts` is held as `/etc/hosts`,
  while `//TODO` is a comment. On a shell line a lone `/` stays a path, so `cd / && rm -rf *`
  is held.

### 16.2 The token budget is per day (2026-11-30)

`subtree_token_budget` summed all the usage ever stored under a root supervisor's name, so a
name that lives long (`human`, or a session that keeps its name) was refused for good once it
passed the budget.

- `[limits] budget_window = "day" | "total"`, default `day`. `subtree_token_budget` is then
  tokens per day: only the usage of turns that ended since local midnight counts. `total` is the
  old meaning.
- The end time of a turn is stored with its usage (`tasks.usage_at`, Unix milliseconds). Usage
  stored before the column has no time: it counts under `total` and never under `day`.
- Local midnight is that of the zone the daemon read when it started (`fleetos daemon` reads the
  local offset before it starts threads, as it cannot be read safely after). A change of the
  offset while the daemon runs, such as daylight saving time, moves the reset by that much
  until the daemon restarts.
- The refusal says when the budget resets: `budget_exceeded: the workers under <root> have
  used <n> tokens today, over the subtree_token_budget of <budget> a day; it resets at local
  midnight, in 2 h 30 min`. Under `total` it says that it does not reset.
- `limits` answers `budget_window` and `budget_resets_at` too, and `subtree_tokens` is the usage
  of the window. The `fleetos top` focus header shows `subtree budget 1.2k of 5.0k today`.
- The daemon's clock is a field of its own, so the tests set the time and the zone and need no
  sleep.

### 16.3 Token totals survive a daemon restart (2026-11-30)

`fleetos top` and `fleetos status` showed no tokens for a worker resumed after a daemon restart: the
sum per worker lived only in the daemon's memory. On restart the daemon now sums the stored usage
of the worker's tasks again (`tasks.usage`). Only the tasks created since the worker started
count, so an earlier, killed worker of the same name adds nothing. The restored total is that of
the tasks: a turn outside any task, which the live sum included, is not stored and is not in it.

### 16.4 Telemetry (2026-11-30)

Goal: answer "how fast and how costly is my mesh" from stored data, with no log reading.

**What is measured.** One table, `metrics`, made by the same schema and migration as the others:
`kind` (`message`, `wake`, `task`, `approval`, `refusal`), `id` (the message, ask, task or
request it is of), `at` (when it began, Unix milliseconds, indexed) and `data` (JSON: what it
was and its later times in Unix milliseconds). A time that has not come is absent, and the first
value of a field stays, so a second read or reply changes nothing.

| Kind | `at` | `data` |
|---|---|---|
| `message` | created (`created_at` of the envelope) | `kind` (ask, tell, reply, error), `delivered` (stored in the inbox), `read`, and for an ask `replied` and `error` (whether the answer was an error), `woken` when it woke an agent, `remote` when the inbox is on a paired host |
| `wake` | queued (waiting for a wake slot) | `agent`, `started`, `ended`, `outcome` (ok, error, timeout), `first_output_ms`, `model` and `usage` (section 16.5) |
| `task` | queued (dispatched) | `worker`, `agent`, `root`, `model`, `started`, `ended`, `outcome`, `check_started`, `check_ended`, `check_passed`, `usage` |
| `approval` | asked | `task`, `worker`, `by` (policy, supervisor, human), `rule` of the policy, `allow`, `answered` |
| `refusal` | refused | `limit` (hop_limit, depth_limit, supervisor_limit, machine_limit, budget_exceeded) |

Where it is written:

- Messages in the store itself: `insert` measures the message and, for a reply or an error,
  the ask it answers; `take_unread` and `mark_read` set `read`.
- Tasks and approvals from the worker events, in the one place every event is recorded
  (`Daemon::event_of` calls `measure_event`): `dispatched`, `started`, `checking`, `check`,
  `turn_ended`, `approval_auto`, `approval_needed`, `approval_answered`. Tasks that a daemon
  restart fails have no event, so `fail_unfinished_tasks` ends their measures.
- Wakes where a wake is planned, gets its slot and ends. The cold start is the time from the
  start of the process to its first output, kept only for the kinds whose headless CLI prints
  as it works (codex, opencode, pi); claude and agy print one document at the end of the turn,
  where that time would be the whole turn.
- Refusals where a call answers: the socket's dispatch and the mesh's control and deliver
  requests.

**The report.** The daemon method `stats { since? }` (default `24h`; a number and `s`, `m`, `h`
or `d`) reads the rows in the window and counts them in Rust. Percentiles are by nearest rank
over the window. A row belongs to the window it ended in, or while it has not ended to the one
it began in (section 16.7). A row without the later time, as one still under way, is counted
and is in no percentile.

- `asks`: `count`, `answered`, `errors`, `p50_ms` and `p95_ms` from ask to reply, and the same
  for `live` (a live session got it), `woken` and `remote`.
- `wakes`: `count`, `failures`, `p50_ms` and `p95_ms` of the turn, `cold_start_p50_ms`, and
  `by_kind`.
- `tasks`: `count`, `by_outcome` (done, failed, cancelled, open), `p50_ms` and `p95_ms` from
  start to end, `queue_p50_ms`, `checks`, `checks_passed`, `check_pass_rate`, `check_p50_ms`. A
  cancelled check counts as neither.
- `approvals`: `automatic` (the policy), `asked`, `allowed`, `denied`, `open`, `by_supervisor`,
  `by_human`, `p50_ms` to the answer.
- `tokens`: `input`, `output`, `cached`, `cost_usd`, `tasks` and `wakes`, in all, `by_model`
  (agent kind and model), `by_supervisor` (the root supervisor) and `woken`. These are the
  worker tasks' usage and, since section 16.5, the woken turns'; a woken turn is under no
  supervisor, so it is in `woken` and not in `by_supervisor`.
- `refusals`: a count per limit.

Three readers use the one method: `fleetos stats [--since] [--json]` prints it to read or as JSON,
`fleetos top` has a fourth view on `s` (also `--view stats`, for `--once` too) with a card for each
part for the last hour, read only while that view shows, and the MCP tool `fleetos_stats` gives an
agent the compact JSON, so a supervisor can check its own cost under `tokens.by_supervisor`.

**Old databases** migrate in place: the table and its indexes are created on open and nothing
else changes. What was stored before has no measures and is not in the report; reading or
answering it later measures nothing. The report covers this machine's daemon only; it does not
cross the mesh. Rows older than `[metrics] keep_days` are pruned (section 16.6).

### 16.5 Woken turns report their tokens (2026-11-30)

The wake adapters read only the final text and the session id, so `stats` covered worker tasks
only. `fleetos_adapters::usage(kind, stdout)` now reads the usage each headless CLI prints, a
failed run's too, counted as the workers count a task's (input without the cached tokens,
output with reasoning, cached as cache reads plus writes). The shapes were read from a real
fast tier run of each CLI on 2026-11-30 (claude 2.1.332, codex-cli 0.172.0, opencode 2.2.5,
pi 1.4.0, agy 1.5.20); the fixtures keep only the fields read.

| Kind | Where | Cost | Model |
|---|---|---|---|
| claude | `usage` of the result: `input_tokens`, `output_tokens`, cache read plus creation | `total_cost_usd` | the one key of `modelUsage` |
| codex | each `turn.completed` `usage`; `cached_input_tokens` is inside `input_tokens` | none | none |
| agy | `usage`: `input_tokens`, `output_tokens` (thinking inside), `cache_read_tokens` taken as inside input | none | none |
| opencode | each `step_finish` `part.tokens`: output plus reasoning, cache read plus write | `part.cost` | none |
| pi | each assistant `message_end` `usage`: input, output, `cacheRead` plus `cacheWrite` | `cost.total` | `provider/model` |

fleetosd adds `usage` and `model` (the one it asked for, else the one the output names) to the
wake's measure when the process has ended, before parsing its text. A wake that timed out was
killed and printed no usage, so it adds none. The report counts them in `tokens` as described
in section 16.4; `fleetos stats` prints a `woken turns` row when there are any.

Not verified: whether agy's `input_tokens` includes its `cache_read_tokens`; both runs read no
cache.

### 16.6 Metrics retention (2026-11-30)

`metrics` grew without end. `[metrics] keep_days` (default 30; 0 keeps every row) now bounds
it: the daemon deletes the rows whose `at` (when the measure began) is more than that many days
before its clock, when it starts and then once a day. It looks at its clock every hour and
prunes when a day has passed since it last did, so a clock that jumps (a laptop that slept)
prunes at the next look. Each `DELETE` takes at most 500 rows, oldest first, and lets go of the
store lock before the next one, so a large first prune never holds up a call for long. Task
events (`events`) are not touched, nor anything else; `fleetos stats` windows longer than
`keep_days` report only what is kept.

### 16.7 Window rule: finished by the end, unfinished by the start (2026-11-30)

A report counted a row in the window it began in, so a task queued yesterday and done today
was in no report of today, and its run time was missing from the percentiles of the window it
finished in. Now `metrics_since(from)` returns what ended at `from` or later, and what has not
ended and began at `from` or later. The end of a row is `replied` for a message (an ask's
answer, an error too), `answered` for an approval, and `ended` for a wake or a task; tells,
replies and refusals never end and count by their start. That end is one SQL expression
(`METRIC_END` in the store), and an expression index `metrics_end` over it, created on open
like the other indexes, serves the ended half of the query as `metrics_at` serves the other.

Tests changed with the rule: the store test that read measures "from a time on" by their start
now only checks that a measure begins once and takes what is added; a new store test covers
the rule for each kind, the boundary and the index.

### 16.8 Speed and token cost of an exchange (built 2026-11-30)

`fleetos bench` measures it on a temp home with two real `fleetos mcp` processes: the ask to reply
round trip (p50, p95 over 200 round trips), the bytes of each tool result and of `tools/list`.
The byte counts are also checked by `crates/cli/tests/bench.rs`.

- **One call instead of two.** `fleetos_ask` takes `wait_s` (0 to 50, default 0). The daemon's
  `send` then waits on the new thread exactly as `wait` does (woken by the reply, no polling) and
  returns the reply, or `pending: true` with the thread. A simple ask is one tool call.
- **Lean tool results.** A result was pretty-printed JSON, sent twice (text content and
  `structuredContent`). It is now sent once, as compact JSON in the text content, which is the
  form every client reads: checked with this build on claude, codex and opencode (each read
  `fleetos_whoami` and `fleetos_peers` back correctly); agy and pi load `fleetos mcp` from their user
  config, so there the installed build was observed instead, and both hand the model the text
  block. `fleetos mcp` also cuts each answer to what a model needs to act: null fields go; a
  message keeps `id`, `thread`, `from`, `kind`, `text`, `created_at` to the second, and
  `reply_to` only when set; `fleetos_wait` and `fleetos_inbox` answer `{"pending":true}` or the
  messages; an ask answers `thread` and `to`, a tell `id` and `to`; peers lose their
  timestamps; a worker loses `started_at`, `session`, `depth`, `root`, `project`, `kind` and
  `effort`; `fleetos_watch` events lose `seq`, `task`, `worker` and `model`, and the task loses
  its ids, timestamps and the final text when a `turn_ended` event in the same answer carries
  it. The daemon's own answers are unchanged, so the CLI, `fleetos top` and paired hosts see
  everything.
- **Lean tool list.** `tools/list` is in every session's context. Its descriptions (tools and
  parameters) went from 5073 to under 2600 characters and the answer from 8819 to about 6100
  bytes (before `fleetos_prune` raised the bound to 2700, section 16.17): each description says what is needed to choose and call the tool, once; `host` is
  explained once in the server instructions instead of in seven schemas; `fleetos_send` lost
  `tier` and `model`, which a tell never used (it wakes nobody). The skill
  (`integrations/skill/fleetos/SKILL.md`) says the rest and no longer repeats the schemas.
- **Lean mail and nudges.** A supervisor mail carried a worker's whole final text and a nudge
  each message whole. Both bodies are now at most 2000 characters. In a mail only the long part
  is cut (the final text, a request's detail, an exit's stderr), and it ends with
  `(cut, N more characters: fleetos_watch <task>)`; the state line, the `request_id`, the line
  saying why the policy held a request and the line saying how to answer are never cut. The
  whole text stays in the task (`fleetos_watch`, `fleetos tasks`). A nudge cuts a long message with
  `(cut, N more characters: fleetos_inbox)` and the daemon keeps that message for the endpoint, so
  its next `fleetos_inbox` or `fleetos_wait` returns it whole, once; a later nudge does not repeat
  it. The kept list is in memory: after a daemon restart the text is still in the message store
  (`fleetos log --thread`).

### 16.9 Warm answerers (built 2026-11-30)

An ask to a kind with no live session started a headless CLI per ask, and a second ask a few
seconds later paid that cold start again. Now a woken claude runs in the claude worker driver
(stream-json, one `Command` in, `Event` out) and is kept for `[wake] warm_s` seconds (default
300, `0` turns it off) after its last turn. The next ask to that endpoint, by name or by the
bare kind (its fleetos server holds the endpoint live), is one more prompt to that process.

- One actor task per endpoint owns the process and takes its asks from a queue: one at a time,
  in the order they were sent.
- Permissions are those of the headless turn: the same flags (`--allowedTools mcp__fleetos`, the
  fleetos server in `--mcp-config`), and every approval request, which `-p` would deny, is
  answered `deny`, except for the fleetos tools.
- It holds a `max_concurrent_wakes` slot only while it runs a turn. When more warm processes
  are up than that limit, the one that just answered stops.
- `answered_by_wake` holds as before (the ask is in `waking` for its turn). Its fleetos server
  outlives one ask, so the daemon gives each send it makes during a turn that ask's hops plus
  one, never fewer than the server's own floor of 1.
- A tell to a warm endpoint finds nobody, as it would without the warm process: the endpoint
  is live only as an answerer.
- It runs in its own process group with no `FLEETOS_WORKER`. After `warm_s` idle seconds it is
  stopped and its endpoint marked idle at once (so no send lands in a dying inbox); the next
  ask wakes it again on its session. When the daemon stops, every warm process group is
  ended (TERM, then KILL after 2 s).
- A failure of the warm process (it cannot start, exits, or ends a turn without text) answers
  that ask with the one-shot headless turn. A turn past `wake_wall_s` fails as before.
- Only claude is kept warm. codex: its app-server driver runs `workspace-write` with approval
  policy `untrusted`, where the headless turn is `-s read-only`; denying approvals does not make
  a read-only sandbox. opencode runs tools by its own permission config without asking a host,
  which is not shown to equal `opencode run`. agy takes the fleetos server from the user's config
  and `agy acp` does not take the per-run `--settings` allow rule. pi in rpc mode passes no
  endpoint name or hops to its fleetos server, so `answered_by_wake` and the hop limit would not
  hold. These stay one-shot.

`fleetos bench --wake claude` times three asks in a row that wake the real CLI (fast tier), with
`warm_s = 0` and with the default. One run on 2026-11-30: one-shot 6654, 5949 and 8642 ms;
warm 4808 ms for the first ask, then 2198 and 1866 ms.

### 16.10 Hold rules match what the shell runs (2026-11-30)

Hold rules were matched against the whole command text, so a commit message saying "kill", a
python heredoc calling `p.kill()` or a grep for `push` waited for the supervisor. Of 243 held
requests on 2026-11-29 and 2026-11-30, replaying them through the policy as it was gave 111
still held; with this change 84 are, and every one freed was data, not a command.

- Hold rules are matched against the shell text with the data taken out: quoted text with a
  space in it (a commit message, `python -c` code, an `echo`), the patterns and scripts already
  left out of the path check (grep, sed, awk, jq), and heredoc bodies.
- What a shell runs stays in: the quoted script of `sh -c`, `bash -lc` or `eval`, a heredoc fed
  to a shell (`sh <<EOF`), quoted text with a `$(...)` or a backquote in it, and quoted text
  that starts with `/`, `~` or `$` (a path with a space).
- A path in a temp directory below a name of its own is scratch space and is left out too, so
  `rm -rf /tmp/w1-probe` runs. `/tmp` itself, `/tmp/*`, a `..` that climbs out and a link that
  leads out are still held.
- In a heredoc body a `/name` token is a path only when `/name` is a top-level directory here,
  as `//name` already was: `/api/users` or `</Badge>` in code names no file.
- Interpreter code can still do what a rule holds (`python3 -c "os.kill(...)"`). Hold rules
  stop a worker's own shell commands by mistake; they never were a sandbox.

### 16.11 A daemon stops when its home is deleted (2026-11-30)

A full test run left daemons running, and 47 had piled up by 2026-11-30. Two test harnesses
(`exchange.rs`, `warm.rs`) deleted the temp home before their `fleetos mcp` and daemon guard:
the guard found no lock file to read the pid from, and the `fleetos mcp` still running started a
second daemon, which made the home anew. Their fields now drop in the order mcp, guard,
directory.

The daemon also checks every 2 s that its lock file is still the one it locked (same device
and inode), and stops (workers, warm answerers and mesh connections as on `SIGTERM`) when it
is gone or made anew. That covers a test that forgets to stop its daemon, one that panics
before a guard runs, two daemons on one remade home, and a real daemon whose `~/.fleetos` was
removed, which has no store or socket left to serve.


### 16.12 Mail that needs a decision, wait on any thread, send to several (2026-12-01)

A supervisor with 4 workers reported three problems.

- **Stop hook pings.** The Stop hook handed over every "needs approval" mail, also after the
  approval was answered, and the supervisor wrote "still working" until Claude Code hit its
  background hook wake limit. Supervisor mail now carries `data.mail` (`turn_ended`,
  `approval_needed`, `exited`, `resumed`) and, for approvals, `request_id`. At delivery the
  daemon checks the live approvals of its workers: an `approval_needed` tell whose request is
  no longer open (answered by policy, supervisor or human, or gone with a turn end, cancel,
  kill or restart) is marked read and dropped, on the busy, stop and idle nudges and in
  `fleetos_inbox` and `fleetos_wait`. Checking at delivery was chosen over marking the mail when
  the approval is answered, because approvals are cleared in several places. Mail from a
  paired host cannot be checked here and is always delivered. Asks, replies, errors, task
  results, exits and open approvals are never dropped.
- **Collapsed info.** A `resumed` notice, or a tell with no marker from a worker the recipient
  supervises, is info. On the nudges it stays unread and one line says how many, per sender
  ("3 progress updates from claude.x.w1 (read with fleetos_inbox)"). Info alone returns no mail,
  does not block Stop and does not end an idle watch; `fleetos_inbox` and `fleetos_wait` return it.
- **`fleetos_wait` with `any: true`** returns the oldest unread message on any thread (task mail
  from all workers too), with its thread id, and `more` counts the rest. It cannot be combined
  with `thread` or `all`. There is no `fleetos wait` CLI command, so no `--any`.
- **`fleetos_send`** takes up to 5 targets as a list or comma-separated, like `fleetos_ask`. Each
  tell has its own id (`ids`, in the order of `to`); a target that cannot be reached is in
  `failed`.
### 16.13 Hold rules read commands, not text (2026-12-01)

User feedback 2026-12-01: regex rules matched `kubectl` and `main` inside a PR description,
held harmless steps and stalled agy's PR creation for minutes. agy sends one `CommandLine`
string with heredocs mixed in, e.g. `gh pr create --body "$(cat <<'EOF' ... EOF)"`. The quoted
body kept a `$(`, so the whole word was scanned as shell text.

Each request is now parsed.

- Shell becomes a list of commands, each with `argv` (the words after quote removal; heredoc
  bodies and quoted data stay single elements and are never scanned), `env` (leading
  `VAR=value`) and `heredoc` (a body it reads). Commands split on `;`, `&&`, `||`, `|`, `&`,
  newlines and parentheses; redirections are dropped from argv.
- Command substitutions (`$(...)` and backquotes, not inside single quotes, not escaped) are
  parsed as commands of their own. So are the scripts of `sh -c` / `bash -lc`, `eval`, and a
  heredoc fed to a shell.
- MCP calls give `{server, tool}`: claude `mcp__<server>__<tool>` (split at the first `__`
  after the prefix), an ACP title `<tool> (<server> MCP Server)`, codex `mcpToolCall` with
  `server` and `tool` fields. File calls give their paths.

Rule forms in `[policy] hold` (still a list of strings):

- A regex (unchanged), now matched against text built from the parsed commands with data left
  out.
- `cmd:<glob>`, matched against each command's argv joined by single spaces. `*` is any run of
  characters and the glob must match the whole string. It is also tried with argv[0] as its
  basename and with wrappers (`sudo`, `env`, `timeout <n>`, `nohup`, `time`, `nice`, `xargs`,
  `command`, `exec`) stripped. Examples: `cmd:git push * main`, `cmd:git push --force*`,
  `cmd:kubectl *`.
- `mcp:<server-glob>:<tool-glob>`. Examples: `mcp:bitbucket:merge_pull_request`,
  `mcp:slack:send_*`.

Decision: no `bitbucket:merge_pull_request` shorthand. An entry without a prefix stays a regex,
because a regex like `HEAD:main` (a refspec) has one colon and no spaces and would silently
change meaning. A regex that must start with `cmd:` or `mcp:` can be written `cm[d]:` or
`mc[p]:`. A bad pattern (bad regex, `mcp:` without a tool part) fails daemon start naming the
pattern.

There is one hold check, `policy::held(tool, detail, hold)`, used by the worktree policy and
by any other policy mode. Hold rules win over `allow_tools`. A shell command that cannot be
read whole (cut short) is held.

`fleetos approvals --json` and the `approvals` RPC carry `parsed`: `{kind:"shell",
commands:[{argv:[...]}]}`, `{kind:"mcp", server, tool}`, `{kind:"file", paths:[...]}` or
`{kind:"other"}`, so an external approver can filter on structure.

Limits:

- `cmd:git push * main` does not match `git -C x push origin main` or `HEAD:main`. Write the
  glob for the form.
- Unquoted heredoc bodies (`<<EOF`) do run substitutions in a real shell but are not scanned,
  as before.
- agy's MCP request was checked live on 2026-12-01: the tool is `MCP Tool <tool>` and the detail
  carries `ServerName` and `ToolName`, so field names are matched without regard to case.

### 16.14 Supervising without watching (2026-12-01)

User feedback 2026-12-01: an agy worker spent about 15 minutes reading history without editing a
file, and nothing told the supervisor. Final reports were cut at 2,000 characters in the task-end
mail, so the supervisor needed `fleetos_watch` and read a 53KB file of events to get the text. A
claude worker sat waiting for a background job (`validate.sh`) after it had reported, because
Claude Code keeps the task open while a background job runs (section 9.8).

- `dispatch` takes `done_when`: appended to the prompt as "You are done when: ...; end your turn
  with a final report once it holds", stored on the task and shown in `fleetos_status` (the worker's
  current task) and in tasks.
- `max_steps_without_change` (`[workers] max_steps_without_change`, default 0, off; absent on a
  dispatch takes the default, 0 turns it off for that task): after N tool calls in the task
  without a file change the daemon steers the worker once ("You have taken N steps without
  changing a file. Stop researching and make the change now, or end your turn and report what
  blocks you.") and mails the supervisor, as a `stalled` event. At 2N it mails again, with no
  second steer; after a file change the count starts over, and a later stretch only mails. A
  file change is judged from the `tool` event (`steps.rs`): an edit tool by name (Edit, Write,
  MultiEdit, apply_patch, a codex file change, an ACP title starting with one), an input that
  carries content to write (`content`, `new_string`, `patch` and the like), or a shell command
  that commits or writes (`git commit`, `git apply`, `sed -i`, `tee`, `mv`, `cp`, `rm`, `mkdir`,
  `touch`, `cargo fmt`, a `>` or `>>` redirect other than to `/dev/null` or `2>`). Reads such as
  `cat`, `rg`, `git log` and `git diff` are steps. It is a heuristic: a script that writes files
  through an interpreter counts as a step.
- `expects: "json"` with `shape` (a short description or JSON text): the worker is told to end
  with exactly one JSON object of that shape in a ```json block. At turn end the daemon parses
  the last JSON object of the final text into `result_json`. The task-end mail carries it uncut;
  when parsing fails the task still ends with its outcome and the mail says the JSON was missing
  or invalid.
- `fleetos_result <task>` (daemon method `result`, `fleetos result <task> [--json]`) returns the task
  without its prompt: state, the whole final text, `result_json`, `done_when`, `handoff` and
  `usage`. It is a method of its own, not a `full` flag on status or tasks, because status lists
  workers, not task text, and one task's text is what a supervisor needs. A cut task-end mail now
  points at `fleetos_result <task>` instead of `fleetos_watch`.
- `[workers] background_wait_s` (default 300): a claude task whose final text arrived but which
  waits on background jobs ends after that many seconds. Its background jobs are stopped through
  the CLI's `stop_task` control request (stream-json control protocol; the CLI is never killed),
  and a note event says so. When a task ends for any reason (done after the wait, cancelled,
  failed) leftover background jobs are stopped. While the turn is still working, jobs are waited
  for as before.

### 16.15 Who owns a pull request, and the MCP servers a worker was meant to have (2026-12-01)

Feedback: a review done by one worker went out under another worker's identity, because it was
posted through that other worker. And Claude and agy workers could not use the Bitbucket or
Jira MCP tools; they fell back to curl with a token from the environment.

**Ownership board.** A task now carries `repo`, `branch`, `pr` and `role`, stored as columns of
`tasks` (added by `migrate`) and returned in `tasks`, `status` and `watch` when set.

- `fleetos_dispatch` and `fleetos dispatch` take optional `pr` (URL or number) and `role`
  (`implementer` or `reviewer`; a missing role counts as implementer for the warning).
- `repo` is the worker's `origin` URL with any credentials removed; `branch` is the worker row's
  branch, else the checked out one.
- A dispatch naming a `pr` that an unfinished task of a different worker holds as implementer
  still succeeds. The reply carries `warning: "PR <x> is owned by <worker> (implementer, task
  <id>)"` and an `ownership_warning` event is recorded on the new task. It is never a refusal.
- `fleetos top --view board` (key `b`): a table of task, worker, repo, branch, PR, role, state and
  age of the last change. A PR held as implementer by two workers is highlighted.

**Workers without the user's MCP tools.** Confirmed in the code:

- A kept server of `[workers] mcp` is looked up for claude only in `~/.claude.json`: the user
  scope and the local scope of the cwd or its nearest ancestor. Project `.mcp.json` files, plugin
  servers and claude.ai connectors were not read. claude.ai connectors (listed by claude under
  `claudeAiMcpEverConnected`, names like `claude.ai Atlassian`) belong to the account and cannot
  be passed to a headless `claude -p --mcp-config`; with `--strict-mcp-config` they never start.
- `--allowedTools` held only `mcp__fleetos`, so every tool of a kept server is a `can_use_tool`
  request. The worktree policy answers only file and shell tools and returns "tool X is not
  covered by worktree policy", so the request waits for the supervisor (or the human).
- `missing` (names `[workers] mcp` lists that the config does not have) only became a `note`
  event, never part of the spawn reply.

Changed: claude now also reads `.mcp.json` from the cwd and every ancestor (user scope, then
those files with the nearest winning, then local scope). The spawn reply's `note` says, for each
requested name not given to the worker, why (connector, plugin, or not in any scope), and, when
servers were kept, that their calls arrive as `mcp__<server>__...` approval requests. New
`[workers] mcp_allow = true` (default false) adds `--allowedTools mcp__<server>` for each kept
claude server, so their tools run without asking; `[policy] allow_tools` still allows single
tools. A name that is only a claude.ai connector (here `Atlassian`; `bitbucket` is in no config
on this machine) has to be added as a local server (`claude mcp add`) before a worker can have it.

Not verified against a real claude: that `-p` takes `.mcp.json` servers through `--mcp-config`
without a trust prompt, and that `--allowedTools mcp__<server>` allows a whole server under
`--permission-prompt-tool stdio`. That the approval wait is what made the servers look unusable
is a hypothesis; it was not reproduced.

### 16.16 Permission modes per worker, agy tiers and worker identity (2026-12-01)

**Permission modes.** `fleetos_spawn` takes `permissions`: `ask`, `worktree`, `auto` or `bypass`.
Absent, it is config `[policy] default` (for example `default = "auto"`), and when that is unset,
`ask`, as before. `hold` (default true) goes with it. Mode and hold are stored on the worker
row, so they survive a daemon restart, a `fresh` successor and a handover, and `fleetos_status`
shows both.

- `ask`: every request goes to the approver.
- `worktree`: the policy of section 9.7: edits in the worker's directory and safe shell commands
  are allowed, the rest asks.
- `auto`: the daemon allows every request at once (`approval_auto`, rule `auto`), but for what
  hold keeps for the supervisor (below).
- `bypass`: the CLI is launched with its own skip flag, so nothing reaches fleetosd: claude
  `--dangerously-skip-permissions`, `agy acp --dangerously-skip-permissions`, codex
  `approvalPolicy: "never"` with `sandbox: "danger-full-access"`, opencode without its `ask`
  permission config (section 16.18); pi never asks. The
  worker runs unattended and its tool calls are not audited. It is never a default and never
  comes from config; the spawn reply says so in a `note`.

Resolution for one request, in one place (`effective_mode` in `control.rs`): the effective mode
is the task's `policy` if set, else the worker's; `hold` is the task's if given, else the
worker's. Under `auto` with hold true, a request that `policy::held` holds (section 16.13), or
that writes under the real `~/.fleetos` by an edit or a shell path (a redirect target is not in
the text hold rules read), still goes to the supervisor; with hold false `auto` allows
everything. Hold rules win over `allow_tools` here as under `worktree`, which always applies
its hold rules whatever `hold` says. `allow_read` and `allow_write` apply when the effective mode is
`worktree`. `fleetos spawn` has `--permissions`, `--bypass` (the same as `--permissions bypass`),
`--no-hold` and `--allow-default-model`; `fleetos dispatch` has `--policy` and `--no-hold`.

**agy tiers and the refusal.** agy now has built-in tiers: fast `gemini-4-hydrogen-low`,
standard `gemini-4-carbon-medium`, deep `gemini-4-neon-high`. The names come from `agy models`:
Neon is the costliest by the user's notes and Hydrogen reads as the light line; the pricing is
unverified. A spawn whose tier resolves to no model for its kind is refused with an error,
unless it passes `allow_default_model: true` or config has `[tiers] allow_default_model = true`.
An explicit `model` always works.

**Worker identity.** Each worker process gets `FLEETOS_PROVIDER` (Anthropic for claude, OpenAI for
codex, Google for agy; for opencode and pi taken from the model prefix; `unknown` when there is
none) and `FLEETOS_MODEL` (the resolved model, or `default`). `fleetos remark` prints
`remark: (<provider> - <model>)` from them, reads no daemon, and exits non-zero with a message on
stderr when they are not set, that is, outside a worker.

**A model agy does not offer (2026-12-01).** agy answers `session/set_model` with `{}` even for a
model id it does not have, and keeps running its default (`gemini-4-neon-high`, its costliest). A
live check showed it with a tier mapped to `gemini-3.8-flash-low`, an id `agy models` no longer
lists. `session/new` and `session/load` list `models.availableModels`; when the model asked for is
not among them, the worker reports the model it really runs and a `note` event names the model,
what agy offers and what runs.

### 16.17 Exited workers: hidden in `fleetos top`, forgotten by `prune` (2026-12-01)

Exited workers flooded the tree, the graph and the timeline, and nothing cleared them.

- **Hidden by default.** The three views and focus leave out exited workers, and a supervisor
  with nothing left to show. One that has a live worker under it stays, so that one keeps its
  place. `e` shows and hides them, and the footer says how many are hidden. Header totals
  still count every worker's tokens.
- **Killed ones are gone.** `kill` (a `fresh` dispatch uses it too) marks its worker and all
  under it `killed` in `status`, and `fleetos top` never shows them, `e` or not. A handover's
  `kill_old` is not a `kill`: that worker is an ordinary exited one, hidden until `e`.
- **`prune`** (`fleetos prune [--older-than <dur>]`, `fleetos_prune`) forgets the exited workers
  below the caller, by the rule of `kill` (the human: all): the slot, the stored row, their
  finished tasks, and the events of those and of the worker. `--older-than` counts from the
  recorded exit. An earlier worker of the same name keeps its own. Left for later: one with a
  live worker still under it, and one whose task is being handed over. Mail and worktrees are
  not touched.
- **Totals stay.** `stats` reads only `metrics`, which `prune` does not touch. The token
  budget summed the `tasks` table, so deleting tasks would have given a subtree its budget
  back: what a pruned task used moves to `pruned_usage` (root, end time, tokens), which the
  budget adds in.
- A worker killed before a daemon restart has no row and no slot left, so its tasks and
  events stay in the store. No view lists it as a worker.

### 16.18 What a 4-worker live run found (2026-12-01)

A live run of 4 fast-tier workers (claude, codex, agy, opencode) under `[policy] default = "auto"`
with `hold = ["cmd:git push *"]` and no approver met the goal of section 16.16: no time waiting on
an approval except for held requests. It also found three gaps, fixed here.

- **opencode ran past the hold rules.** opencode runs every tool unasked unless its config says
  `ask`, so no request reached the policy and its `git push` went through. The driver now gives
  opencode `permission: {bash: "ask", edit: "ask"}` in `OPENCODE_CONFIG_CONTENT` unless the
  worker bypasses (checked with opencode 2.4.3: both kinds of call then arrive as
  `session/request_permission`). pi still never asks: a pi worker spawned in any mode but
  `bypass` gets a spawn note saying the policy and its hold rules cannot stop it.
- **A held command took the rest of its call with it.** claude ran `git add && git commit &&
  git push` as one call; the push was held and denied, so the commit never ran. A denial of a
  request a hold rule held now carries a note naming the rule and saying the other commands of
  that call may run on their own. claude passes it to the model with the denial. A codex decline
  or an ACP rejection carries no message, and a live codex ended its turn 4 s after the decline
  without retrying the rest (a `turn/steer` with the note came too late to matter), so for them
  the go-on prompt below carries the note.
- **agy and opencode stopped without a report after a denial.** agy ends the turn 3 ms after a
  rejected permission with no text at all (its usage shows tokens it never streamed), and opencode
  cancels the whole turn. The task then ended with no report and no `result_json`. Once per task,
  the ACP driver now answers such an end (no text, or a cancel FleetOS did not ask for, after a
  denial) with a prompt that says what was denied and asks the worker to go on without it and
  report; the usage of both turns is summed. The codex driver does the same when a turn with a
  denial completes.

### 16.19 Terminal workers you can join, and a top that says who needs you (2026-12-06)

Headless workers (`claude -p`, `codex app-server`, ACP, pi RPC) can be steered but not joined:
nobody can look at the agent's own screen, type to it, or answer its own dialog. Orca's workers
are real terminals, but only inside Orca's app. A terminal worker is the agent's real TUI in a
PTY that fleetosd holds, joinable from any terminal.

- `[workers] terminal = ["claude"]` starts claude workers so (`fleetos_workers::terminal`),
  default off. fleetosd types each prompt in as a bracketed paste and learns what happens from
  Claude Code's hooks, given with `--settings`, each running `fleetos terminal-hook <event>`
  (the daemon method `terminal_hook`): `SessionStart` (session, transcript), `PreToolUse` (tool
  events), `PermissionRequest` (an approval through the same policy as headless, answered by the
  hook's output; a held one prints nothing until answered, so Claude's own dialog waits for a
  person too), `PostToolUse` (a request still open was answered in the dialog:
  `ApprovalSettled`, recorded as `approval_answered` by `terminal`) and `Stop` (the turn ends).
  The transcript gives what the agent said, its tokens and its context size; it has no cost.
- fleetosd answers OSC 7501 (the Program Status Protocol) as the agent's terminal, so Claude
  Code reports `idle`, `working`, `blocked` and `done`. `idle` means ready for a prompt, and
  `idle` during a turn means the turn was interrupted, which no hook reports: that is how a
  cancel (Esc) ends a task. A steer is Esc, then the new instruction once the turn has stopped,
  as one task, because text typed during a turn waits for the turn to end.
- The worker starts in `--permission-mode default` (in auto mode `PermissionRequest` never
  fires). The trust dialog of a new folder, which no hook sees, is the one thing read off the
  screen: "trust" is chosen, one key per redraw.
- `fleetos attach <worker>` (and `enter` in top) joins the PTY over the daemon socket: an
  `attach` request, then the agent's bytes one way and `[kind][len u16][data]` frames (keys, a
  new size) the other; from fleetosd frames too, `[kind][len u32][data]`, the agent's bytes or
  its screen's size. The PTY takes the size of the viewer that last attached, typed or
  resized (tmux's `window-size latest`): with the smallest viewer's size, a bigger pane
  showed the agent with empty space. The client plays the bytes into a vt100 screen of its own
  and sends its terminal only the changes, so it can keep the last row for a status line
  (`▣ worker · Ctrl-] detach`, added after a person could not find how to leave) and show a
  screen bigger than its terminal cut around the cursor. Ctrl-] is also read in its kitty
  keyboard and modifyOtherKeys encodings, and leaving resets those modes. `fleetos screen
  <worker>` prints the screen as text.
- A spawn from Rex or tmux opens a pane beside the caller running `fleetos attach`
  (`fleetos_daemon::pane`; `--no-pane`, MCP `pane: false`), the first to the right, the next
  under the last. fleetosd still holds the PTY: a pane is a view that may close, which is why
  the agent does not run in the pane itself (a closed pane would end it, and fleetosd would
  need each terminal's own API to type and read; Warp and iTerm have none, a VPS has no pane).
  Orca does the same with its own app as the view.
- agy (1.5.25) is a terminal worker too, driven by OSC 7501 alone: `idle` ready, `blocked`
  `kind=permission` its own dialog (`msg` `Approve Bash: <command>`), answered with keys, the
  first option to allow and the last to deny; a denial stops its turn, so the note is typed as
  the next message. `done` ends the turn with the reply in `msg`. It starts with
  `--settings {"agentMode":""}` (Default mode; its default, Auto, asks for almost nothing).
  Its hooks come only from hooks.json, so install.sh adds `SessionStart` and `PreToolUse`
  running `fleetos terminal-hook`, which acts only when `FLEETOS_TERMINAL` is set.
- Not yet: codex, opencode and pi as terminal workers (agentos: section 16.53), attaching across the mesh, agy's token
  counts, and background commands (a terminal worker's turn ends without waiting for them).
- A spawn may name the worker for its job: `--name "add receipt function"` (MCP `name`) gives
  `claude.add-receipt-function`, at most 4 words of letters and digits, `-2` and on when the
  name is held. The name is the worker's address (approve, attach, mail), so it is set once:
  a later task keeps it. Without one it is `<kind>.<project>.w<n>` as before.
- `fleetos events` showed approvals and task ends only, so a running worker looked silent:
  it now shows each task given, tool call, first line of what the agent said, steer and
  stall as well.

`fleetos top` was rebuilt at the same time. The graph and cards looked good but did not answer
the three questions a supervisor has: is it working, is it stuck, does it need me. Busy hid
stalled workers, and workers on paired hosts never showed. Now each row is one worker in the
supervision tree with `working` (and its last tool call and age), `needs you` (and what it
wants), `stalled`, `checking`, or how its task ended (`done` with the check that passed). It
redraws when the `events` long poll answers instead of polling every second.

### 16.20 Schedules that say what, how, when and why (2026-12-07)

Recurring work had no home: a cron job outside FleetOS runs blind, with no record of what it
started, and a schedule an agent sets up could spend tokens every night with nobody having
seen it. A schedule is open about four things, shown by `fleetos schedule list`, the MCP tool
and `fleetos top`:

- **What**: the kind, the model the tier maps to today, the directory and the prompt.
- **How**: each run spawns a new worker named after the schedule (`claude.<name>`), dispatches
  the prompt with the check, and kills the worker when the task ends. A new worker per run
  keeps the context, and so the cost, flat; the same worker every run would grow both.
  Approvals of a run go to the human, as for any worker the human spawned.
- **When**: the cron expression, the same in words ("at 02:00 on Mon-Fri"), the daemon's UTC
  offset, and the next three due times.
- **Why**: required at `add`, kept with the schedule, and put on every run's `scheduled`
  event, so any task traces back to the schedule and its reason.

Who: the human adds schedules that are `on` at once. An agent's (`fleetos_schedule`, or the
CLI in a worker's shell) starts `proposed` and never runs until the human approves it (`a` in
top or `fleetos schedule approve`); `d` in top rejects it. Only the human turns schedules on,
off, removes them or starts a run by hand; an agent may remove its own proposal.

Every due time is recorded in `schedule_runs`: `running` then the task's end (`done`,
`failed`, `cancelled`), `skipped` when the last run was still going, `error` with why when it
could not start, `killed` when a person killed its worker, `lost` when the daemon ended under
it. When the daemon was down (stopped, or the machine slept) the latest missed due time runs
once, late, saying by how much, and each earlier one is recorded as `missed` with that reason:
the history never shows a run that did not happen. Turning a schedule on, or approving it,
starts counting from then, so time spent off is not missed.

The loop sleeps until the next due time, waking at once when a schedule changes, but at most
60 s at a time: tokio's timer runs on the monotonic clock, which stops while the machine
sleeps, so one long sleep would wake hours late after a night with the lid closed. macOS
reports waking through IOKit only, which the crate cannot call without unsafe code. Each look
is a comparison of times; the store is read only when something is due.

Times use the UTC offset fleetosd read when it started (as the token budget's day does), so
a change to or from daylight saving needs a daemon restart to move due times with it.

### 16.21 One console for all of FleetOS (2026-12-07)

`fleetos top` answered "who needs me" but most control still meant typing commands beside it:
spawn, dispatch, steer, kill, schedules, a denial with a note, hosts, stats. It is now the
console for all of them, chosen over a web page first because it works in any terminal and over
ssh on the VPS; a page served by fleetosd can come later on the same daemon calls.

- Six tabs (Workers, Schedules, Approvals, Events, Hosts, Stats), each drawn by a pure function
  in `top/console.rs` so tests read frames without a terminal.
- Forms for spawn, dispatch, steer, deny with a note and a new schedule: each field typed or
  picked, required fields checked before sending, the daemon's own error shown in the form.
  A form makes exactly the call the CLI makes, as `human`.
- Killing a worker and removing a running schedule take the key twice; a proposed schedule is
  rejected with one `d`, since it never ran.
- The Events tab keeps the last 500 events from the same long poll that redraws the tree, so it
  costs no further requests. Hosts and Stats are read when their tab opens and on `r`.
- Keys are read as text, not single bytes, so a form takes any character; `K` (not `k`) kills
  because `j`/`k` still move the selection.
- It is named `fleetos console`, since it is no longer only a view; `fleetos top` stays as an
  alias so the old name still opens it.

### 16.22 The console in a browser (2026-12-07)

`fleetos console --web` serves the console to a browser. It runs in the CLI, not in fleetosd:
nothing listens unless someone started it, and the daemon keeps its one unix socket.

- Bound to 127.0.0.1 only. A random 32-byte token per start, in the URL's fragment, must come
  with every call (a header, or the query for the event stream and the terminal, which cannot
  set headers), compared in constant time. The `Host` header must name 127.0.0.1 or localhost
  on the server's port, which stops DNS rebinding; the terminal's websocket also checks
  `Origin`. A content security policy allows only the server's own scripts and connections.
  Styles may be inline because xterm.js writes its own.
- `/api/call` takes only approve, cancel, kill and schedule, always as `human`. Spawn, dispatch
  and steer go through `/api/form`, which fills and checks the same `console::Form` the terminal
  uses, so both send the same calls.
- The server reads the event feed and pushes each batch to the page over server-sent events; the
  page reads the fleet again on each one, with at most one read in flight. Ages tick in the page.
- Rows, header, schedule text and event lines come from the same functions the terminal console
  draws with (`view::rows`, `console::worker_rows`, `schedule::render`, `events::line_pieces`),
  so the two cannot disagree.
- A worker's terminal opens in xterm.js (vendored, MIT) over a websocket that carries the attach
  frames unchanged; the screen follows the last viewer that typed or resized, as with
  `fleetos attach`.
- The page follows the MemoryOS and PlanOS layout (rail, stat cards, lists, drawer, light and
  dark) with its own colors: a harbor blue accent on cool slate grays. Amber still means it
  waits on you, red that something failed.

### 16.23 Config a running daemon follows, and rules that fail closed (2026-12-09)

Found by an agent running 9 workers on tickets (feedback of 2026-12-08).

- **`[limits]` and `[policy]` are read again** on each spawn, approval request, wake and limits
  read, whenever config.toml's modification time or size changed (`server/live.rs`). A raised
  `max_workers_per_supervisor` applies to the next spawn without a restart that would end the
  live workers. `max_concurrent_wakes` is the one limit read only at start. A file that no longer
  parses keeps the last good settings, with a warning.
- **A hold rule that does not compile holds every request** instead of stopping the daemon. A
  daemon that would not start left agents with only "connection refused", which is worse than a
  supervisor asked too often. The warning goes to the log and to `config_warnings` in the limits
  read. The regex error says how to write the rule as `cmd:` or `mcp:`, since `*merge_pull_request*`
  (an MCP tool) and `git push * main` (a command) were meant as globs. A bare regex with ` *` in
  it compiles but repeats the space; it gets a warning that names the `cmd:` form.
- **Why a daemon would not start reaches the caller.** `ensure_running` loads config.toml first
  and returns its parse error, and when the daemon still does not answer, the lines it wrote to
  the log while starting.
- `[policy] allow_tools` takes globs (`mcp__memoryos__*`), so a brief that has every worker read
  a MemoryOS page does not raise one approval per worker.
- A worker's name counts words split by spaces only: `CPL-2579 drop ngmis-admin` is 3 words and
  names `claude.cpl-2579-drop-ngmis-admin`.
- The limit refusals name the config key to raise.

### 16.24 A caller is known by its process (2026-12-09)

The `fleetos` CLI named its caller from `FLEETOS_WORKER`, so any process could act as any
endpoint: `env -u FLEETOS_WORKER fleetos approve ...` in a worker's shell acted as `human`, and
the variable set to an agent's name spawned workers under that agent (feedback of 2026-12-08).

fleetosd now reads the peer's pid from the socket (`SO_PEERCRED` on Linux, `LOCAL_PEEREPID` on
macOS) and walks its ancestry once per connection, for a request that carries `as` or is
`register`, `attach`, `pair` or `unpair` (`server/identity.rs`):

- Under a worker's process, or in its process group, the caller is that worker, whatever it
  claims. So is a process fleetosd runs for a worker: a task's check, and `git worktree add`
  with its hooks for a worker's spawn.
- Else, under an agent session whose `fleetos mcp` registered (its parent is the agent), the
  caller is that session. It may claim another endpoint registered under the same agent, never
  `human`. A plain `fleetos spawn` in an agent's shell so puts the worker under the agent, which
  is what the agent in the feedback wanted.
- Else (a terminal, a script, `[notify]`) the claim stands: that is the person.

The walk stops at fleetosd, whose own parents (the session that started it) say nothing of its
children. A refused claim is `not_this_caller`. A worker also cannot register another name or
pair hosts, and a worker or agent session cannot join a terminal it is not above. `register` keeps the sent ancestry only when it
starts with the peer's pid.

`fleetos spawn --supervisor <name>` (human only, local) puts a new worker under a worker or a
live agent session, so a CLI spawn can join an agent's tree.

Limits: everything runs as one user, so this stops acting as someone else by accident or by an
environment variable. It is no sandbox: a process that leaves its tree on purpose (`setsid` and
a double fork) is seen as the person. An agent session may still register an endpoint under a
worker's name; it is attended, and the guarantee is for workers.

### 16.25 Moving a running worker to another supervisor (2026-12-09)

An agent spawned 3 of 9 workers from the CLI as `human`, and could not bring them under itself
without killing them mid-task (feedback of 2026-12-08). `handover` moves a task, not a worker.

`fleetos adopt <worker> --to <supervisor>` (RPC `adopt`) moves a running worker, with every
worker below it, under a local worker, a live agent session, or `human`:

- Only the human may (identity of section 16.24), and only on this machine.
- Refused when the target is the worker or below it (`adopt_cycle`), would put the deepest
  worker of the moved tree over `max_depth`, or already has `max_workers_per_supervisor` live
  workers. The machine total does not change.
- In one step under the workers lock: each moved worker's lineage, depth and root, and the
  supervisor of the adopted one. The stored rows follow, the adopted worker's unfinished tasks
  get the new supervisor and root, and those of the workers below it the new root.
- The process, its session, its pane and the running task are untouched. The `adopted` event
  mails the new supervisor ("now supervised by you"), and each open approval is raised again as
  `approval_needed`, so it reaches the new supervisor's `fleetos_wait`.
- Live peers that FleetOS did not start cannot be adopted: FleetOS holds no process or PTY for
  them. Start interactive work as a terminal worker instead (section 16.19).

### 16.26 Requests only the human answers (2026-12-09)

An interactive agent told to ask its user before `cargo install` refused two approvals its
coordinator relayed ("the user says yes"): a message from an agent quoting the user is not the
user (feedback of 2026-12-08). It was right, and FleetOS had no channel it could trust.

- `fleetos_request_approval` (MCP; RPC `request_approval`) takes `question` and `detail` from a
  live endpoint or worker and returns a `request_id` and a `thread` (`server/human_ask.rs`).
- The request is listed by `approvals` beside the workers' requests (`tool`
  `request_approval`), so `fleetos approvals` and both consoles show it, and the `[notify]`
  command runs for it.
- `approve` answers it only for `human`. Since section 16.24 that is only the person's own
  terminal or a console started there: a worker, or a process in an agent session, is refused.
- The answer is a `tell` on the request's thread from `human`, with data
  `{ "mail": "human_answer", "request_id", "allow" }` and the note. Events
  `approval_requested` and `approval_answered` record both ends under the asker's name.
- Open requests are kept in memory: a daemon restart drops them, and the agent asks again.

### 16.27 The rest of the feedback of 2026-12-08 (2026-12-09)

Four gaps the same report named, after sections 16.23 to 16.26.

- **An interactive worker without the config.** An agent asked for "a real interactive
  Claude" on a machine whose `[workers] terminal` was empty, so it opened `claude "<brief>"` in
  a tab: a peer it could not supervise. `spawn` takes `interactive` (`true` the real TUI,
  `false` headless, absent the config), for the kinds whose definition has `terminal`. It is kept on the worker row
  (`workers.terminal`), so a resume after a restart and `fresh` run it the same way.
- **`fleetos config check [file]`** parses config.toml and compiles the hold rules, as fleetosd
  would (`fleetos_daemon::check_config`). It prints `ok: <path>`, or the error or warnings and
  exits non-zero: a warning is a rule that holds everything.
- **`fleetos restart`** restarts fleetosd so it reads every section again, the way
  `fleetos update` does but without installing. With a worker busy, awaiting approval or
  checking it refuses; `--when-idle` waits for the first moment none is, and `--force`
  restarts at once. The wait reads the events long poll, which wakes on any worker's change,
  and checks `status` again each time: no timer.
- **Peers in the console.** A live endpoint that is no worker, not `human`, and supervises no
  worker shows in a `peers` group under the tree, in the TUI and the web console, with its
  kind, model, cwd and last seen. It is not counted as a worker and has no actions: FleetOS did
  not start it, so it cannot be steered, killed or adopted (section 16.25). An agent reaches it
  with `fleetos_ask`.

### 16.28 Schedules said in words (2026-12-09)

Cron was the only way to say when, and the console's form asked for `0 2 * * 1-5`. The person
wants "weekdays", "Monday only", "every weekend".

- `cron::to_cron` turns plain words into five cron fields: day words (`every day`/`daily`,
  `weekdays`, `weekends`, day names in full, plural or 3 letters, `1st of the month`) and a
  time (`09:00`, `9am`, `6:30 pm`, `midnight`, `noon`), or `every hour` and `every N minutes`.
  Filler (`every`, `on`, `at`, `only`, `and`, `of`, `the`) is skipped. A day with no time,
  or a time with no day, is refused with examples. Text that is five fields starting with a
  minute, or an `@` name, is cron as before.
- `schedule add` stores the cron the words stand for (`weekdays 09:00` is `0 9 * * 1-5`), so
  `describe` and the next due times are unchanged, and `Cron::parse` takes words too.
- The console form (TUI and web) has Repeat (every day, weekdays, weekends, a day's name,
  1st of the month, every hour, custom cron), At, and a Custom cron field used only with
  custom cron. The CLI `--cron` and MCP `cron` take the same words.

### 16.29 What a schedule's run did (2026-12-09)

A run said only when it was due and how it ended. What the worker did, its report and the
check were in its task, which a person could reach only by copying its id into
`fleetos result`.

- `schedule list` gives each run with a task the task's `result`, `task_state`, `check`
  (`passed`, `code`), `tools` (tool calls), `tokens`, and `took_s` once it ended.
- `fleetos schedules` and the console's Schedules tab print under each run the first 3 lines of
  its result, then the check, time, tool calls, tokens, and `fleetos result <task>` and
  `fleetos watch <task>`. The console reads the last 10 runs.
- In the web console a run opens to its whole report, the check's output, and every event of
  its task drawn as the Events tab draws them (`GET /api/task?id=`: `result` and `watch`).

### 16.30 Schedules that fire and never wait (2026-12-09)

A walkthrough as a new user found that schedules could not be trusted, for two reasons that
the code confirms. A daemon started by `fleetos mcp` exits `idle_exit_s` (600 s) after the
last session, and `is_idle` never counted schedules: on the Mac two of four timed runs of one
schedule started 85 and 729 minutes late. And a run asked its approvals of the human like any
task, so with `ask` (the default) it stopped at its first tool call, and while it waited every
later due time was recorded `skipped`.

- **The daemon stays up while a schedule is on.** The loop records whether any schedule is
  `on` each time it reads them (on every change and at least once a minute) and wakes the idle
  timer when that changes; `is_idle` is false while one is. `fleetos schedule add` starts the
  daemon when none answers.
- **A run never waits.** When a request reaches the approver (the policy did not allow it) and
  its worker is doing a scheduled run, fleetosd denies it at once: "Unattended scheduled run:
  nobody can approve <tool> <detail>. Do without it, or end your turn and say what you
  needed." The task records `approval_blocked`, the run lists it under `blocked`, and the human
  is told once per run. A run's worker is known as one before its task is dispatched, and is
  started headless, since its own TUI could wait on a dialog nobody sees.
- **Permissions of a run** are the schedule's own, else `[policy] default`, else `worktree`; a
  default of `ask` is no default for a run, since every request would be denied. The console
  form offers worktree first and says what each means.
- **Command schedules.** `run` is a shell command a run runs in `cwd` instead of an agent, up
  to an hour. Its summary (the `fleetos run` summary, now `fleetos_daemon::summary`) is kept in
  `schedule_runs.output` and the whole output in `$FLEETOS_HOME/runs/<schedule>-<id>.log`. It
  spends no tokens. With `on_fail`, an agent (`kind`) gets that prompt and the summary only when
  the command fails, and the run goes on as an agent run that ends `failed` (the command failed)
  with the agent's report, and tells the human. `prompt` and `run` are one or the other.
- **The human is told** of a run that ends other than done, is blocked, or was missed: the
  `[notify]` command with `{"kind": "schedule_run", ...}`, or without one a macOS
  notification. Nothing is said for a run that passed.
- A run still waiting on an approval (from before this) shows as "waiting on you", not
  "running".

### 16.31 The work of a task, in both consoles (2026-12-09)

The consoles listed workers and schedules but not the work: a worker's row said "done · check
passed", its report was reachable only through `fleetos result <uuid>`, the Events tab was a raw
log, and only a schedule's run (16.29) opened to more. 兴来大人: "I see it but I don't see it".

- **One work view of a task** (`crates/cli/src/work.rs`), read from `result` and every page of
  `watch`: a headline (worker, model, state and time, check, tokens), TASK (the prompt, from
  its `dispatched` event), DOING while it runs (its latest step, or "waiting on you: <call>"),
  RESULT in full, CHECK output when it failed, FILES it wrote or edited, and STEPS: one line per
  tool call in a plain verb (`ran`, `wrote`, `edited`, `read`, `searched`, `web`, `agent`,
  `used`) with who let it through ("you allowed", "denied: nobody to answer"), plus what it
  said, steers, stalls, the check and the end. `ready`, `started` and the like are left out.
- **Terminal console:** `enter` on a worker opens the work of the task it runs, else its latest;
  on Schedules, of the last run. Full screen, up and down scroll, Esc goes back. It reads the
  task again on each change the events feed brings, so it follows the task as it goes.
  Attaching to a terminal worker moves to `A`.
- **Web console:** a worker's panel and a schedule's run draw the same view from
  `GET /api/task?id=`, which now answers with the work. Each worker row carries `work_task`.
  The stream says which tasks its events are of, and an open view reads its task again.
- Both consoles' event feeds leave out events with no badge of their own.

### 16.32 A worker with every MCP server, and a web console that holds still (2026-12-10)

`daily-standup` on 兴来大人's other laptop answered "the tools it needs are not available" on
every run, at 160k to 300k tokens each, and the run still read `done`. Its skill needs
`amartha-workbench` and the claude.ai Slack connector. A claude worker starts with
`--strict-mcp-config` (9.9), so it had only `[workers] mcp` (`memoryos`, `gateos`). A claude.ai
connector can never be named there: a test on 2026-12-10 showed `claude -p` loads claude.ai's
servers only without `--strict-mcp-config`.

- **`mcp: "all"`** on spawn (`fleetos spawn --mcp all`) and on a schedule (`schedule add --mcp
  all`, `fleetos schedule mcp <name> all|config`, human only): the worker starts without
  `--strict-mcp-config`, so it has every server the user's own session has, plugins' and
  claude.ai's included. Other kinds start all of theirs already, so nothing is left out. Kept on
  the worker row (`mcp_all`), so a restart or `fresh` keeps it.
- With `[workers] mcp_allow`, every tool of each server it knows of is allowed
  (`--allowedTools mcp__<server>`, connectors as `mcp__claude_ai_<Name>`), so an unattended run
  (16.30) is not denied them. The default stays `config`: every server costs each spawn its start
  and each turn its tool definitions.
- `result` gives the worker's `cwd`, from the store when the worker has ended, so the work view
  (16.31) shows paths from there.

The web console redrew its whole page and drawer on every event, so a selection was wiped, the
drawer jumped back to its top, and a press could land on a node that was gone. Rows were
`<button>`s, whose text cannot be selected. Now:

- A redraw builds the new view and patches the page to it: a node that did not change stays,
  with its selection, scroll and focus. No redraw lands while the mouse is down; it follows on
  release.
- Rows are plain elements with `role=button`, opened by a click or Enter. A click that ends a
  text selection selects; it opens nothing. Ages tick by changing their text only when it
  changes.
- Reads of one task's work never overlap: events during a read make one more read after it.

### 16.33 Done means it worked, and the first five minutes (2026-12-10)

A run whose agent wrote "the daily update didn't run, none of the tools it needs are available"
was recorded `done`: a task's outcome was its CLI's, and a CLI ends a turn as a success whatever
the turn achieved.

- **NOT DONE.** Every task's prompt now ends: "If you could not do what was asked, end your final
  message with one line: `NOT DONE: <why, in one sentence>`" (for a task that expects JSON, in
  place of the JSON). A turn that ends so is `failed`, its check does not run, and a scheduled
  run tells the human (16.30). The line is read from the last three non-empty lines, with
  markdown marks around it allowed. The stored prompt stays as given; only what the worker
  reads has the line.

The rest is PR 3 of the 2026-12-09 plan (16.30), from the new-user walkthrough:

- **`fleetos` alone** opens the console in a terminal, and prints the help elsewhere. Both
  consoles start fleetosd if it is not running, as `schedule add` does; `console --once` still
  never starts it.
- **Help** lists the everyday commands first (console, spawn, dispatch, status, tasks, result,
  watch, approvals, approve, cancel, kill, attach, schedule, schedules, events, stats, update).
  Those for agents and setup are left out of the list and named under it; all still run.
- **`spawn --task "..." [--check ...]`** spawns and dispatches in one step. Its answer carries the
  dispatch's as `dispatched`. `spawn` starts fleetosd if it is not running, as `hosts` does, so a
  first spawn on a machine works.
- **Words, then JSON.** In a terminal, `spawn`, `dispatch` and `tasks` answer in words with the
  next command (`fleetos watch <task>`, `fleetos result <task>`); `--json`, or a stdout that is
  no terminal, prints the JSON as before, so scripts, tests and agents read the same.
- **Allow for this task.** `fleetos approve <id> --allow --for-task`, `A` on the console's
  Approvals tab and "Allow for this task" in the web console allow the call and the rest of the
  task's calls of the same tool, without asking. Kept on the worker in memory, never stored,
  and cleared when a task starts or ends.

### 16.34 Code mode: a supervisor's plan as one script (built 2026-12-13)

A supervisor drives workers one tool call at a time: three workers on three jobs is three
`fleetos_spawn`, three `fleetos_dispatch`, `fleetos_wait` until each ends and three
`fleetos_result`, about ten calls, and every report lands whole in the supervisor's context
whether it needs it or not. Orchestration is already a small program (fan out, wait, branch,
retry), and code mode (GateOS ADR-0010, Claude Code's Workflow tool) lets an agent write it as
one: the agent sends a script, fleetosd runs it, and only what the script returns comes back.

```
Today (about 10 tool calls)          Code mode (1 tool call)
---------------------------          -----------------------
fleetos_spawn  claude "api"          fleetos_run(`
fleetos_spawn  claude "ui"             const jobs = ["api", "ui", "tests"];
fleetos_spawn  claude "tests"          const ws = await Promise.all(jobs.map(j =>
fleetos_dispatch api  "..."              fleetos.spawn({ kind: "claude", name: j })));
fleetos_dispatch ui   "..."            const done = await Promise.all(ws.map((w, i) =>
fleetos_dispatch tests "..."             fleetos.dispatch({ worker: w.name, prompt: prompts[i] })
fleetos_wait ...  (repeat)                 .then(t => fleetos.done(t))));
fleetos_result api   (whole report)    const failed = done.filter(r => r.state !== "done");
fleetos_result ui    (whole report)    return { failed: failed.map(r => r.worker),
fleetos_result tests (whole report)             summary: done.map(r => r.result.slice(0, 200)) };
                                     `)
```

**`fleetos_run`** (MCP) takes `code` (at most 64 KiB) and `wait_s?` (max 50, as `fleetos_ask`).
It answers at once with a run id and `state`; with `wait_s`, the script's return value too when
it ends within that time. A run that ends later sends its end as mail from `fleetos.script` on
thread = run id (`{"mail": "script_ended", "run", "state"}`), the way a task's end does (9.6), so
`fleetos_wait` reads it with no polling. A person runs one with `fleetos run-script <file|->`
(`--detach`, `--json`), which prints each step as it happens, and lists runs with `fleetos
scripts [run]`. `fleetos cancel <run>` ends a run, as its caller or `human`.

- **Where it runs.** Inside fleetosd, in embedded QuickJS (`rquickjs` 0.15 with `futures`), in
  `daemon/src/server/script.rs`. The runtime is not `Send`, so each run has its own OS thread
  with a current-thread tokio runtime; a `fleetos` call goes to the daemon's runtime over a
  channel and its answer resolves the script's promise. A run outlives the MCP call that started
  it. A spike confirmed that three parallel waits of 3 s, 1 s and 2 s take 3 s together, and that
  hours of awaiting cost no CPU.
- **The `fleetos` object** has one async function per tool, the names without the prefix:
  `peers`, `send`, `ask`, `reply`, `progress`, `wait`, `inbox`, `spawn`, `dispatch`, `status`,
  `result`, `watch`, `steer`, `cancel`, `handover`, `kill`, `stats`, each taking the tool's
  arguments as one object. The tool-to-request translation is one function,
  `daemon/src/tools.rs` `request_of`, used by both the MCP server and scripts, so the two cannot
  drift. `fleetos.done(task)` (a task id, or what `fleetos.dispatch` returned) resolves when the
  task ends, with what `fleetos_result` gives; it is woken by the daemon's own events, not by
  polling. `console.log` (and `error`, `warn`, `info`) lines are kept as steps.
- **The tool description is short**, not TypeScript declarations: the tool list has a context
  budget (`crates/cli/tests/bench.rs`), and the names and arguments are those of the tools the
  agent already sees. The budget was raised to 3200 description characters and 9800 bytes for
  the 23rd tool (main: 2992 and 9388; with `fleetos_run` and `fleetos_schedule`'s `script`: 3171
  and 9779).
- **Who it acts as.** The caller, as 16.24 names it: the agent session or worker that called
  `fleetos_run`, or `human` from a terminal. Every call is a request with `as` set to the
  caller, through the same checks as a tool call: limits (section 10), hold rules and who may
  control whom. Workers a script spawns are the caller's workers, and outlive the run.
- **Approvals stay with the caller.** `approve` is not in the `fleetos` object. A worker's
  request reaches the caller as mail as it does today, and the caller answers it with
  `fleetos_approve` while the script waits.
- **Limits**, in `[limits]`: CPU time per run (`script_cpu_ms`, 10 000), `fleetos` calls per run
  (`script_calls`, 200), wall time (`script_wall_s`, 4 h), live runs per caller (`script_runs`,
  3), heap 64 MiB, stack 1 MiB and return value 100 KiB. The interrupt handler reads the run
  thread's own CPU clock, so time spent awaiting a worker does not count. A breach ends the run
  `failed`, naming the limit; workers it spawned keep running. At most 500 log steps are kept.
- **Errors keep the script's line numbers**: the prelude is evaluated on its own and the
  wrapper opens on the script's first line, so `eval_script:2` is the script's line 2.
- **Seen in the consoles.** A run sends `script_started`, `script_step` and `script_ended`
  events, so both consoles follow it live; `fleetos events` shows the start and the end. Tab 7,
  Scripts, in `fleetos console` and the web console lists runs with when, state, caller, calls
  and first line; a run opens to its code, every step (each `fleetos` call with its answer, log
  lines), the error or return value, and cancels with a confirm.
- **A daemon restart** ends a running script `interrupted` and tells its caller; the workers it
  spawned are restored as any worker is. A script is not resumed halfway, as its JavaScript
  state is not saved. A run's end is recorded after its effects (a scheduled run's outcome, the
  workers it killed), so whoever sees the run ended sees them too.

**Schedules as scripts.** A schedule has `prompt` (an agent) or `run` (a command, with
`on_fail`) (16.30), and now `script` (`fleetos schedule add --script <file>`, or `script` in
`fleetos_schedule`): exactly one of the three. The run executes the script as `human`'s
scheduled run under 16.30's rules. Workers it spawns are headless, take the schedule's
permissions, have their approval requests denied at once, and are killed when the script ends,
so an unattended run leaves nothing behind. The script's return value or error is the run's
output, and done, failed and cancelled map to the run's outcome. A schedule is skipped while
its last script is still going. An agent's script schedule starts `proposed`, as any agent's
schedule does (16.20).

**Not in FleetOS: code mode for a worker's own tools.** A worker that needs many MCP tools
(`mcp: "all"`, 16.32) gets code mode from GateOS with `tool_exposure` set to code: GateOS is
already one of `[workers] mcp`. FleetOS does not build that a second time.

**Decided when building:** the name is `fleetos_run` (`run-script` on the CLI, next to `fleetos
run`); `approve` stays out of every script, scheduled ones included; the default limits are as
proposed; and the spike settled the open question of `rquickjs` promises resolved from tokio
tasks that wait for hours.

**Checked live (2026-12-13):** `fleetos run-script` spawned two Haiku workers in parallel,
dispatched to both, waited on both with `fleetos.done`, killed them and returned
`[{file: "a.txt", lines: "3"}, {file: "b.txt", lines: "2"}]` in 6.8 s with 1 ms of script CPU;
a headless Claude called `fleetos_run` over MCP, and the run was recorded as its own
(`claude.proj.1`) and returned its value to it.

### 16.35 Rex as FleetOS's screen (built 2026-12-15)

FleetOS gets no window of its own: in Rex, its views are Rex panes that it places, names and
keeps up to date through Rex's server API (specs/rex.md). Rex cannot host other native widgets
(its block kinds are its own: terminal, fs, tunnel), so every view stays a terminal block.

The crate `crates/rex` (`fleetos-rex-api`) speaks to Rex only through `rex api call <method> -`,
the documented CLI over Rex's undocumented socket protocol, with pure request builders beside it.

- **Worker panes.** A terminal worker spawned from a Rex terminal opens with
  `session.new_split`: right of the caller for the first FleetOS pane of the window, below the
  last one after that, unfocused, running `fleetos attach <worker>` with the caller's
  `FLEETOS_HOME` (a Rex terminal starts from the Rex server's environment, not the caller's).
- **Live labels.** `fleetos attach` in a Rex pane sends its `REX_BLOCK` and `REX_SERVER` with the
  attach request. While it is attached, every event of the worker relabels the pane
  `▣ <worker> · <state>` (idle, busy, approval, checking) when the state changed. Labels go to
  Rex from one thread in order, so an earlier state never lands after a later one. A pane whose
  label cannot be set is let go; Rex is never needed.
- **Floating console.** `fleetos console --float` shows the console in a floating layer of the
  caller's window, then hides it (minimized, still running), then shows it again with focus.

Not built yet: the Rex event stream (nothing needs it), Lua keys and command palette actions,
Rex prompts for approvals, and panes for a paired machine's workers through `rex hosts`.

**Checked live (2026-12-15):** two real Claude workers spawned from a Rex pane opened right of
it, then below the first; a task that needed approval relabeled its pane `approval`, `busy` once
approved, and `idle` when it ended; `console --float` showed, hid and showed the console of the
same daemon.

### 16.37 A model and effort of your choosing (built 2026-12-16)

A tier (deep, standard, fast) is a good default, but a person or supervisor sometimes wants one
exact model: Opus at max effort for a review, a Codex model at xhigh, Claude through agy
(specs/model-choice.md). Spawn always took `model`; what was missing was knowing the ids, choosing
an effort, and choosing either in the consoles. (16.36 is the desktop app, on its own branch.)

- **The lists come from the CLIs.** `models {kind}` runs the kind's program (`[programs]`) with
  its own list command: `agy models`, `codex debug models` (JSON; models codex hides are left
  out, and each model brings its reasoning levels), `opencode models`, `pi --list-models` (a
  table; a model without thinking takes no effort). Claude Code has no list, so its aliases
  (`opus`, `sonnet`, `haiku`, `fable`) and the ids of the built-in tiers stand in. A list is kept
  10 minutes; one that fails or takes over 20 s (`agy models` fetches its list: 7 s) is an error
  naming the command, and a spawn never
  waits on it. The answer also says what each tier runs, so a choice can be weighed against it.
- **Effort is its own choice.** `ModelChoice` gained `effort`, which wins over the tier's as
  `model` does (each on its own: `--effort max` on tier deep keeps deep's model). It reaches the
  CLI as it takes it: `--effort` for claude, codex and agy, a `:effort` model suffix for pi.
  opencode refuses one, since its variant is part of the model id. A worker's effort was already
  stored; a restart now asks for it again instead of the default tier's.
- **Where it is chosen.** `fleetos models [kind]`, `fleetos spawn --model --effort`,
  `fleetos_spawn` `effort`, and the new-worker form of both consoles: model and effort start at
  "tier's" (shown with what the tier runs, and not sent), ← → step through the kind's list,
  typing an id narrows it or is taken as typed, and opencode's form has no effort. The list is
  fetched when the kind changes, in the background for the text console, so the screen never
  waits on a CLI.

Asks, wakes and schedules still choose by tier or model only.

### 16.38 A typed order is never refused for lack of a task (built 2026-12-26)

With no task running, a request that needed approval was refused at once, also when a person
had typed the prompt in the pane (ten refusals of "push" and "release it" on 2026-12-26).
specs/typed-prompt.md: a turn is typed when an Enter came through a viewer attached by the
person's own terminal (`Caller::Free`, 16.24) in the 5 seconds before it began; fleetosd's own
writes and a worker's or agent session's viewer never count. A typed turn's request goes to the
policy: allowed is allowed, held is left to the CLI's own dialog in the pane (`Event::TypedApproval`,
`Command::Defer`). A task dispatched meanwhile is held and typed when the turn ends and the
prompt reports idle. The refusal for a turn the worker started itself stays, and says what to
do next. agy follows the same rule. Limit: the one of 16.24, and an automatic turn that begins
within 5 seconds of an unrelated Enter of the person's is taken for typed.

### 16.39 Read-only gh commands no longer ask (built 2026-12-26)

On 2026-12-26, 12 of 22 approval requests were `gh run view|list|watch` and
`gh release view|list`, which only read. specs/gh-read-only.md: the default hold entry for `gh`
is now the named rule `builtin:gh`, which holds every `gh` command except those five, under
`worktree` and under `auto` with hold on. A user's own rule that matches `gh` (a regex, even a
copy of the old default, or `cmd:gh *`) is not `builtin:gh` and holds all it matches. The rule
lets a command through only when the parser is sure: a command of the line itself (not in a
substitution, `eval` or `sh -c`), program word exactly `gh`, literal `run view` and so on, no
`$` or `--web`/`-w`, no heredoc, output only to `/dev/null`, a descriptor or a path inside the
worker's directory, and not piped into a shell, `eval`, `xargs` or a bare interpreter. One other
`gh` command in the line holds all of it. `policy::held_in` takes the worker's directory for the
redirection check. Limit: a wrapper (`timeout 600 gh run watch`) still asks.

### 16.40 A restart keeps PATH and TZ, and only it starts the new daemon (built 2026-12-27)

On 2026-12-26, while v0.1.38 was installed, an attached Rex pane that was reconnecting started
the new daemon before `fleetos update` could, with the pane's short `PATH`: the daemon and its 8
resumed workers lost node, gh, memoryos and planos. The daemon also takes `TZ` from whoever
starts it, so `TZ=UTC` moved every schedule. specs/restart-environment.md:

- `restart.lock` (mode 0600) is held exclusively by `restart_manual` from before it stops the old
  daemon until the new one answers. `ensure_running` (attach, MCP, hooks, consoles, spawn,
  schedule) waits on a shared lock when it finds no daemon, a blocked `flock` woken by the
  release, up to `[daemon] restart_wait_s` (60). A restarter that dies releases the lock at
  once. A second restart fails with "another restart is running". `restart_systemd` is unchanged.
- Each daemon writes `fleetosd.env` (mode 0600: `pid`, `path`, `tz`, nothing else) at start. A
  restart reads it before stopping the daemon, only when its pid is the one it stops, and starts
  the new daemon with that `PATH` and `TZ`, a `TZ` not set included. With no usable record (an
  older daemon) it uses its own, as before.
- An autostart (no previous daemon) keeps the starter's `TZ`, and its `PATH` gets the entries of
  `$SHELL -l -c` it lacks appended (3 second bound, killed with its process group, the starter's
  `PATH` as it is on any failure). Limit: a `PATH` set only in `.zshrc` is not found.

### 16.41 The web console shows work, not lists, and a page that is always there (built 2026-12-29)

`specs/web-console.md` and the standalone part of `specs/console-access.md`. Asked for by the user:
the console and the control system were behind their other tools.

- The page has one panel of what needs the person, a map of agents under the one that gave them
  work, and one box to start work or tell an agent something. Last hour, automations and computers
  are other views of the same cards. `board.rs` makes all of it from what `fleetos console` reads;
  `/api/board` replaces `/api/fleet` and `/api/hosts`.
- Finished or failed work the person gave stays until they accept or dismiss it: table `handled`
  holds `task:<id>` and `run:<id>`, written by the method `handle`, for `human` only. Work that
  ended before the table was made counts as handled, so an update does not list it all.
- `schedule` has op `cron`, for `human` only: it changes the time and keeps runs and prompt.
- `usage` counts tokens of the turns that ended in the last 24 hours. The sum shown before was each
  worker's since it started.
- `session_opened` and `session_closed` are events, so the page needs no timer to see sessions.
- `fleetos standalone` (`server/page.rs`) serves the page from fleetosd at `http://localhost:7480`,
  with no sign-in and no token. The file `$FLEETOS_HOME/standalone` holds the port and brings the
  page back after a restart. The page runs in a tokio runtime of its own, which `--off` ends with
  every stream and terminal in it. The CLI crate has the page, so it gives fleetosd a `PageHost`.
- Another website cannot use it: `Host` must be this server's, `/api` calls carry `X-FleetOS-UI`,
  and a websocket must have the page's own `Origin`. Any program on the computer can.
- While standalone is on, `on_control` refuses every paired host, also one paired with `--control`.

### 16.42 One page for all computers, with a sign-in (built 2026-12-29)

The login part of `specs/console-access.md`: FleetOS on a server shows and controls the user's
laptops, reached from any browser.

- `[login]` in `config.toml` makes fleetosd serve the page with Google sign-in (OpenID Connect code
  flow with state, nonce and PKCE; `crates/cli/src/login.rs`, routes in `web/door.rs`). A part of
  the settings, a `url` that is not https, or standalone on the same daemon: the page does not open
  and the log says why. Plain http is taken for localhost only, for tests.
- Sessions are rows of `web_sessions` by the hash of their token. `web_owners` pins an address to
  the Google `sub` that signed in first. Each open stream and terminal ends with its session.
- `fleetos login` sends the computer's name, certificate fingerprint and the hash of a secret; the
  signed-in owner allows it by its code; the answer is given once, within 2 minutes, to the one
  with the secret. Both sides then pair, with `hosts.link`: `owner` on the laptop, `computer` on
  the server. `control` stays off on both sides, so section 9.6 is as before for every other host.
- The mesh op `owner` runs a method as `human` on the laptop, for a host with link `owner` only and
  from a fixed list (`server/owner.rs`): pairing, login and standalone are not on it. On the server
  the method `remote`, for `human` only, sends it. `Client::on(host)` makes any call that way.
- `board.rs` reads each joined computer beside this one and names its ids `<id>@<computer>`; the web
  server takes that apart again to know whom to call. One that does not answer in 5 s is left out.
- The page follows the events feed of each joined computer with the same long poll as its own. The
  events `computer_online` and `computer_offline` start and end that. Turning standalone on or off
  drops the laptop's connection, which it makes anew, so the server's page reads it again.
- Times are shown in the browser's zone. A schedule keeps the zone of its computer.
- A name that resolves to IPv4 and IPv6 is dialed at IPv4: a listener on `0.0.0.0` is not at the other.
- A mesh request that ends in a newline keeps its stream open after one line of answer. The op
  `terminal` uses it: `attach` with `host`, for the person's own processes only, carries the frames
  of a worker's terminal on a joined computer. Frame kind 2 says that the connection was lost.

### 16.43 Choosing the agent in the box, and AgentOS (built 2026-12-29)

- `web/picker.js`: the agent by its mark, then a tier, or one model and an effort, read from
  `/api/models` of the computer the work goes to (`specs/web-console.md` R-018). Antigravity lists
  each effort of a model as its own model; the picker shows them as one.
- `web/lists.js` is every list the page opens: one panel, one look, the same keys (R-019).
- The marks in `web/logo`: Claude's from Simple Icons (CC0), Antigravity's and OpenCode's from T3 Code (MIT),
  AgentOS's drawn for this page: it had none but a bot avatar, too detailed for 16 pixels.
- AgentOS is a kind (`specs/agentos.md`): `agentos acp` for workers, `agentos run` for an ask. The
  policy knows its tools by name and not by title. Run live with 0.1.43: an edit and a command
  went through the `worktree` policy, a `git push` was held and denied, FleetOS's tools answered.

### 16.44 Plans and triggers (built 2026-12-30)

Plans (`specs/plans.md`, `server/plan.rs`):

- A plan is kept whole as JSON in `plans` and saved after each change. What an end means is recorded
  at once in `plan_task_ended`; git and spawns run after it in `plan_advance`, under one lock.
- Steps start from the head of the plan's branch and are merged with `--no-ff`, without hooks or
  signing. The merge commit is kept on the step: its changes are that commit against its first parent.
- A conflict goes back to the step's own agent, at most twice, so the branch never holds half a merge.
- The tasks of a plan are marked as handled when given: the plan asks for the person, not its steps.
- `.fleetos/.gitignore` (`*`) keeps the copies out of the person's `git status`.

Triggers (`specs/triggers.md`, `server/trigger.rs`):

- An automation with `spec.on` has an empty cron, so the clock never starts it. An event is a run with
  the outcome `waiting`; `start_waiting` starts the oldest one whenever no run goes.
- `files` and `commit` use the system's file events (`notify`); for a commit, those of git's `logs`.
- GitHub calls `POST /hook/github` on the server's page. fleetosd checks the signature, keeps the event
  for each joined computer (`hook_events`) and hands it over with the mesh method `trigger`.
- A run for GitHub fetches the branch first: the laptop may not have the commit that failed.
- A worker that crashes now ends its scheduled run as failed. It stayed "running" before.

### 16.45 A list with one page, and computers that can be set (built 2026-12-30)

The map of agents, the box at the bottom and the last hour are gone: they showed that much went on, not
what to do (`specs/web-console.md`).

- `web/team.js` is the list (needs you, teams, on their own, your sessions, waiting for work) and
  `web/new.js` New work. A row is kept by its key and changed in place; so is the open page.
- States are words. A question a lead may answer says "Asks its lead" for a minute, then "Asks you".
- `settings` (`server/settings.rs`) writes `config.toml` with `toml_edit`, so comments and order stay. Only
  the person may call it, never `bypass`, and a file that cannot be read is left alone. The limits apply
  without a restart (`server/live.rs`).
- A computer's name on the page and the agent it starts with are in the store of the daemon that serves
  the page (`computers`), not on that computer.
- `[workers] close_idle_s` closes an idle worker, never one whose work was not looked at or whose terminal
  is open. It sleeps until the next one is due, and wakes on a change.

### 16.46 Sessions by their names (built 2026-12-30)

- A session's title and turn come from Claude Code's `~/.claude/sessions/<pid>.json`, read when its
  `fleetos mcp` registers and on each file event of that folder (`server/sessions.rs`). Only `<pid>.json` is
  read: the folder also holds keys. Older versions and other agents tell them through `fleetos hook`.
- They are kept in memory and given by `peers` (`title`, `working`, `since`); a change is the event
  `session_changed`, which only the page follows. `session_opened` and `session_closed` are followed again:
  the page did not hear them in 0.1.45.
- The list is Needs you, Working now, Your turn, Quiet, and the page opens on what works.

### 16.47 Held sessions, step 1: the holder and the window (built 2026-12-30)

- `crates/holder` keeps the terminals of sessions the person opens with `fleetos hold <program>`
  (specs/held-sessions.md). `serve.rs` is the holder: one thread, one `poll` over all PTYs and viewers, no timer
  unless a viewer is behind or a session is ending. `window.rs` is the person's window, raw bytes both ways.
  `client.rs` finds or starts a holder, `proto.rs` is the wire (kinds are only ever added, since a holder of an
  older build runs until its last session ends).
- Sockets are `<home>/held/<build>.sock`, `<build>` a hash of the version and the binary, so a new build starts its
  own holder. `-ssh` is added for a login over ssh on macOS, whose keychain differs.
- The holder keeps the last 1 MB of a program's output and its first 16 KB, where it sets its terminal up. A viewer
  that joins or a window that is used again draws the screen from them with vt100. vt100 has no REP, which Claude Code
  uses where the terminal has it: `repeat.rs` writes the characters out.
- `run.rs` is a process between holder and program. A process group with no parent in its session but outside it is
  orphaned, and SIGTSTP does nothing there: Claude Code said it was suspended and hung.
- The daemon is in none of this. `fleetos hold` runs before clap and any runtime: its arguments are the program's.
- Measured on 兴来大人's Mac, release build: a key 62 against 26 microseconds (99 of 100), start 18 against 3 ms with a
  holder and 84 ms without one, 20 full sessions 17 MB, 100 MB of output 1.00 against 0.92 s in Rex. Run again with
  `cargo test --release -p fleetos --test held_speed -- --ignored --test-threads 1 --nocapture`.

### 16.48 Agents are definitions (built 2026-12-30)

- What FleetOS knows of an agent is a file, `crates/proto/agents/<id>.toml`, read into `Agent` (`proto/src/agent.rs`,
  specs/own-agents.md, step 1): its name, mark, driver, tiers, efforts, and what it can do. `AgentKind` is its id, no
  longer an enum, and `AgentKind::all` lists them. An agent of a person's own comes in step 2.
- `workers/src/acp.rs` runs every ACP agent and names none; what differs is in `[acp]` of the definition.
- Code of its own is left where a CLI has a form of its own: the claude, codex and pi drivers, one-shot turns and their
  usage (`adapters`), model lists (`models.rs`), the person's MCP servers (`user_mcp.rs`) and hooks (`hook.rs`). The
  page's names and logos are still in `web/lists.js` and `web.rs`.

### 16.49 Agents of the person's own (built 2026-12-30)

- `agents/<id>.toml` in the FleetOS home is a definition like the built-in ones (`daemon/src/agents.rs`,
  specs/own-agents.md, step 2). The folder's file events load it at once. A broken file is listed with its line and
  why, and nothing else stops. A built-in id changes only the fields the file has.
- `fleetos agent add|list|check|remove`, and "Turn on" on a computer's page, which takes an id and never a command.
  `check` (`agent_check.rs`) does a real task in an empty folder and keeps the result for that command in
  `agents/checked/<id>.json`. One that never asked before a command works only with `auto` or `bypass`; what else it
  lacks is said to who starts it.
- A question shows the command, path or address of the request's own data. Without it the agent's words are shown as
  its words, and no allow rule matches them.
- Checked for real: Gemini CLI 0.38.1 does tasks and asks, and does not take up a session after a restart (its own
  fault). Copilot and MiMo start, but no task was done with them: the first is refused by its organization's policy, the
  second needs `mimo auth login`.
- Logos of Gemini, Copilot, Qwen, Kimi and Cursor: `@lobehub/icons-static-svg` 1.107.0 (MIT).

### 16.50 Held sessions, step 2: joined from everywhere (built 2026-12-30)

- The holder tells who sends `WATCH` of every change (`CHANGED`): its sessions, whether each writes, and what it said of
  itself. fleetosd (`server/held.rs`) listens to every holder and finds a new one by the file events of `<home>/held`,
  so nothing asks by a timer. It keeps none of it: after a restart it hears it again.
- A program writes when its output goes on for 300 ms and is quiet after 700 ms without any; the echo of a key does not
  count. An agent with a `fleetos mcp` is its session on the page, which says itself whether it works. Another program is a card
  `held:<name>[@computer]`.
- `attach` takes a held session like a terminal worker, also over the mesh. fleetosd draws the screen (vt100) and sends
  that first, not the megabyte the holder kept. Only the person may join: a process under a held session is refused.
- `fleetos report working|waiting|done` finds its session from its process and is kept by the holder, so a restart of
  fleetosd loses nothing. `waiting` is under "Needs you" until the person types to it.
- The page shows the screen in the size it has, smaller when it does not fit; typing fits it to the page.
- A holder of a build before this one knows no `WATCH`: its sessions can be joined, but are not on the page.

### 16.51 The installer connects AgentOS (built 2026-12-30)

- `install.sh` writes AgentOS's extension `fleetos.jsonc` (`specs/agentos.md` R-007), as it sets up the
  other agents. It is JSON made by `jq`; `${address}` in it is AgentOS's own variable, the name the
  conversation had before.
- A worker keeps the server fleetosd gives it: in AgentOS a server the client brings wins over one of
  the same name in an extension.
- Tried live with 0.1.52: a question came into an open `agentos code` and was answered; AgentOS asks the
  person before `fleetos_reply` until they choose "always allow". The plain chat takes the
  channel from AgentOS 0.1.54 on; an older one starts the server without its variables, so nothing is
  pushed there.

### 16.52 Mail is not handed to a closed connection (built 2026-12-30)

- `push` waits up to an hour for mail, and fleetosd did not read the connection meanwhile. A session that
  connected again under its name (AgentOS's `/reload`) raced its own old connection for the next message:
  the old one took it, marked it read and failed to write it ("Broken pipe" in the log). A test that stops
  and restarts `fleetos mcp` lost a message in 11 of 12 runs.
- The connection now watches for its end while a `push` waits, and drops the wait (`closed` in `server.rs`,
  `specs/messaging.md` R-013). Other calls end soon and are answered as before.

### 16.53 AgentOS as a terminal worker (built 2027-01-01)

AgentOS could only run headless as a worker (`agentos acp`): the real TUI was refused for it and no text
said why. Nothing prevented it but two things its chat lacked, now in AgentOS (its `specs/hooks.md` R-027 and
R-028): a `PermissionRequest` hook, and `--settings` for one chat.

- The worker is `agentos chat --settings <json>` in the PTY of section 16.19. The settings have the hooks
  that run `fleetos terminal-hook`, `permissions.mode: "ask"`, and the `fleetos` server under the worker's own
  name. AgentOS then leaves the channel of its FleetOS extension alone, so mail comes once.
- OSC 7501 ends a turn (`done`, or `error` with why) and the `Stop` hook before it brings the whole reply: the
  report holds one line of at most 160 characters. `idle` before the turn's first `working` is AgentOS's
  answer to the paste, not an interruption.
- AgentOS takes a message into its running turn, so a steer is typed and interrupts nothing. An open card takes
  no typing: there the steer is the answer to the card, a "no" with the instruction.
- Esc answers an open card "no" and only then stops a turn, so a cancel presses it once more for each.
- A person may answer a card in the pane. AgentOS then stops the hook; fleetosd sees its connection end
  (`closed`, section 16.52) and settles the request. This holds for Claude's hooks as well.
- A new conversation has its lasting id only once its first message is stored. The worker keeps the id of the
  hooks after that, so it goes on with the same conversation after a restart.
- An answer given in the terminal is shown as `answered`: the feeds called it `deny`, also when the person had
  allowed the call, because the event does not say which it was.
- AgentOS asks its terminal for the cursor at its start and ends without an answer. Nobody may be attached
  then, so fleetosd answers, and viewers do not get the question.
- AgentOS reports no tokens and has no transcript, so a task shows none, and only tool calls and the final
  reply are seen in `fleetos watch`. The pane shows everything.
- A terminal worker of any kind now gets the variables its definition names (`env`), which only headless
  ones got.

### 16.54 The logo of AgentOS in the color of its dragon (built 2027-01-01)

- `logo/agentos.svg` is the new mark, two halves in the official gray. `agentos_logo.rs` colors it by `mascotColor` of
  AgentOS's own configuration (`AGENTOS_USER_CONFIG`, else `~/.config/agentos/agentos.jsonc`) and sends it as the
  agent's `picture`, as for a logo of the person's own. Without a color there is no picture and the page has the gray one.
- The folder of that file is watched and only a changed color raises `agents_changed`: AgentOS keeps its database there
  too. Without the folder there is no watch, and the color is read when a page opens. A color set only in a project's
  `agentos.jsonc` is not seen.
- The page keeps the pictures of each computer apart, so a mark is that of the computer the agent is on, and changes the
  marks it shows in place. Before, the picture told last was used for all computers.

### 16.55 Working with agents from the page (built 2027-01-01)

The page shows a whole conversation with each agent, so that a person need not open a terminal on each computer.
The specs are `conversation`, `web-console`, `pages`, `alerts`, `ship`, `message-files`, `search`, `rewind`,
`browser` and `agent-args`.

**Conversation** (`talk.rs`, `web/talk.js`, `web/tools.js`)

- It is made from the events fleetosd keeps, for every agent the same. New is `tool_end`: the call, whether it went
  well, its time, and at most 8 KiB of what it gave, for 30 days. Only the person reads results.
- Claude Code writes the words of a turn after the call they came with. They carry that call, and the page puts
  them before it.
- A request stands once: its call is hidden while it waits for an answer.
- A restart of fleetosd ends the work that ran, and now an event says so (`fail_unfinished_tasks`).
- A view follows new words only from its end, and stays at its end when the window changes its size.
- An address names each place (`#/work/<id>`), so the browser's own back and forward work.
- The worker loop takes commands first, then a kill, then the program's lines (`biased` in `workers/src/lib.rs`). A kill that
  came just as a task began could be handled first, and the task ended as failed. The unfinished tasks of a
  worker that was told to stop now end as cancelled, whether its program answers or not.
- The joined terminal flickered because one drawing arrived in several pieces. Pieces are held until the
  drawing is whole.

**The graph** (`web/graph.js`) draws the same board as the list, left to right or top to bottom. It has no library.

**Pages of agents** (`server/pages.rs`, `web/pages.rs`)

- `fleetos publish` and `fleetos_publish` take one HTML file from any agent. The server that computers join keeps it.
- A page is code nobody checked. It is always served with a `sandbox` policy, so it has an origin of its own and reads
  neither the console nor its cookie, and it loads and sends nothing elsewhere.

**Alerts** (`web/alerts.rs`): Web Push with our own encryption (RFC 8291) and signature (RFC 8292). One never has the
command, because a lock screen shows it.

**Commit and pull request** (`server/ship.rs`) run git and the person's `gh` on the computer of the work. Nothing goes to the
default branch. Checks come by the webhook where there is one, else from one `gh` watch that ends with the page.

**Files in a message** lie in `$FLEETOS_HOME/files/<task>` on the computer of the agent, and the message names their paths, so
that every kind of agent can read them.

**Search** is an SQLite full text index that is written in the same transaction as the event.

**Going back** (`control/rewind.rs`)

- Before each turn the files are kept as a git tree, with an index file of its own. The person's index, branches and stash are not
  touched.
- Only files this agent changed since are put back. Work that is undone no longer waits for a review.

**Browser** (`server/browser.rs`)

- It is Chrome without a window, driven over a pipe and not a port, with an empty profile that is deleted after. At most 3
  are open, and one closes when nobody looked for 10 minutes.
- Only the person uses it. What a website says is marked as text of that website for the agent.

**Options of an agent's program** (`agent_args.rs`)

- `spawn` takes `args`, which go after FleetOS's own. `[workers] args` and `terminal_args` come before them.
- The worker's row keeps the given ones. Those of config.toml are read again at each start.
- Options for model, effort, session, settings, MCP, output format and skipping permissions are refused, because FleetOS sets them.
- With options, `spawn` waits until the program is ready or has ended, at most 20 s. One that ended leaves no slot, row or
  worktree, and the answer has its words.
- An ACP agent without its screen is another command (`agentos acp`), which does not know `--mascot`. Given options, it starts
  with its screen unless it was asked to be headless.
- Between computers it is `spawn_args`, so that an older fleetosd, which does not know them, is found out.
