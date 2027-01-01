//! Pictures and files in a message (specs/message-files.md). Each is kept in a folder of its own
//! under `<home>/files` on the computer of the agent, and the message names its path. An agent
//! reads the files that were sent to it without asking.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::owner::human_only;
use super::policy::{extract_command, extract_edit_paths, is_file_call, is_read};
use super::{Daemon, RpcResult, store_err};
use crate::rpc::RpcError;

/// The most files of one message, and the most bytes of one file.
const MAX_FILES: usize = 10;
const MAX_BYTES: u64 = 10 << 20;
/// The most bytes one `put` takes, and one `get` gives: a call crosses the mesh in one frame.
const PUT_MAX: usize = 1 << 20;
const PIECE: u64 = 512 << 10;
/// A name's most characters and bytes.
const NAME_CHARS: usize = 100;
const NAME_BYTES: usize = 200;
/// What is kept beside a file. No file's own name begins with a dot.
const META: &str = ".meta";
/// When a file nobody sent goes, and one sent to a session, which has no task to forget.
const UNSENT: Duration = Duration::from_secs(24 * 3600);
const SESSION_SENT: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Default, Serialize, Deserialize)]
struct Meta {
    name: String,
    /// Whether every piece has come.
    done: bool,
    /// The agents it was sent to, and the tasks it went with.
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    tasks: Vec<Uuid>,
}

/// A file that goes with a message.
pub(super) struct Sent {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub path: PathBuf,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Put {
        name: String,
        data: String,
        /// To go on with the file of an earlier piece.
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        last: bool,
    },
    Get {
        id: String,
        #[serde(default)]
        from: u64,
    },
}

#[derive(Deserialize)]
pub(super) struct FileParams {
    #[serde(rename = "as")]
    caller: String,
    #[serde(flatten)]
    op: Op,
}

/// `name` without a folder, without anything that hides or splits it, and short.
fn clean(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let safe: String = last.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' }).collect();
    let safe = safe.trim_start_matches(['.', '-']).trim_end_matches('.');
    // The kind of the file stays when the rest is cut.
    let (stem, ext) = match safe.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.len() <= 12 => (s, format!(".{e}")),
        _ => (safe, String::new()),
    };
    let mut out = String::new();
    for c in stem.chars() {
        if out.chars().count() + ext.chars().count() >= NAME_CHARS || out.len() + c.len_utf8() + ext.len() > NAME_BYTES {
            break;
        }
        out.push(c);
    }
    if out.is_empty() { "file".into() } else { out + &ext }
}

/// The type of a file: by its first bytes for the pictures a page may show, else by its name.
fn type_of(name: &str, head: &[u8]) -> &'static str {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg";
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        return "image/webp";
    }
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("svg") => "image/svg+xml",
        Some("html" | "htm") => "text/html",
        Some("pdf") => "application/pdf",
        Some("txt" | "md" | "log" | "csv" | "diff" | "patch") => "text/plain",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn io(e: std::io::Error) -> RpcError {
    RpcError::internal(format!("files: {e}"))
}

fn unknown(id: &str) -> RpcError {
    RpcError::app("unknown_file", format!("no file {id}"))
}

fn too_large() -> RpcError {
    RpcError::app("file_too_large", "a file is at most 10 MiB")
}

fn read_meta(dir: &Path) -> Option<Meta> {
    serde_json::from_slice(&fs::read(dir.join(META)).ok()?).ok()
}

fn write_meta(dir: &Path, meta: &Meta) -> Result<(), RpcError> {
    let bytes = serde_json::to_vec(meta).map_err(|e| RpcError::internal(e.to_string()))?;
    fs::write(dir.join(META), bytes).map_err(io)
}

/// What the message of an agent says of the files that go with it.
pub(super) fn with_paths(text: &str, files: &[Sent]) -> String {
    if files.is_empty() {
        return text.to_owned();
    }
    let list: Vec<String> = files.iter().map(|f| format!("- {}", f.path.display())).collect();
    let text = text.trim_end();
    let gap = if text.is_empty() { "" } else { "\n\n" };
    format!("{text}{gap}Attached files (read them with your file tools):\n{}", list.join("\n"))
}

/// `data` of the event of a message, with its files when it has some.
pub(super) fn add_to(mut data: Value, files: &[Sent]) -> Value {
    if !files.is_empty() {
        let list: Vec<Value> = files
            .iter()
            .map(|f| {
                let mut head = [0u8; 16];
                let n = fs::File::open(&f.path).and_then(|mut file| file.read(&mut head)).unwrap_or(0);
                json!({ "id": f.id, "name": f.name, "type": type_of(&f.name, &head[..n]), "size": f.size })
            })
            .collect();
        data["files"] = json!(list);
    }
    data
}

