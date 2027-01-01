//! The console page this daemon serves itself (specs/console-access.md): always at the same
//! address, on this computer only. While it is on, the computer is standalone: no paired host
//! may control it.

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use serde_json::json;
use time::UtcOffset;

use super::control::HUMAN;
use super::{Daemon, RpcResult};
use crate::config::LoginConfig;
use crate::paths::Paths;
use crate::rpc::RpcError;

/// Which page: without a sign-in on this computer only, or with one for a server.
pub enum Page {
    Standalone,
    Login(LoginConfig),
}

/// Serves the page on a listener, in a runtime of its own: ending that runtime ends every open
/// stream and terminal with it. The page is in the CLI's crate, so the CLI gives this.
pub type PageHost = fn(TcpListener, &Paths, UtcOffset, Page) -> Result<tokio::runtime::Runtime, String>;

/// Where the page is, so that it can be a bookmark.
const PORT: u16 = 7480;

const BOTH: &str = "this computer has a page with a sign-in ([login] in config.toml), so it cannot \
                    also be standalone (`fleetos standalone`), which has none: turn one of them off";

pub(super) struct PageState {
    host: Option<PageHost>,
    zone: UtcOffset,
    on: AtomicBool,
    open: Mutex<Option<Open>>,
}

struct Open {
    port: u16,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for Open {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
    }
}

impl PageState {
    pub(super) fn new(host: Option<PageHost>, zone: UtcOffset) -> PageState {
        PageState { host, zone, on: AtomicBool::new(false), open: Mutex::new(None) }
    }

    /// Whether this computer is standalone: also when its page could not open.
    pub(super) fn standalone(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }
}

#[derive(Deserialize)]
pub(super) struct StandaloneParams {
    #[serde(rename = "as")]
    caller: Option<String>,
    /// Turn it on or off; left out, only say how it is.
    on: Option<bool>,
    port: Option<u16>,
}

impl Daemon {
    /// Open the page again when it was on before this daemon started.
    pub(super) fn restore_page(&self) {
        let kept = std::fs::read_to_string(self.paths().standalone()).ok();
        self.page.on.store(kept.is_some(), Ordering::SeqCst);
        let opened = match (self.login(), kept) {
            (Err(e), _) => Err(e),
            (Ok(Some(_)), Some(_)) => Err(BOTH.to_owned()),
            (Ok(Some(l)), None) => {
                eprintln!("fleetosd: the console page is at {} (127.0.0.1:{})", l.url, l.port);
                self.open_page(l.port, Page::Login(l)).map(|_| ())
            }
            (Ok(None), Some(port)) => {
                self.open_page(port.trim().parse().unwrap_or(PORT), Page::Standalone).map(|_| ())
            }
            (Ok(None), None) => Ok(()),
        };
        if let Err(e) = opened {
            eprintln!("fleetosd: the console page is not open: {e}");
        }
    }

    fn login(&self) -> Result<Option<LoginConfig>, String> {
        self.cfg.login.ready(|name| std::env::var(name).ok())
    }

    /// Where this computer's page is, for the address of a page made here: its sign-in address,
    /// or the one it serves standalone. None while it serves none.
    pub(super) fn page_address(&self) -> Option<String> {
        if let Ok(Some(l)) = self.login() {
            return Some(l.url);
        }
        let open = self.page.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.as_ref().map(|o| format!("http://localhost:{}", o.port))
    }

    /// Close the page; what it had open ends with it.
    pub(super) fn close_page(&self) {
        *self.page.open.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn paths(&self) -> Paths {
        Paths::new(&self.home)
    }

    /// Serve the page on `port` and give the port it got.
    fn open_page(&self, port: u16, page: Page) -> Result<u16, String> {
        let host = self.page.host.ok_or("this daemon has no console page")?;
        let mut open = self.page.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(o) = open.as_ref().filter(|o| o.port == port) {
            return Ok(o.port);
        }
        // Loopback only: there is no sign-in on this page.
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => format!(
                "another program uses port {port}: close it (it may be `fleetos console --web`), \
                 or choose another with --port"
            ),
            _ => format!("cannot listen on port {port}: {e}"),
        })?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let runtime = Some(host(listener, &self.paths(), self.page.zone, page)?);
        *open = Some(Open { port, runtime });
        Ok(port)
    }

    /// `fleetos standalone`. Its answer says whether the caller is the human, who alone may turn
    /// it on or off: `fleetos login` asks that before anything else.
    pub(super) fn standalone(self: &Arc<Self>, p: StandaloneParams) -> RpcResult {
        let human = p.caller.as_deref() == Some(HUMAN);
        if let Some(on) = p.on {
            if !human {
                return Err(RpcError::app(
                    "human_only",
                    "only you turn standalone on or off, and this runs inside an agent's session: \
                     run it in a terminal of your own",
                ));
            }
            let kept = self.paths().standalone();
            let io = |e: std::io::Error| RpcError::app("internal", format!("{}: {e}", kept.display()));
            if on {
                if !matches!(self.login(), Ok(None)) {
                    return Err(RpcError::app("page_not_open", BOTH));
                }
                let port = self
                    .open_page(p.port.unwrap_or(PORT), Page::Standalone)
                    .map_err(|e| RpcError::app("page_not_open", e))?;
                std::fs::write(&kept, port.to_string()).map_err(io)?;
            } else {
                match std::fs::remove_file(&kept) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
                    _ => self.close_page(),
                }
            }
            if self.page.on.swap(on, Ordering::SeqCst) != on {
                self.event(None, "standalone", "standalone", json!({ "on": on, "by": HUMAN }));
                self.redial_owner();
            }
        }
        let open = self.page.open.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(json!({
            "on": self.page.standalone(),
            "human": human,
            "url": open.as_ref().map(|o| format!("http://localhost:{}", o.port)),
        }))
    }
}
