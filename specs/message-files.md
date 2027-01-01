# Pictures and files in a message

The person gives an agent a screenshot or a file with what they say. Asked for by 兴来大人 on 2027-01-01.

## Requirements

- R-001: A picture or file is added to a message by pasting, dropping or choosing it, also on a phone, and in
  "New work". Each is shown with its name before it is sent and can be taken out.
- R-002: It is kept on the computer of the agent, in a folder of its own under FleetOS's home, and the message
  names its path. So it works for each kind of agent. A worker that it was sent to reads it without asking; no
  other worker does.
  - AC-001: Given a worker of any kind, when a picture is sent with a message, then the message has a path and
    the file there has the same bytes.
  - AC-002: Given a worker that asks before each step, when it reads that file, then nobody is asked.
  - AC-003: Given an agent on a joined computer, when a file is sent, then the path is one on that computer.
- R-003: At most 10 files of 10 MiB each. A name is cleaned: it has no folder in it and hides nothing.
  - AC-004: Given the names `../../x`, `.zshrc` and one of 300 characters, when they are kept, then all are
    inside the file's own folder, and no name begins with a dot.
- R-004: The conversation shows the pictures. They are sent to the page as what they are and never run.
  - AC-005: Given an SVG or HTML file, when the page asks for it, then it comes as a download.
- R-005: They go when the task is forgotten (`fleetos prune`). One sent to a session, which has no task, goes
  with the next prune after 30 days, and one never sent after a day.

## API

`files` (only the human): `{op: "put", name, data}` (base64, up to 1 MiB, with `id` to go on with one, `last: bool`)
gives `{id}`, and with `last` also `name`, `type` and `size`; `{op: "get", id, from}` (a byte offset) gives
`{name, type, data, last}`. `steer`, `dispatch`, `send` and `approve` (with its note) take `files: [id]`; the event
of the message has `files: [{id, name, type, size}]`. Files of a `send` stay on this computer, so a paired computer
that did not join takes none. Web: `POST /api/file?agent=|host=&name=` with the bytes as the body;
`GET /api/file?id=&agent=|host=`; `/api/tell` and `/api/start` take `files: [id]`. Work that is scheduled, planned
or waits for a trigger takes none.
