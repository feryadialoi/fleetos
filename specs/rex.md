# Rex

Rex is FleetOS's screen. Instead of a FleetOS window of its own, workers and the console live in
Rex panes that FleetOS places, names and keeps up to date through Rex's server API
(`rex api call`, documented by `rex api describe`). Outside Rex nothing changes: tmux and
`fleetos attach` work as before.

Rex offers no way to add native widgets (its block kinds are its own: terminal, fs, tunnel), so
every FleetOS view is a terminal pane; what FleetOS adds is where panes go, what they are
called, and that their names follow the work.

## Requirements

- R-001: A terminal worker spawned from a Rex terminal opens in a pane beside the caller, made
  through `session.new_split`: the first worker right of the caller, the next ones below the last
  worker pane, without taking focus. The pane runs `fleetos attach <worker>`.
  - AC-001: Given a caller in a Rex terminal, when it spawns two terminal workers, then the first
    pane is split right of the caller's block and the second below the first, each labeled with
    its worker's name, and focus stays on the caller.
- R-002: A worker pane's label shows the worker and its state, and follows it: starting, idle,
  busy, waiting for approval, and an approval answered or the task ending changes it again.
  - AC-002: Given a worker pane, when the worker becomes busy, then asks for an approval, then
    the approval is answered and the task ends, then the pane's label reads in turn
    `▣ <worker> · busy`, `▣ <worker> · approval`, `▣ <worker> · busy`, `▣ <worker> · idle`.
- R-003: `fleetos console --float` shows the console in a floating layer over the caller's
  window; run again, it hides the layer, and again shows it, without starting a second console.
  - AC-003: Given a caller in a Rex terminal, when it runs `fleetos console --float` three times,
    then one floating layer is created, then minimized, then shown again.
- R-004: Rex is never required: a Rex call that fails leaves the worker running, says why in the
  spawn's `pane` field, and stops label updates for that pane; outside Rex, tmux and no pane work
  as before.
  - AC-004: Given `rex` failing, when a worker is spawned from a Rex terminal, then the spawn
    succeeds and its `pane` field holds the error.
