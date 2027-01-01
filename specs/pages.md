# Pages made by agents

An agent shows something as a page: a report, a mockup, a comparison. FleetOS keeps it and serves it where
the person opens the web console, from any device. 兴来大人 asked for it on 2027-01-01, because Claude
artifacts work for one kind of agent only. Approved from the mockup on the
same day. Not built yet.

```mermaid
flowchart LR
    any[Any agent, on any computer] -->|fleetos publish, or fleetos_publish| d[fleetosd there]
    d -->|mesh, when it joined a server| s[fleetosd of the page]
    s --> db[(Pages and their versions)]
    db -->|signed in| me[The person]
    db -->|secret link, only when shared| other[Somebody else]
```

```mermaid
stateDiagram-v2
    [*] --> Private: published
    Private --> Private: a new version
    Private --> Shared: the person shares it
    Shared --> Shared: a new version
    Shared --> Private: made private, the link is dead
    Private --> [*]: deleted
    Shared --> [*]: deleted
```

## Requirements

### Publishing

- R-001: `fleetos publish <file> [--title <title>] [--name <name>]` and the tool `fleetos_publish` give an HTML
  file to FleetOS and answer with its address. Both do the same, so an agent without MCP can publish too.
  - AC-001: Given a worker of a kind without MCP, when it runs the command, then the page is listed with the
    worker as its maker.
- R-002: The same name from the same agent, or from its lead or worker, is a new version at the same address.
  The last 20 versions stay. An open page shows the new one by the daemon's event, without a timer.
  - AC-002: Given a published page, when it is published again, then the address is the same and the
    version is 2.
  - AC-003: Given a page of another team with that name, when it is published, then it is a page of its own.
- R-003: A page is one file of at most 5 MiB, with its styles, scripts and pictures inside. A larger one, or one
  that is no HTML, is refused with the reason.
- R-004: A page made on a joined computer is kept by the server it joined, and stays when that computer is
  off. Without a server, this computer keeps it.
  - AC-004: Given a joined computer that went offline, when its page is opened, then it is shown.

### Who sees it

- R-005: A page is private: it needs the same sign-in as the console.
- R-006: Only the person shares a page, makes it private, or deletes it. The link of a shared page has at
  least 128 random bits, needs no sign-in, and is not found by search engines. Made private again, the
  link is dead, and a later one is new.
  - AC-005: Given an agent's call, when it shares a page, then it is refused.
  - AC-006: Given a shared page made private, when its link is opened, then the answer is the same as for a
    link that never was.

### Kept apart from the console

- R-007: A page is code of an agent and is not trusted. It is always served with `Content-Security-Policy:
  sandbox allow-scripts`, so that it has no origin of its own: it cannot read the console, its
  session or other pages, and cannot call FleetOS. This holds inside the console and opened by itself.
  Why: one page on the console's origin could allow commands in the person's name.
  - AC-007: Given a page that calls `/api/call` and reads `document.cookie` and `localStorage`, when it is
    opened by itself by a signed-in person, in a real browser, then each of them fails.
- R-008: A page loads nothing from other servers and sends nothing to them.
  Why: a page that was told to by what the agent read could carry the person's data away.
  - AC-008: Given a page with an outside picture, script, form and `fetch`, when it is opened, then no request
    leaves the browser.

### On the page

- R-009: "Pages" lists them, newest first, with their maker and whether they are shared. The conversation of
  the maker has the page where it was made (conversation R-001).
- R-010: A page has a box that asks its agent for a change. It reaches the agent with the page's name.
  It is not shown when the agent is gone.

## API

`publish` (any agent or the human): `{as, name, title, html}` (sent in parts of at most 1 MiB with `id` and `last`)
gives `{id, version, url}`. `pages` (only the human): `{op: "list"}` gives `[{id, title, name, by, project, host, at, version,
shared}]`; `{op: "get", id, version}`; `{op: "share", id, on}` gives `{link}`; `{op: "remove", id}`. Web: `GET /page/<id>` with the
session, `GET /p/<secret>` without one. Event `page` with `{id, title, version}` on the maker's task.

## Out of scope

Pages with several files, pages that keep data, comments by others, and addresses of one's own.
