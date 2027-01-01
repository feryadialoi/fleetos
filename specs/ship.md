# From work to pull request

What an agent changed is committed, pushed and made a pull request from its page, and what fails there goes
back to the agent. Asked for by 兴来大人 on 2027-01-01. It uses the git and `gh` of the computer the work is on,
with the accounts they have.

```mermaid
stateDiagram-v2
    [*] --> Changed: the agent changed files
    Changed --> Committed: Commit
    Committed --> Open: Open pull request
    Open --> Failing: a check fails
    Failing --> Open: sent to the agent, it fixes and pushes
    Open --> Passing: all checks pass
    Passing --> Merged: on GitHub
```

## Requirements

- R-001: "Changes" says on which branch the work is, what is not committed, what is not pushed, and its pull
  request with its checks. Without git, a remote on GitHub, or `gh` signed in, it says which one is missing.
- R-002: "Commit" shows the message and the files first, and both can be changed. The message starts as a draft
  from the title of the work and what the agent reported. Only files this agent changed are chosen at first.
  - AC-001: Given a folder where the agent changed one file and the person another, when it is committed as
    offered, then the commit has only the agent's file, and the other is as it was.
- R-003: Nothing is committed on or pushed to the default branch, `main` or `master`. There a new branch is made
  first, and its name is shown before.
  - AC-002: Given work on `main`, when it is committed, then `main` is where it was and a new branch has the commit.
- R-004: "Open pull request" shows title, text and the branch it goes to, pushes the branch and opens it, as
  a draft when chosen. It never pushes with force.
  - AC-003: Given a remote branch that has commits this one has not, when it is pushed, then it is refused and said why.
- R-005: Files that look like secrets (`.env`, private keys, `*.pem`) are not chosen, and are named.
  - AC-004: Given a changed `.env`, when the commit is offered, then it is not chosen and the page says so.
- R-006: The checks of an open pull request are shown as they change: by GitHub's webhook on a server that
  has one (specs/triggers.md), else by `gh pr checks --watch` while the page shows them.
  Why not without asking GitHub: it tells changes only to a server it can reach.
- R-007: "Send to the agent" gives the agent the failed checks with the last 200 lines of their logs, or the open
  review comments with file and line. It goes as a message of the person and says that it is text from GitHub.
  Why: a comment there is written by anybody, and is not an order of the person.
  - AC-005: Given a pull request with a failed check and one that passed, when they are sent, then the message
    has the log of the failed one only.
- R-008: Only the person does any of this on the page. Merging is done on GitHub.
  - AC-006: Given an agent's call, when it commits or opens one through it, then it is refused.

## API

`ship` (only the human): `{op: "state", task}` gives `{branch, default, repo, files: [{path, state, mine, secret}],
unpushed, missing: null | "git" | "remote" | "gh", why, draft: {message, branch}, pr: null | {number, url, title, state,
draft, checks: [{name, state, url}], comments: [{by, path, line, text}]}}`; `{op: "commit", task, message, paths, branch}`
gives `{commit, branch}`; `{op: "open", task, title, body, base, draft}` gives `{number, url}`; `{op: "send", task, what:
"checks" | "comments"}` gives `{message}`; `{op: "watch", task, on: bool}`. Event `ship` on the task when something changed.
