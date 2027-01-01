//! The `fleetos` binary: daemon, MCP server, and inspection commands. DESIGN.md section 3.

mod agent;
mod attach;
mod bench;
mod events;
mod hold;
mod hook;
mod login;
mod models;
mod publish;
mod run;
// Used by build.rs; here so its tests run.
#[cfg(test)]
mod version;
mod schedule;
mod script;
mod shell;
mod stats;
mod talk;
mod top;
mod update;
mod web;
mod board;
mod work;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use fleetos_daemon::{Client, Paths};
use fleetos_proto::{Address, AgentKind};
use serde_json::{Value, json};

/// What `fleetos --version` says, made by build.rs (specs/version.md).
const VERSION: &str = env!("FLEETOS_BUILD_VERSION");



/// How `fleetos claude` starts Claude Code (specs/messaging.md R-009): with the channel of the
/// fleetos MCP server loaded, and `FLEETOS_CHANNEL=1` so that server pushes mail into it.
fn claude_command(args: &[String]) -> (String, Vec<String>, Vec<(&'static str, &'static str)>) {
    let mut argv = vec![
        "--dangerously-load-development-channels".to_owned(),
        "server:fleetos".to_owned(),
    ];
    argv.extend(args.iter().cloned());
    ("claude".to_owned(), argv, vec![("FLEETOS_CHANNEL", "1")])
}

