# Pages made by agents

An agent shows something as a page: a report, a mockup, a comparison. FleetOS keeps it and serves it where
the person opens the web console, from any device. 兴来大人 asked for it on 2027-01-01, because Claude
artifacts work for one kind of agent only. Approved from the mockup on the
same day. Built as below.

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

`publish` (any agent or the human): `{as, name, title, html}`. A page over 1 MiB goes in parts, each with the same `id`, its
number `part` from 0, and `last` on the final one; parts out of order, or after a restart of fleetosd, are refused with
`upload_lost` and nothing is kept. It gives `{id, version, title, url}`. Between computers it goes as the mesh request
`page_publish`, and the server adds the computer's label to the team and the maker, so a laptop cannot overwrite a page kept
by the server.

`pages` (only the human): `{op: "list"}` gives `[{id, title, name, by, project, host, at, version, shared}]`;
`{op: "get", id | secret, version, html}` gives the page, its `versions`, the `shown` version and its `link` when shared
(`html: false` leaves the text out; a secret always shows the newest version); `{op: "share", id, on}` gives `{link}`;
`{op: "remove", id}`. Web: `GET /page/<id>` with the session (a console opened with a key asks `POST /api/page/ticket` for a
5 minute ticket for that one page and opens `/page/<id>?k=<ticket>`), `GET /p/<secret>` without one.

Events: `page` with `{id, title, version}` on the maker's task when a version is made, and `page` with `{id, change}` when
the person shares, unshares or deletes, so a second browser reads it again. The console stream tells a browser `pages: true`
when one comes. Command: `fleetos publish <file> [--title] [--name]`. Tool: `fleetos_publish {file | html, name}`.

## What it cannot stop

A page is given no cookie, no key and no way out, but the browser lets a page send its own frame or window somewhere else
(`location = ...`). It carries only what the page already holds, no cookie (the origin is opaque) and no referrer.

## Out of scope

Pages with several files, pages that keep data, comments by others, and addresses of one's own.
