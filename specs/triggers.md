# Triggers

An automation starts at a time, or when something happens: CI fails, a pull request opens, a commit
lands, or files change. FleetOS is told about each; it never asks at an interval.

## How GitHub tells a laptop

```mermaid
sequenceDiagram
    participant G as GitHub
    participant S as FleetOS on the server
    participant L as FleetOS on a laptop
    G->>S: POST /hook/github, signed
    S->>S: check the signature with the repository's secret
    alt the laptop is connected
        S->>L: the event, over the mesh
    else it is asleep
        S->>S: keep it, at most a day
        L-->>S: connects
        S->>L: the kept events
    end
    L->>L: start the automations of that repository
```

## Requirements

### What starts a run

- R-001: An automation has a time or one trigger: `ci_failed` (a GitHub Actions run failed),
  `pr_opened` (a pull request opened or became ready for review), `commit` (a new commit on the branch
  that is checked out) or `files` (files of the folder changed, all or those a pattern names).
  - AC-001: Given an automation on `commit`, when a commit is made in its folder, then one run starts,
    and its agent is told which commit.
  - AC-002: Given an automation on `files` with the pattern `*.md`, when a `.txt` file changes, then
    nothing runs, and when a `.md` file changes, then one run starts.
- R-002: `commit` and `files` come from the system's own file events, never from a timer that looks.
- R-003: Files git ignores, and git's own files, do not count as changed.
- R-004: What a run itself changes does not start the next run of `commit` or `files`.
  Why: an agent that fixes files would start itself for ever.
  - AC-004: Given an automation on `files` whose run changes a file, when the run has ended, then no
    second run starts.
- R-005: Events of GitHub that come while a run goes wait and run after it, one by one. A newer event
  about the same branch or pull request takes the place of a waiting one.
  - AC-005: Given a run that goes, when two pull requests open, then both are run after it.
- R-006: At most 6 runs of one trigger start in an hour. More are recorded as skipped and the person
  is told.
  Why: a fix that fails CI again would start the next fix without end.
  - AC-006: Given six runs of a trigger in this hour, when one more event arrives, then it is recorded
    as skipped.
- R-007: Events that wait survive a restart of the daemon.
  - AC-007: Given an event that waits for a run, when the daemon restarts, then it runs.

### GitHub

- R-008: The server takes an event only with a signature made with the secret of its repository. Any
  other call gets the same refusal, whatever is wrong with it.
  - AC-008: Given an event with a wrong signature, or for a repository without a secret, when it
    arrives, then it is refused and nothing runs.
- R-009: A pull request, or a CI run of one, from outside the repository starts nothing. Nor does a
  pull request whose author is not an owner, member or collaborator.
  Why: anybody can open one on a public repository, and would start an agent on the person's laptop.
  - AC-009: Given a pull request from a fork, when its signed event arrives, then nothing runs.
- R-010: The agent is told what happened as facts: the workflow, branch, commit, number and address.
  A title written by others is marked as data and not instructions.
- R-011: The run of a GitHub trigger works in its own copy, on a new branch from the branch the event
  is about, never in the person's checkout. The branch is
  fetched first, and a copy without changes is removed afterwards. A command cannot have such a trigger,
  because it runs in the folder itself.
- R-012: An event for a computer that is not connected is kept for a day and given when it connects.
  - AC-012: Given a computer that is offline, when an event arrives and the computer connects, then
    it gets the event once.
- R-013: Connecting a repository is one press on the server's page. The computer with the folder asks
  GitHub with its own `gh`. Until then the automation says that GitHub does not tell it yet. When it
  cannot be connected, the page says why.
  - AC-013: Given a repository that is not connected, when it is connected, then `gh` is asked to make
    a webhook with the server's address, and the secret is in no argument of a process.

### On the page

- R-014: New work offers the triggers beside the times, and hears "when CI fails" and "when a pull
  request opens" in the words.
- R-015: "Automations" shows a trigger's past runs on the same days as the others and says in words what
  it waits for, instead of coming times.
- R-016: An automation proposed by an agent can have a trigger, and also waits for the person's yes.
  - AC-016: Given an agent, when it proposes work for each commit with `fleetos_schedule`, then it is
    listed as proposed, and a commit starts nothing.

## Out of scope

Other events and other senders than GitHub, a trigger that starts a plan, and scripts on a trigger.
