//! Pages made by agents (specs/pages.md). The server a computer joined keeps its pages, so a
//! publish on a laptop goes up to it; a computer without a server keeps its own.
//!
//! Only `publish` is an agent's. Everything that shows, shares or deletes a page is the
//! person's, and the page that serves them is the only one that calls it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleetos_mesh::Connection;
use fleetos_store::NewVersion;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::owner::{COMPUTER, OWNER, human_only};
use super::{Daemon, RpcResult, store_err};
use crate::pages::{MAX_PAGE, MAX_PART, check_html, check_name, clean_title, title_of, too_big};
use crate::rpc::RpcError;

/// How long a page sent in parts waits for its next part.
const PART_WITHIN: Duration = Duration::from_secs(300);
/// The pages one sender has half sent at most.
const OPEN_UPLOADS: usize = 16;
/// How long a computer has to keep a page up on its server.
const KEEP_WITHIN: Duration = Duration::from_secs(60);

struct Upload {
    html: String,
    /// The number the next part must have.
    next: u32,
    at: Instant,
}

/// Pages that arrive in parts, by who sends them and the id they share.
#[derive(Default)]
pub(super) struct Uploads(Mutex<HashMap<String, Upload>>);

impl Uploads {
    /// Add `part` from `who` to the page `id`. The whole page when this was its last part, and
    /// none while it waits for more. A call without an id is a whole page of one part.
    fn take(&self, who: &str, id: Option<&str>, number: Option<u32>, last: bool, part: String) -> Result<Option<String>, RpcError> {
        if part.len() > MAX_PART {
            return Err(RpcError::app(
                "part_too_big",
                "one call carries at most 1 MiB: send a larger page in parts, with an id and last",
            ));
        }
        let Some(id) = id else {
            return Ok(Some(part));
        };
        let mut open = self.0.lock().unwrap_or_else(|p| p.into_inner());
        open.retain(|_, u| u.at.elapsed() < PART_WITHIN);
        let Some(number) = number else {
            return Err(RpcError::invalid_params("a part of a page carries its number, from 0, as `part`"));
        };
        let key = format!("{who}\n{id}");
        // Parts come in order, from the first. One that does not follow what is here is of a page
        // that was lost (fleetosd restarted, or it waited too long): never keep it as a whole page.
        if open.get(&key).map_or(0, |u| u.next) != number {
            open.remove(&key);
            return Err(RpcError::app(
                "upload_lost",
                format!("part {number} of the page came, and the parts before it are not here: send the whole page again"),
            ));
        }
        if !open.contains_key(&key) && open.keys().filter(|k| k.starts_with(&format!("{who}\n"))).count() >= OPEN_UPLOADS {
            return Err(RpcError::app("too_many_uploads", "too many pages are half sent: finish one first"));
        }
        let upload = open.entry(key.clone()).or_insert_with(|| Upload { html: String::new(), next: 0, at: Instant::now() });
        upload.html.push_str(&part);
        upload.next += 1;
        upload.at = Instant::now();
        if upload.html.len() > MAX_PAGE {
            open.remove(&key);
            return Err(RpcError::app("page_too_big", too_big(MAX_PAGE + 1)));
        }
        Ok(if last { open.remove(&key).map(|u| u.html) } else { None })
    }
}

#[derive(Deserialize)]
pub(super) struct PublishParams {
    #[serde(rename = "as")]
    caller: String,
    name: String,
    #[serde(default)]
    title: Option<String>,
    html: String,
    /// Shared by the parts of one page.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    part: Option<u32>,
    #[serde(default)]
    last: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    List,
    /// One page, by its id or by the secret of its link. Its HTML unless `html` is false.
    Get {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        secret: Option<String>,
        #[serde(default)]
        version: Option<i64>,
        #[serde(default = "yes")]
        html: bool,
    },
    Share { id: String, on: bool },
    Remove { id: String },
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
pub(super) struct PagesParams {
    #[serde(rename = "as")]
    caller: String,
    #[serde(flatten)]
    op: Op,
}

/// A page whole, ready to keep.
struct Whole {
    by: String,
    team: String,
    project: String,
    /// The computer it was made on, empty for this one.
    host: String,
    name: String,
    title: Option<String>,
    html: String,
}

/// `bytes` random bytes from the system, in hex: an id, or the secret of a link.
fn random_hex(bytes: usize) -> Result<String, RpcError> {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| RpcError::internal(format!("no randomness for a page: {e}")))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn unknown(id: &str) -> RpcError {
    RpcError::app("unknown_page", format!("there is no page {}", id.chars().take(40).collect::<String>()))
}

impl Daemon {
    /// The server this computer joined, whose pages they are: none on a server or when this
    /// computer is standalone.
    fn page_server(&self) -> Option<String> {
        if self.page.standalone() {
            return None;
        }
        self.store().hosts().ok()?.into_iter().find(|h| h.link.as_deref() == Some(OWNER)).map(|h| h.label)
    }

