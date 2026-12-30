# Bring your own agent

Any coding agent works in FleetOS, from one small file and without a FleetOS release. Today six are built in
(Claude Code, Codex, Antigravity, OpenCode, Pi, AgentOS), named in 294 places of 18 source files.

Asked for by 兴来大人 on 2026-12-30: FleetOS is to run any agent the person brings.

Most of the way is open already: agents share a protocol, ACP (Agent Client Protocol), which FleetOS speaks with
three of its six. Tried on 兴来大人's Mac on 2026-12-30 with a real `initialize` and `session/new`, no model used:

| Agent | Command | Answered | Session |
|---|---|---|---|
| Gemini CLI | `gemini --acp` | yes | opened |
| GitHub Copilot | `copilot --acp` | yes | opened |
| MiMo | `mimo acp` | yes | opened |
| Qwen Code | `qwen --acp` | yes | needs its sign-in |
| Kimi | `kimi acp` | yes | needs its sign-in |
| Cursor | `cursor-agent acp` | yes | needs its sign-in |
| Droid | `droid exec --output-format acp` | yes | needs its sign-in |

All seven say that they can open an earlier session again and take MCP servers. Not tried: a whole task, an approval, and
whether what they say about themselves holds. `fleetos agent check` (R-005) is for that.

## What it looks like

```toml
# ~/.fleetos/agents/gemini.toml
name = "Gemini CLI"
run  = "gemini"                    # what `fleetos hold` and "Open in a terminal" run
acp  = "gemini --acp"              # what a FleetOS worker runs; without it the agent is only held
logo = "gemini.svg"                # beside this file; without it, its first letter

[tiers]                            # optional: which of its models each tier is
deep = "<a model it lists>"
fast = "<another>"
```

```
$ fleetos agent add
Found on this computer:
  1  Gemini CLI       gemini
  2  GitHub Copilot   copilot
  3  Qwen Code        qwen           needs its sign-in: run `qwen` once
Which one? Or: fleetos agent add <name> --run <command> [--acp <command>]
```

```mermaid
flowchart TD
    a[An agent] --> q{Speaks ACP?}
    q -->|yes| full[Worker: tasks, approvals, plans, automations, asks, joining]
    q -->|no, a terminal program| held[Held session: joined and seen from anywhere]
    held --> r{Calls fleetos report?}
    r -->|yes| state[Working, waiting for you, done, and its own title]
    r -->|no| screen[Writing or quiet, from its output]
```

## Requirements

### Bringing one

- R-001: A file `agents/<id>.toml` in the FleetOS home makes `<id>` an agent wherever one is chosen or named: the page,
  spawn, plans, automations, asks and addresses (`gemini@@vps`). It is known the moment the file is saved, with no restart.
  - AC-001: Given a running fleetosd, when a file for a small ACP program is written, then a worker of that kind does a task,
    and the page has it among the agents.
- R-002: A file that cannot be used never stops FleetOS or another agent: it is named with its line and what is wrong, on the
  page and by `fleetos agent list`. Work that is under way keeps the definition it started with.
  - AC-002: Given a broken file beside a good one, when the agents are read, then the good one works and the broken one is
    listed with its reason.
- R-003: The six built-in agents are definitions of the same form that come with FleetOS. A file of the same id changes only
  the fields it has. Nothing changes for someone who writes no file.
  - AC-003: Given no files, when every existing test runs, then it passes unchanged.
- R-004: FleetOS comes with definitions for the agents in the table above, off until chosen. `fleetos agent add` and the page
  show those found on that computer, and what is missing when one needs its sign-in.
  - AC-004: Given `gemini` in `PATH` and not `qwen`, when the page's settings of that computer open, then Gemini can be turned on
    there and Qwen is not shown.
- R-005: `fleetos agent check <id>` tries an agent in an empty folder and says in words what works: starts, takes a task, asks before
  running a command, can be stopped, goes on after a restart, takes FleetOS's tools. It says first that it uses the agent's model.
  What failed is not offered: an agent that never asked before a command can only run where commands need no approval.
  - AC-005: Given a program that answers all but cancel, when it is checked, then only cancel is named as missing.

### Working with one

- R-006: One driver runs every agent that speaks ACP. What an agent can do comes from what it says and from the check, never from
  its name. The special cases of Antigravity, OpenCode and AgentOS become fields of their definitions.
  - AC-006: Given the driver's source, when it is searched, then it names no agent.
- R-007: An approval shows the command, path or address itself from the request's own data. What the agent wrote as a title is shown
  as its words and never decides: a rule that needs a tool name FleetOS cannot be sure of does not match, and the person is asked.
  Why: a title is text the model wrote (found with AgentOS, specs/agentos.md R-004).
  - AC-007: Given a request to run `rm -rf x` with the title "List files", when a rule allows listing files, then the person is
    asked and sees `rm -rf x`.
- R-008: A model or tier is offered only when the definition or the agent names it. Without one the agent's own default runs, and the
  page says so.
  - AC-008: Given an agent with no tiers, when it is chosen for a plan, then the plan starts with its default model.

### An agent that is only a terminal program

- R-009: `fleetos hold <program>` holds it (specs/held-sessions.md), and `fleetos shell install <id>` does so for each one typed.
  Its card has its name and logo, its folder, and whether it is writing or quiet.
  - AC-009: Given a held program that never heard of FleetOS, when it writes and then stops, then its card says so within a second.
- R-010: `fleetos report working|waiting|done [--title T] [--message M] [--resume COMMAND]`, called by the agent or one of its hooks,
  sets what its card says. It finds its session from the calling process, so it needs no id and cannot speak for another one.
  Outside a held session it does nothing and succeeds.
  - AC-010: Given two held sessions, when a process of one reports waiting, then only that one is under "Needs you", with its message.
  - AC-011: Given `fleetos report` in a plain terminal, when it runs, then it exits with 0 and prints nothing.

### Safety

- R-011: A definition names a command, so it is only ever read from the computer it is on. Another computer can choose an agent there
  by its id and never gives a command; the page can turn on what FleetOS found and never takes a command typed in a browser.
  - AC-012: Given a paired computer that sends a spawn with a command in it, when it arrives, then the command is not run.
- R-012: Keys are never written in a definition: `env = ["GEMINI_API_KEY"]` names variables that are passed on, and a value is refused.
  Its own sign-in stays with the agent.
  - AC-013: Given `env = ["KEY=abc"]`, when the file is read, then it is refused without showing `abc`.
- R-013: A computer with an older FleetOS that does not know an agent's id says so in one sentence, and everything else between the two
  goes on.
  - AC-014: Given an address of an unknown kind from a newer computer, when it arrives, then the sender is told, and the next
    message is delivered.

## Order of work

1. The six built-in agents as definitions, with nothing visible changed (R-003, R-006).
2. Files, `fleetos agent add` and `check`, and the page (R-001, R-002, R-004, R-005, R-007, R-008, R-011 to R-013), with Gemini CLI,
   Copilot and MiMo as the first three, each with a real task. Built on 2026-12-30 (DESIGN.md 16.49); the real tasks of
   Copilot (not allowed by its organization) and MiMo (needs its sign-in) are still to do.
3. Terminal programs and `fleetos report` (R-009, R-010), after joining from the page is there (specs/held-sessions.md, step 2). Built on 2026-12-30 (DESIGN.md 16.50).

## Out of scope

- Choosing the agent for the person by result, cost and limits, and handing work over when one is stuck: a spec of its own, which needs this.
- Protocols other than ACP. Claude Code, Codex and Pi keep their own drivers, which can do more.
- A shared place to publish definitions.
