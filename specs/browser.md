# A browser to point in

The person sees a website an agent works on, points at a part of it, and says what should be different. Asked for
by 兴来大人 on 2027-01-01. Chrome runs on the computer of the agent, where the website is, and its picture is
on the page: so it also works from a phone and for a website only that computer can reach.

```mermaid
sequenceDiagram
    actor P as Person
    participant W as Page
    participant D as fleetosd of the agent's computer
    participant C as Chrome, without a window
    P->>W: opens localhost:3000
    W->>D: open
    D->>C: starts it with a new, empty profile
    C-->>W: each changed picture
    P->>W: Point, then a tap
    D->>C: what is there?
    C-->>W: its element, text, styles and a picture of it
    P->>W: Make it green
    W->>D: the message with these
```

## Requirements

- R-001: The page of an agent has "Browser". It opens an address, goes back, forward and again, and takes clicks,
  scrolling and keys. Pictures come when something changed, by Chrome's screencast and no timer.
- R-002: "Point" marks the part under the pointer. Choosing it puts into the message its selector, its HTML (at
  most 2,000 characters), its text, size and main styles, the address, and its picture as a file.
  - AC-001: Given a page with a button, when it is pointed at, then the message has its selector, and that selector
    finds only this button.
- R-003: Several parts can be marked, each with its own words, and are sent as one message.
- R-004: Chrome has a profile of its own that is empty and is deleted after. It is never the person's Chrome, and
  nothing in it is signed in.
  - AC-002: Given a browser that was closed, when the folder of its profile is looked for, then it is gone.
- R-005: It opens `http` and `https` only. Its control port is a pipe or open to this computer only.
  - AC-003: Given `file:///etc/passwd` and `chrome://settings`, when they are opened, then they are refused.
- R-006: Only the person uses it. What a website says is text for the agent and is marked as such.
- R-007: It closes when nobody looked at it for 10 minutes, and with the agent. At most 3 are open on a computer.
- R-008: Without Chrome, Chromium or Edge on that computer the page says so, and how to get one.

## API

Web: `GET /api/browser?agent=&width=&height=` is a websocket. To the server, JSON: `{go: url}`, `{nav: "back" |
"forward" | "again"}`, `{mouse: {kind, x, y, button, dx, dy}}`, `{key: {kind, key, code, text}}`, `{size: [w, h]}`,
`{point: [x, y], take: bool}`. From it: binary JPEG frames, and JSON `{at: url, title}`, `{part: {selector, tag, html,
text, size, url, title, box: [x, y, w, h], styles, source: "website", picture}, take: true}` where `picture` is the
JPEG of the part in base64 (it is no file), `{part: {selector, tag, box}, take: false}` for hovering, `{note}` for a
dialog the website showed, `{error, take?}`, and `{error, closed: true}` when the browser closed (a page that
crashed, Chrome that stopped, the agent that ended, nobody looking for 10 minutes). The same Chrome serves every page
that looks at one agent; `width` and `height` only size a browser that is not open yet. Between the daemon and the
web server the connection carries frames `[kind u8][length u32 big endian][data]`: kind 0 a JPEG, kind 1 JSON, kind 2
the reason a connection over the mesh closed. It goes over the mesh as `attach` does (`host` names the computer).
An address that answers slowly is said so after 8 seconds and is still tried; another address replaces it.
