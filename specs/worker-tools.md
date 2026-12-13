# Worker tools

A worker has the same tools as 兴来大人's own session unless a spawn asks for less: the MCP
servers of the user's config and the plugins (CodeOS, SpecOS, PlanOS, MemoryOS), so a worker
works through those tools and not around them. Before 2026-12-13 a worker started with only
fleetos and the servers named in `[workers] mcp`, under `--strict-mcp-config`, which also
drops every plugin server, so no worker could use SpecOS or CodeOS.

## Requirements

- R-001: A spawn that names no `mcp` starts the worker with every MCP server of the user's own
  session (as `mcp: "all"`, DESIGN.md 16.32).
  Why: the user's tools are the way work is done; a worker without them works around them.
  - AC-001: Given a spawn with no `mcp`, when the worker is started, then it is recorded as
    starting every server of the user's session (`mcp_all`).
- R-002: A claude worker started that way runs without `--strict-mcp-config`, so plugin
  servers (SpecOS, CodeOS, PlanOS) and the user's config servers load.
  - AC-002: Given a claude worker spawned with no `mcp`, when its command line is made, then
    it has no `--strict-mcp-config`.
- R-003: `mcp: "config"` still starts only fleetos and the `[workers] mcp` servers, for a lean
  worker asked for on purpose.
  - AC-003: Given a spawn with `mcp: "config"`, when the worker is started, then it is not
    recorded as `mcp_all`.
- R-004: `mcp` other than `all` or `config` is refused, naming both.
  - AC-004: Given a spawn with `mcp: "some"`, when it is checked, then it is refused with a
    message naming `all` and `config`.

- R-005: A schedule added with no `mcp` gives its runs every MCP server of the user's own
  session; `fleetos schedule mcp <name> config` makes a schedule lean on purpose. Schedules
  added before keep the `mcp` they were stored with.
  Why: an unattended run with fewer tools than the user's session fails where the user would
  not (daily-standup on 2026-12-10 had no Slack tools).
  - AC-006: Given a schedule added with no `mcp`, when it is listed, then its `how.mcp` says it
    gets all of the user's session's servers.

## Assumptions

Taken as true; never tested.

- AS-001: Without `--strict-mcp-config`, claude loads the servers of the user's config and of
  enabled plugins, as a session the user opens does.
