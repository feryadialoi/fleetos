# Held sessions

A person types `claude` in any terminal and gets Claude Code as always. FleetOS holds it, so the same
session can be joined from the web page, a phone, another terminal or another computer, and it goes on
when the window is closed.

Asked for by 兴来大人 on 2026-12-30: the page said "You opened this session in your own terminal, so its
steps are only shown there". A worker can be joined because fleetosd holds its terminal. A session the
person opened belongs to the window it was opened in.

herdr-core keeps programs in a small holder process for the same reason (read from its source on
2026-12-30, Apache-2.0). This is our own code; what we take is the split: the holder keeps programs
running and understands nothing, everything clever lives in fleetosd.

## Parts

```mermaid
flowchart LR
    win[Terminal window] <-->|raw bytes| hold
    subgraph laptop[This computer]
        hold[Holder: keeps the terminals] <--> cl[claude]
        hold <-->|only while someone joins| d[fleetosd: draws the screen]
    end
    d <--> page[Web page and phone]
    d <--> att[fleetos attach]
    d <-->|mesh| other[Another computer]
```

- **Holder** (`fleetos holder`, new crate `crates/holder`): one per computer, started by the first
  `claude` and not by fleetosd. It starts programs in a PTY, passes bytes, and keeps the last 1 MB of
  each. No screen model, no async runtime, no settings.
- **Window** (`fleetos hold claude ...`): what the shell runs for `claude`. It connects the terminal to
  the holder and copies bytes both ways. fleetosd is not in this path, so typing does not depend on it.
- **fleetosd**: connects to the holder when somebody joins, rebuilds the screen from the kept bytes with
  the screen model it already has for workers, and serves the page, `fleetos attach` and the mesh.

```mermaid
sequenceDiagram
    actor P as Person
    participant W as Window
    participant H as Holder
    participant C as claude
    participant D as fleetosd
    P->>W: claude
    W->>H: start: arguments, environment, folder, size
    H->>C: runs it in a PTY
    C-->>W: its screen, byte for byte
    P->>W: closes the window
    Note over H,C: claude goes on
    P->>D: Join terminal, on the phone
    D->>H: join
    H-->>D: the last 1 MB, then what is new
    D-->>P: the screen
    P->>C: /exit
    C-->>H: ended, with its exit code
```

```mermaid
stateDiagram-v2
    [*] --> InWindow: claude
    InWindow --> Unattended: window closed or detached
    Unattended --> InWindow: fleetos attach
    InWindow --> Elsewhere: someone types on the page
    Elsewhere --> InWindow: a key in the window
    Unattended --> Elsewhere: joined on the page
    Elsewhere --> Unattended: left
    InWindow --> [*]: /exit
    Elsewhere --> [*]: /exit
    Unattended --> [*]: idle for 12 hours
```

## Requirements

### Starting it

- R-001: `fleetos shell install` adds one function to the person's zsh, bash or fish start file that sends
  `claude` through FleetOS; `fleetos shell remove` takes it out. It shows the lines first and changes
  nothing else in the file. `command claude` always starts Claude Code without FleetOS.
  Why a function and not a program named `claude` earlier in `PATH`: scripts, editors and other tools
  that call `claude` keep the real one.
  - AC-001: Given a start file with other content, when it is installed twice and removed once, then the
    file is as it was, byte for byte.
- R-002: The program gets the window's arguments, environment, folder and size as they are, and no setting,
  flag or permission rule of FleetOS. Its exit code is the command's exit code.
  - AC-002: Given a program that prints its arguments, environment and folder and exits with 7, when it
    is held, then all are those of the shell that started it, and the command exits with 7.
- R-003: The real `claude` runs directly, in place of the command, when there is no terminal on both ends,
  with `-p` or `--print` or for a command such as `claude mcp`, inside a FleetOS worker, or inside another agent's shell.
  Why: those have no person who would join, and an agent must not get a program outside its own process
  tree, where FleetOS no longer knows whose it is.
  - AC-003: Given `echo hi | claude -p`, or `claude` in a worker's shell, when it runs, then the holder
    has no new session.
- R-004: When the holder cannot be started or does not answer within 500 ms, the real `claude` starts
  directly, after one line that says it cannot be joined.
  - AC-004: Given a holder that accepts and never answers, when `claude` is run, then the program runs
    in the window within a second.

### In the window

- R-005: The window shows what the program writes byte for byte: scrollback, selection, images, colors and
  every key work as without FleetOS. There is no status line.
  - AC-005: Given a program that writes every byte value and reads keys back, when it is held, then the
    window gets the same bytes in the same order, and the program the same keys.
- R-006: Ctrl-Z in the program gives the shell back, and `fg` returns to it. With no window, a program that
  stopped itself is started again at once.
  Why it is written down: the system ignores Ctrl-Z's signal for a program with no parent in its terminal, so
  each held program gets one, which does nothing but wait for it.
  - AC-006: Given a held program that stops itself with SIGTSTP, as Claude Code does, when the window is resumed, then the program goes on.
- R-007: Closing the window, or losing its ssh connection, leaves the program running.
  - AC-007: Given a held program, when its window is killed, then the program still runs and can be joined.

### Joining it

- R-008: A held session is joined like a worker: "Join terminal" on the page, and `fleetos attach <name>`,
  also for a session on a joined computer. The page no longer says that it can only be joined in its own
  window; for a session that is not held it says how to get one that is.
  - AC-008: Given a held session with a registered `fleetos mcp`, when the board is made, then it can be
    joined, and joining shows the screen as it is.
