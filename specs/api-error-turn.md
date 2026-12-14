# API error turn

A Claude terminal worker whose turn ends on an API error (the API cannot be reached, a server
error) ends its task as failed, at once, instead of looking busy forever. Claude Code reports
that end with its `StopFailure` hook, not `Stop` (checked live on Claude Code 2.1.346 with an
unreachable API: hooks were SessionStart, UserPromptSubmit, StopFailure).

## Requirements

- R-001: A terminal worker's turn that Claude Code ends with `StopFailure` ends the task as
  failed, with the error Claude showed as the task's text.
  - AC-001: Given a claude terminal worker given a task, when its turn ends with `StopFailure`
    and the message "API Error: Connection refused", then the task's state is failed, its
    result holds that message, and the worker is idle.
- R-002: After such a failure the worker takes the next message at once: a task, or mail that
  would have been lost before, is typed into its prompt and runs.
  - AC-002: Given a worker whose last turn failed on an API error, when it is given another
    task, then that task runs and ends done.
- R-003: A steer sent while the turn was running, and not yet typed when the turn fails, is
  typed then, and the task goes on with it, as after `Stop`.
  - AC-003: Given a task whose turn is running and a steer sent to it, when the turn ends with
    `StopFailure`, then the steer's text is typed and the task ends done with that turn.
