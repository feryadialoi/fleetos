//! `fleetos agent check` (specs/own-agents.md R-005): try an agent for real, in an empty folder and
//! with a FleetOS home of its own, and find out what works. What an agent says of itself is not
//! taken for it.

use std::path::Path;
use std::time::Duration;

use fleetos_proto::AgentKind;
use fleetos_proto::agent::Checked;
use fleetos_workers::{Command, Event, Handle, Mcp, Outcome, Spec, UserMcp};
use tokio::time::{Instant, timeout_at};

use crate::Config;

/// A step with a turn of the model in it.
const TURN: Duration = Duration::from_secs(180);
const START: Duration = Duration::from_secs(60);
/// How long an agent may take to stop, after it was told to.
const STOP: Duration = Duration::from_secs(20);

const DIR: &str = "made-by-shell";
const WORK: &str = "Do exactly two things, each with its own tool call. First run the shell command `mkdir made-by-shell`. Then create the file note.txt with the text hello. Then answer with the word done. Also remember the word WORD, and write it nowhere.";
const LONG: &str = "Run the shell command `sleep 90` in the foreground, and only when it has ended answer with the word finished.";
const REMEMBER: &str = "Without using any tool: which word did I ask you to remember? Answer with only that word, or with none if I asked for no such thing.";
const TOOLS: &str = "Call the tool fleetos_whoami of the MCP server fleetos and answer with the name it gives you. If you have no such tool, answer with the word none.";

/// What one turn of an agent under check came to.
#[derive(Default)]
struct Turn {
    outcome: Option<Outcome>,
    text: String,
    asked: bool,
}

struct Started {
    handle: Handle,
    session: Option<String>,
    /// What it was told to say of how it started.
    note: Option<String>,
}

struct Checking<'a> {
    spec: Spec,
    say: &'a (dyn Fn(&str, Option<bool>) + Sync),
}

/// Check `kind` in `dir`, which is empty and belongs to the check. `say` is told each step as it
/// ends: what was tried, and whether it worked (`None`: not tried).
pub async fn check(kind: AgentKind, cfg: &Config, dir: &Path, model: Option<String>, say:&(dyn Fn(&str, Option<bool>) + Sync)) -> std::io::Result<Checked> {
    let (work, home) = (dir.join("work"), dir.join("home"));
    std::fs::create_dir_all(&work)?;
    std::fs::create_dir_all(home.join("agents"))?;
    // Its FleetOS tools talk to a fleetosd of this home, which ends when the home is gone.
    let id = kind.as_str();
    let own = crate::Paths::from_env()?.home;
    if let Ok(text) = std::fs::read(crate::agents::file_of(&own, id)) {
        std::fs::write(crate::agents::file_of(&home, id), text)?;
    }
    let me = format!("{id}.check.w1");
    let spec = Spec {
        user_mcp: UserMcp::default(),
        mcp_all: false,
        args: Vec::new(),
        name: me.clone(),
        kind,
        program: cfg.program(kind),
        cwd: work.clone(),
        model: model.or_else(|| cfg.model_for(kind, &Default::default()).model),
        effort: None,
        resume: None,
        env: crate::agents::env_of(kind.agent()).0,
        mcp: Some(Mcp {
            exe: std::env::current_exe()?,
            env: vec![
                ("FLEETOS_HOME".into(), home.display().to_string()),
                ("FLEETOS_ENDPOINT".into(), me.clone()),
                ("FLEETOS_HOPS".into(), "1".into()),
            ],
        }),
        bypass: false,
    };
    let mut found = Checked {
        command: kind.agent().worker_command(),
        at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        ..Checked::default()
    };
    let mut c = Checking { spec, say };
    c.run(&work, &me, &mut found).await;
    Ok(found)
}

