# FleetOS: instructions for Claude

## Never stop a process you did not start, and never by name

Stop only the processes you started in this session, by the PID you recorded when you started them (for example `kill $(cat $H/daemon.pid)`). Never use `pkill`, `killall`, or `kill $(pgrep ...)` to match by name or command line.

When testing FleetOS, start the test daemon with `FLEETOS_HOME` set to a temp directory and save its PID at once. The real daemon (`~/.cargo/bin/fleetos daemon`), its workers, the user's Claude Code sessions, Rex panes and browser tabs are never yours to stop.

**Why:** on 2026-12-13 a `pkill -n -f "fleetos daemon"`, meant for a test daemon, stopped the real fleetosd. On restart its workers claude.worker-one, two and three could not resume and exited, which closed their Rex panes.
