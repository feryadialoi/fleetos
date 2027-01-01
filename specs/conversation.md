# Conversation with an agent

The page of an agent is a conversation: what the person does in the agent's terminal is done there, for
every kind of agent and on every computer. 兴来大人 asked on 2027-01-01 to work with
agents mainly from FleetOS and not from the terminal of each computer. Approved from the mockup on
the same day, with a picture of each tool call. Not built yet.

Before this, the page had what the agent was asked, its last words and a list of its steps. The daemon got
the name of each tool call and a short detail, but not what came of it.

```mermaid
flowchart LR
    claude[Claude: PostToolUse hook, tool_result] --> ev
    codex[Codex: item/completed] --> ev
    acp[ACP agents: tool_call_update] --> ev
    pi[Pi: tool_execution_end] --> ev
    ev[One event: the call ended] --> store[(Events of the task)]
    store --> conv[Conversation]
    store --> time[Tool calls over time]
```

```mermaid
sequenceDiagram
    actor P as Person
    participant W as Page
    participant D as fleetosd
    participant A as Agent
    P->>W: Tell it something
    W->>D: tell
    alt it works
        D->>A: steer, read at its next step
    else it waits
        D->>A: a new turn
    end
    A-->>D: words, tool call, its result
    D-->>W: each as it comes
    P->>W: Stop
    W->>D: cancel
    D->>A: interrupt, the session stays
```

## Requirements

### The conversation

- R-001: The page of an agent opens on its conversation, oldest first and at its end: what it was told and by
  whom, what it said, each tool call, each page it made, each answer to a request, and last what it does now
  or asks. Earlier work of the same agent comes before it, loaded when asked for.
  - AC-001: Given a worker that was told something, spoke, ran a tool and was told something again, when its
    conversation is read, then it has these four in that order, each with its time.
- R-002: The box at its end sends to the agent, whatever it does: at work, it reads it at its next step; waiting
  for an answer, the request is denied with that text; idle or finished, it starts a new turn. The box says
  which one it will be before it is sent.
  - AC-002: Given a worker that waits for an approval, when the person sends text, then the request is
    denied with the text as the note, and the worker goes on with it.
- R-003: "Stop" ends the turn and keeps the agent and what it knows. The agent then waits for the person.
  - AC-003: Given a stopped worker, when it is told something, then the same session goes on.
- R-004: The model can be changed in the conversation where the agent can change it in a running session, and
  counts from its next turn. Where it cannot, the model is shown and is not a button.
  - AC-004: Given a worker whose protocol takes another model, when it is changed, then the next turn runs
    with it and the session is the same.
- R-005: New words come in while the person reads: the page follows only when it is at its end, and else
  says that there is more.
- R-006: A session opened without FleetOS says so, and offers to go on here when its agent can resume a
  session by its id. It is offered only once the session ended in its terminal.
  Why: two programs that write one session spoil it.
  - AC-005: Given a session that still runs in its own terminal, when it is to be continued, then it is refused
    with the reason; after it ended, a worker with the same session starts.
- R-007: The terminal stays as a tab for an agent that has one (web-console R-025).

### Tool calls

- R-008: A tool call ends with an event of its own: the call it belongs to, whether it went well, how long it
  took and what came of it. Each driver gives it where its protocol does; where it does not, the call stands
  without a result and nothing is guessed.
  - AC-006: Given a recorded run of each of Claude, Codex, an ACP agent and Pi with one call that went well
    and one that failed, when it is read, then each call has its end, with the right outcome.
- R-009: At most 8 KiB of a result are kept: its first and last 4 KiB, with how much is left out. Only
  the person reads results on the page; `fleetos_watch` and the other tools do not get them.
  Why: results can be long and can hold secrets, and a supervisor pays for each token it reads.
  - AC-007: Given a result of 1 MB, when it is stored, then 8 KiB are, and the page says how much is missing.
  - AC-008: Given an agent's call, when it asks for the result of a tool call, then it is refused.
- R-010: A call is drawn by what it is. A change shows its lines added and removed. A command shows its
  output, and for tests how many passed and failed. Reading shows the file and lines, a search what was found
  in which file, a look on the web its address. Anything else shows its name, words and result.
  - AC-009: Given the output of `cargo test`, `go test`, `pytest` and `npm test` (TAP and Jest), when it is
    drawn, then the numbers are those of the output; for unknown output there are no numbers.
- R-011: Changes and failures are open at first, all else is closed behind "Show".
- R-012: A call of GateOS's `gateos__run_code` is one call that has the calls made inside it, each with its
  tool, outcome and time, when GateOS gives them in its result. Without them it is drawn as a script.
  - AC-010: Given a result with three inner calls and one without, when they are drawn, then the first has three
    and the second has its script.
- R-013: "Tool calls" shows all calls of the work on one line of time, with how often and how long each
  kind ran. It says what share of the time no tool ran.
  - AC-011: Given two calls that ran at the same time, when the time of tools is added up, then the time both
    ran counts once.

### Notes on changed lines

- R-015: A line or several in "Changes" can be given a note. The notes are kept in this browser until they are sent
  together as one message, each with its file, lines and the changed text.
  - AC-012: Given notes on two files, when they are sent, then the agent gets one message with both, each with its
    path and the numbers of its lines as they are now.

### Safety

- R-014: Words and results enter the page as text only (web-console R-016). Color codes of a terminal are
  taken out.

## API

- Event `tool` gets `call`, an id within the task. Event `tool_end`: `{call, ok: bool | null, took_ms, size, text, more,
  inner: [{tool, ok, took_ms, text}]}` with `text` as R-009 keeps it. `watch` gives an agent `tool_end` without `text`
  and `inner`.
- Web `GET /api/talk?agent=&before=` gives `{items, more, model, models, can: {model, stop, resume}}`, oldest first. An item
  has `id`, `at` (ms), `task`, `seq` and one of: `{told: {by, text, files}}`, `{said}`, `{call: {kind, title, tool, cwd, path, command,
  state: "running" | "ok" | "failed" | "unknown", took_ms, text, more, diff: [{path, lines}], tests: {passed, failed},
  found: [{path, n}], inner, note}}`, `{page: {id, title, version}}`, `{end: {state, text}}`. `kind` is `read`, `edit`, `run`,
  `find`, `web`, `code` or `other`.
- `POST /api/tell` takes `files`. `POST /api/call` takes `model` `{worker, model, effort}` and `resume` `{session, kind, cwd}`.

## Out of scope

Each has its own spec: pictures and files (message-files), going back (rewind), searching (search), and pointing
at a website (browser).
