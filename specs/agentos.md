# AgentOS as an agent

FleetOS runs AgentOS (`agentos`, 0.1.43 or newer) like the other agents: as a worker that takes
tasks, and woken for an ask when no session is live.

The worker is `agentos acp`, the Agent Client Protocol it speaks to editors. An ask runs
`agentos run --output-format json`. AgentOS has no tiers: one configuration names one model, and a
person may choose another that its providers offer. It takes no effort. Its ACP reports no token
use, so a task of it shows none.

## Requirements

- R-001: `agentos` is an agent kind everywhere a kind is named: spawn, schedules, asks, the
  console, the page and the MCP tools.
- R-002: A worker runs the model asked for, else the one AgentOS's own configuration names. A tier
  without a model is not refused for this kind.
  - AC-001: Given a spawn with no model, when it starts, then it is taken and AgentOS is told no
    model; and given a model, then the session's option `model` is set to it.
- R-003: The models are those `agentos models list` prints, the configured one first.
  - AC-002: Given its real output, when it is read, then each model is there once, the configured
    one first; and given a provider that cannot list any, then the configured one alone.
- R-004: Its permission requests go through FleetOS's policy by the tool's own name, never by the
  title, which holds text the model wrote. A tool of an MCP server is known as
  `mcp__<server>__<tool>`. With `bypass` every request is allowed at once: AgentOS has no flag
  for that.
  - AC-003: Given a request for the shell with a title that looks like something else, when it
    arrives, then the approval names `shell` and holds the whole command.
  - AC-004: Given `bypass`, when it asks, then it is allowed for that one call with no approval.
- R-005: An ask's reply is the result's text; the run's error is given as AgentOS words it.
  - AC-005: Given the real output of a run, when it is read, then the reply, the session and the
    tokens are there; and given one that ended in an error, then its words are.
- R-006: A worker goes on with its conversation after a restart of the daemon, and what it did before
  is not reported again as new. This holds for every kind that is run over ACP.
  - AC-006: Given a session that tells its past while it loads, when it is ready, then no tool call
    or text of it was reported.
- R-007: `install.sh` connects the AgentOS a person opens: when it finds `agentos`, it writes the
  extension `fleetos.jsonc` beside AgentOS's configuration, with the MCP server and the channel that
  brings mail into an open `agentos code` (AgentOS 0.1.44 or newer) or plain `agentos` chat (0.1.54 or
  newer; an older one has the tools, and reads its mail with `fleetos_inbox`). An extension that names
  fleetos already is left as it is.
  - AC-007: Given a computer with AgentOS and no extension, when the installer runs, then the
    extension starts this fleetos with `mcp --kind agentos` and has the channel; and when it runs
    again after the person changed the file, then the file is the same.
