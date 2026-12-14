# Background turn

A Claude terminal worker that ends its turn with a background command still running is not
done: Claude Code wakes the session when the command ends and the worker goes on. Its task
stays open until then, so the work stays under the task (approvals go to the supervisor, the
final report is the real one), as headless Claude workers already do.

Checked live on Claude Code 2.1.346: the `Stop` hook input has `background_tasks`, each with
`status` `running` and a `description`; when the command ends Claude starts a turn of its own
(`UserPromptSubmit` with a `<task-notification>` prompt) whose `Stop` has an empty list.

## Requirements

- R-001: A terminal worker's turn that stops with background commands running keeps its task
  open; the task ends with the turn that stops with none running.
  - AC-001: Given a task whose turn stops with a background command running, when that
    command ends and Claude's own turn stops with none running, then the task ends done with
    that last turn's text.
- R-002: The wait is bounded by `[workers] background_wait_s`: after it the task ends done
  with the text it has, and a note says the commands were left running (the terminal gives
  FleetOS no way to stop them).
  - AC-002: Given `background_wait_s = 1` and a background command that runs longer, when the
    turn stops with it running, then the task ends done within a few seconds with the turn's
    text.
- R-003: While the task waits on background commands, a steer is typed at once, and a cancel
  ends the task as cancelled.
  - AC-003: Given a task waiting on a background command, when it is steered, then the
    worker gets the steer's text before the command ends.
  - AC-004: Given a task waiting on a background command, when it is cancelled, then the task
    ends cancelled before the command ends.
