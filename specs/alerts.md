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

`alerts` (only the human): `{op: "key"}` gives `{key}`; `{op: "add", name, endpoint, p256dh, auth}` gives `{id}`;
`{op: "list"}` gives `[{id, name, added_at, last_at}]`; `{op: "remove", id}`; `{op: "try", id}`;
`{op: "front", id, front: bool}`. Web: `POST /api/call` with method `alerts`; `GET /sw.js`, `GET /manifest.webmanifest`.
