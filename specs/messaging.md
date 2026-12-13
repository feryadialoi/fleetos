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

## Assumptions

- AS-001: Every worker kind accepts a steer (in place, or by interrupt), as `fleetos_steer` does.
