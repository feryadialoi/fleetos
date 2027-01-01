# Alerts

The phone or computer of the person says when an agent needs them, also with the page closed. Asked for by
兴来大人 on 2027-01-01 (Orca and T3 Code have it). It is Web Push: no app from a store, and no service of ours.

```mermaid
sequenceDiagram
    participant A as Agent
    participant D as fleetosd
    participant S as Push service of the browser
    participant W as Service worker on the phone
    actor P as Person
    A->>D: needs an answer
    D->>D: an entry is new in "needs you"
    D->>S: encrypted alert
    S->>W: wakes it
    W->>P: Run the checkout tests. Voucher codes, in shop
    P->>W: taps it
    W->>P: the page at that agent
```

## Requirements

- R-001: An alert is sent for each entry that is new in "needs you" (web-console R-001), once, and for nothing
  else. One whose entry is gone before it was sent is not sent.
  - AC-001: Given an approval that the lead answers within its 60 seconds, when they are over, then no alert was sent.
  - AC-002: Given one approval on a joined computer, when it becomes an entry, then each signed-up device gets one.
- R-002: It says what is needed in the words of the entry, and the work it is for. It never has the command,
  a result or a file. Tapping it opens the page at that work.
  Why: a locked screen shows it to everybody.
  - AC-003: Given a request with a description and a command, when its alert is made, then the command is not in it.
- R-003: A device is signed up on the page by a button that asks the browser, and signed off the same way.
  The page lists the devices, sends a try, and says what to do where the browser cannot: on an iPhone the
  page must be on the Home Screen first. The page can be installed there.
- R-004: No alert goes to a device that has the page in front at that moment.
- R-005: The content is encrypted for the device (RFC 8291) and signed with this server's own key (RFC 8292). The
  key is made once and only its owner can read its file.
  - AC-004: Given the example of RFC 8291 appendix A, when it is encrypted with its keys, then the bytes are those.
- R-006: A device the push service says is gone (404 or 410) is forgotten. Any other failure is tried again
  twice and then noted in the log.
  - AC-005: Given a push service that answers 410, when an alert is sent, then the device is not listed any more.
- R-007: Only addresses of `https` are sent to, and none inside this network.
  Why: the address comes from the browser, and the server would call it.
- R-008: `[notify] command` works as before.

## API

`alerts` (only the human): `{op: "key"}` gives `{key}`; `{op: "add", name, endpoint, p256dh, auth}` gives `{id}`
(the same endpoint again is the same device); `{op: "list"}` gives `[{id, name, added_at, last_at}]` (times in
milliseconds, `last_at` null before the first alert); `{op: "remove", id}`; `{op: "try", id}`; `{op: "front", id, front: bool}`.
Web: `POST /api/call` with method `alerts`; `GET /sw.js`, `GET /manifest.webmanifest` and the icons
`/logo/fleetos-192.png`, `/logo/fleetos-512.png`, `/logo/fleetos-maskable.png`, none of them behind the sign in
(a browser asks for them without it). The page has `alertsView(box)` in `alerts.js`.

How it runs. The web server process (the page server, in fleetosd on a server or `fleetos console --web`) reads the
board when an event comes, and when the 60 seconds of one held back request are over (a deadline of that entry, not
a timer that asks). It tells fleetosd with `{op: "notify", entries: [{key, title, body, at}], present: [key], away: [label]}`:
`entries` are those that are due, `present` the key of every entry on the board, `away` the joined computers it could
not read. fleetosd keeps the keys it alerted, so an entry is alerted once, also over a restart and when two page
servers see it, and forgets a key when its entry is gone (not one of a computer in `away`), so that a later entry with
the same key is new. The key is the type and id of the entry, and for a failing automation its run. The content is
`{title, body, at, tag}`: `at` is the work the page opens (`placeOf` in app.js) and `tag` the key.

The first device to sign up does not get what is on the board then: the page server is woken at once by the event
`alerts_changed`, and that look is taken as what the device starts from. With no device, the board is not read.

A page in front says `front` when it shows, and again every 45 seconds while it does, and not in front when it hides or
closes. It counts as in front for 90 seconds after it says so, because no event says that a tab was killed.

Options only tests set: `FLEETOS_TEST_PUSH_ALLOW_LOCAL=1` lets a push service on this computer, with `http`, be an
address (R-007); `FLEETOS_TEST_LEAD_FIRST_MS` is the wait of a lead in the page server, in place of the 60 seconds.