#[derive(Parser)]
#[command(
    name = "fleetos",
    version = VERSION,
    about = "Messaging, orchestration and control mesh for coding agents",
    long_about = "Messaging, orchestration and control mesh for coding agents.\n\n\
`fleetos` alone opens the console, and starts fleetosd if it is not running.",
    after_help = "For agents and setup, also: daemon, mcp, hook, peers, hosts, pair, unpair, run, \
log, remark, handover, adopt, screen, prune, bench, restart, config, kinds, parse, \
run-script, scripts. \
`fleetos help <command>` explains each.\n\n`fleetos` alone opens the console."
)]
struct Cli {
    /// None: the console, in a terminal; the help, elsewhere (DESIGN.md 16.33).
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum HeldCmd {
    /// End a session, as closing its terminal used to.
    End { name: String },
}

#[derive(Subcommand)]
enum ShellCmd {
    /// Add a function for each agent to your zsh, bash or fish start file, after showing it.
    Install {
        /// Agents by their id, such as `gemini` (fleetos agent list).
        #[arg(default_value = "claude")]
        agents: Vec<String>,
    },
    /// Take them out again, or only those of these agents.
    Remove { agents: Vec<String> },
}

/// What a program says of itself.
#[derive(Clone, Copy, clap::ValueEnum)]
enum Says {
    Working,
    Waiting,
    Done,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run fleetosd in the foreground. `fleetos mcp` starts it on demand.
    #[command(hide = true)]
    Daemon {
        /// Exit cleanly after this many seconds with no connections, live workers, or running
        /// wakes (0 disables). Omit when running by hand or under a service manager.
        #[arg(long, value_name = "SECONDS")]
        idle_exit: Option<u64>,
    },
    /// Stdio MCP server for one agent session. Register it in each agent's MCP config.
    #[command(hide = true)]
    Mcp {
        /// Which agent runs this server.
        #[arg(long)]
        kind: AgentKind,
        /// Project name for endpoint names; defaults to $FLEETOS_PROJECT, then the cwd's basename.
        #[arg(long)]
        project: Option<String>,
    },
    /// Run by an agent's hooks: hand this session its unread mail (DESIGN.md section 8).
    #[command(hide = true)]
    Hook {
        /// Which agent runs this hook; picks the output form its hook system reads.
        #[arg(long)]
        kind: AgentKind,
        /// busy (a turn starts), stop (a turn ends) or idle (wait for mail).
        #[arg(value_enum)]
        event: hook::Event,
        /// Print the daemon's answer as JSON, for an extension (pi, opencode).
        #[arg(long)]
        json: bool,
        /// Longest an idle hook waits, in seconds (default and cap: one day).
        #[arg(long)]
        timeout_s: Option<u64>,
        /// Model the session is running, when the caller already knows it (pi, opencode).
        #[arg(long)]
        model: Option<String>,
    },
    /// List endpoints known to the daemon, or to a paired host.
    #[command(hide = true)]
    Peers {
        #[arg(long)]
        host: Option<String>,
    },
    /// This machine's mesh fingerprint and the paired hosts.
    #[command(hide = true)]
    Hosts,
    /// Pair a host: trust its fingerprint and call it LABEL in addresses (pi@@LABEL).
    /// Run it on both machines, each with the other's fingerprint from `fleetos hosts`.
    #[command(hide = true)]
    Pair {
        label: String,
        fingerprint: String,
        /// Where to dial it (ip:port). Leave out for a host that dials in, such as one behind NAT.
        #[arg(long)]
        addr: Option<String>,
        /// Let this host control the workers on this machine. Pairing again without it
        /// takes that away.
        #[arg(long)]
        control: bool,
    },
    /// Forget a paired host and drop what is queued for it.
    #[command(hide = true)]
    Unpair { label: String },
    /// Run a command and print only how it went: pass or fail, the failing lines and the last
    /// few. The whole output is kept in a file. For agents, so a test log costs few tokens.
    #[command(hide = true)]
    Run {
        /// Most failing lines shown.
        #[arg(long, default_value_t = 40)]
        keep: usize,
        /// Last lines shown.
        #[arg(long, default_value_t = 10)]
        tail: usize,
        /// The command: one shell line, or its words after --.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Run a plan as one JavaScript program in fleetosd, as you (DESIGN.md 16.34): it calls
    /// fleetos.spawn, dispatch, done(task), result... and returns a value. Prints each step.
    #[command(hide = true)]
    RunScript {
        /// The script, or - for stdin: the body of an async function.
        file: String,
        /// Only start it, and print its run id.
        #[arg(long)]
        detach: bool,
        /// Print the daemon's JSON answer. Without a terminal it is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// Script runs, newest first, or one run's code and steps.
    #[command(hide = true)]
    Scripts {
        run: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Print the daemon's JSON answer. Without a terminal it is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// Print recent messages, or one thread.
    #[command(hide = true)]
    Log {
        #[arg(long)]
        thread: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Start a worker you supervise from the CLI: as `human` from your terminal, as the worker
    /// or agent session whose shell runs it otherwise.
    ///
    /// Kinds listed in config.toml `[workers] terminal` (for example claude) run as terminal
    /// workers: the agent's real interactive TUI, in a terminal fleetosd holds. A pane showing it
    /// opens beside yours in Rex or tmux, and `fleetos attach <worker>` joins it from any
    /// terminal (Ctrl-] detaches). It is still supervised: its tasks, approvals and end reach
    /// its supervisor. Other kinds run headless and show only in `fleetos console`.
    #[command(display_order = 2)]
    Spawn {
        /// One of `fleetos agent list`. With --host, one of that computer.
        #[arg(long, value_parser = AgentKind::stored)]
        kind: AgentKind,
        /// Working directory; defaults to the current one. Required with --host.
        #[arg(long)]
        cwd: Option<String>,
        /// Start it on this paired host, which must have paired this machine with --control.
        #[arg(long)]
        host: Option<String>,
        /// deep, standard or fast.
        #[arg(long)]
        tier: Option<String>,
        /// An exact model over the tier's; `fleetos models <kind>` lists them.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort over the tier's, such as low, high or max. opencode takes none: its
        /// variant is part of the model id.
        #[arg(long)]
        effort: Option<String>,
        /// Create this worker in a separate git worktree.
        #[arg(long)]
        worktree: bool,
        /// With --worktree: where its branch starts, such as origin/dev (fetched first).
        #[arg(long, requires = "worktree")]
        base: Option<String>,
        /// bypass, auto, worktree or ask (default: config [policy] default, else ask). bypass
        /// runs the CLI with its own skip flag: unattended, no audit.
        #[arg(long, value_parser = ["bypass", "auto", "worktree", "ask"])]
        permissions: Option<String>,
        /// Shorthand for --permissions bypass.
        #[arg(long, conflicts_with = "permissions")]
        bypass: bool,
        /// With auto or worktree: do not ask the supervisor for [policy] hold matches either.
        #[arg(long)]
        no_hold: bool,
        /// Run with the CLI's default model when the tier maps to none (else refused).
        #[arg(long)]
        allow_default_model: bool,
        /// Do not open a pane that shows a terminal worker (one opens in Rex or tmux).
        #[arg(long)]
        no_pane: bool,
        /// What it is for, in at most 4 words split by spaces: "add receipt function" names it
        /// claude.add-receipt-function, "CPL-2579 drop ngmis-admin" claude.cpl-2579-drop-ngmis-admin.
        #[arg(long)]
        name: Option<String>,
        /// Put it under this worker or live agent session (see `fleetos peers`) instead of you,
        /// so its approvals and its end go there. Only from your own terminal: inside a worker
        /// or an agent session, fleetos spawns under that one.
        #[arg(long, conflicts_with = "host")]
        supervisor: Option<String>,
        /// Run the agent's real interactive TUI (claude, agy, agentos), whatever config
        /// `[workers] terminal` says; a pane opens on it in Rex or tmux.
        #[arg(long, conflicts_with = "headless")]
        interactive: bool,
        /// Run it headless even when config `[workers] terminal` lists its kind.
        #[arg(long)]
        headless: bool,
        /// Which MCP servers it starts: config (only [workers] mcp, the default) or all (every
        /// one your own claude session has, claude.ai connectors such as Slack too).
        #[arg(long, value_parser = ["config", "all"])]
        mcp: Option<String>,
        /// Give it this task as soon as it is up: spawn and dispatch in one.
        #[arg(long)]
        task: Option<String>,
        /// With --task: a shell command that must exit 0 for the task to count as done.
        #[arg(long, requires = "task")]
        check: Option<String>,
        /// Print the daemon's JSON answer. Without a terminal it is JSON anyway.
        #[arg(long)]
        json: bool,
        /// After `--`: options of the agent's own program, each passed on as it is, such as
        /// `-- --mascot red --nickname Long`. `[workers.args]` in config.toml names those every
        /// worker of a kind gets.
        #[arg(last = true, value_name = "OPTIONS")]
        args: Vec<String>,
    },
    /// Print this worker's provider and model, from FLEETOS_PROVIDER and FLEETOS_MODEL.
    #[command(hide = true)]
    Remark,
    /// Give a worker (<worker>@<host> on a paired host) a task.
    #[command(display_order = 3)]
    Dispatch {
        worker: String,
        prompt: String,
        /// supervisor (default) or human.
        #[arg(long)]
        approvals: Option<String>,
        /// Automatic approval policy for this task: worktree, auto or ask.
        #[arg(long)]
        policy: Option<String>,
        /// With auto or worktree: do not ask the supervisor for [policy] hold matches either.
        #[arg(long)]
        no_hold: bool,
        #[arg(long)]
        wall_s: Option<u64>,
        /// Shell command to verify the task after a successful turn.
        #[arg(long)]
        check: Option<String>,
        /// With --policy worktree: a directory outside the worker's own it may read (repeat).
        #[arg(long = "allow-read", value_name = "PATH")]
        allow_read: Vec<String>,
        /// With --policy worktree: a directory outside the worker's own it may write (repeat).
        #[arg(long = "allow-write", value_name = "PATH")]
        allow_write: Vec<String>,
        /// Start the task in a new session: a new worker in this one's directory takes over.
        #[arg(long)]
        fresh: bool,
        /// Finish condition: the worker ends its turn with a report once it holds.
        #[arg(long = "done-when", value_name = "TEXT")]
        done_when: Option<String>,
        /// Steer the worker and mail the supervisor after N tool calls without a file change.
        #[arg(long = "max-steps-without-change", value_name = "N")]
        max_steps_without_change: Option<u64>,
        /// The worker ends with one JSON object (see --shape): json.
        #[arg(long, value_name = "FORMAT", value_parser = ["json"])]
        expects: Option<String>,
        /// With --expects json: the shape of the object, a description or JSON text.
        #[arg(long, requires = "expects")]
        shape: Option<String>,
        /// The pull request the task is about (URL or number).
        #[arg(long)]
        pr: Option<String>,
        /// implementer or reviewer, on that pull request.
        #[arg(long)]
        role: Option<String>,
        /// Print the daemon's JSON answer. Without a terminal it is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// Workers and their state.
    #[command(display_order = 4)]
    Status {
        /// On this paired host.
        #[arg(long)]
        host: Option<String>,
    },
    /// Recent tasks and their results.
    #[command(display_order = 5)]
    Tasks {
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// On this paired host.
        #[arg(long)]
        host: Option<String>,
        /// Print the daemon's JSON answer. Without a terminal it is JSON anyway.
        #[arg(long)]
        json: bool,
    },
    /// A task's whole final report, its JSON result and finish condition.
    #[command(display_order = 6)]
    Result {
        task: String,
        /// The paired host the task runs on.
        #[arg(long)]
        host: Option<String>,
        /// Print the task as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Open permission requests of all workers.
    #[command(display_order = 8)]
    Approvals {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// What the workers do, across all tasks: tasks given, tool calls, what they say, approvals,
    /// checks, ends and exits.
    #[command(display_order = 15)]
    Events {
        /// Keep printing new events as they come.
        #[arg(long)]
        follow: bool,
        /// Only this worker's events.
        #[arg(long)]
        worker: Option<String>,
        /// Only which agent sessions open and close.
        #[arg(long)]
        sessions: bool,
        /// Print each event as one line of JSON.
        #[arg(long)]
        json: bool,
    },
    /// The console for all of FleetOS: workers, schedules, approvals, events, hosts and stats,
    /// with forms to act on them. `fleetos top` still opens it.
    #[command(alias = "top")]
    #[command(display_order = 1)]
    Console {
        /// Draw one frame without color to stdout and exit.
        #[arg(long)]
        once: bool,
        /// Show one supervisor's workers: its name, one of its workers, or their project.
        #[arg(long)]
        focus: Option<String>,
        /// Open the console in the browser instead: served on 127.0.0.1 with a token new each
        /// start, until Ctrl-C.
        #[arg(long, conflicts_with_all = ["once", "focus"])]
        web: bool,
        /// With --web: the port to serve on (default 7480, or a free one when it is taken).
        #[arg(long, requires = "web")]
        port: Option<u16>,
        /// With --web: print the URL without opening a browser (as over ssh).
        #[arg(long, requires = "web")]
        no_open: bool,
        /// In Rex: show the console floating over this window; again hides it, and again
        /// shows it, without starting a second one.
        #[arg(long, conflicts_with_all = ["once", "web"])]
        float: bool,
    },
    /// Serve the console at a fixed address on this computer, http://localhost:7480, without a
    /// sign-in, and let no other computer control this one. It stays on over restarts.
    #[command(display_order = 3)]
    Standalone {
        /// Close the page; computers paired with --control may control this one again.
        #[arg(long)]
        off: bool,
        /// Print the address without opening a browser (as over ssh).
        #[arg(long, conflicts_with = "off")]
        no_open: bool,
        /// Another port than 7480.
        #[arg(long, conflicts_with = "off")]
        port: Option<u16>,
    },
    /// Join a FleetOS server: its page then shows this computer's agents and may control them,
    /// from any browser you sign in with. You allow it on that page.
    #[command(display_order = 3)]
    Login {
        /// The address of the page, such as https://fleetos.example.com.
        url: String,
        /// Print the address without opening a browser (as over ssh).
        #[arg(long)]
        no_open: bool,
    },
    /// Leave the FleetOS server joined with `fleetos login`.
    #[command(display_order = 3)]
    Logout {
        /// Which one, when there are several (fleetos hosts).
        server: Option<String>,
    },
    /// The models each agent CLI offers, what each tier runs, and the efforts it takes: what
    /// `spawn --model` and `--effort` accept. Read from each CLI's own list.
    #[command(display_order = 3)]
    Models {
        /// One kind; all of them without it.
        kind: Option<AgentKind>,
        /// Print the lists as JSON.
        #[arg(long)]
        json: bool,
    },
    /// How fast and how costly the mesh is: asks, wakes, tasks, approvals, tokens and
    /// refusals of the last while, from what the daemon measured.
    #[command(display_order = 16)]
    Stats {
        /// How far back: a number and s, m, h or d, such as 1h, 24h or 7d. Default 24h.
        #[arg(long)]
        since: Option<String>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Give an HTML file to FleetOS as a page and print its address. The same name again is a
    /// new version. Only the person shares or deletes a page.
    #[command(display_order = 17)]
    Publish {
        /// The HTML file: one file, at most 5 MiB, with its styles, scripts and pictures inside.
        file: std::path::PathBuf,
        /// The page's title; default its own <title>.
        #[arg(long)]
        title: Option<String>,
        /// The page's name: lowercase letters, digits, dots, dashes, underscores. Default from the file.
        #[arg(long)]
        name: Option<String>,
    },
    /// Follow a task's events until it finishes.
    #[command(display_order = 7)]
    Watch {
        task: String,
        /// The paired host the task runs on.
        #[arg(long)]
        host: Option<String>,
    },
    /// Answer a worker's permission request.
    #[command(display_order = 9)]
    Approve {
        request_id: String,
        #[arg(long, conflicts_with = "deny")]
        allow: bool,
        #[arg(long)]
        deny: bool,
        /// With --allow: also allow the rest of this task's calls of the same tool.
        #[arg(long, requires = "allow")]
        for_task: bool,
        #[arg(long)]
        note: Option<String>,
        /// The paired host of the worker that asked.
        #[arg(long)]
        host: Option<String>,
    },
    /// Cancel a task.
    #[command(display_order = 10)]
    Cancel {
        task: String,
        /// First have the worker commit its work in progress and write a handoff note.
        #[arg(long)]
        wrap_up: bool,
        /// The paired host the task runs on.
        #[arg(long)]
        host: Option<String>,
    },
    /// Move an unfinished task to another worker, with a handoff note.
    #[command(hide = true)]
    Handover {
        task: String,
        /// An agent kind, which spawns a worker in the same directory, or a worker name.
        #[arg(long)]
        to: String,
        /// Kill the old worker afterwards.
        #[arg(long)]
        kill_old: bool,
        /// The paired host the task runs on.
        #[arg(long)]
        host: Option<String>,
    },
    /// Stop a worker.
    #[command(display_order = 11)]
    Kill { worker: String },
    /// Move a running worker, with the workers below it, under another supervisor: a worker,
    /// a live agent session (see `fleetos peers`) or `human`. Its process, session, pane and
    /// running task go on; its unfinished tasks and open approvals go to the new supervisor.
    /// Only from your own terminal.
    #[command(hide = true)]
    Adopt {
        worker: String,
        /// The new supervisor.
        #[arg(long)]
        to: String,
    },
    /// Work on a timetable: each schedule says what it runs, how, when and why, and keeps
    /// every run, missed ones too.
    #[command(display_order = 13)]
    Schedule {
        #[command(subcommand)]
        cmd: schedule::ScheduleCmd,
    },
    /// Every schedule with its last runs: `fleetos schedule list`.
    #[command(display_order = 14)]
    Schedules {
        #[arg(long, default_value_t = 5)]
        runs: u32,
        #[arg(long)]
        json: bool,
    },
    /// Join a session of yours (`fleetos held`) or a terminal worker from this terminal: watch
    /// it, type to it, answer its dialogs. Ctrl-] detaches and leaves it running. `name@computer`
    /// is one on a computer that joined this one.
    #[command(display_order = 12)]
    Attach { worker: String },
    /// Start Claude Code with FleetOS messages pushed into it the moment they arrive (a Claude
    /// Code channel), instead of at its next turn. The args go to claude as they are.
    #[command(display_order = 13)]
    Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run an agent in this window so that it can be joined from elsewhere and goes on when the
    /// window is closed. `fleetos shell install` does it for every `claude` you type.
    #[command(display_order = 13)]
    Hold {
        program: std::ffi::OsString,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Your own sessions that can be joined with `fleetos attach`.
    #[command(display_order = 13)]
    Held {
        #[command(subcommand)]
        cmd: Option<HeldCmd>,
        #[arg(long)]
        json: bool,
    },
    /// The agents FleetOS can use here: add one, take it away, or check what works with it.
    #[command(display_order = 12)]
    Agent {
        #[command(subcommand)]
        cmd: agent::AgentCmd,
    },
    /// For an agent in a terminal: what its card in FleetOS says. Called by the agent, or by one
    /// of its hooks. Does nothing outside `fleetos hold`.
    #[command(display_order = 14)]
    Report {
        state: Says,
        /// What it works on. Stays until another is given.
        #[arg(long, default_value = "")]
        title: String,
        /// What it asks or tells the person.
        #[arg(long, default_value = "")]
        message: String,
        /// The command that opens this session again after it ended.
        #[arg(long, value_name = "COMMAND", default_value = "")]
        resume: String,
    },
    /// Make the `claude`, or another agent, that you type a session that can be joined from
    /// elsewhere.
    #[command(display_order = 13)]
    Shell {
        #[command(subcommand)]
        cmd: ShellCmd,
    },
    /// Keeps the terminals of `fleetos hold`, which starts it.
    #[command(hide = true)]
    Holder {
        #[arg(long)]
        serve: bool,
        /// Be the parent of this program in its terminal.
        #[arg(last = true)]
        run: Vec<std::ffi::OsString>,
    },
    /// Print a terminal worker's screen as it is now.
    #[command(hide = true)]
    Screen { worker: String },
    /// Run by a terminal worker's hooks (fleetosd sets them up).
    #[command(hide = true)]
    TerminalHook { event: String },
    /// Forget exited workers, their finished tasks and events; `stats` totals stay.
    #[command(hide = true)]
    Prune {
        /// Only those that exited longer ago than this, such as 30m, 24h or 7d.
        #[arg(long, value_name = "DUR")]
        older_than: Option<String>,
    },
    /// Update FleetOS and restart the daemon when it is safe.
    #[command(display_order = 17)]
    Update {
        /// Run <checkout>/install.sh instead of downloading install.sh.
        #[arg(long, value_name = "CHECKOUT")]
        from: Option<std::path::PathBuf>,
        /// Pass --no-agents to install.sh (only install the binary).
        #[arg(long)]
        no_agents: bool,
        /// Restart the daemon even if a worker is busy, awaiting approval or checking.
        #[arg(long)]
        force: bool,
    },
    /// Developer measurement on a temp home: ask to reply round trip between two `fleetos mcp`
    /// processes, and the bytes of each tool result and of tools/list.
    #[command(hide = true)]
    Bench {
        #[arg(long, default_value_t = 200)]
        rounds: u32,
        /// Instead: time three asks that wake this kind's real CLI (fast tier), one-shot
        /// versus warm. Uses that CLI's login and model quota.
        #[arg(long)]
        wake: Option<String>,
        /// Print the report as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Restart fleetosd so it reads all of config.toml again ([limits] and [policy] apply
    /// without one). Refuses while a worker is busy, awaiting approval or checking.
    #[command(hide = true)]
    Restart {
        /// Wait until no worker is busy, then restart.
        #[arg(long, conflicts_with = "force")]
        when_idle: bool,
        /// Restart now; a running task then fails. Idle workers resume after it.
        #[arg(long)]
        force: bool,
    },
    /// Check config.toml: what fleetosd would refuse or warn about, before it reads it.
    #[command(hide = true)]
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// List the agent kinds FleetOS knows.
    #[command(hide = true)]
    Kinds,
    /// Parse an address and print how it resolves.
    #[command(hide = true)]
    Parse { address: String },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Parse config.toml and compile its hold rules; exits non-zero on an error or warning.
    Check {
        /// The file to check; default `<FLEETOS_HOME>/config.toml`.
        file: Option<std::path::PathBuf>,
    },
}

fn main() -> ExitCode {
    // A held program's arguments are its own: `--help` and `--` among them are not for clap.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == "hold")
        && let Some(program) = args.next().filter(|p| !p.to_string_lossy().starts_with('-'))
    {
        return hold::hold(program, args.collect());
    }
    // The person's own agents, which an argument can name.
    fleetos_daemon::agents::start();
    let mut cli = Cli::parse();
    // In the way of every `claude`, so before anything else is set up.
    match cli.cmd {
        Some(Cmd::Hold { program, args }) => return hold::hold(program, args),
        Some(Cmd::Holder { serve, run }) => return hold::holder(serve, run),
        Some(Cmd::Held { cmd: Some(HeldCmd::End { name }), .. }) => return hold::end(&name),
        Some(Cmd::Held { json, .. }) => return hold::list(json),
        Some(Cmd::Report { state, title, message, resume }) => {
            let state = match state {
                Says::Working => "working",
                Says::Waiting => "waiting",
                Says::Done => "done",
            };
            return hold::report(state, title, message, resume);
        }
        Some(Cmd::Shell { cmd: ShellCmd::Install { agents } }) => return shell::install(&agents),
        Some(Cmd::Shell { cmd: ShellCmd::Remove { agents } }) => return shell::remove(&agents),
        other => cli.cmd = other,
    }
    // Read while the process has one thread, as it can only be read safely then. The daemon's
    // day of the token budget starts at this zone's midnight.
    let zone = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let _ = ZONE.set(zone);
    let Some(cmd) = cli.cmd else {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            return top::run(false, None);
        }
        let _ = <Cli as clap::CommandFactory>::command().print_help();
        return ExitCode::SUCCESS;
    };
    match cmd {
        Cmd::Kinds => {
            for k in AgentKind::all() {
                println!("{k}");
            }
            ExitCode::SUCCESS
        }
        Cmd::Remark => match remark(
            std::env::var("FLEETOS_PROVIDER").ok().as_deref(),
            std::env::var("FLEETOS_MODEL").ok().as_deref(),
        ) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        Cmd::Parse { address } => match address.parse::<Address>() {
            Ok(a) => {
                println!("{a:?}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        // Reads the local time offset and then builds its own runtime.
        Cmd::Console {
            web: true,
            port,
            no_open,
            ..
        } => web::run(port, !no_open),
        Cmd::Console {
            float: true, focus, ..
        } => float_console(focus),
        Cmd::Console { once, focus, .. } => top::run(once, focus),
        // Needs no daemon.
        Cmd::Run {
            command,
            keep,
            tail,
        } => run::run(command, keep, tail),
        // Uses its own temp home, never $FLEETOS_HOME.
        Cmd::Bench { rounds, wake, json } => match tokio::runtime::Runtime::new() {
            Ok(rt) => rt.block_on(bench::run(rounds, wake, json)),
            Err(e) => fail(e),
        },
        cmd => match runtime(&cmd) {
            Ok(rt) => rt.block_on(run(cmd, zone)),
            Err(e) => fail(e),
        },
    }
}

fn runtime(cmd: &Cmd) -> std::io::Result<tokio::runtime::Runtime> {
    match cmd {
        // The local time offset can only be read safely while the process has one thread.
        Cmd::Events { .. } => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        _ => tokio::runtime::Runtime::new(),
    }
}

/// Who the control commands claim to act as: the worker whose shell or tool this is, which
/// fleetosd marks with `FLEETOS_WORKER`, else the human. fleetosd checks the claim against this
/// process's ancestry and acts as the worker or agent session it runs in, whatever the claim
/// (DESIGN.md section 16.24). A worker so keeps its own limits and may do only what its MCP
/// tools may (DESIGN.md section 10).
fn caller() -> String {
    std::env::var("FLEETOS_WORKER")
        .ok()
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "human".into())
}

/// `remark: (<provider> - <model>)`, or an error outside a worker, where fleetosd sets neither.
fn remark(provider: Option<&str>, model: Option<&str>) -> Result<String, &'static str> {
    match (
        provider.filter(|v| !v.is_empty()),
        model.filter(|v| !v.is_empty()),
    ) {
        (Some(p), Some(m)) => Ok(format!("remark: ({p} - {m})")),
        _ => Err("FLEETOS_PROVIDER and FLEETOS_MODEL are not set: not running inside a fleetos worker"),
    }
}

/// `fleetos console --float`: the console in a floating Rex layer, shown or hidden in turn
/// (specs/rex.md R-003).
fn float_console(focus: Option<String>) -> ExitCode {
    let Some(here) = rex_api::Here::from_env() else {
        return fail("--float needs a Rex terminal (REX_BLOCK is not set)");
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p.display().to_string(),
        Err(e) => return fail(e),
    };
    let mut argv = vec![exe, "console".to_owned()];
    if let Some(f) = focus {
        argv.extend(["--focus".to_owned(), f]);
    }
    match here.rex.toggle_console(&here.block, &argv) {
        Ok(done) => {
            println!("console {done}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

/// Print how a command went.
fn said(got: Result<String, String>) -> ExitCode {
    match got {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("fleetos: {e}");
    ExitCode::FAILURE
}

async fn run(cmd: Cmd, zone: time::UtcOffset) -> ExitCode {
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    match cmd {
        Cmd::Daemon { idle_exit } => {
            let _ = fleetos_daemon::VERSION.set(VERSION);
            let idle_exit = idle_exit.filter(|&s| s > 0).map(std::time::Duration::from_secs);
            match fleetos_daemon::serve_with_page(zone, paths, idle_exit, Some(web::host)).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(e),
            }
        }
        Cmd::Standalone { off, no_open, port } => web::standalone(&paths, !off, port, !no_open).await,
        Cmd::Login { url, no_open } => {
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            said(login::login(&Client::new(paths), &url, !no_open).await)
        }
        Cmd::Logout { server } => {
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            said(login::logout(&Client::new(paths), server.as_deref()).await)
        }
        Cmd::Mcp { kind, project } => {
            let cwd = std::env::current_dir().ok();
            let project = project
                .or_else(|| {
                    std::env::var("FLEETOS_PROJECT")
                        .ok()
                        .filter(|p| !p.is_empty())
                })
                .or_else(|| {
                    cwd.as_ref()
                        .and_then(|c| c.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "default".into());
            let exe = match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => return fail(e),
            };
            let worker = std::env::var("FLEETOS_WORKER")
                .ok()
                .filter(|w| !w.is_empty());
            let cfg = fleetos_mcp::Config {
                kind,
                paths,
                exe,
                project,
                session: std::env::var("FLEETOS_SESSION")
                    .ok()
                    .filter(|s| !s.is_empty()),
                cwd: cwd.map(|c| c.display().to_string()),
                endpoint: std::env::var("FLEETOS_ENDPOINT")
                    .ok()
                    .filter(|s| !s.is_empty())
                    // A server the agent starts from its own config gets no name from fleetosd,
                    // but in a worker it inherits the worker's.
                    .or_else(|| worker.clone()),
                worker: worker.is_some(),
                hops: std::env::var("FLEETOS_HOPS")
                    .ok()
                    .and_then(|h| h.parse().ok())
                    .unwrap_or(0),
            };
            match fleetos_mcp::serve(cfg).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(e),
            }
        }
        Cmd::Hook {
            kind,
            event,
            json,
            timeout_s,
            model,
        } => hook::run(paths, kind, event, json, timeout_s, model).await,
        Cmd::Peers { host } => print(
            Client::new(paths)
                .call("peers", json!({ "host": host }))
                .await,
        ),
        Cmd::Hosts => {
            // The fingerprint is made by the daemon on its first start, so start it.
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            print(Client::new(paths).call("hosts", json!({})).await)
        }
        Cmd::Pair {
            label,
            fingerprint,
            addr,
            control,
        } => {
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            print(
                Client::new(paths)
                    .call(
                        "pair",
                        json!({ "label": label, "fingerprint": fingerprint, "addr": addr, "control": control }),
                    )
                    .await,
            )
        }
        Cmd::Unpair { label } => print(
            Client::new(paths)
                .call("unpair", json!({ "label": label }))
                .await,
        ),
        Cmd::Log { thread, limit } => {
            let p = json!({ "thread": thread, "limit": limit });
            print(Client::new(paths).call("log", p).await)
        }
        Cmd::Spawn {
            kind,
            cwd,
            host,
            tier,
            model,
            effort,
            worktree,
            base,
            permissions,
            bypass,
            no_hold,
            allow_default_model,
            no_pane,
            name,
            supervisor,
            interactive,
            headless,
            mcp,
            task,
            check,
            json,
            args,
        } => {
            let interactive = if interactive {
                Some(true)
            } else if headless {
                Some(false)
            } else {
                None
            };
            let permissions = if bypass { Some("bypass".to_string()) } else { permissions };
            let hold = no_hold.then_some(false);
            // This machine's current directory means nothing on another host.
            let cwd = cwd.or_else(|| {
                std::env::current_dir()
                    .ok()
                    .filter(|_| host.is_none())
                    .map(|c| c.display().to_string())
            });
            let p = json!({ "as": caller(), "kind": kind, "cwd": cwd, "host": host, "tier": tier, "model": model, "effort": effort, "worktree": worktree, "base": base, "permissions": permissions, "hold": hold, "allow_default_model": allow_default_model.then_some(true), "name": name, "supervisor": supervisor, "interactive": interactive, "mcp": mcp, "args": (!args.is_empty()).then_some(args) });
            // A spawn needs fleetosd: the first one on a machine starts it (DESIGN.md 16.33).
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            let client = Client::new(paths);
            let mut spawned = client.call("spawn", p).await;
            if let Ok(v) = &mut spawned {
                show(v, no_pane);
            }
            // Spawn and dispatch in one: the task goes to the worker just started.
            if let (Ok(v), Some(prompt)) = (&mut spawned, task) {
                let worker = v["name"].as_str().unwrap_or_default().to_owned();
                let d = json!({ "as": caller(), "worker": worker, "prompt": prompt, "check": check });
                match client.call("dispatch", d).await {
                    Ok(given) => v["dispatched"] = given,
                    Err(e) => {
                        eprintln!("fleetos: {worker} is up, but the task was not given: {e}");
                        v["dispatched"] = Value::Null;
                    }
                }
            }
            say(spawned, json, said_spawned)
        }
        Cmd::Dispatch {
            worker,
            prompt,
            approvals,
            policy,
            no_hold,
            wall_s,
            check,
            allow_read,
            allow_write,
            fresh,
            done_when,
            max_steps_without_change,
            expects,
            shape,
            pr,
            role,
            json,
        } => {
            let hold = no_hold.then_some(false);
            let p = json!({ "as": caller(), "worker": worker, "prompt": prompt, "approvals": approvals, "policy": policy, "hold": hold, "wall_s": wall_s, "check": check, "allow_read": allow_read, "allow_write": allow_write, "fresh": fresh, "done_when": done_when, "max_steps_without_change": max_steps_without_change, "expects": expects, "shape": shape, "pr": pr, "role": role });
            say(Client::new(paths).call("dispatch", p).await, json, said_dispatched)
        }
        Cmd::Adopt { worker, to } => print(
            Client::new(paths)
                .call("adopt", json!({ "as": caller(), "worker": worker, "to": to }))
                .await,
        ),
        Cmd::Status { host } => {
            let client = Client::new(paths);
            if host.is_none()
                && let Ok(limits) = client.call("limits", json!({})).await
            {
                for w in limits["config_warnings"].as_array().into_iter().flatten() {
                    eprintln!("fleetos: warning: {}", w.as_str().unwrap_or_default());
                }
            }
            print(client.call("status", json!({ "host": host })).await)
        }
        Cmd::RunScript { file, detach, json } => {
            script::run(Client::new(paths), file, detach, json).await
        }
        Cmd::Scripts { run, limit, json } => script::list(Client::new(paths), run, limit, json).await,
        Cmd::Tasks { limit, host, json } => say(
            Client::new(paths)
                .call("tasks", json!({ "limit": limit, "host": host }))
                .await,
            json,
            said_tasks,
        ),
        Cmd::Events {
            follow,
            worker,
            sessions,
            json,
        } => {
            let kinds = if sessions { &events::SESSIONS[..] } else { &events::KINDS[..] };
            events::run(Client::new(paths), follow, worker, kinds, json).await
        }
        Cmd::Stats { since, json } => stats::run(Client::new(paths), since, json).await,
        Cmd::Publish { file, title, name } => {
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            publish::run(Client::new(paths), caller(), &file, title, name).await
        }
        Cmd::Agent { cmd } => agent::run(cmd).await,
        Cmd::Models { kind, json } => {
            if let Err(e) = start_daemon(&paths).await {
                return fail(e);
            }
            models::run(Client::new(paths), kind, json).await
        }
        Cmd::Result { task, host, json } => {
            let r = Client::new(paths)
                .call("result", json!({ "task": task, "host": host }))
                .await;
            match r {
                Ok(v) if !json => {
                    print_result(&v);
                    ExitCode::SUCCESS
                }
                r => print(r),
            }
        }
        Cmd::Watch { task, host } => watch(Client::new(paths), task, host).await,
        Cmd::Approvals { json: as_json } => {
            let r = Client::new(paths).call("approvals", json!({})).await;
            match r {
                Ok(v) if !as_json => {
                    print!("{}", approvals_table(&v));
                    ExitCode::SUCCESS
                }
                r => print(r),
            }
        }
        Cmd::Approve {
            request_id,
            allow,
            deny,
            for_task,
            note,
            host,
        } => {
            if allow == deny {
                return fail("pass exactly one of --allow or --deny");
            }
            let p = json!({ "as": caller(), "request_id": request_id, "allow": allow, "for_task": for_task, "note": note, "host": host });
            print(Client::new(paths).call("approve", p).await)
        }
        Cmd::Cancel {
            task,
            wrap_up,
            host,
        } => print(
            Client::new(paths)
                .call(
                    "cancel",
                    json!({ "as": caller(), "task": task, "wrap_up": wrap_up, "host": host }),
                )
                .await,
        ),
        Cmd::Handover {
            task,
            to,
            kill_old,
            host,
        } => print(
            Client::new(paths)
                .call(
                    "handover",
                    json!({ "as": caller(), "task": task, "to": to, "kill_old": kill_old, "host": host }),
                )
                .await,
        ),
        Cmd::Kill { worker } => print(
            Client::new(paths)
                .call("kill", json!({ "as": caller(), "worker": worker }))
                .await,
        ),
        Cmd::Schedule { cmd } => schedule::run(paths, caller(), cmd, zone).await,
        Cmd::Schedules { runs, json } => {
            let cmd = schedule::ScheduleCmd::List { runs, json };
            schedule::run(paths, caller(), cmd, zone).await
        }
        Cmd::Claude { args } => {
            use std::os::unix::process::CommandExt;
            let (program, argv, env) = claude_command(&args);
            // Replaced by claude: it owns the terminal from here.
            let err = std::process::Command::new(&program)
                .args(&argv)
                .envs(env)
                .exec();
            eprintln!("fleetos claude: could not start {program}: {err}");
            ExitCode::FAILURE
        }
        Cmd::Attach { worker } => match attach::attach(&paths, &worker).await {
            Ok(attach::Ended::Detached) => {
                println!("Detached from {worker}; it keeps running.");
                ExitCode::SUCCESS
            }
            Ok(attach::Ended::WorkerGone) => {
                println!("{worker} ended");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        Cmd::Screen { worker } => match Client::new(paths)
            .call("screen", json!({ "worker": worker }))
            .await
        {
            Ok(v) => {
                print!("{}", v["text"].as_str().unwrap_or(""));
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        Cmd::TerminalHook { event } => attach::hook(paths, &event).await,
        Cmd::Prune { older_than } => print(
            Client::new(paths)
                .call("prune", json!({ "as": caller(), "older_than": older_than }))
                .await,
        ),
        Cmd::Restart { when_idle, force } => update::restart(paths, when_idle, force).await,
        Cmd::Config {
            cmd: ConfigCmd::Check { file },
        } => {
            let path = file.unwrap_or_else(|| paths.config());
            match fleetos_daemon::check_config(&path) {
                Err(e) => {
                    eprintln!("fleetos config check: {e}");
                    ExitCode::FAILURE
                }
                Ok(warnings) if warnings.is_empty() => {
                    println!("ok: {}", path.display());
                    ExitCode::SUCCESS
                }
                Ok(warnings) => {
                    for w in &warnings {
                        eprintln!("warning: {w}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        Cmd::Update {
            from,
            no_agents,
            force,
        } => {
            update::run(
                paths,
                update::UpdateOpts {
                    from,
                    no_agents,
                    force,
                },
            )
            .await
        }
        Cmd::Hold { .. }
        | Cmd::Held { .. }
        | Cmd::Holder { .. }
        | Cmd::Shell { .. }
        | Cmd::Report { .. }
        | Cmd::Kinds
        | Cmd::Remark
        | Cmd::Parse { .. }
        | Cmd::Console { .. }
        | Cmd::Bench { .. }
        | Cmd::Run { .. } => {
            ExitCode::SUCCESS
        }
    }
}

/// The `approvals` answer as aligned columns, one request per line. The detail comes last, on
/// one line.
fn approvals_table(v: &Value) -> String {
    const COLUMNS: [&str; 6] = [
        "request_id",
        "worker",
        "task",
        "approvals",
        "tool",
        "detail",
    ];
    let open = v.as_array().map(Vec::as_slice).unwrap_or_default();
    if open.is_empty() {
        return "no open approvals\n".into();
    }
    let mut rows = vec![COLUMNS.map(str::to_uppercase)];
    rows.extend(open.iter().map(|a| {
        COLUMNS.map(|c| {
            a[c].as_str()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
    }));
    let widths: [usize; 6] =
        std::array::from_fn(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0));
    rows.iter()
        .map(|r| {
            let line: Vec<String> = r
                .iter()
                .zip(widths)
                .map(|(cell, w)| format!("{cell:<w$}"))
                .collect();
            format!("{}\n", line.join("  ").trim_end())
        })
        .collect()
}

/// Print each event of a task as one line until the task finishes.
async fn watch(client: Client, task: String, host: Option<String>) -> ExitCode {
    let mut since = 0i64;
    loop {
        let r = match client
            .call(
                "watch",
                json!({ "task": task, "since": since, "timeout_s": 50, "host": host }),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return fail(e),
        };
        for e in r["events"].as_array().into_iter().flatten() {
            println!(
                "{} {:<18} {}",
                e["seq"],
                e["kind"].as_str().unwrap_or(""),
                e["data"]
            );
        }
        since = r["cursor"].as_i64().unwrap_or(since);
        let state = r["task"]["state"].as_str().unwrap_or("");
        if matches!(state, "done" | "cancelled" | "failed") {
            println!("task {state}");
            return ExitCode::SUCCESS;
        }
    }
}

/// A task's state, its whole final text, then `result_json` pretty when the task has one.
fn print_result(v: &Value) {
    println!("state: {}", v["state"].as_str().unwrap_or(""));
    if let Some(d) = v["done_when"].as_str().filter(|d| !d.is_empty()) {
        println!("done when: {d}");
    }
    println!("{}", v["result"].as_str().unwrap_or(""));
    if !v["result_json"].is_null() {
        let j = &v["result_json"];
        println!(
            "\nresult_json:\n{}",
            serde_json::to_string_pretty(j).unwrap_or_else(|_| j.to_string())
        );
    }
}

pub(crate) async fn start_daemon(paths: &Paths) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    fleetos_daemon::ensure_running(paths, &exe)
        .await
        .map_err(|e| e.to_string())
}

/// Open a pane on a terminal worker just spawned, and say where in its answer as `pane`.
fn show(spawned: &mut Value, no_pane: bool) {
    let Some(name) = spawned["name"].as_str().map(str::to_owned) else {
        return;
    };
    if no_pane || spawned["terminal"] != json!(true) {
        return;
    }
    spawned["pane"] = match fleetos_daemon::pane::open(&name) {
        Ok(at) => json!(at),
        Err(why) => json!(format!("none: {why}")),
    };
}

/// An answer for a person in a terminal, in words with what to do next; JSON with `--json` or
/// when stdout is no terminal, so scripts and agents read it as before (DESIGN.md 16.33).
fn say(
    r: Result<Value, fleetos_daemon::client::ClientError>,
    json: bool,
    words: fn(&Value) -> String,
) -> ExitCode {
    use std::io::IsTerminal;
    if json || !std::io::stdout().is_terminal() {
        return print(r);
    }
    match r {
        Ok(v) => {
            print!("{}", words(&v));
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn said_spawned(v: &Value) -> String {
    let name = v["name"].as_str().unwrap_or("?");
    let model = v["model"].as_str().map(|m| format!(" ({m})")).unwrap_or_default();
    let cwd = v["cwd"].as_str().unwrap_or_default();
    let mut out = format!("{name}{model} is up in {cwd}\n");
    if let Some(pane) = v["pane"].as_str() {
        out.push_str(&format!("  its screen: {pane}\n"));
    }
    match v.get("dispatched") {
        Some(Value::Object(_)) => out.push_str(&said_dispatched(&v["dispatched"])),
        Some(_) => {}
        None => out.push_str(&format!(
            "  give it a task: fleetos dispatch {name} \"...\"  (or spawn with --task)\n"
        )),
    }
    if let Some(note) = v["note"].as_str() {
        out.push_str(&format!("  note: {note}\n"));
    }
    out
}

fn said_dispatched(v: &Value) -> String {
    let task = v["task"].as_str().unwrap_or("?");
    let worker = v["worker"].as_str().unwrap_or("?");
    let mut out = format!(
        "task {task} given to {worker}\n  follow it: fleetos watch {task}\n  its report: fleetos result {task}\n  or all of it: fleetos\n"
    );
    if let Some(w) = v["warning"].as_str() {
        out.push_str(&format!("  warning: {w}\n"));
    }
    out
}

/// This machine's zone, read in `main` while the process has one thread.
static ZONE: std::sync::OnceLock<time::UtcOffset> = std::sync::OnceLock::new();

/// An RFC 3339 time as `Thu 10 Dec 14:51` in this machine's zone.
fn local_minute(at: &str) -> String {
    let zone = ZONE.get().copied().unwrap_or(time::UtcOffset::UTC);
    let format = time::macros::format_description!(
        "[weekday repr:short] [day] [month repr:short] [hour]:[minute]"
    );
    time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|t| t.to_offset(zone).format(&format).ok())
        .unwrap_or_else(|| at.to_owned())
}

fn said_tasks(v: &Value) -> String {
    let tasks = v.as_array().cloned().unwrap_or_default();
    if tasks.is_empty() {
        return "no tasks yet: fleetos spawn --kind claude --task \"...\"\n".into();
    }
    let mut out = String::new();
    for t in &tasks {
        let first = |k: &str| {
            t[k].as_str()
                .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(|l| {
                    let cut: String = l.chars().take(70).collect();
                    if cut.len() < l.len() { format!("{cut}…") } else { cut }
                })
                .unwrap_or_default()
        };
        let when = local_minute(t["created_at"].as_str().unwrap_or_default());
        let state = match t["state"].as_str().unwrap_or("?") {
            "awaiting_approval" => "waiting on you",
            "running" => "working",
            other => other,
        };
        let said = match first("result") {
            r if !r.is_empty() => format!("→ {r}"),
            _ => first("prompt"),
        };
        out.push_str(&format!(
            "{state:<15} {:<28} {when}\n  {said}\n  fleetos result {}\n",
            t["worker"].as_str().unwrap_or("?"),
            t["id"].as_str().unwrap_or("?"),
        ));
    }
    out
}

fn print(r: Result<Value, fleetos_daemon::client::ClientError>) -> ExitCode {
    match r {
        Ok(v) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::remark;

    // spec: messaging.AC-010
    #[test]
    fn fleetos_claude_starts_claude_with_the_fleetos_channel() {
        let (program, argv, env) = super::claude_command(&["--model".into(), "x".into()]);
        assert_eq!(program, "claude");
        assert_eq!(
            argv,
            ["--dangerously-load-development-channels", "server:fleetos", "--model", "x"]
        );
        assert_eq!(env, [("FLEETOS_CHANNEL", "1")]);
    }

    #[test]
    fn remark_formats_provider_and_model() {
        assert_eq!(
            remark(Some("Anthropic"), Some("claude-opus-4-8")).expect("remark"),
            "remark: (Anthropic - claude-opus-4-8)"
        );
    }

    #[test]
    fn remark_errors_outside_a_worker() {
        assert!(remark(None, None).is_err());
        assert!(remark(Some("Anthropic"), None).is_err());
        assert!(remark(Some(""), Some("default")).is_err());
    }
}