- R-009: The terminal has the size of the viewer that was used last. A window whose size it no longer has
  stops drawing and says in one line where the session is used and that any key takes it back; that key
  is not sent on.
  Why: raw bytes made for a phone garble a wide window.
  - AC-009: Given a window of 120 columns and a viewer of 40 that types, when a key is pressed in the
    window, then the program has 120 columns again and did not get that key.
- R-010: Answers a terminal gives by itself (to a question about its colors or keys) do not count as use,
  and only those of the viewer used last reach the program.
  Why: with two viewers the program would get each answer twice, as if it was typed.
  - AC-010: Given a window and a page, when the program asks for the terminal's attributes, then it gets
    one answer and the size stays.
- R-011: What the person tells a held session on the page is typed into it at once when it waits for the
  person and nothing is half typed there. Else it reaches it as today, at its next step.
  - AC-011: Given a session with unsent text in its prompt, when the page tells it something, then that
    text is unchanged and nothing is sent.
- R-012: Only the person joins a held session: not a worker, not another agent session, not a computer that
  is only paired. The holder's socket is the user's own (0600), and it refuses a process that runs under a
  program it holds or under a worker.
  - AC-012: Given a process inside a worker or a held session, when it connects to the holder, then it is
    refused.

### Staying up

- R-013: Restarting, updating or stopping fleetosd, or its crash, does not touch a held session or what its
  window shows.
  - AC-013: Given a held program that counts, when fleetosd is killed and started again, then the window
    misses no number and the session can be joined again.
- R-014: After an update new sessions start in a new holder. The old one takes no more and ends with its last
  session.
  - AC-014: Given a session in a holder of an older build, when a new one starts, then both run, both can be
    joined, and the old holder is gone when its session ends.
- R-015: A session with no window or viewer, no unfinished turn and no running background work is closed after
  12 hours (`[sessions] close_unattended_s`, 0 is never). The page then says how to open it again
  (`claude --resume <id>`).
  Why: closed windows no longer end Claude Code, and this Mac has 16 GB.
  - AC-015: Given 1 second, when an unattended session is idle, then it is closed; one that works, or that a
    window shows, stays.
- R-016: A viewer that stops reading never stops the program for the others: after 1 MB and 5 seconds behind it
  is let go. The window used last may slow the program down before that, as any terminal does.
  - AC-016: Given a flood of output and a viewer that does not read, when another viewer reads, then it gets
    all of it.

### Speed

Measured in CI on a release build, and by hand on 兴来大人's Mac, both next to the same program without a holder.

- R-017: A key takes at most 1 ms longer (99 of 100) from the window to the program and back.
  - AC-017: Given 10,000 keys echoed by the program, when it is held, then the 99th percentile is at most 1 ms
    above that of a plain PTY.
- R-018: 100 MB of output takes at most 10% longer in a terminal app, and at most twice as long for a reader
  that draws nothing.
  Why two limits: the first draft had 10% for both. macOS hands out a PTY's output 1 KB at a time, and a held
  program goes through two PTYs. Measured on 2026-12-30: Rex 0.92 s plain and 1.00 s held; a reader that does
  nothing 0.41 s and 0.60 to 0.68 s (`script`, which does the same copy without keeping anything, took 0.75 s
  where plain took 0.49 s).
  - AC-018: Given that output, when it is held with no other viewer and read by a program that does nothing with
    it, then it takes at most twice as long as in a plain PTY.
- R-019: Starting adds at most 30 ms with a holder running and 100 ms without one. (`fleetos --version` takes 6 ms
  on this Mac, `claude --version` 15 ms.)
  - AC-019: Given both cases, when the median of 20 starts is taken, then it is within that.
- R-020: The holder uses at most 10 MB plus 1.5 MB for each session, and no processor time while nothing is
  written.
  - AC-020: Given 20 idle sessions, when 10 seconds pass, then its memory is within that and it did not wake.

## Checked before building on it

- AS-001: Claude Code finds its login in the macOS keychain when its holder was started from Rex: tried on 2026-12-30, it
  answered a prompt. Over ssh to a Mac it was not tried, so there a login over ssh has a holder of its own.
- AS-002: macOS asks for folder access in the name of the app that started the holder, not of the window in use. Not tried:
  to watch for while 兴来大人 uses it.
- AS-003: On the VPS the settings let a holder outlive its ssh login (`Linger=yes`, `KillUserProcesses` off). Not tried yet.

## Order of work

1. The holder, the window, `fleetos held`, `fleetos attach` for held sessions of this computer, and `fleetos shell`. Built on
   2026-12-30 (DESIGN.md 16.47): R-001 to R-007, R-009, R-010, R-012, R-014 and R-016 to R-020.
2. Joining from the page and from joined computers (R-008, R-013). Built on 2026-12-30 (DESIGN.md 16.50).
3. Telling it something from the page (R-011), and closing unattended ones (R-015). Until then a closed window's session runs
   until `fleetos held end <name>`.

兴来大人 uses each step on their own Mac before the next one starts.

## Out of scope

- Sessions that are already open: they cannot be moved. `claude --resume` in a new window opens them held.
- Opening sessions again after the computer restarted.
- Antigravity, AgentOS and the others, and moving FleetOS workers into the holder so that an update no longer
  restarts them: the holder does not care what it runs, but each needs its own check, in a later spec.
- Windows.
