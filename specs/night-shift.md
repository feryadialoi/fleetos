# Night shift

The owner hands over a backlog in the evening. By morning every item is either merged, working
code on one tested line, with proof, or set aside with the reason. Nobody watches in between.

A night is one directory, `$FLEETOS_HOME/night/<id>/`:

- `vault/`: what workers can neither read nor write. The merge line's own clone, the checkers'
  clones, the hidden probes, the verdicts and the journal.
- `base.git`: a bare mirror of the line's tip. Workers may read it.
- `work/<item>/`: one clone per item, with its own refs and hooks. Its worker may write there.
- `slots/<n>/`: warm build directories that workers share, one build at a time in each.

The engine (`crates/night`) is its own process, `fleetos night serve <id>`. fleetosd starts it and
starts it again after a crash or a restart. All state is one append-only journal, and what a night
is doing is a fold of that journal, so a stop at any moment loses at most the turn under way.

## Requirements

### Taking the list

- R-001: A backlog is taken in the form the owner has it: Markdown bullets, checkboxes, numbered
  lists or headings, plain lines, or JSON. Each item gets an id and keeps its own text whole.
  - AC-001: Given a Markdown list with nested notes, when it is read, then each top-level entry is
    one item and its nested lines are part of that item's text.
  - AC-002: Given entries already ticked `[x]`, when it is read, then they are left out.
  - AC-003: Given an item that says `after: <n>` or `after #<n>`, when the night runs, then it
    starts only once that item has landed, on a tree that has it.
- R-002: Up to `workers` items (100 by default) are worked on at once, over and above
  `[limits] max_workers`, which still bounds everything else.
  Why: the limits guard against runaway spawning; a night is a number the owner chose.
  - AC-004: Given `max_workers = 2` and a night of 5 workers, when it runs, then 5 night workers
    are live at once and a third ordinary spawn is still refused.

### Working

- R-003: Each item has a clone of its own, so no worker can touch another's work or the line.
  - AC-005: Given a running night worker, when a command in its jail writes to another item's
    clone, the vault, the owner's repository or `~/.claude/settings.json`, then the write fails.
- R-004: A worker cannot see the checker: not the vault, the probes, the verdicts, or the
  checker's own session transcripts.
  - AC-006: Given a jailed worker, when it reads any path in the vault or a checker transcript,
    then the read fails, also after it tries to undo the jail.
  - AC-007: Given a night worker, when it calls FleetOS to spawn, dispatch, message or steer,
    then the call is refused.
- R-005: Nothing a worker asks can wait for a person: a held request is denied at once, with a
  note telling it to do without.
  - AC-008: Given a night worker whose command a hold rule holds, when it asks, then it is denied
    within a second and the turn goes on.
- R-006: Builds share `slots` warm build directories, so disk grows with the slots and not with
  the workers.
  - AC-009: Given 20 clones and 2 slots, when each builds, then at most 2 build directories exist.

### Checking

- R-007: Before a change lands, an agent that did not write it tries to break it, on the change
  merged with the line's tip. It writes probes: small tests the worker never sees.
  - AC-010: Given a change whose own tests pass but which does not do what its item says, when it
    is checked, then it does not land.
- R-008: A checker's word alone blocks nothing. A block needs a probe that the engine itself runs
  and sees fail, with the failure the checker named.
  Why: a checker that is wrong must not throw away good work.
  - AC-011: Given a verdict that blocks with a probe that passes when the engine runs it, then the
    change is not blocked by it, and the report says so.
- R-020: A change lands only with a probe that fails without it and holds with it. A checker whose
  probes show nothing is asked once more, then another checker is, and then the item is set aside.
  A block of which no probe could be run is asked again the same way: it is no pass. Where no
  command could show an item is done (words in a document, a workflow that runs elsewhere), the
  verdict says why, and the report shows it as "no hidden probe".
  - AC-026: Given verdicts whose probes never run, or hold without the change as well, when the
    second checker gives no better, then the item is set aside; and given a verdict that says why
    no probe can exist, then the change lands and the report gives that reason.
- R-021: A change that only merged the line into work already checked needs no new checker. It is
  that only if it differs from git's own merge of the two in no file but those git could not
  merge, it came back for nothing but conflicts since its check, and every earlier probe still
  runs and holds. A probe that no longer runs is dropped, and the checker is told what it claimed.
