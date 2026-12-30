# Console access

Who may open the FleetOS web page, and how a computer joins. Decided by 兴来大人 on 2026-12-29:
FleetOS on the VPS has a login like MemoryOS, and local use has a standalone mode without one.
Status: approved by 兴来大人 on 2026-12-29. Built on branch fleetos/console-access.

## Systems

```mermaid
C4Context
  Person(owner, "Owner", "Signs in from any browser")
  System(home, "FleetOS on the VPS", "Web page with login, plans, automations")
  System(mac, "FleetOS on a laptop", "Runs agents, dials out to the VPS")
  System(solo, "FleetOS standalone", "Web page without login, this computer only")
  System_Ext(google, "Google", "Sign-in")
  Rel(owner, home, "uses", "HTTPS, session")
  Rel(home, google, "checks who signs in", "OpenID Connect")
  Rel(mac, home, "connects to", "QUIC, pinned certificates")
  Rel(owner, solo, "uses", "HTTP on 127.0.0.1")
```

## A computer's modes

```mermaid
stateDiagram-v2
    [*] --> Standalone: new install
    Standalone --> Joined: fleetos login (browser, approve)
    Joined --> Standalone: fleetos standalone (login is kept)
    Standalone --> Joined: fleetos standalone --off (no sign-in)
    Joined --> LoggedOut: fleetos logout (login is revoked)
    LoggedOut --> Standalone: fleetos standalone
```

## Requirements

### Standalone

- R-001: `fleetos standalone` serves the page at the fixed address `http://localhost:7480`, without a
  sign-in and without a token in the URL, and opens it unless `--no-open` is given.
  Why: today the address changes on every start, so it cannot be bookmarked.
  - AC-001: Given a standalone daemon, when the page is opened, closed and opened again after a
    daemon restart, then the same address works.
- R-002: The standalone page listens on loopback only. With a login configured on the same daemon, it
  does not start and says why.
  - AC-002: Given a login and standalone both configured, when the daemon starts the page, then it
    refuses and names both settings.
- R-003: Another website cannot use the page: `Host` must name this server, every `/api` call needs the
  header `X-FleetOS-UI`, and a websocket must come from this page's own origin.
  - AC-003: Given a request with another `Host`, an `/api` call without the header, or a websocket with
    another `Origin`, then it gets 403.
- R-004: While a computer is standalone, no other computer can control it, also one it was joined to.
  - AC-004: Given a laptop joined to the VPS, when it goes standalone, then a control call from the VPS
    is refused, and `fleetos standalone --off` allows it again without a sign-in.

### Login on the VPS

- R-005: The login is on when the public URL, the Google client id and its secret are all set. With
  some of them, or a public URL that is not https, the page does not start and says why.
  - AC-005: Given only the client id, when the page starts, then it refuses and names what is missing.
- R-006: Only the addresses in the owner list can sign in. There is no open sign-up.
  Why: this page runs commands on the owner's computers.
  - AC-006: Given an address not in the list, when it signs in with Google, then no session is made.
- R-007: Sign-in is the OpenID Connect code flow with state, nonce and PKCE. A person is their Google
  `sub`; an unverified email is refused.
  - AC-007: Given a callback with another state, a used reference, or an ID token with a wrong nonce,
    audience, signature or a past expiry, then no session is made.
- R-008: A session is a random token in an HttpOnly, SameSite, Secure cookie, stored as its hash. It
  lasts 30 days, and ending it takes effect on the next request and closes its open streams.
  - AC-008: Given an open worker terminal in the browser, when its session is ended elsewhere, then the
    terminal closes and takes no more input.

### Joining a computer

- R-009: `fleetos login <url>` opens the browser, the owner approves the named computer, and both sides
  pin each other's certificate. No fingerprint is copied by hand.
  - AC-009: Given an approved code, when it is used twice, after 2 minutes, or with another secret,
    then no computer is joined.
  - AC-014: Given `fleetos login` run inside an agent's session, when it starts, then it says to use a
    terminal of one's own and asks nothing of the server.
    Why: the last step is only the person's, and it was refused after they had pressed Allow.
- R-010: A joined computer dials out. It opens no port.
- R-011: The signed-in owner may see and act on all work of a joined computer, as `human` does there.
  Another paired host keeps today's limits (DESIGN.md 9.6).
  - AC-010: Given a worker on the laptop started from its own terminal, when the owner opens the page
    on the VPS, then the worker is listed and its approval can be answered there.
- R-013: The owner may use the terminal of a worker on a joined computer from the page. Only the
  signed-in owner can: an agent on the VPS cannot. What cuts the owner off (R-004, R-008, R-012) closes it.
  - AC-012: Given a terminal worker on the laptop, when the owner opens its terminal on the page, then
    typed keys reach it and its screen is shown. When the laptop goes standalone, then the terminal
    closes, says that the connection was lost, and takes no more input.
  - AC-013: Given an agent session on the VPS, when it asks for that terminal, then it is refused.
- R-012: The Computers view lists each joined computer with when it was last seen, and can remove it.
  While one cannot be reached, the page says that its work is not shown, never only that nothing needs the owner.
  - AC-011: Given a removed computer, when the VPS sends it a control call, then it is refused, and the
    computer cannot connect again without a new login.

## Decided

- Approvals for a laptop's agents are answered on the VPS page (兴来大人, 2026-12-29), so they work from
  a phone. A laptop cuts the VPS off with `fleetos standalone` (R-004).

## What this does not protect against

- A program running on the same computer can use the standalone page. Turn it off on a shared computer.
- Someone who controls the VPS controls what joined computers let it do.

## Out of scope

Teams, other sign-in providers, plans, automation triggers, and work that waits for a sleeping laptop.
Those come in their own specs.
