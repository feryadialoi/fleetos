# Go back in a conversation

The person goes back to something they said, changes it, and the agent goes on from there. Asked for by 兴来大人
on 2027-01-01.

```mermaid
flowchart LR
    turn[A turn starts] --> keep[Files kept as they are]
    back[Go back to here] --> now[Files of now kept too] --> files[Files as they were]
    files --> can{Can the agent go back in its session?}
    can -->|yes| fork[Its session, cut there]
    can -->|no| new[A new session that gets the earlier conversation]
```

## Requirements

- R-001: Before each turn of a worker in a git folder its files are kept, without touching the index, the
  branches or the files, and without what git ignores. It keeps the last 50 of a worker.
  - AC-001: Given a folder with staged, changed and new files, when a turn starts, then `git status` is the same
    before and after, and all three kinds are kept.
- R-002: At each message of the person is "Go back to here". It says before which files will change, and puts
  the message in the box to be changed and sent.
- R-003: Only files this agent changed since are put back. One that somebody else changed since is left and named.
  - AC-002: Given a file the agent changed and one the person changed after it, when one goes back, then the first
    is as it was and the second is untouched.
- R-004: It is refused while the agent works, and while another agent works in the same folder.
- R-005: Going back can be undone until the next message: files and conversation are as before.
  - AC-003: Given a rewind, when it is undone, then each file has the bytes it had.
- R-006: The agent knows nothing of what came after. Where its program can cut its session that is used, and else a
  new session gets the earlier words of both, at most 20,000 characters, the latest ones.
  - AC-004: Given three messages, when one goes back to the second, then what the agent gets next has the first
    and its answer and nothing of the second or third.
- R-007: Commits, pushes and what was done outside the folder stay. The page says so.
- R-008: Outside git only the conversation goes back, and the page says so.

## API

`rewind` (only the human): `{op: "look", task, seq}` gives `{files: [path], left: [{path, why}], kept: bool, why}`;
`{op: "go", task, seq}` gives `{text, undo}`; `{op: "undo", undo}`.