    /// An agent or the person publishes a page.
    pub(super) async fn publish(self: &Arc<Self>, p: PublishParams) -> RpcResult {
        let Some(html) = self.uploads.take(&p.caller, p.id.as_deref(), p.part, p.last, p.html)? else {
            return Ok(json!({ "received": true }));
        };
        let title = self.page_checked(&p.name, p.title.as_deref(), &html)?;
        let (team, task) = match self.standing_of(&p.caller) {
            Some((root, task)) => (root, task),
            None => (p.caller.clone(), None),
        };
        let whole = Whole {
            by: p.caller.clone(),
            team,
            project: self.project_of(&p.caller),
            host: String::new(),
            name: p.name,
            title: Some(title.clone()),
            html,
        };
        let made = match self.page_server() {
            None => self.keep(whole)?,
            Some(server) => self.keep_up(&server, &whole).await?,
        };
        // The maker's conversation has the page where it was made (specs/pages.md R-009).
        let data = json!({ "id": made["id"], "title": title, "version": made["version"] });
        self.event(task, &p.caller, "page", data);
        Ok(made)
    }

    /// The name and the page checked, and its title: the one given, else the page's own, else
    /// its name.
    fn page_checked(&self, name: &str, title: Option<&str>, html: &str) -> Result<String, RpcError> {
        check_name(name).map_err(|e| RpcError::app("bad_page_name", e))?;
        check_html(html).map_err(|e| RpcError::app("bad_page", e))?;
        let given = title.map(clean_title).filter(|t| !t.is_empty());
        Ok(given.or_else(|| title_of(html)).unwrap_or_else(|| name.to_owned()))
    }

    fn project_of(&self, name: &str) -> String {
        let store = self.store();
        store
            .endpoint(name)
            .ok()
            .flatten()
            .map(|e| e.project)
            .or_else(|| store.workers().ok()?.into_iter().find(|w| w.name == name).map(|w| w.project))
            .unwrap_or_default()
    }

    /// Keep a page here: a new page, or the next version of the one of its team and name.
    fn keep(self: &Arc<Self>, w: Whole) -> RpcResult {
        let title = w.title.clone().unwrap_or_else(|| w.name.clone());
        let id = random_hex(16)?;
        let at = i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0);
        let page = self
            .store()
            .page_publish(&NewVersion {
                id: &id,
                team: &w.team,
                name: &w.name,
                title: &title,
                by: &w.by,
                project: &w.project,
                host: &w.host,
                html: &w.html,
                at,
            })
            .map_err(store_err)?;
        Ok(json!({ "id": page.id, "version": page.version, "title": page.title, "url": self.page_url("page", &page.id) }))
    }

    /// `/page/<id>` or `/p/<secret>`, in full when this computer knows where its page is.
    fn page_url(&self, kind: &str, what: &str) -> String {
        let base = self.page_address().unwrap_or_default();
        let kind = if kind == "page" { "page" } else { "p" };
        format!("{base}/{kind}/{what}")
    }

    /// Send a page up to `server`, in parts. Its answer is the page's.
    async fn keep_up(&self, server: &str, w: &Whole) -> RpcResult {
        let html = w.html.as_str();
        let upload = random_hex(8)?;
        let calls = crate::pages::calls(&w.name, w.title.as_deref(), html, &upload)
            .map_err(|e| RpcError::app("bad_page", e))?;
        let mut answer = Value::Null;
        for call in calls {
            let req = json!({
                "op": "page_publish", "by": w.by, "team": w.team, "project": w.project,
                "name": call["name"], "title": call["title"], "html": call["html"],
                "upload": call.get("id"), "part": call.get("part"), "last": call["last"] == json!(true),
            });
            let mut got = self.ask_host(server, &req, KEEP_WITHIN).await.map_err(|e| match e.reason() {
                Some("host_unreachable") => RpcError::app(
                    "server_unreachable",
                    format!("this computer joined {server}, which keeps its pages, and {server} does not answer now: publish again when it is back ({})", e.message),
                ),
                _ => e,
            })?;
            answer = got["result"].take();
        }
        Ok(answer)
    }

