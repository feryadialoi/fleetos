# Messaging

A message sent through FleetOS reaches its agent at once, whatever the agent (claude, codex,
agy, opencode, pi), and reads plainly: who sent it, whether an answer is wanted and how to give
it. Before 2026-12-13 mail to a FleetOS worker was stored and never shown to it, and every
message said it came from a peer, even one 兴来大人 sent.

## Requirements

- R-001: A message that needs the worker (an ask, or a tell that is not a progress note) sent
  to a FleetOS worker running a task reaches it at once, as a steer on that task.
  Why: a worker runs without hooks; stored mail it never sees is lost.
  - AC-001: Given a worker running a task, when an agent sends it a tell, then the worker gets
    a steer holding the sender and the text, and the message is marked read.
- R-002: Such a message to an idle FleetOS worker starts a task on it, given by the worker's
  supervisor, whose prompt is the message.
  - AC-002: Given an idle worker, when an agent asks it something, then a task starts on the
    worker whose prompt holds the sender, the text and how to answer.
- R-003: Mail that came while a worker was busy and could not be steered (it was waiting on an
  approval, or starting) is handed over when its task ends.
  - AC-003: Given an unread message to a worker, when the worker's task ends, then a task
    starts on it holding that message.
- R-004: A message from 兴来大人 (sender `human`) says it is from the user, never that it is
  from a peer.
  - AC-004: Given a tell from `human`, when it is made into text, then the text says it is from
    兴来大人, your user, and does not say it comes from a peer agent.
- R-005: A message reads as one header line, then its text: the kind, the sender, and for an
  ask that an answer is expected and the fleetos_reply call that gives it. No thread id.
  - AC-005: Given an ask from claude.codeos.1, when it is made into text, then its first line
    names claude.codeos.1, says an answer is expected, and gives fleetos_reply with its
    message_id, and the text has no thread id.
- R-006: A progress note from a worker to its supervisor is never pushed; it stays in the
  inbox, as before.
  - AC-006: Given a progress tell from a supervised worker, when it is delivered, then the
    supervisor worker is not steered.

- R-007: A Claude session started with channels on (`fleetos claude`, which sets
  `FLEETOS_CHANNEL=1` and Claude Code's channel flag for the fleetos server) gets each message
  pushed into it the moment it arrives, as a `notifications/claude/channel` from its
  `fleetos mcp`, with no hook and no prompt from the user.
  Why: hooks run only at turn boundaries, so an idle session saw its mail late or never.
  - AC-007: Given a `fleetos mcp` with `FLEETOS_CHANNEL=1`, when it starts, then it declares the
    `claude/channel` capability.
  - AC-008: Given that session idle, when an agent sends it a tell, then within 2 s its
    `fleetos mcp` writes a `notifications/claude/channel` whose content is the message text,
    and the message is marked read.
- R-008: A session without `FLEETOS_CHANNEL` is never pushed to, so mail is not marked read
  where nothing shows it; its hooks deliver it as before.
  - AC-009: Given a `fleetos mcp` without `FLEETOS_CHANNEL`, when an agent sends it a tell,
    then it writes no channel notification and the message stays unread.
- R-009: `fleetos claude [args]` starts Claude Code with the args given, channels on for the
  fleetos server.
  - AC-010: Given `fleetos claude --model x`, when it starts Claude, then Claude gets
    `--dangerously-load-development-channels server:fleetos --model x` and
    `FLEETOS_CHANNEL=1` in its environment.

- R-010: A message addressed to a FleetOS worker by name reaches it even when the worker has no
  endpoint of its own (pi runs with MCP off, so it never registers one).
  - AC-011: Given a worker whose agent registered no endpoint, when an agent sends it a tell by
    its name, then the send succeeds and the worker gets the message.
- R-011: An ask handed to a worker as a task is answered with the task's final text when the
  task ends, unless the worker answered it itself with fleetos_reply. So every kind answers,
  with or without the fleetos tools, and the asker never gets two replies.
  - AC-012: Given an ask given to an idle worker as a task, when the task ends without a
    fleetos_reply, then the asker gets a reply holding the task's final text.
  - AC-013: Given such an ask the worker answered itself, when the task ends, then the asker
    gets no second reply.

- R-012: `fleetos events --sessions` shows only which agent sessions open and close, and with
  `--follow` each one as it happens. The feed without it and the consoles stay as they are.
  Why: a program that talks to other agents (AgentOS) can then say who came and went without
  asking for the list again and again; in the feed of the work these lines would be noise.
  - AC-014: Given a follower with `--sessions --json`, when an agent's `fleetos mcp` starts and
    then ends, then the follower prints one `session_opened` and one `session_closed` event with
    the agent's name, and `fleetos events` prints neither.

- R-013: Mail is never handed to a session's connection that is closed. The next connection with
  that name gets it.
  Why: a session that connected again (AgentOS's `/reload`) lost a message, marked read, because
  the old connection still waited for mail in fleetosd.
  - AC-015: Given a channel session whose `fleetos mcp` was stopped and started again with the
    same name, when an agent sends it two tells, then both are pushed into the new one.

## Assumptions

- AS-001: Every worker kind accepts a steer (in place, or by interrupt), as `fleetos_steer` does.
