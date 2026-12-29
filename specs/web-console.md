# Web console

The page of `fleetos console --web`, redesigned from the mockup 兴来大人 approved on 2026-12-29: what
needs you on the left, the agents at work beside it on a map, and one box at the bottom to say
something. It replaces the seven tabs of DESIGN.md 16.22.

## One state for each piece of work

`board.rs` works out the state once, from what the daemon stores. The terminal console takes it over in
its own spec.

```mermaid
stateDiagram-v2
    [*] --> Working: work is given
    Working --> NeedsYou: asks to run something
    NeedsYou --> Working: allowed or denied
    Working --> Checking: its check runs
    Checking --> Working: check failed, goes on
    Checking --> ToReview: check passed
    Working --> ToReview: finished
    Working --> Failed: could not do it
    ToReview --> History: Accept
    Failed --> History: Dismiss
    ToReview --> Working: told what to change
    Failed --> Working: run again
```

## Requirements

### What needs you

- R-001: The panel "needs you" lists, and only these: open approvals, schedules an agent proposed, a
  schedule whose last run failed, and work the person gave that finished or failed.
  An approval the agent's lead may answer too is held back for its first 60 seconds.
  Why: 219 of 268 tasks in the real store were given by agents. The one who gave the work checks it.
  A lead mostly answers within seconds, and an entry that comes and goes only disturbs.
  - AC-001: Given a finished task given by an agent, when the board is made, then it is not listed.
- R-002: Finished or failed work stays there until the person accepts or dismisses it, also over a
  restart of the daemon.
  Why: shop-tests-check failed three days in a row and no screen kept saying so.
  - AC-002: Given a finished task the person gave, when it is accepted and the daemon restarts, then it
    is not listed, and History has it.
- R-003: Runs of one schedule that failed after each other are one entry, with their number and the
  reason. A run that goes well ends it.
  - AC-003: Given three failed runs, when the board is made, then there is one entry saying 3 runs.
- R-004: Work that finished before this version counts as handled. A failing schedule does not.
  - AC-004: Given a store of an older version with finished tasks, when it is opened, then none is
    listed as to review.
- R-005: Only the person may mark work as handled.
  - AC-005: Given an agent's call, when it marks a task as handled, then it is refused.

### The views

- R-006: "Now" shows each live agent as a card under the one that gave it work. A session FleetOS did
  not start says "Open", because FleetOS cannot see whether it works.
- R-007: "Last hour" shows when each worker worked, waited for the person, was checked and ended.
- R-008: "Automations" shows each schedule over 3 days back and 4 ahead: its real runs, and the times it
  comes due. Dragging a coming run changes the time of a schedule that has one time of day.
  - AC-008: Given a schedule on weekdays at 09:00, when its time is changed to 13:15, then it runs on
    weekdays at 13:15, and its past runs and prompt are unchanged.
- R-009: "Computers" shows this computer and each paired one with its workers, and says when one is
  offline or does not let this one see its work.
- R-010: History holds handled work, scripts, and everything that happened. Usage counts the tokens of
  turns that ended in the last 24 hours.
  Why: "tokens today" was the sum of each worker since it started.

### Acting

- R-011: The box at the bottom gives new work to a new worker, now or on a schedule, or tells an agent
  something. It reads a time such as "every weekday at 8" from the words, and shows it before sending.
- R-012: "Allow every <tool> call in this task" answers the request with `for_task` (DESIGN.md 16.33).
  The button names the tool, because it allows all of that tool's calls and not only this one.
- R-018: The box chooses the agent by its mark and name, and then a tier or one model and an effort,
  from what that agent offers on the computer the work goes to. When it cannot say, because it is
  signed out for example, the page says so and what to do.
  - AC-018: Given a model and an effort chosen in the box, when the work starts, then the agent runs
    with them.
  - AC-021: Given Claude signed out or AgentOS without a model, when the page asks for its models, then
    it gets the reason, with a status no proxy replaces by a page of its own.
- R-021: With several computers the box names the one the work goes to. On a server's page that is a
  joined laptop until the person chooses. One picks the computer first and then sees only its folders
  and agents, a few folders at a time, can search them, and can type the path of any other. Start on an agent that cannot work there shows why instead.
  Why: the box aimed at the server, where no agent was signed in, and only said "502"; and one list of
  every folder on every computer was a long scroll.
- R-020: Everywhere the page names an agent, its mark stands before the name. A kind without a mark of
  its own shows its first letter.
- R-019: Every list the page opens has the same look and keys; none is the browser's own.
- R-013: The page never shows a control that does nothing.

### Behaviour

- R-014: An update changes only what changed: selected text, scroll, focus and typed text stay.
- R-015: The page follows the daemon's events and has no timer that asks for changes.
- R-016: Text from agents enters the page only as text, never as markup.
- R-017: It works at 1440, 1180 and 390 pixels wide, dark and light, without cut-off text.

## Out of scope

Plans of several steps, triggers other than time, and Reviewing hunk by hunk: CodeOS does that. Who may
open the page is `specs/console-access.md`.
