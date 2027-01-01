# Options of the agent's own program

An agent started by FleetOS can be given options of its own program, such as `--mascot red --nickname Long` for
AgentOS. 兴来大人 found on 2027-01-01 that they could not be given: `fleetos spawn` knew only FleetOS's own options.

```sh
fleetos spawn --kind agentos --interactive -- --mascot red --nickname Long
```

```toml
[workers.args]            # for every worker of the kind
claude = ["--add-dir", "/Users/me/notes"]
[workers.terminal_args]   # only for one that runs its real screen in a terminal
agentos = ["--mascot", "red"]
```

```mermaid
flowchart LR
    conf[workers.args and terminal_args of the kind] --> all
    given[Given with this spawn] --> all
    all[Checked, one list] --> argv[FleetOS's own arguments, then these]
    argv --> start[First start]
    argv --> again[Every later start of the same worker]
```

## Requirements

- R-001: `fleetos spawn` takes options of the agent's program after `--`, `fleetos_spawn` takes them as `args`, a list of
  strings, and the page has a field for them among all choices of new work. They reach the program as they are, each as
  one argument, never through a shell.
  - AC-001: Given a stand-in agent, when it is spawned with `-- --nickname "Long Wei"`, then its program gets these two
    arguments after those of FleetOS, in a terminal and headless.
- R-002: `[workers.args]` and `[workers.terminal_args]` in config.toml name those each worker of a kind gets. They come
  before the given ones, so a given one wins where the program takes the last. `fleetos config check` refuses what is no
  list of strings and a kind that does not exist.
  - AC-002: Given both, when a worker starts in a terminal and another headless, then the first gets both and the second only
    those of `args`.
- R-003: The worker keeps them: each later start of it has them too (fleetosd restarts, its model changes, it goes back, it
  resumes its session, a fresh session takes its place, a retry).
  - AC-003: Given a worker with options, when fleetosd restarts and when its model is changed, then its program is started with them
    each time.
- R-004: An option FleetOS sets itself is refused before anything starts, with what to use instead: the model, the session,
  the settings and MCP configuration, the output format. So is one that skips permissions (`permissions` is for that), in the
  forms `--name value` and `--name=value` and the short one. An agent can choose `permissions: bypass` already, but
  then it is recorded and shown.
  - AC-004: Given `--dangerously-skip-permissions`, `--model=x` or `--settings`, when a worker is spawned with it, then it is refused and the
    answer names `permissions`, `model` or that FleetOS sets it.
- R-005: An option the program does not know ends the start with what the program said, for the person and for the agent that
  spawned it, and no worker stays behind. For that, a spawn with options answers only once the program is ready or
  has ended, after 20 seconds at the latest.
  - AC-005: Given a program that ends with "unexpected argument '--mascot'", when it is spawned with it, then the spawn or its first
    task fails with these words.
- R-006: They are shown with the worker in `fleetos_status` and recorded with its start. A spawn on another computer sends them there;
  one with an older FleetOS says that it has to be updated, and does not start the agent without them.
  - AC-006: Given two paired computers, when a worker is spawned on the other with options, then its program there gets them.
- R-007: An agent that without its screen is another command of its program (`agentos acp`, `agy`) starts with its real screen
  when it is given options, unless it was asked to be headless. config.toml's `[workers] terminal` does not have to name it.
  Why: `--mascot` is an option of `agentos` and not of `agentos acp`, so from the page it could never work.
  - AC-007: Given a config.toml with no terminal kinds, when an AgentOS worker is spawned with `--mascot red` and nothing else
    is said, then it runs in a terminal with it; with `interactive: false` it runs headless.

## API

- RPC `spawn` and MCP tool `fleetos_spawn`: `args: [string]`, at most 40, each at most 4096 bytes, without NUL. A worker in `status` has `args` when it
  has some: config.toml's, then those given.
- A client asks for a spawn with options as `spawn_args`, also between computers. A fleetosd from before options does
  not know that method and refuses, where it would start the agent without them under `spawn`.
- `POST /api/start` refuses options for a plan or a schedule, which start their workers later.
- `POST /api/start`: `args: [string]`. The page splits its field as a shell would split words with quotes, and expands nothing.
