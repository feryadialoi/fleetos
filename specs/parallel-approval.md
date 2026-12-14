# Parallel approval

Claude Code runs tool calls of one message in parallel. A terminal worker's approval for one
call must stay open while another call finishes: only that call's own end, or the end of the
turn, means it was answered in Claude's own dialog.

Seen on 2026-12-14 (worker claude.pr-subjek-pantauan): an approval was asked at 15:45:58.20, a
parallel `git diff` started at 15:45:59.07, and its `PostToolUse` at 15:45:59.12 settled the
approval as answered "by terminal". The hook then printed nothing, Claude showed its own
dialog, nobody was told, and the worker sat for 7 minutes.

## Requirements

- R-001: A `PostToolUse` settles only the open approval for the same call (same tool and
  input); approvals for other calls stay open for the supervisor.
  - AC-001: Given an open approval for one call, when another call of the same turn ends,
    then the approval is still open, and approving it lets the call run.
- R-002: An approval answered in Claude's own dialog is still settled when that call ends.
  - AC-002: Given an open approval, when the same call's `PostToolUse` comes, then the
    approval is settled as answered in the terminal.