- R-009: What blocked a change goes back to its worker as behaviour (what was tried, what was
  expected, what happened), never as the probe itself. After `attempts` tries (3) the item is set
  aside.
  - AC-012: Given a blocked change, when its worker is told, then the text holds none of the
    probe's code.
- R-010: An existing test may not be weakened to get a change through. A limit loosened in a test
  is refused outright; any other edit to an existing test must be accepted by name by the checker.
  - AC-013: Given a change that raises `assert!(size <= 9800)` to 9900, when it is handed in, then
    it is refused and the worker is told to meet the limit.
  - AC-014: Given a change that deletes an existing test, and a verdict that does not name it,
    then it does not land.
  What the checker accepts is that one edit, by its whole text before and after: another edit is
  asked about again. Text shortened for a prompt says that it is. Text and file names out of a
  change go into prompts as JSON strings, and the checker is told which files of the change
  agents read as instructions.

### Landing

- R-011: One merge line lands changes one after another, in the list's order among those ready.
  The full suite runs on exactly the tree that becomes the new tip: changes tested together land
  in one journal entry.
  - AC-015: Given two changes that merge without a git conflict but break the build together, when
    both are ready, then only the first lands and the second goes back to its worker.
  - AC-016: Given several changes ready, when they are tested together and fail, then the line
    finds the one at fault and lands the others.
- R-012: A change that conflicts goes back to its own worker, to merge the new tip into its work.
  Whatever either side had added and the merge no longer has is found by the engine, and must be
  accepted by name by the checker.
  - AC-017: Given a hand-made merge that drops a field the line had added, when it is handed in,
    then it does not land and the worker is told which name was lost.
- R-013: Failures the starting commit already had do not block; new ones do. A test that fails and
  then passes unchanged is recorded as flaky, by name, in the report.
  A test that failed before and passes, twice, on a landed tree is no longer known to fail: it may
  not break again. Flaky means that it passed when asked again and failed nowhere then. A suite
  that names no tests is run once more as a whole. A run cut short is never taken for a result.
  - AC-018: Given a suite with one test failing before the night, when a good change is tested,
    then it lands.
- R-014: At the end the suite and every landed item's probes run once more on the final tip. A
  landed item whose probe fails there is traced to the change that broke it, and that change is
  taken out. When it cannot be, the item is set aside as broken, still on the line, and the report
  offers nothing to accept. A probe that can no longer run takes nothing out: the report says that
  it shows nothing on the final commit. When the suite no longer runs on a tip that passed, the
  machine is at fault and the engine stops with that error, blaming no item.
  - AC-019: Given a later change that breaks an earlier one's probe but no suite test, when the
    night closes, then the report does not list a feature that is no longer there as shipped.

### The morning

- R-015: `fleetos night report` lists what shipped, and for each item its proof: the merge commit,
  the suite's result on that commit, each probe with its result before and after the change; then
  what was set aside and why, flaky tests, spend, and anything that needs the owner.
  - AC-020: Given a finished night, when the report is made, then every item of the backlog is in
    exactly one of shipped and set aside.
- R-016: Nothing reaches the owner's `main`, or any remote, without the owner's yes. The night
  lands on `night/<id>`; `fleetos night accept <id>` moves main there.
  - AC-021: Given a finished night, when it is not accepted, then main is where it was.
  - AC-025: Given the owner has `night/<id>` checked out, so that git will not move it, when
    changes land, then the night goes on, notes it, and keeps the commits at `refs/night/<id>`.

### Going on alone

- R-017: A night outlives a crash of the engine, a restart of fleetosd and a restart of the
  machine, and goes on where it was.
  - AC-022: Given a night with work under way, when the engine is killed and started again, then
    every item still ends landed or set aside, and none lands twice.
- R-018: An account out of usage pauses new turns until it resets, and costs no item an attempt.
  - AC-023: Given a turn that ends on a usage limit, when the limit resets, then the same item goes
    on and its attempt count is unchanged.
- R-019: `max_cost_usd` and `until` bound a night. Once either is reached no new work starts, what
  is ready still lands, and the rest is set aside as not started or unfinished, its branch kept.
  - AC-027: Given a checker out of usage until after `until`, when that hour comes, then its item
    is set aside as not checked and the night closes.
  - AC-024: Given a cap that two items use up, when a third would start, then it is set aside with
    the cap as the reason.

## Assumptions

Taken as true; never tested.

- AS-001: The jail is against an agent that oversteps, cheats or is confused, not against one that
  attacks the kernel.
- AS-002: A repository's suite, run on the starting commit, tells what "working" means there.
