//! `fleetos top`: a live terminal dashboard for supervising workers (DESIGN.md 9.8).
//!
//! The screen and the keys run on the main thread. A second thread reads the daemon about once a
//! second and does what the keys ask, so a slow daemon never stops the drawing.

mod draw;
mod focus;
mod inside;
pub(crate) mod layout;
mod poll;
mod request;
pub(crate) mod state;

use std::io::{ErrorKind, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use fleetos_daemon::{Client, Paths};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event};
use time::{OffsetDateTime, UtcOffset};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use state::{Action, App, Link, Update};

/// How often the daemon is read.
const EVERY: Duration = Duration::from_secs(1);

/// The longest the screen waits for a key before it draws again.
const FRAME: Duration = Duration::from_millis(100);

const ONCE_WIDTH: u16 = 100;

/// To the reading thread.
enum Ask {
    Watch(Option<String>),
    Focus(Vec<String>),
    /// Whether the stats view shows, which alone reads the stats.
    Stats(bool),
    Do(Action),
}

/// From the reading thread.
enum Told {
    Read(Result<Box<Update>, String>),
    Did(Result<String, String>),
}

fn now() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// This machine's name, without the `.local` macOS adds.
fn hostname() -> String {
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    name.strip_suffix(".local")
        .map(str::to_owned)
        .unwrap_or(name)
}

/// The workers whose tool calls the focused screen shows.
fn focused(app: &App) -> Vec<String> {
    app.focus_cards()
        .into_iter()
        .map(|(w, _)| w.name.clone())
        .collect()
}

/// Run the dashboard, or with `once` print one frame; `focus` names what to open focused on,
/// and `view` the view to open in.
/// Call it while the process has one thread: only then can the local time offset be read.
pub fn run(once: bool, focus: Option<String>, view: Option<state::View>) -> ExitCode {
    if !once && !std::io::stdout().is_terminal() {
        return crate::fail(
            "top needs a terminal; for a feed use `fleetos events` (--follow), \
             or `fleetos top --once` for one frame",
        );
    }
    let zone = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return crate::fail(e),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return crate::fail(e),
    };
    let mut app = App::new(hostname(), zone);
    app.wanted_focus = focus;
    app.view = view.unwrap_or(app.view);
    let client = Client::new(paths);
    if once {
        print_frame(&runtime, &client, app)
    } else {
        match live(runtime, client, app) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => crate::fail(e),
        }
    }
}

/// The width `--once` draws at: the terminal's, else `COLUMNS`, else 100.
fn once_width() -> u16 {
    let terminal = std::io::stdout()
        .is_terminal()
        .then(terminal_size::terminal_size)
        .flatten()
        .map(|(width, _)| width.0);
    terminal
        .or_else(|| std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()))
        .filter(|w| *w > 0)
        .unwrap_or(ONCE_WIDTH)
}

/// One frame, as tall as it needs to be, without color. Fails when no daemon answers.
fn print_frame(runtime: &Runtime, client: &Client, mut app: App) -> ExitCode {
    let wanted = app.wanted_focus.clone();
    let read = runtime.block_on(async {
        let mut poller = poll::Poller::default();
        poller.stats(app.view == state::View::Stats);
        app.apply(poller.poll(client).await?, now());
        // The first read picks the selection and the focus; the second reads their events.
        poller.focus(focused(&app));
        poller.watch(app.selected_task());
        app.apply(poller.poll(client).await?, now());
        Ok::<(), String>(())
    });
    let answered = read.is_ok();
    // One frame of everything would pass for the focused one that was asked for.
    if answered
        && app.focus.is_none()
        && let Some(name) = wanted
    {
        return crate::fail(format!("no supervisor, worker or project named {name}"));
    }
    if let Err(e) = read {
        app.link = Link::Offline(e);
    }
    let width = once_width();
    let at = now();
    let height = draw::natural_height(&app, width, at);
    // A test backend cannot fail. These patterns stop compiling if that ever changes.
    let Ok(mut terminal) = Terminal::new(TestBackend::new(width, height));
    let Ok(_) = terminal.draw(|f| {
        draw::draw(f, &app, at);
    });
    let text = draw::text_of(terminal.backend().buffer());
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => crate::fail(e),
        _ if answered => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

/// Read the daemon every [`EVERY`], and at once after a change of selection or an action. Ends
/// when the screen is gone.
async fn read(
    client: Client,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    tell: mpsc::UnboundedSender<Told>,
) {
    let mut poller = poll::Poller::default();
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            ask = asks.recv() => match ask {
                Some(Ask::Watch(task)) => poller.watch(task),
                Some(Ask::Focus(workers)) => poller.focus(workers),
                Some(Ask::Stats(shown)) => poller.stats(shown),
                Some(Ask::Do(action)) => {
                    let did = poll::act(&client, action).await;
                    if tell.send(Told::Did(did)).is_err() {
                        return;
                    }
                }
                None => return,
            }
        }
        let read = poller.poll(&client).await.map(Box::new);
        if tell.send(Told::Read(read)).is_err() {
            return;
        }
    }
}

fn live(runtime: Runtime, client: Client, mut app: App) -> std::io::Result<()> {
    let (ask, asks) = mpsc::unbounded_channel();
    let (tell, mut told) = mpsc::unbounded_channel();
    // Left running at exit: the process ends, and nothing it does needs finishing.
    std::thread::spawn(move || runtime.block_on(read(client, asks, tell)));
    // Also restores the terminal if the program panics.
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        let mut watching = None;
        let mut reading = Vec::new();
        let mut stats_shown = false;
        loop {
            while let Ok(message) = told.try_recv() {
                match message {
                    Told::Read(Ok(update)) => app.apply(*update, now()),
                    Told::Read(Err(e)) => app.link = Link::Offline(e),
                    Told::Did(Ok(said)) => app.notify(said, false, now()),
                    Told::Did(Err(e)) => app.notify(e, true, now()),
                }
            }
            let task = app.selected_task();
            if task != watching {
                watching = task.clone();
                let _ = ask.send(Ask::Watch(task));
            }
            let stats = app.view == state::View::Stats && app.focus.is_none();
            if stats != stats_shown {
                stats_shown = stats;
                let _ = ask.send(Ask::Stats(stats));
            }
            let workers = focused(&app);
            if workers != reading {
                reading = workers.clone();
                let _ = ask.send(Ask::Focus(workers));
            }
            let at = now();
            let mut seen = request::Seen::new();
            terminal.draw(|f| seen = draw::draw(f, &app, at))?;
            // The next key is judged by what this frame shows.
            app.seen = seen;
            if !event::poll(FRAME)? {
                continue;
            }
            // One key per frame, so each is read against what is on the screen.
            if let Event::Key(key) = event::read()? {
                match app.key(key, now()) {
                    Some(Action::Quit) => return Ok(()),
                    Some(action) => {
                        let _ = ask.send(Ask::Do(action));
                    }
                    None => {}
                }
            }
        }
    })();
    ratatui::restore();
    result
}
