# Web console

The page of `fleetos console --web`, redone from the mockup 兴来大人 approved on 2026-12-30: a list of
the work on the left, and what is chosen in it, or new work, on the right. It replaces the map with
floating windows of 2026-12-29, which showed who is connected to whom but not what to do.

```mermaid
flowchart LR
    list[The list: needs you, working now, your turn, quiet] -->|choose one| page
    list -->|New work| new[What, where, who, when]
    new -->|Start| page[Its page: work, changes, terminal]
    page -->|its lead| lead[The lead: who was asked what, what came back]
    lead -->|a worker| page
```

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

- R-006: "Work" is a list and one page beside it. The list has, in this order and only when there is
  something in them: what needs you, what works now, sessions whose turn ended in the last 12 hours ("Your
  turn"), stopped plans, and what is quiet. Quiet sessions and idle agents are closed at first and say how
  many. The page opens on what works now, and else on what waits for the person.
  Why: 兴来大人 watched a session on the other laptop and could not find it: the page opened on New work, and
  the list showed "home", "home 10", "home 11".
- R-029: A session is called what its agent calls it, and says since when it works or when it last did.
  Without a title it is "Session in <folder>" with when it was opened. Claude Code's own list of running
  sessions tells it, followed by file events; its hooks tell it where that list is missing. The page says
  which computer needs an update before its sessions have names.
  - AC-031: Given a session with a title that works, when the board is made, then it has that title, "Working"
    and when it was asked; after the turn it says "Your turn"; one only opened says "Open".
  - AC-034: Given a session file that changes, when the page reads the board next, then title and turn are new,
    without a hook or a timer.
- R-030: What an agent does is said in words, never as the raw call. A task that came as mail is called by
  what it asks, not by the mail's first line.
  - AC-033: Given a step whose call is JSON, also cut, when the board is made, then it shows the call's own
    description, or its command.
- R-031: Folders for new work come by their last use.
  - AC-032: Given folders used on different days, when the board is made, then the latest is first.
- R-022: A team is a lead with its workers under it: a session or a worker that gave work, or a plan.
  Finished workers of a team are closed at first and say how many.
  - AC-022: Given a worker whose task is finished, when the board is made, then its state is said as
    "Finished", and one that never had work says "Idle".
- R-023: The page of a lead says what each worker was asked and what came back. The page of a worker
  names its lead and goes to it.
  - AC-023: Given a worker with a finished task and a running one, when the board is made, then it has
    what it was asked, and nothing has come back yet; after the end it has the report's first line.
- R-024: An agent is named in words: `claude.fix-login` is "Fix login", a session
  has its title (R-029), `claude.shop.w2` is "shop worker 2". Its page gives the name for the terminal.
- R-025: The terminal of an agent is joined and left with buttons that say so, and it says that
  leaving does not stop the agent. A session FleetOS did not start says why it cannot be joined.
- R-008: "Automations" is a week, two days back and four ahead: each run stands in its day with its
  time and how it went in words, each coming one with its time. More than three in a day are one entry
  with their number. Pressing a run shows it, pressing a coming one changes its time. An automation's
  times are in the time of the computer it runs on.
  Why: dots needed a legend, and a browser that said UTC moved every time by seven hours.
  - AC-008: Given a schedule on weekdays at 09:00, when its time is changed to 13:15, then it runs on
    weekdays at 13:15, and its past runs and prompt are unchanged.
- R-009: "Computers" lists this computer and each joined or paired one, and says when one is offline or
  does not let this one see its work.
- R-010: History holds handled work, finished plans, scripts, and everything that happened. Usage counts
  the tokens of turns that ended in the last 24 hours.
  Why: "tokens today" was the sum of each worker since it started.

### The settings of a computer

- R-026: Each computer can be given a name of its own on the page, and the agent new work starts with
  there. Both are kept by the daemon whose page it is; addresses such as `claude.site@mac` stay.
  - AC-026: Given a joined or own computer, when it gets a name, then the board has it, also after a
    restart, and an empty one takes it away.
- R-027: The page sets, on this computer and each joined one: how many agents may be open at once in
  all and for one lead, what they may do without asking, and when idle ones are closed. It writes them
  to that computer's `config.toml` and leaves everything else in it as it was. They apply at once.
  - AC-027: Given a config with comments, when the page sets agents at once, then the comments are still
    there, the limit applies to the next start, and the daemon was not restarted.
  - AC-028: Given an agent's call, or "bypass", or a config that does not parse, when a setting is
    changed, then it is refused and the file is unchanged.
- R-028: `[workers] close_idle_s` closes an agent that had nothing to do for that long; 0, the default,
  never does. One whose work the person has not looked at stays, and so does one whose terminal is open.
  - AC-029: Given 1 second, when a worker finished its lead's work, then it is closed; when it finished
    the person's, then it stays until that is accepted.

### Acting

- R-011: "New work" asks what, where, who and when, and says in one sentence what will happen. It reads
  a time such as "every weekday at 8" from the words, and shows it before sending. "Several agents"
  makes a plan first (specs/plans.md). The page of an agent has a box to tell it something.
- R-012: "Allow every <tool> call in this task" answers the request with `for_task` (DESIGN.md 16.33).
  The button names the tool, because it allows all of that tool's calls and not only this one.
- R-018: New work chooses the agent by its mark and name, and then a tier or one model and an effort,
  from what that agent offers on the computer the work goes to. When it cannot say, because it is
  signed out for example, the page says so and what to do.
  - AC-018: Given a model and an effort chosen there, when the work starts, then the agent runs
    with them.
  - AC-021: Given Claude signed out or AgentOS without a model, when the page asks for its models, then
    it gets the reason, with a status no proxy replaces by a page of its own.
- R-021: The folders used last are one press away, each with its computer. For another one picks the
  computer first and then sees only its folders, can search them, and can type the path of any other.
  On a server's page a joined laptop comes first. Folders inside caches and temporary places are not
  offered. Start on an agent that cannot work there shows why instead.
  - AC-030: Given work done in a cache folder, when the board is made, then that folder is not offered.
  Why: the box aimed at the server, where no agent was signed in, and only said "502"; and one list of
  every folder on every computer was a long scroll.
- R-020: Everywhere the page names an agent, its mark stands before the name. A kind without a mark of
  its own shows its first letter. A mark is the one of the computer the agent is on.
- R-019: Every list the page opens has the same look and keys; none is the browser's own.
- R-013: The page never shows a control that does nothing.

### Behaviour

- R-014: An update changes only what changed: selected text, scroll, focus and typed text stay.
- R-015: The page follows the daemon's events and has no timer that asks for changes.
- R-016: Text from agents enters the page only as text, never as markup.
- R-017: It works at 1440, 1180 and 390 pixels wide, dark and light, without cut-off text.

## Out of scope

Reviewing hunk by hunk: CodeOS does that. Who may open the page is `specs/console-access.md`, plans of
several steps are `specs/plans.md`, and what starts an automation besides a time is `specs/triggers.md`.