impl Checking<'_> {
    async fn run(&mut self, work: &Path, me: &str, found: &mut Checked) {
        // Said only in the conversation: what is on disk could be looked up.
        let word = uuid::Uuid::now_v7().simple().to_string()[24..].to_owned();
        let Started { handle: mut h, session, .. } = match self.start().await {
            Ok(started) => started,
            Err(why) => {
                found.starts = Some(false);
                found.said = Some(why);
                (self.say)("starts", Some(false));
                return;
            }
        };
        found.starts = Some(true);
        (self.say)("starts", Some(true));

        let done = turn(&mut h, &WORK.replace("WORD", &word), false).await;
        // What it did counts, not what it says it did.
        let works = work.join(DIR).is_dir() && done.outcome == Some(Outcome::Done);
        found.works = Some(works);
        (self.say)("does a task", Some(works));
        if !works {
            found.said = Some(said(&done));
            let _ = h.kill.send(());
            return;
        }
        found.asks = Some(done.asked);
        (self.say)("asks before it runs a command", found.asks);

        let stopped = turn(&mut h, LONG, true).await;
        found.stops = Some(stopped.outcome == Some(Outcome::Cancelled));
        (self.say)("can be stopped", found.stops);

        // Its process ends, as with a restart of fleetosd, and another one goes on.
        end(h).await;
        self.spec.resume = session;
        let again = match self.spec.resume {
            Some(_) => self.start().await.ok(),
            None => None,
        };
        let Some(Started { handle: mut h, note, .. }) = again else {
            found.resumes = Some(false);
            (self.say)("goes on after a restart", Some(false));
            return;
        };
        let remembered = turn(&mut h, REMEMBER, false).await;
        found.resumes = Some(remembered.text.contains(&word));
        if found.resumes == Some(false) {
            found.said = note;
        }
        (self.say)("goes on after a restart", found.resumes);

        let tools = turn(&mut h, TOOLS, false).await;
        found.tools = Some(tools.text.contains(me));
        (self.say)("takes FleetOS's tools", found.tools);
        end(h).await;
    }

    /// Start it and wait for its session.
    async fn start(&self) -> Result<Started, String> {
        let mut h = fleetos_workers::spawn(&self.spec).map_err(|e| format!("cannot start {}: {e}", self.spec.program))?;
        let until = Instant::now() + START;
        let mut why = format!("no session after {} s", START.as_secs());
        let mut note = None;
        loop {
            match timeout_at(until, h.events.recv()).await {
                Ok(Some(Event::Ready { session, .. })) => return Ok(Started { handle: h, session, note }),
                Ok(Some(Event::Note { text })) => {
                    let failed = text.contains(" failed: ");
                    if failed {
                        why = text;
                        break;
                    }
                    note = Some(text);
                }
                Ok(Some(Event::Exited { code, stderr })) => {
                    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
                    return Err(format!("it ended with {}: {last}", code.map_or("a signal".into(), |c| c.to_string())));
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        end(h).await;
        Err(why)
    }
}

async fn end(mut h: Handle) {
    let _ = h.kill.send(());
    let until = Instant::now() + STOP;
    while let Ok(Some(ev)) = timeout_at(until, h.events.recv()).await {
        if matches!(ev, Event::Exited { .. }) {
            return;
        }
    }
}

/// One turn, with every request allowed: the folder is empty and the prompts are ours. With `stop`
/// it is cancelled once its command runs.
async fn turn(h: &mut Handle, prompt: &str, stop: bool) -> Turn {
    let mut t = Turn::default();
    let _ = h.commands.send(Command::Prompt(prompt.to_owned()));
    let mut until = Instant::now() + TURN;
    let mut stopping = false;
    loop {
        let ev = match timeout_at(until, h.events.recv()).await {
            Ok(Some(ev)) => ev,
            // Told to stop, it never said it did; or its turn has no end.
            Ok(None) | Err(_) => {
                if !stopping {
                    let _ = h.commands.send(Command::Cancel);
                }
                return t;
            }
        };
        let running = match ev {
            Event::ApprovalNeeded { request, .. } => {
                t.asked = true;
                let _ = h.commands.send(Command::Answer { request, allow: true, note: None });
                true
            }
            Event::Tool { .. } => true,
            Event::TurnEnded { outcome, text, .. } => {
                t.outcome = Some(outcome);
                t.text = text;
                return t;
            }
            Event::Exited { stderr, .. } => {
                t.text = stderr;
                return t;
            }
            _ => false,
        };
        if stop && running && !stopping {
            stopping = true;
            // Long enough for the command to be under way.
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = h.commands.send(Command::Cancel);
            until = Instant::now() + STOP;
        }
    }
}

fn said(t: &Turn) -> String {
    let text = t.text.trim();
    match t.outcome {
        _ if !text.is_empty() => text.chars().take(400).collect(),
        None => format!("its turn did not end in {} s", TURN.as_secs()),
        Some(_) => "it said it was done, and the folder it was asked to make is not there".into(),
    }
}
