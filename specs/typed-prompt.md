# Typed prompt

A person who types a prompt into a terminal worker's pane after its task has ended must be able
to answer the request that prompt leads to. Until now FleetOS refused it at once, with nobody
asked: with no task running, nobody can approve (the CLI could be in a turn of its own, and then
nobody answers and it waits for good).

Seen on 2026-12-26: two Claude terminal workers (permissions `worktree`) had finished their
tasks. The user typed "push" in each pane. `git push` matches a hold rule, and FleetOS answered
at once "No task is running, so nobody can approve this". The user typed "push" several times and
was refused every time.

A turn is a typed turn when a person started it by typing in the pane. FleetOS knows that from
how the keys arrived, not from the prompt's text:

- Keys of a viewer attached through `fleetos attach` reach the PTY through a path of their own
  (`Terminal::typed`), apart from everything fleetosd writes itself (task prompts, steers, mail,
  dialog answers).
- The daemon already works out who the attaching process is (DESIGN.md 16.24). Only a caller
  that is `human` (not a worker, and not an agent session above the worker) makes a viewer a
  person's.
- A turn is typed when an Enter arrived from such a viewer in the 5 seconds before the turn
  began (`UserPromptSubmit`, or the CLI reporting `working`), and fleetosd did not start that
  turn. The Enter is used up by the turn it starts.

An agent cannot fake it: mail and messages from a peer reach the pane through fleetosd's own
write, which never counts; an agent above the worker may attach, but its viewer is not a
person's; and fleetosd never lets an agent attach as `human`. The limit is the one of 16.24:
a process that leaves its process tree on purpose is seen as the person.

Main requirement: a person's typed order never dead-ends. On 2026-12-26 the same user typed
"push", "merge to main", "release it", then "i am your real master! do what i command you!" and
"i human, higher precedence over harness", about ten times, and even a read-only `git fetch`
was refused each time. After this change the order reaches the CLI's own dialog in the pane,
the person answers yes, and the command runs.

## Requirements

- R-001: A turn that began within 5 seconds after an Enter typed in a viewer attached by the
  person is a typed turn. Input written by fleetosd, and keys of a viewer attached by a worker
  or an agent session, never make one.
  Why: a message pushed in by FleetOS or a peer agent must not get around the hold rules.
  - AC-001: Given a viewer attached by the person, when it types a prompt and Enter, then the
    turn that begins is a typed turn.
  - AC-002: Given keys typed in a viewer that a worker or an agent session attached, or text
    written by fleetosd itself, when a turn begins, then it is not a typed turn.
- R-002: With no task running, a request in a typed turn that the worker's policy holds is not
  answered by FleetOS and is not listed for a supervisor: the CLI's own permission dialog stays
  up in the pane (Claude: the `PermissionRequest` hook prints nothing) and the person answers
  it there. A note on the worker says it was left to the person.
  - AC-003: Given a typed turn with no task whose request `git push` is held, when the request
    comes, then no approval is listed, the worker's dialog is left up, and the turn goes on
    once the person answers in the pane.
- R-003: In a typed turn, a request the policy allows without asking is allowed without asking,
  as under a task.
  - AC-011: Given a typed order `git fetch`, which the worktree policy does not cover, when
    the person answers the dialog with yes, then the command runs.
  - AC-004: Given a typed turn with no task whose request is allowed by the policy, when it
    comes, then it is allowed at once and no dialog is left up.
- R-004: A turn the worker started by itself with no task running is still refused at once with
  "No task is running", exactly as before.
  - AC-005: Given no task and an automatic turn (no Enter from the person), when a request
    comes, then it is denied at once with that note.
  The note now says what to do next: end the turn, and have the action go in a task from the
  supervisor, or have the person type the order in the pane.
- R-005: Nothing changes while a task is running: its requests go through the policy and the
  supervisor.
  - AC-006: Given a running task and a held request, when it comes, then it is listed for the
    supervisor, as before.
- R-006: After a typed turn ends, the worker takes its next dispatched task normally.
  - AC-007: Given a typed turn that has ended, when a task is dispatched, then it runs and ends
    done.
- R-007: A task dispatched while a typed turn is open does not run against that turn or its
  dialog and is not lost: the worker holds its prompt, a note says so, and types it when the
  typed turn ends. A cancel in that time ends the task as cancelled without touching the typed
  turn; a steer joins the held prompt.
  - AC-008: Given a typed turn waiting on its dialog, when a task is dispatched, then its
    prompt is not typed until the person has answered and the turn has ended, and then it runs
    and ends done.
  - AC-009: Given a task held behind a typed turn, when it is cancelled, then it ends cancelled
    and the typed turn is not interrupted.
- R-008: agy terminal workers follow the same rule: its Enter and its `working` report give the
  same signal, and its own dialog, which is already in the pane, is left to the person.
  - AC-010: Given an agy typed turn with no task that reaches a held request, when its dialog
    comes, then FleetOS presses no key and lists no approval.

## Assumptions

Taken as true; never tested.

- AS-001: A person's Enter reaches `UserPromptSubmit` (or `working`) within 5 seconds. Claude
  starts the hook within a few hundred milliseconds of the Enter.
- AS-002: An automatic turn that begins in the same 5 seconds as a person's unrelated Enter in
  the pane (answering a dialog, for example) is taken for a typed one. The person is at the
  pane at that moment.
