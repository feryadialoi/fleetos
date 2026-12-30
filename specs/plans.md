# Plans

One goal, split into steps that agents work on, some at the same time. The person sees the plan and
changes it before anything starts, and gets one branch to review at the end.

What makes it FleetOS's own: the plan is a picture of the work, not a chat. Each step is a card at
its place, the lines say what waits for what, and the same cards show the agents at work.

## Flow

```mermaid
sequenceDiagram
    actor P as Person
    participant W as Console page
    participant D as fleetosd
    participant A as Agents
    P->>W: a goal, "Plan it first"
    W->>D: plan add
    D->>A: one agent reads the project and proposes steps
    A-->>D: steps as JSON
    D-->>W: plan ready
    P->>W: changes steps, or says what to change
    P->>W: Start
    loop until every step is done
        D->>A: each step whose steps before it are done, in its own copy
        A-->>D: report, its check passed
        D->>D: merge the step into the plan's branch
    end
    D-->>W: plan done, one branch to review
```

```mermaid
stateDiagram-v2
    [*] --> planning: a goal is given
    planning --> ready: steps proposed
    planning --> failed: no usable steps
    failed --> planning: tried again
    ready --> planning: told what to change
    ready --> running: Start
    running --> stuck: a step failed and nothing else can go on
    stuck --> running: tried again, or skipped
    running --> stopped: Stop
    stopped --> running: Go on
    running --> done: every step done or skipped
    done --> [*]: Accept
```

## Requirements

### Making a plan

- R-001: The person gives a goal, a folder and an agent, and gets a plan: a short name and 1 to 12
  steps, each with a title, what to do, the steps it waits for, and optionally a check and a tier.
  - AC-001: Given a goal, when the planning agent answers with steps, then the plan is ready with
    these steps, and no step has started.
- R-002: The agent that plans works in a copy that is thrown away, so planning changes nothing in the
  person's folder. Without git it is told to change nothing.
- R-003: Steps that cannot work (none, more than 12, one that waits for a step that does not exist, or
  steps that wait for each other) are never shown as a plan. The planning agent is told what is wrong
  once, and after that the plan has failed and says why.
  - AC-003: Given an agent that answers twice with steps that wait for each other, when it has ended,
    then the plan has failed, with that reason.
- R-004: Before the start the person can change the title, the work, the agent, the check and what a
  step waits for, add and remove steps, or say in words what to change, which plans again.
  - AC-004: Given a ready plan, when its steps are changed to ones that wait for each other, then the
    change is refused and the plan stays as it was.
- R-005: Only the person makes, changes, starts and stops plans.
  Why: a plan starts agents with the person's own rights.
  - AC-005: Given a call by an agent, when it starts a plan, then it is refused.

### Running it

- R-006: A step starts when every step it waits for is done or skipped. At most 3 steps of a plan run
  at once.
  - AC-006: Given a plan where B and C wait for A, when A is done, then B and C run at the same time,
    and neither had started before.
- R-007: In a git repository each step works in its own copy, on a branch that starts from the plan's
  branch. When it is done FleetOS commits what the agent left uncommitted, merges the step into the
  plan's branch and removes the copy. The person's own checkout and branches are never changed.
  Why: agents at the same time in one folder overwrite each other; one branch is one review.
  - AC-007: Given two steps that ran at the same time and changed different files, when the plan is
    done, then its branch has both changes, and the person's folder is as it was.
- R-008: When a step does not merge, its own agent is asked to bring in the plan's branch and settle
  the conflict, and then it is merged. If it still does not merge the step has failed.
  - AC-008: Given two steps that changed the same line, when the second is done, then its agent is asked
    to settle the conflict, and the plan's branch has the settled text.
- R-009: In a folder without git the steps work in the folder itself, one after the other.
- R-010: A step's agent is told the goal, its own work, and what the steps it waits for reported.
- R-011: A failed step stops only the steps that wait for it. The person can try it again, also with a
  word on what to do differently, or skip it.
  - AC-011: Given a failed step that is tried again and then works, when the plan goes on, then the
    steps after it run and the plan is done.
- R-012: Stop stops the agents at work and starts no more. Go on carries on with what is left.
- R-013: A plan survives a restart of the daemon. A step that was cut off has failed and says so.
  - AC-013: Given a running plan, when the daemon restarts, then the plan is there with its done steps
    done and the step that was cut off to be tried again.
- R-014: A step's agent ends when its step is done.

### On the page

- R-015: "Several agents" stands beside "One agent" in New work. The button then says "Make the plan",
  and the line beside it that nothing starts before the person agrees.
- R-016: A plan is a team in the list of work, with the agents of its steps under it. Its page draws the
  steps in columns: a step stands right of the steps it waits for, with a line from each. Finished
  plans are in History.
- R-017: "Needs you" lists a plan that is ready, one with a failed step and one that is done, each once. The
  tasks of its steps are not listed on their own; what its agents ask to run is.
  - AC-017: Given a plan that is done, when the board is made, then "needs you" has one entry for it
    and none for its steps.
- R-018: A done plan shows its branch, what changed on it, and how to take it. FleetOS never merges it
  into a branch of the person.
- R-019: The list of work shows the agents of a plan under that plan.
- R-020: A plan on a joined computer works the same from the server's page. A computer whose FleetOS
  is older still shows its other work.

## Out of scope

Plans started by a trigger or at a time, plans across computers, plans proposed by agents, and plans
in the terminal console (its own spec comes next).
