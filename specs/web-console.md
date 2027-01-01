# Web console

The page of `fleetos console --web`, redone from the mockup 兴来大人 approved on 2026-12-30: a list of
the work on the left, and what is chosen in it, or new work, on the right. It replaces the map with
floating windows of 2026-12-29, which showed who is connected to whom but not what to do. R-032 to R-048 are
from the mockup approved on 2027-01-01 (Work page, graph, going back, Computers), and are not built yet.
An agent's page is `specs/conversation.md`, pages agents make are `specs/pages.md`.

```mermaid
flowchart LR
    list[The list: needs you, working now, your turn, quiet] -->|choose one| page
    list -->|New work| new[What, where, who, when]
    new -->|Start| page[Its page: conversation, tool calls, changes, pages, terminal]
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
- R-032: An open request is called by what the agent says it does ("Run the checkout tests"), with the work
  it is for, its folder and how long it waits. The page says that these are the agent's own words. An
  agent that gives no description is called by its command.
  Why: the row said "Wants to run cd /Users/…" and was cut off, so it had to be opened to be understood.
  - AC-035: Given a request whose call has a description, when the board is made, then the request has the
    description and the command, each on its own; without a description it has the command only.
- R-033: A request can be answered in the list only when its whole command stands there: one line of at most
  60 characters. Any other says that it is too long to show and is answered on its page, where the whole
  command is. A question an agent asks is answered on its page.
  Why: the description is the agent's claim. Nobody should allow a command they could not read.
  - AC-036: Given a command of 60 characters, one of 61 and one of two lines, when the board is made, then
    only the first can be answered in the list.

### The views

- R-034: Above the list one line says how many entries need the person, how many agents work and how much was
  done today. Today is the day of the browser. "Done" is work that finished well and waits for nobody; it opens
  History. The number counts all of it, also what History no longer lists.
  - AC-037: Given 90 tasks done today and one that waits to be reviewed, when the board is made, then it says 90.
- R-035: A row of working work says what its agent does now and in which folder. The computer is named only when
  the page shows more than one. A session whose steps FleetOS cannot see says that they show in its own
  window.
  Why: with one computer, each row ended in the same computer name and said nothing of the work.
  - AC-038: Given a session FleetOS does not hold and a worker with a step, when the board is made, then the
    first is marked as one without steps and the second has its step in words.
- R-036: The page of an agent shows each thing once: a command that waits for an answer stands in its request
  and not again under what the agent says or did. Model, folder, who gave the work, what changed and the name
  in FleetOS stand in a column beside the work, and under it on a narrow page.
  Why: one long command stood on the page three times.
  - AC-039: Given a worker with an open request, when its work is read, then the steps do not have that request;
    once it is answered, they have it with the answer.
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

### The graph

- R-038: "Work" is shown as a list or as a graph. It opens on the list the first time, and then on what this
  browser used last. What needs the person stands beside the graph, and on a narrow page its number does.
  Why: the map of 2026-12-29 showed who is connected to whom and not what to do.
- R-039: A line goes from who gave work to who does it, beginning at the person. A dashed line with its words is a
  question between two agents that has no answer yet. Each node says in words its state and what it does;
  a request that can be answered in the list (R-033) can be answered on its node.
  - AC-040: Given a lead with two workers and an open ask between two agents, when the graph is made, then it
    has a line from the person to the lead, two from the lead, and one dashed.
- R-040: It goes from left to right or from top to bottom, as the person chooses; this browser keeps the choice.
  At first a wide page goes from left to right and a narrow one from top to bottom. On a narrow page top
  to bottom is one column that fits the width.
- R-041: Nodes stand in the order the work was given, whatever their state, and an update moves no node that
  did not change its size or its team.
  Why: a graph sorted by state puts another agent under the pointer when one is answered.
  - AC-041: Given a graph, when a request is answered, then the order of the nodes is the same.
- R-042: Choosing a node opens its page beside the graph and dims what is not its lead or worker. The graph is
  moved by dragging and made larger and smaller with the wheel, two fingers, and buttons. Some of it always
  stays in sight.

### Going back

- R-043: Each place has an address: a view, what is chosen in it, its tab, a computer's settings, History.
  Opening that address, also after a reload, shows that place. One that is gone opens its list and says so.
  - AC-042: Given the address of an agent's changes, when the page is reloaded, then it shows these changes.
- R-044: The browser's Back and Forward go through the places in order, also by a swipe. Changing a tab or
  closing something that was opened adds no step. Coming back, scroll and text not yet sent are as they were.
  - AC-043: Given the list scrolled down, when an agent is opened and Back is used, then the list is
    where it was.
- R-045: A page opened from another one has a button that names it: "Back to Server". On a narrow page each page
  that was opened has one.

### Computers

- R-046: The page of a computer has, in this order: what is wrong there and the command that helps, with a
  button to copy it; what works there; the agents that can be used there; its settings in words.
  What is wrong is: it is offline, with since when and how many messages wait for it; an agent is signed out;
  its FleetOS is older than the page. The list says it under the computer's name.
  Why: the page began with settings, and what to do about a signed-out agent had to be known.
  - AC-044: Given an offline computer with two messages waiting, when the board is made, then it has both facts.
  - AC-045: Given an agent signed out on a computer, when it signs in and is checked again, then it is ready
    without a reload.
- R-047: Its settings (R-026, R-027) are changed on a page of their own, each saved at once and said to be.
- R-048: "Add a computer" is a page with the steps: install FleetOS, `fleetos login` with this page's address,
  allow it. The computer shows up in the list by itself.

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
- R-037: What can be pressed looks like it: a button, a row or a card, never text alone. What opens and closes
  something is a button that says so in words ("Show command", "Hide command"), never an arrow.
  Why: 兴来大人 does not like arrows that fold, nor text that can be pressed but looks like plain text.

### Behaviour

- R-014: An update changes only what changed: selected text, scroll, focus and typed text stay.
- R-015: The page follows the daemon's events and has no timer that asks for changes.
- R-016: Text from agents enters the page only as text, never as markup.
- R-017: It works at 1440, 1180 and 390 pixels wide, dark and light, without cut-off text.

## Out of scope

Reviewing hunk by hunk: CodeOS does that. Who may open the page is `specs/console-access.md`, plans of
several steps are `specs/plans.md`, and what starts an automation besides a time is `specs/triggers.md`.
