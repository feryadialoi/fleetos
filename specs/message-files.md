# Pictures and files in a message

The person gives an agent a screenshot or a file with what they say. Asked for by 兴来大人 on 2027-01-01.

## Requirements

- R-001: A picture or file is added to a message by pasting, dropping or choosing it, also on a phone, and in
  "New work". Each is shown with its name before it is sent and can be taken out.
- R-002: It is kept on the computer of the agent, in a folder of its own under FleetOS's home that the agent may
  read without asking, and the message names its path. So it works for each kind of agent.
  - AC-001: Given a worker of any kind, when a picture is sent with a message, then the message has a path and
    the file there has the same bytes.
  - AC-002: Given a worker that asks before each step, when it reads that file, then nobody is asked.
  - AC-003: Given an agent on a joined computer, when a file is sent, then the path is one on that computer.
- R-003: At most 10 files of 10 MiB each. A name is cleaned: it has no folder in it and hides nothing.
  - AC-004: Given the names `../../x`, `.zshrc` and one of 300 characters, when they are kept, then all are
    inside the message's own folder, and no name begins with a dot.
- R-004: The conversation shows the pictures. They are sent to the page as what they are and never run.
  - AC-005: Given an SVG or HTML file, when the page asks for it, then it comes as a download.
- R-005: They go when the task is forgotten (`fleetos prune`).

## API

`files` (only the human): `{op: "put", name, data}` (base64, up to 1 MiB, with `id` to go on with one, `last: bool`)
gives `{id}`; `{op: "get", id, from}` gives `{name, type, data, last}`. `steer`, `dispatch` and `send` take
`files: [id]`; the event of the message has `files: [{id, name, type, size}]`. Web: `POST /api/file?agent=`,
`GET /api/file?id=`.
