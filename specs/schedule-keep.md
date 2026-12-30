# Schedule keep

A scheduled run's worker stays up for a while after its run ends, so a person can still attach
to it, read it or give it a follow-up task, before it exits.

## Requirements

- R-001: When a scheduled run's task ends, its worker stays up for `[workers] schedule_keep_s`
  seconds before it exits, instead of exiting at once.
  - AC-001: Given a schedule run whose task has just ended, when the worker list is read, then
    the run's worker is still up and idle.
  - AC-002: Given `schedule_keep_s` has passed since the run ended and the worker is idle, when
    the worker list is read, then the run's worker has exited.
- R-002: The keep is one hour unless config.toml says otherwise; `0` ends the worker at once,
  as before.
  - AC-003: Given a config.toml with no `schedule_keep_s`, when it is read, then the keep is
    3600 seconds.
- R-003: A kept worker that is busy when its keep runs out is not ended then; it gets another
  full keep from that moment.
  - AC-004: Given a kept worker given a task that is still running when the keep runs out, when
    the worker list is read just after, then the worker is still up; and once the task ends and
    another keep passes idle, it has exited.

- R-004: A run that ended is never shown as running again.
  Why: an agent that ended at once was recorded as done before its run was marked running, so the run
  looked stuck.
  - AC-005: Given a run whose work ended before its start was recorded, when the start is recorded, then
    the run keeps how it ended, and its worker and task.

## Assumptions

- AS-001: A kept worker counts as a live worker, so fleetosd does not idle-exit while one is up.