impl Daemon {
    fn files_dir(&self) -> PathBuf {
        self.home.join("files")
    }

    /// The folder of the file `id`, which is one of ours and no path.
    fn file_dir(&self, id: &str) -> Result<PathBuf, RpcError> {
        let ours = Uuid::parse_str(id).map_err(|_| unknown(id))?;
        Ok(self.files_dir().join(ours.simple().to_string()))
    }

    /// Put a file here, in pieces, or read one back.
    pub(super) fn files(&self, p: FileParams) -> RpcResult {
        human_only(&p.caller)?;
        match p.op {
            Op::Put { name, data, id, last } => self.put_file(&name, &data, id.as_deref(), last),
            Op::Get { id, from } => self.get_file(&id, from),
        }
    }

    fn put_file(&self, name: &str, data: &str, id: Option<&str>, last: bool) -> RpcResult {
        if data.len() > PUT_MAX.div_ceil(3) * 4 {
            return Err(RpcError::invalid_params("data: at most 1 MiB in one piece"));
        }
        let bytes = STANDARD.decode(data).map_err(|_| RpcError::invalid_params("data: not base64"))?;
        let (id, dir, meta) = match id {
            Some(id) => {
                let dir = self.file_dir(id)?;
                let meta = read_meta(&dir).filter(|m| !m.done).ok_or_else(|| unknown(id))?;
                (id.to_owned(), dir, meta)
            }
            None => {
                let id = Uuid::now_v7().simple().to_string();
                let dir = self.files_dir().join(&id);
                fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(io)?;
                let meta = Meta { name: clean(name), ..Meta::default() };
                write_meta(&dir, &meta)?;
                (id, dir, meta)
            }
        };
        let path = dir.join(&meta.name);
        let mut file = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path).map_err(io)?;
        let had = file.metadata().map_err(io)?.len();
        if had + bytes.len() as u64 > MAX_BYTES {
            let _ = fs::remove_dir_all(&dir);
            return Err(too_large());
        }
        file.write_all(&bytes).map_err(io)?;
        if !last {
            return Ok(json!({ "id": id }));
        }
        let mut head = [0u8; 16];
        let n = fs::File::open(&path).and_then(|mut f| f.read(&mut head)).map_err(io)?;
        let kind = type_of(&meta.name, &head[..n]);
        let name = meta.name.clone();
        write_meta(&dir, &Meta { done: true, ..meta })?;
        Ok(json!({ "id": id, "name": name, "type": kind, "size": had + bytes.len() as u64 }))
    }

    fn get_file(&self, id: &str, from: u64) -> RpcResult {
        let dir = self.file_dir(id)?;
        let meta = read_meta(&dir).filter(|m| m.done).ok_or_else(|| unknown(id))?;
        let mut file = fs::File::open(dir.join(&meta.name)).map_err(|_| unknown(id))?;
        let size = file.metadata().map_err(io)?.len();
        let mut head = [0u8; 16];
        let n = file.read(&mut head).map_err(io)?;
        file.seek(SeekFrom::Start(from.min(size))).map_err(io)?;
        let mut piece = Vec::new();
        (&mut file).take(PIECE).read_to_end(&mut piece).map_err(io)?;
        let last = from + piece.len() as u64 >= size;
        Ok(json!({ "name": meta.name, "type": type_of(&meta.name, &head[..n]),
            "data": STANDARD.encode(&piece), "last": last }))
    }

    /// The files `ids` that `caller` sends with a message. Only the person attaches one.
    pub(super) fn files_of(&self, caller: &str, ids: &[String]) -> Result<Vec<Sent>, RpcError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        human_only(caller)?;
        if ids.len() > MAX_FILES {
            return Err(RpcError::app("too_many_files", "a message takes at most 10 files"));
        }
        ids.iter()
            .map(|id| {
                let dir = self.file_dir(id)?;
                let meta = read_meta(&dir).filter(|m| m.done).ok_or_else(|| unknown(id))?;
                let path = dir.join(&meta.name);
                let size = fs::metadata(&path).map_err(|_| unknown(id))?.len();
                Ok(Sent { id: id.clone(), name: meta.name, size, path })
            })
            .collect()
    }

    /// Note that `files` went to the agent `to`, with `task` when there is one.
    pub(super) fn sent(&self, files: &[Sent], to: &str, task: Option<Uuid>) {
        for f in files {
            let Some(dir) = f.path.parent() else { continue };
            let Some(mut meta) = read_meta(dir) else { continue };
            if !meta.to.iter().any(|t| t == to) {
                meta.to.push(to.to_owned());
            }
            meta.tasks.extend(task);
            if let Err(e) = write_meta(dir, &meta) {
                eprintln!("fleetosd: {e}");
            }
        }
    }

    /// Whether `path` is a file, or the folder of a file, that was sent to `worker`.
    fn was_sent(&self, worker: &str, path: &Path) -> bool {
        let (Ok(root), Ok(real)) = (self.files_dir().canonicalize(), path.canonicalize()) else { return false };
        let Ok(inside) = real.strip_prefix(&root) else { return false };
        let mut parts = inside.components();
        let Some(id) = parts.next() else { return false };
        let named_meta = parts.any(|p| p.as_os_str() == META);
        !named_meta && read_meta(&root.join(id)).is_some_and(|m| m.to.iter().any(|t| t == worker))
    }

    /// Whether a call of `worker` only reads files that were sent to it: then nobody is asked
    /// (R-002). Anything this cannot tell for sure is judged as every call is.
    pub(super) fn reads_sent_file(&self, worker: &str, tool: &str, detail: &str) -> bool {
        if is_file_call(tool, detail) {
            let paths = if is_read(tool, detail) { extract_edit_paths(detail) } else { Vec::new() };
            return !paths.is_empty() && paths.iter().all(|p| self.was_sent(worker, Path::new(p)));
        }
        let Ok(command) = extract_command(detail) else { return false };
        // A shell with the command in one word, as codex runs it.
        let inner = ["/bin/zsh -lc ", "/bin/bash -lc ", "zsh -lc ", "bash -lc "]
            .iter()
            .find_map(|s| command.strip_prefix(s))
            .map(|c| c.trim_matches(['\'', '"']).to_owned());
        let command = inner.unwrap_or(command);
        if command.contains([';', '&', '|', '<', '>', '(', ')', '$', '`', '\\', '\n', '*', '?', '~', '{', '}', '[', ']']) {
            return false;
        }
        let mut words = command.split_whitespace();
        if !matches!(words.next(), Some("cat" | "head" | "tail" | "wc" | "file" | "stat" | "ls")) {
            return false;
        }
        let mut named = 0;
        for word in words {
            let word = word.trim_matches(['\'', '"']);
            if word.starts_with('-') || word.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if !self.was_sent(worker, Path::new(word)) {
                return false;
            }
            named += 1;
        }
        named > 0
    }

    /// Remove the files whose tasks are all forgotten, and those that no message holds anymore
    /// (R-005).
    pub(super) fn sweep_files(&self) -> Result<(), RpcError> {
        let Ok(entries) = fs::read_dir(self.files_dir()) else { return Ok(()) };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let dir = entry.path();
            let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).unwrap_or_default();
            let gone = match read_meta(&dir) {
                None => age > UNSENT,
                Some(m) if !m.tasks.is_empty() => {
                    let store = self.store();
                    let mut kept = false;
                    for task in &m.tasks {
                        kept |= store.task(*task).map_err(store_err)?.is_some();
                    }
                    !kept
                }
                Some(m) => age > if m.to.is_empty() { UNSENT } else { SESSION_SENT },
            };
            if gone && let Err(e) = fs::remove_dir_all(&dir) {
                eprintln!("fleetosd: could not remove {}: {e}", dir.display());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: message-files.AC-004
    #[test]
    fn a_name_has_no_folder_and_hides_nothing() {
        let long = "a".repeat(296) + ".txt";
        for name in ["../../x", ".zshrc", "..", "", "-rf", "a\u{202e}gpj.exe", "C:\\x\\y.png", "é".repeat(300).as_str(), &long] {
            let got = clean(name);
            assert!(!got.is_empty() && !got.contains(['/', '\\']) && !got.starts_with(['.', '-']), "{name:?}: {got:?}");
            assert!(got.len() <= NAME_BYTES && got.chars().count() <= NAME_CHARS, "{got:?}");
            assert!(got.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_')), "{got:?}");
        }
        assert_eq!(clean("../../x"), "x");
        assert_eq!(clean(".zshrc"), "zshrc");
        assert_eq!(clean("Screen Shot 1.png"), "Screen-Shot-1.png");
        assert!(clean(&long).ends_with(".txt"));
    }
}