    /// A page from a computer that joined this one: kept here, as made there.
    pub(super) fn on_page_publish(self: &Arc<Self>, from: &str, conn: &Connection, mut req: Value) -> RpcResult {
        let host = self.store().host(from).map_err(store_err)?;
        if self.page.standalone()
            || !self.proven(from, conn)
            || host.and_then(|h| h.link).as_deref() != Some(COMPUTER)
        {
            return Err(RpcError::app("unknown_host", format!("{from} is not a computer that joined this one")));
        }
        let text = |req: &mut Value, key: &str| req[key].take().as_str().map(str::to_owned).unwrap_or_default();
        let html = text(&mut req, "html");
        let upload = req["upload"].as_str().map(str::to_owned);
        let who = format!("host:{from}");
        let Some(html) = self.uploads.take(&who, upload.as_deref(), req["part"].as_u64().and_then(|n| u32::try_from(n).ok()), req["last"] == json!(true), html)? else {
            return Ok(json!({ "received": true }));
        };
        let (name, title) = (text(&mut req, "name"), text(&mut req, "title"));
        let title = self.page_checked(&name, Some(&title), &html)?;
        // Named as the computer it came from: a name there is never a name here.
        let at = |s: String| format!("{s}@{from}");
        let (by, team, project) = (text(&mut req, "by"), text(&mut req, "team"), text(&mut req, "project"));
        if by.is_empty() || team.is_empty() {
            return Err(RpcError::app("bad_page", "a page names its maker and its team"));
        }
        self.keep(Whole { by: at(by), team: at(team), project, host: from.to_owned(), name, title: Some(title), html })
    }

    /// `pages`: what the person does with them.
    /// Tell every open console that a page changed in a way its maker did not make, so that a
    /// second browser reads it again. It is the person's own act, not any agent's.
    fn page_changed(self: &Arc<Self>, id: &str, what: &str) {
        self.event(None, "human", "page", json!({ "id": id, "change": what }));
    }

    pub(super) fn pages(self: &Arc<Self>, p: PagesParams) -> RpcResult {
        human_only(&p.caller)?;
        let store = self.store();
        match p.op {
            Op::List => Ok(json!(store.pages().map_err(store_err)?)),
            Op::Get { id, secret, version, html } => {
                let page = match (&id, &secret) {
                    (Some(id), None) => store.page(id),
                    (None, Some(s)) => store.page_of_secret(s),
                    _ => return Err(RpcError::invalid_params("give the id of a page, or the secret of its link")),
                }
                .map_err(store_err)?
                .ok_or_else(|| unknown(id.as_deref().unwrap_or("")))?;
                let mut out = json!(page);
                // A link shows what is newest; the person's page may ask for an older one.
                let version = if id.is_some() { version } else { None };
                let shown = store.page_html(&page.id, version).map_err(store_err)?;
                let Some(shown) = shown else {
                    return Err(RpcError::app("unknown_version", format!("{} has no version {}", page.name, version.unwrap_or(0))));
                };
                out["versions"] = json!(store.page_versions(&page.id).map_err(store_err)?);
                out["shown"] = json!(version.unwrap_or(page.version));
                if html {
                    out["html"] = json!(shown);
                }
                if id.is_some()
                    && let Some(link) = store.page_secret(&page.id).map_err(store_err)?
                {
                    out["link"] = json!(self.page_url("p", &link));
                }
                Ok(out)
            }
            Op::Share { id, on } => {
                let link = if on {
                    let link = store.page_share(&id, &random_hex(32)?).map_err(store_err)?.ok_or_else(|| unknown(&id))?;
                    Some(self.page_url("p", &link))
                } else {
                    if !store.page_unshare(&id).map_err(store_err)? {
                        return Err(unknown(&id));
                    }
                    None
                };
                drop(store);
                self.page_changed(&id, if on { "shared" } else { "private" });
                Ok(json!({ "link": link }))
            }
            Op::Remove { id } => {
                if !store.page_remove(&id).map_err(store_err)? {
                    return Err(unknown(&id));
                }
                drop(store);
                self.page_changed(&id, "removed");
                Ok(json!({ "removed": true }))
            }
        }
    }
}
