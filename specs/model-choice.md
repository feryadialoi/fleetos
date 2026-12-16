# Model choice

A worker can run an exact model and effort, not only a tier (deep, standard, fast). FleetOS
lists the models each agent CLI offers, so the person or agent choosing does not have to guess
ids, and both consoles let them pick one when they start a worker.

Each CLI lists its own models: `agy models`, `codex debug models` (JSON), `opencode models`,
`pi --list-models` (a table). Claude Code has no list, so FleetOS offers its aliases
(`opus`, `sonnet`, `haiku`, `fable`) and the ids its own tiers use. Effort is a flag for claude,
codex and agy (`--effort`) and a model suffix for pi (`model:high`); opencode puts it in the
model id (`provider/model#variant`), so it takes no separate effort.

## Requirements

- R-001: The daemon lists the models of an agent kind by running that kind's configured program
  with its list command and reading the output, each as `{id, name, efforts}`; codex models its
  list hides are left out. A list that fails or takes over 20 s is an error that names the
  command; it never blocks a spawn. A list is kept for 10 minutes.
  - AC-001: Given the real output of `agy models`, `codex debug models`, `opencode models` and
    `pi --list-models`, when each is read, then every model id it lists is returned with its
    name and, for codex, its effort levels, and codex's hidden models are left out.
  - AC-002: Given a stand-in program for a kind, when `fleetos models <kind>` runs, then it
    prints the stand-in's models; and given one that exits non-zero, then it fails with an error
    that names the command.
- R-002: A spawn takes an effort beside the model and tier; the effort given wins over the
  tier's, reaches the CLI as that CLI takes it, and is kept when the worker is restarted.
  opencode refuses an effort and says to put the variant in the model id.
  - AC-003: Given a claude worker spawned with model `opus` and effort `max` on tier fast, when
    it starts, then its CLI is run with `--model opus --effort max`.
  - AC-004: Given a spawn of an opencode worker with an effort, when it is asked, then it is
    refused with an error that says opencode takes the variant in the model id.
  - AC-005: Given a worker spawned with model and effort, when the daemon restarts, then the
    worker starts again with the same model and effort.
- R-003: The console's new-worker form (text and web) has a model and an effort beside the tier.
  Model starts at the tier's own model and steps through the kind's list; effort starts at the
  tier's and steps through the efforts the kind takes, and is not offered for opencode. A model
  or effort left at the tier's is not sent, so the tier decides.
  - AC-006: Given the new-worker form for kind agy, when model is stepped once, then it shows
    the first model of agy's list, and the spawn it sends carries that model and no effort.
  - AC-007: Given the new-worker form, when kind is opencode, then the form has no effort field.
