//! Three gates a change passes before an agent looks at it (specs/night-shift.md R-010, R-012):
//! what a merge lost, which existing tests were edited, and which files that judge or release the
//! work were touched. They read git objects only. Nothing in the repository is run, and its
//! config, hooks, attributes and replace refs are not trusted.
//!
//! The languages are read with one small lexer, not a parser, so the gates are heuristics:
//! a `Name` or `Loosened` finding is strong evidence, a `Line` or `Changed` one is a question.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::{NightError, Result, other};

// ---------------------------------------------------------------------------------------------
// What the gates say

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Ours,
    Theirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostKind {
    /// A whole file a side had added or changed.
    File,
    /// A field, function, variant, key, flag or test name: strong evidence of a dropped feature.
    Name,
    /// An added line that is gone: weak evidence.
    Line,
}

/// Something a side had added that the merge no longer has.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Lost {
    pub file: String,
    /// The side that had added it.
    pub side: Side,
    pub what: LostKind,
    pub text: String,
    /// Set when the text is still there but the other side's new code takes the name away again:
    /// that code, as `file: line`. A merge without a conflict loses features this way too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestEditKind {
    Changed,
    /// A bound moved the easier way, or an assertion removed or replaced by a weaker one.
    Loosened,
    /// Still there, but it no longer runs, or not to its end.
    Ignored,
    Deleted,
}

/// An edit to a test, or to what tests share, that existed at the base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestEdit {
    pub file: String,
    /// `None`: a helper, a constant or a fixture.
    pub test: Option<String>,
    pub kind: TestEditKind,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Git

fn git(repo: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_EXTERNAL_DIFF",
    ] {
        c.env_remove(var);
    }
    // A worker's clone could swap objects with replace refs, or have a missing object fetched
    // with a command of its choice.
    c.env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "");
    c.arg("-C").arg(repo);
    c.args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "--no-pager"]);
    c.args(args).stdin(Stdio::null());
    c
}

fn failed(args: &[&str], stderr: &[u8]) -> NightError {
    NightError::Git { args: args.join(" "), stderr: String::from_utf8_lossy(stderr).trim().to_string() }
}

fn run(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(repo, args).output()?;
    if out.status.success() { Ok(out.stdout) } else { Err(failed(args, &out.stderr)) }
}

fn tree(repo: &Path, rev: &str) -> Result<String> {
    let spec = format!("{rev}^{{tree}}");
    let out = run(repo, &["rev-parse", "--verify", "--end-of-options", &spec])?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Paths that differ between two trees, with the blob on each side (`None`: not there).
type Changes = BTreeMap<String, (Option<String>, Option<String>)>;

fn changes(repo: &Path, a: &str, b: &str) -> Result<Changes> {
    let out = run(repo, &["diff-tree", "-r", "-z", "--raw", "--no-renames", "--no-abbrev", a, b])?;
    let mut map = Changes::new();
    let mut parts = out.split(|b| *b == 0);
    while let (Some(meta), Some(path)) = (parts.next(), parts.next()) {
        let meta = String::from_utf8_lossy(meta);
        // `:100644 100644 <old> <new> M`
        let f: Vec<&str> = meta.split_whitespace().collect();
        if f.len() < 5 {
            continue;
        }
        // A submodule's id is not an object of this repository.
        let id = |mode: &str, id: &str| {
            (!mode.ends_with("000000") && !mode.ends_with("160000")).then(|| id.to_string())
        };
        map.insert(String::from_utf8_lossy(path).into_owned(), (id(f[0], f[2]), id(f[1], f[3])));
    }
    Ok(map)
}

type Blobs = HashMap<String, Vec<u8>>;

fn blobs(repo: &Path, ids: BTreeSet<&str>) -> Result<Blobs> {
    let mut map = Blobs::new();
    if ids.is_empty() {
        return Ok(map);
    }
    let args = ["cat-file", "--batch"];
    let mut child = git(repo, &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| other("no stdout"))?;
    let ask: String = ids.iter().map(|i| format!("{i}\n")).collect();
    // Written from a thread: git blocks on its output while we still write.
    let writer = std::thread::spawn(move || stdin.write_all(ask.as_bytes()));
    let mut out = BufReader::new(stdout);
    let mut read = || -> Result<()> {
        for id in &ids {
            let mut head = String::new();
            out.read_line(&mut head)?;
            let size = head.split_whitespace().nth(2).and_then(|s| s.parse::<usize>().ok());
            let size = size.ok_or_else(|| other(format!("git has no object {id}: {}", head.trim())))?;
            let mut body = vec![0; size + 1];
            out.read_exact(&mut body)?;
            body.pop();
            map.insert((*id).to_string(), body);
        }
        Ok(())
    };
    let done = read();
    drop(out);
    let _ = writer.join();
    child.wait()?;
    done?;
    Ok(map)
}

/// A blob as text. `None` for a binary file.
fn text<'a>(blobs: &'a Blobs, id: Option<&String>) -> Option<&'a str> {
    let b = blobs.get(id?)?;
    if b.contains(&0) { None } else { std::str::from_utf8(b).ok() }
}

// ---------------------------------------------------------------------------------------------
// Reading code

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Js,
    Py,
    Go,
    Swift,
    /// TOML, YAML, INI: `#` comments, and keys at the start of a line.
    Conf,
    /// Anything else: words, no comments.
    Text,
}

impl Lang {
    fn of(path: &str) -> Lang {
        match path.rsplit('/').next().unwrap_or(path).rsplit_once('.').map(|(_, e)| e) {
            Some("rs") => Lang::Rust,
            Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "json") => Lang::Js,
            Some("py") => Lang::Py,
            Some("go") => Lang::Go,
            Some("swift") => Lang::Swift,
            Some("toml" | "yml" | "yaml" | "ini" | "cfg") => Lang::Conf,
            _ => Lang::Text,
        }
    }
    fn is_code(self) -> bool {
        !matches!(self, Lang::Conf | Lang::Text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Num,
    Str,
    Punct,
}

#[derive(Debug, Clone, Copy)]
struct Tok<'a> {
    kind: Kind,
    /// A string's text is without its quotes.
    text: &'a str,
    line: usize,
    col: usize,
}

impl Tok<'_> {
    fn is(&self, text: &str) -> bool {
        self.kind != Kind::Str && self.text == text
    }
}

const OPS: [&str; 17] =
    ["===", "!==", "..=", "..<", "...", "<=", ">=", "==", "!=", "&&", "||", "->", "=>", "::", ":=", "..", "+="];

fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Tokens without comments. A string over several lines is one token per line.
fn lex(src: &str, lang: Lang) -> Vec<Tok<'_>> {
    let b = src.as_bytes();
    let mut out: Vec<Tok> = Vec::new();
    let (mut i, mut line, mut start) = (0, 0, 0);
    let slash = matches!(lang, Lang::Rust | Lang::Js | Lang::Go | Lang::Swift);
    let hash = matches!(lang, Lang::Py | Lang::Conf);
    let at = |i: usize, s: &str| b[i..].starts_with(s.as_bytes());
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            i += 1;
            line += 1;
            start = i;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if (slash && at(i, "//")) || (hash && c == b'#') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if slash && at(i, "/*") {
            let nests = matches!(lang, Lang::Rust | Lang::Swift);
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if at(i, "*/") {
                    depth -= 1;
                    i += 2;
                } else if nests && at(i, "/*") {
                    depth += 1;
                    i += 2;
                } else {
                    if b[i] == b'\n' {
                        line += 1;
                        start = i + 1;
                    }
                    i += 1;
                }
            }
            continue;
        }
        let col = i - start;
        // Strings: where the text starts, what ends it, whether `\` escapes, whether it may
        // go over lines.
        let string: Option<(usize, String, bool, bool)> = if lang == Lang::Text {
            None
        } else if lang == Lang::Rust && matches!(c, b'r' | b'b' | b'c') {
            let mut j = i + usize::from(matches!(c, b'b' | b'c'));
            let raw = b.get(j) == Some(&b'r');
            j += usize::from(raw);
            let hashes = if raw { b[j..].iter().take_while(|x| **x == b'#').count() } else { 0 };
            (b.get(j + hashes) == Some(&b'"')).then(|| (j + hashes + 1, format!("\"{}", "#".repeat(hashes)), !raw, true))
        } else if matches!(lang, Lang::Py | Lang::Swift) && at(i, "\"\"\"") {
            Some((i + 3, "\"\"\"".into(), true, true))
        } else if lang == Lang::Py && at(i, "'''") {
            Some((i + 3, "'''".into(), true, true))
        } else if c == b'"' {
            Some((i + 1, "\"".into(), true, lang == Lang::Rust))
        } else if c == b'`' && matches!(lang, Lang::Js | Lang::Go) {
            Some((i + 1, "`".into(), lang == Lang::Js, true))
        } else if c == b'\'' && matches!(lang, Lang::Js | Lang::Py | Lang::Conf | Lang::Go) {
            Some((i + 1, "'".into(), lang != Lang::Conf, false))
        } else if c == b'\'' && lang == Lang::Rust {
            // A character, not a lifetime.
            let one = src[i + 1..].chars().next().map_or(1, char::len_utf8);
            (b.get(i + 1) == Some(&b'\\') || b.get(i + 1 + one) == Some(&b'\'')).then(|| (i + 1, "'".into(), true, false))
        } else if c == b'/' && lang == Lang::Js {
            // A regular expression, where a value may start.
            let value = out.last().is_none_or(|t| t.kind == Kind::Punct && !matches!(t.text, ")" | "]" | "}"));
            value.then(|| (i + 1, "/".into(), true, false))
        } else {
            None
        };
        if let Some((from, end, escapes, lines)) = string {
            let mut j = from;
            let closed = loop {
                if j >= b.len() || (b[j] == b'\n' && !lines) {
                    break false;
                }
                if escapes && b[j] == b'\\' {
                    j += 2;
                } else if at(j, &end) {
                    break true;
                } else {
                    j += 1;
                }
            };
            // An apostrophe in plain words is not a string.
            if closed || lines {
                let mut stop = j.min(b.len());
                while !src.is_char_boundary(stop) {
                    stop -= 1;
                }
                let (mut l, mut s, mut c) = (line, from, col);
                loop {
                    let e = src[s..stop].find('\n').map_or(stop, |n| s + n);
                    if e > s || l == line {
                        out.push(Tok { kind: Kind::Str, text: src[s..e].trim(), line: l, col: c });
                    }
                    if e == stop {
                        break;
                    }
                    l += 1;
                    s = e + 1;
                    start = s;
                    c = 0;
                }
                line = l;
                i = (j + end.len()).min(b.len());
                while !src.is_char_boundary(i) {
                    i += 1;
                }
                continue;
            }
        }
        if c.is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len() {
                let hex = at(i, "0x");
                let exp = !hex && matches!(b[j - 1], b'e' | b'E') && matches!(b[j], b'-' | b'+');
                let dot = b[j] == b'.' && b.get(j + 1).is_some_and(u8::is_ascii_digit) && !at(j, "..");
                if b[j].is_ascii_alphanumeric() || b[j] == b'_' || exp || dot {
                    j += 1;
                } else {
                    break;
                }
            }
            out.push(Tok { kind: Kind::Num, text: &src[i..j], line, col });
            i = j;
        } else if word_byte(c) {
            let mut j = i + 1;
            while j < b.len() && word_byte(b[j]) {
                j += 1;
            }
            out.push(Tok { kind: Kind::Ident, text: &src[i..j], line, col });
            i = j;
        } else {
            let len = OPS.iter().find(|o| at(i, o)).map_or(1, |o| o.len());
            out.push(Tok { kind: Kind::Punct, text: &src[i..i + len], line, col });
            i += len;
        }
    }
    out
}

/// For each bracket the index of its partner; for others, and unmatched ones, itself.
fn mates(toks: &[Tok]) -> Vec<usize> {
    let mut mate: Vec<usize> = (0..toks.len()).collect();
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.kind != Kind::Punct {
            continue;
        }
        match t.text {
            "(" | "[" | "{" => open.push(i),
            ")" | "]" | "}" => {
                let want = match t.text {
                    ")" => "(",
                    "]" => "[",
                    _ => "{",
                };
                if let Some(at) = open.iter().rposition(|o| toks[*o].text == want) {
                    let o = open[at];
                    open.truncate(at);
                    mate[o] = i;
                    mate[i] = o;
                }
            }
            _ => {}
        }
    }
    mate
}

fn keyword(w: &str) -> bool {
    matches!(
        w,
        "if" | "else" | "for" | "while" | "loop" | "match" | "return" | "let" | "mut" | "pub" | "fn" | "use"
            | "mod" | "struct" | "enum" | "impl" | "trait" | "type" | "const" | "static" | "in" | "as" | "move"
            | "ref" | "self" | "Self" | "super" | "crate" | "where" | "async" | "await" | "break" | "continue"
            | "true" | "false" | "None" | "Some" | "Ok" | "Err" | "null" | "nil" | "undefined" | "this" | "new"
            | "class" | "def" | "func" | "function" | "var" | "import" | "from" | "export" | "default" | "try"
            | "catch" | "except" | "with" | "not" | "and" | "or" | "is" | "switch" | "case" | "guard" | "do"
            | "elif" | "pass" | "raise" | "throw" | "lambda" | "yield" | "unsafe" | "dyn" | "extern"
            | "String" | "str" | "Vec" | "Option" | "Result" | "Box" | "vec" | "bool" | "int" | "void"
    )
}

/// Words in free text; `--flag-like` ones whole.
fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')).filter_map(|w| {
        let flag = w.starts_with("--") && w.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase);
        let w = if flag { w.trim_end_matches('-') } else { w.trim_matches('-') };
        (!w.is_empty()).then_some(w)
    })
}

// ---------------------------------------------------------------------------------------------
// What a merge lost

/// How a name stands in a file. Every form but `Use` defines something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Form {
    /// Function, type, constant, module.
    Def,
    Field,
    Variant,
    /// A string that reads as a key.
    Key,
    Flag,
    /// Called, or reached through `.` or `::`.
    Use,
}

type Counts<'a> = HashMap<&'a str, usize>;

/// One version of a file, read for `merge_loss`.
#[derive(Default)]
struct Seen<'a> {
    /// Every word, also in strings; not in comments.
    words: Counts<'a>,
    forms: HashMap<(Form, &'a str), usize>,
    /// Lines a form stands on.
    form_lines: HashMap<(Form, &'a str), Vec<usize>>,
    /// The code of each line without spaces or comments, by line number.
    lines: BTreeMap<usize, String>,
    line_counts: HashMap<String, usize>,
    line_toks: BTreeMap<usize, Vec<&'a str>>,
    /// All lines on end, so that a line wrapped or joined is still found.
    run_on: String,
    /// String keys given to something that takes them away: name, line.
    removals: Vec<(&'a str, usize)>,
    raw: Vec<&'a str>,
}

fn key_like(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=48).contains(&b.len())
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

/// Whether a called name says it takes something away: `remove`, `strip_keys`, `omitFields`.
fn takes_away(name: &str) -> bool {
    let mut parts = vec![String::new()];
    for c in name.chars() {
        if c == '_' {
            parts.push(String::new());
        } else {
            if c.is_uppercase() {
                parts.push(String::new());
            }
            if let Some(p) = parts.last_mut() {
                p.extend(c.to_lowercase());
            }
        }
    }
    // Taking away a file or a variable says nothing about the keys of a result.
    let things = ["file", "dir", "path", "env", "var", "table", "database"];
    !parts.iter().any(|p| things.contains(&p.as_str())) && parts.iter().any(|p| {
        matches!(
            p.as_str(),
            "remove" | "delete" | "del" | "omit" | "exclude" | "strip" | "drop" | "without" | "discard" | "unset"
                | "hide" | "redact" | "pop"
        )
    })
}

impl<'a> Seen<'a> {
    fn read(src: &'a str, lang: Lang) -> Seen<'a> {
        let mut s = Seen { raw: src.lines().collect(), ..Seen::default() };
        if lang == Lang::Text {
            for (n, l) in s.raw.iter().enumerate() {
                let ws: Vec<&str> = words(l).collect();
                for w in &ws {
                    *s.words.entry(w).or_default() += 1;
                    if w.starts_with("--") {
                        *s.forms.entry((Form::Flag, w)).or_default() += 1;
                        s.form_lines.entry((Form::Flag, w)).or_default().push(n);
                    }
                }
                let norm: String = l.split_whitespace().collect();
                if !norm.is_empty() {
                    s.lines.insert(n, norm);
                    s.line_toks.insert(n, ws);
                }
            }
        } else {
            let toks = lex(src, lang);
            s.names(&toks, lang);
            for (i, t) in toks.iter().enumerate() {
                let line = s.lines.entry(t.line).or_default();
                // A comma before a closing bracket comes and goes with the wrapping.
                if t.is(",") && toks.get(i + 1).is_some_and(|n| n.is(")") || n.is("]") || n.is("}")) {
                    continue;
                }
                if t.kind == Kind::Str {
                    line.push('"');
                    line.extend(t.text.split_whitespace());
                    line.push('"');
                } else {
                    line.push_str(t.text);
                }
                s.line_toks.entry(t.line).or_default().push(t.text);
            }
        }
        for l in s.lines.values() {
            *s.line_counts.entry(l.clone()).or_default() += 1;
            s.run_on.push_str(l);
        }
        s
    }

    fn names(&mut self, toks: &[Tok<'a>], lang: Lang) {
        let mate = mates(toks);
        // Open brackets, and whether each is an enum's body.
        let mut open: Vec<(&str, bool)> = Vec::new();
        let mut in_enum = false;
        for (i, t) in toks.iter().enumerate() {
            let prev = i.checked_sub(1).map(|p| &toks[p]);
            let next = toks.get(i + 1);
            let next_is = |s: &str| next.is_some_and(|n| n.is(s));
            let after = |w: &str| prev.is_some_and(|p| p.is(w));
            let mut add = |form, name: &'a str| {
                *self.forms.entry((form, name)).or_default() += 1;
                self.form_lines.entry((form, name)).or_default().push(t.line);
            };
            match t.kind {
                Kind::Str => {
                    if key_like(t.text) {
                        add(Form::Key, t.text);
                        // `"depth": 1` and `x["depth"] = 1` give something a field.
                        let set = after("[") && next_is("]") && toks.get(i + 2).is_some_and(|e| e.is("="));
                        if next_is(":") || set {
                            add(Form::Field, t.text);
                        }
                        // A key that is no single word: `config.toml`, `run-`.
                        if words(t.text).all(|w| w != t.text) {
                            *self.words.entry(t.text).or_default() += 1;
                        }
                    }
                    for w in words(t.text) {
                        if w.starts_with("--") {
                            add(Form::Flag, w);
                        }
                        *self.words.entry(w).or_default() += 1;
                    }
                }
                Kind::Punct => match t.text {
                    "(" | "[" | "{" => {
                        open.push((t.text, t.text == "{" && in_enum));
                        in_enum &= t.text != "{";
                    }
                    ")" | "]" | "}" => {
                        open.pop();
                    }
                    ";" => in_enum = false,
                    _ => {}
                },
                Kind::Num => {}
                Kind::Ident => {
                    *self.words.entry(t.text).or_default() += 1;
                    if keyword(t.text) {
                        in_enum |= t.text == "enum";
                        continue;
                    }
                    let first = prev.is_none_or(|p| p.line < t.line);
                    let inside = open.last().copied();
                    let braces = inside.is_some_and(|o| o.0 == "{");
                    let shown = after("pub") || after("public") || (after(")") && toks[mate[i - 1]].line == t.line && {
                        mate[i - 1].checked_sub(1).is_some_and(|p| toks[p].is("pub"))
                    });
                    let opens = first || shown || after("{") || after(",");
                    let binding = match lang {
                        Lang::Js => t.col < 14 && prev.is_some_and(|p| p.col == 0 || after("const") && p.col == 7),
                        Lang::Swift => prev.is_some_and(|p| p.col <= 4),
                        _ => false,
                    };
                    let def = prev.is_some_and(|p| {
                        matches!(
                            p.text,
                            "fn" | "struct" | "enum" | "trait" | "type" | "static" | "mod" | "class" | "def"
                                | "func" | "function" | "interface" | "protocol"
                        ) || (p.is("const") && lang != Lang::Js)
                            || (matches!(p.text, "const" | "let" | "var") && binding)
                    });
                    if def {
                        add(Form::Def, t.text);
                    } else if lang == Lang::Conf {
                        if first && (next_is("=") || next_is(":") || next_is(".") || next_is("-")) {
                            add(Form::Field, t.text);
                        }
                    } else if next_is(":") && (braces || lang == Lang::Py && inside.is_none()) && opens {
                        add(Form::Field, t.text);
                    } else if inside.is_some_and(|o| o.1)
                        && opens
                        && t.text.starts_with(|c: char| c.is_uppercase())
                    {
                        add(Form::Variant, t.text);
                    } else if next_is("(") || next_is("!") || after(".") || after("::") {
                        add(Form::Use, t.text);
                    }
                    // `let x = m.remove("k")` takes the value out to use it.
                    let kept = || {
                        let before = toks[..i].iter().rev().take_while(|b| !(b.is(";") || b.is("{") || b.is("}")));
                        before.into_iter().any(|b| b.is("=") || b.is("match") || b.is("if") || b.is("return"))
                            && lang != Lang::Py
                    };
                    if next_is("(") && takes_away(t.text) && !def && !kept() {
                        let keys = toks[i + 1..mate[i + 1].max(i + 1)].iter();
                        self.removals.extend(
                            keys.filter(|k| k.kind == Kind::Str && key_like(k.text)).map(|k| (k.text, k.line)),
                        );
                    }
                }
            }
        }
    }

    /// Whether a line says enough to be missed: more than brackets and keywords.
    fn telling(&self, line: usize) -> bool {
        self.lines.get(&line).is_some_and(|l| l.len() >= 4)
            && self.line_toks.get(&line).is_some_and(|ts| {
                ts.iter().any(|t| t.len() >= 2 && t.starts_with(|c: char| c.is_alphanumeric() || c == '_') && !keyword(t))
            })
    }

    fn word(&self, w: &str) -> usize {
        self.words.get(w).copied().unwrap_or(0)
    }
    fn form(&self, f: Form, w: &str) -> usize {
        self.forms.get(&(f, w)).copied().unwrap_or(0)
    }
    fn line(&self, l: &str) -> usize {
        self.line_counts.get(l).copied().unwrap_or(0)
    }
    fn shown(&self, line: usize) -> String {
        self.raw.get(line).map(|l| l.trim().to_string()).unwrap_or_default()
    }
}

/// Shared tokens of two lines, 0 to 1.
fn alike(a: &[&str], b: &[&str]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let same = b.len() - minus(b, a).len();
    2.0 * same as f64 / (a.len() + b.len()) as f64
}

/// `a` without the tokens of `b`, each counted once.
fn minus<'a>(a: &[&'a str], b: &[&str]) -> Vec<&'a str> {
    let mut have: HashMap<&str, usize> = HashMap::new();
    for t in b {
        *have.entry(t).or_default() += 1;
    }
    a.iter()
        .filter(|t| match have.get_mut(**t) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .copied()
        .collect()
}

/// One path in the four trees.
#[derive(Clone, Default)]
struct Four<'c> {
    ids: [Option<&'c String>; 4],
}
const BASE: usize = 0;
const RESULT: usize = 3;

/// What either side had added since `base` that `result` no longer has.
///
/// `undone_by` marks the one case where the text is still there: the other side's new code
/// removes a key by name that this side newly uses.
pub fn merge_loss(repo: &Path, base: &str, ours: &str, theirs: &str, result: &str) -> Result<Vec<Lost>> {
    let base = tree(repo, base)?;
    let mut diffs: Vec<Changes> = Vec::new();
    for t in [ours, theirs, result] {
        diffs.push(changes(repo, &base, &tree(repo, t)?)?);
    }
    let paths: BTreeSet<&String> = diffs.iter().flat_map(|d| d.keys()).collect();
    let mut files: BTreeMap<&str, Four> = BTreeMap::new();
    for p in paths {
        let at_base = diffs.iter().find_map(|d| d.get(p)).and_then(|c| c.0.as_ref());
        let mut four = Four { ids: [at_base; 4] };
        for (n, d) in diffs.iter().enumerate() {
            if let Some(c) = d.get(p) {
                four.ids[n + 1] = c.1.as_ref();
            }
        }
        files.insert(p, four);
    }
    // A side whose every change is in the result as it was has lost nothing.
    let clean = |side: usize| {
        files.values().all(|f| f.ids[side] == f.ids[BASE] || f.ids[side] == f.ids[RESULT])
    };
    let only_side = |side: usize| files.values().all(|f| f.ids[3 - side] == f.ids[BASE]);
    if (clean(1) && only_side(1)) || (clean(2) && only_side(2)) {
        return Ok(Vec::new());
    }
    let store = blobs(repo, files.values().flat_map(|f| f.ids.iter().flatten().map(|s| s.as_str())).collect())?;
    // Each blob is read once; most stand in several trees.
    let mut read: HashMap<(&String, bool), Seen> = HashMap::new();
    let empty = Seen::default();
    for (path, f) in &files {
        for id in f.ids.iter().flatten() {
            if let Some(t) = text(&store, Some(id)) {
                let lang = Lang::of(path);
                read.entry((id, lang == Lang::Text)).or_insert_with(|| Seen::read(t, lang));
            }
        }
    }
    let views: BTreeMap<&str, [&Seen; 4]> = files
        .iter()
        .map(|(path, f)| {
            let text = Lang::of(path) == Lang::Text;
            (*path, f.ids.map(|id| id.and_then(|id| read.get(&(id, text))).unwrap_or(&empty)))
        })
        .collect();
    // How much more of something the result has in files other than `but` than either side had
    // there: where it moved to.
    let moved = |but: &str, count: &dyn Fn(&Seen) -> usize| -> bool {
        files.iter().filter(|(p, _)| **p != but).any(|(p, _)| {
            count(views[*p][RESULT]) > count(views[*p][1]).max(count(views[*p][2]))
        })
    };

    let mut lost: BTreeSet<Lost> = BTreeSet::new();
    for (side, name) in [(1, Side::Ours), (2, Side::Theirs)] {
        let rest = 3 - side;
        // Words the other side took out wherever it had them: it renamed or removed them.
        let gone_by_choice = |w: &str| {
            let (mut before, mut after) = (0, 0);
            for (p, _) in files.iter().filter(|(_, f)| f.ids[rest] != f.ids[BASE]) {
                before += views[*p][BASE].word(w);
                after += views[*p][rest].word(w);
            }
            before > 0 && after == 0
        };
        for (path, f) in &files {
            let [b, r] = [f.ids[BASE], f.ids[RESULT]];
            let (s, o) = (f.ids[side], f.ids[rest]);
            if s == b || s == r || s.is_none() {
                continue;
            }
            let mut add = |what, text: String| {
                lost.insert(Lost { file: (*path).to_string(), side: name, what, text, undone_by: None });
            };
            let (sb, ss, so, sr) = (views[*path][BASE], views[*path][side], views[*path][rest], views[*path][RESULT]);
            if text(&store, s).is_none() {
                // A binary file: one side's version can only be kept or lost whole.
                if s != o {
                    add(LostKind::File, (*path).to_string());
                }
                continue;
            }
            if r.is_none() && (b.is_none() || o.is_some()) {
                let lines: Vec<&String> = ss.lines.iter().filter(|(n, _)| ss.telling(**n)).map(|(_, l)| l).collect();
                let kept = lines.iter().filter(|l| moved(path, &|v| v.line(l))).count();
                if kept * 2 < lines.len() || lines.is_empty() {
                    add(LostKind::File, (*path).to_string());
                    continue;
                }
            }

            // Lines.
            let count = |v: &Seen, l: &str| v.run_on.matches(l).count();
            let mut lost_lines: Vec<usize> = Vec::new();
            let mut told: HashSet<&str> = HashSet::new();
            for (n, l) in &ss.lines {
                if ss.line(l) <= sb.line(l) || !ss.telling(*n) {
                    continue;
                }
                // Copies the other side took out are not missed.
                let want = |a: usize, b: usize, o: usize| a.saturating_sub(b.saturating_sub(o));
                if sr.line(l) >= want(ss.line(l), sb.line(l), so.line(l))
                    || count(sr, l) >= want(count(ss, l), count(sb, l), count(so, l))
                    || moved(path, &|v| v.line(l))
                    || combined(&ss.line_toks[n], sb, ss, sr)
                {
                    continue;
                }
                lost_lines.push(*n);
                if told.insert(l) {
                    add(LostKind::Line, ss.shown(*n));
                }
            }

            // Names.
            for ((form, w), n) in &ss.forms {
                // A key named only to be taken away is no feature of its own; its line is told.
                if *form == Form::Key && ss.removals.iter().filter(|r| r.0 == *w).count() >= *n {
                    continue;
                }
                if w.len() < 2 || (*n <= sb.form(*form, w)) {
                    continue;
                }
                let is = |v: &Seen| v.word(w);
                // New to the file, and gone from it.
                let vanished = is(sb) == 0 && is(sr) == 0 && !moved(path, &is);
                // One fewer of a name than this side had, gone with its line, while the other side
                // was not itself using it less. A string is repeated too freely to count so: there
                // all that were added must be gone.
                let one_less = *form != Form::Use
                    && so.form(*form, w) >= sb.form(*form, w)
                    && sr.form(*form, w) < if *form == Form::Key { sb.form(*form, w) + 1 } else { *n }
                    && ss.form_lines[&(*form, *w)].iter().any(|l| lost_lines.contains(l))
                    && !moved(path, &|v| v.form(*form, w));
                if (vanished || one_less) && !gone_by_choice(w) {
                    add(LostKind::Name, (*w).to_string());
                }
            }
        }

        // Keys the other side's new code takes away by name, while this side brought them to a
        // file that did not have them. New files are left out: they make objects of their own.
        for (path, _) in files.iter().filter(|(p, f)| !is_test_path(p) && f.ids[rest] != f.ids[BASE]) {
            let (sb, ss, so, sr) = (views[*path][BASE], views[*path][side], views[*path][rest], views[*path][RESULT]);
            let times = |v: &Seen, k: &str| v.removals.iter().filter(|r| r.0 == k).count();
            for (key, line) in &so.removals {
                if times(so, key) <= times(sb, key).max(times(ss, key)) || times(sr, key) < times(so, key) {
                    continue;
                }
                for (p, _) in files.iter().filter(|(p, g)| !is_test_path(p) && g.ids[BASE].is_some()).filter(|(_, g)| g.ids[side] != g.ids[BASE]) {
                    let uses = |n: usize| {
                        let v = views[*p][n];
                        (v.form(Form::Key, key).max(v.form(Form::Field, key))).saturating_sub(times(v, key))
                    };
                    if uses(BASE) == 0 && uses(side) > 0 && uses(RESULT) > 0 {
                        lost.insert(Lost {
                            file: (*p).to_string(),
                            side: name,
                            what: LostKind::Name,
                            text: (*key).to_string(),
                            undone_by: Some(format!("{path}: {}", so.shown(*line))),
                        });
                    }
                }
            }
        }
    }
    // What both sides had added is told once.
    let twice: Vec<Lost> = lost
        .iter()
        .filter(|l| l.side == Side::Theirs && lost.contains(&Lost { side: Side::Ours, ..(*l).clone() }))
        .cloned()
        .collect();
    for l in twice {
        lost.remove(&l);
    }
    Ok(lost.into_iter().collect())
}

/// Whether the result has a line that both sides' changes went into: like `line`, new to this
/// side, and with everything this side had put in it.
fn combined(line: &[&str], base: &Seen, side: &Seen, result: &Seen) -> bool {
    let near = base
        .line_toks
        .iter()
        .filter(|(n, _)| side.line(&base.lines[*n]) < base.line(&base.lines[*n]))
        .map(|(_, t)| (alike(t, line), t))
        .filter(|(a, _)| *a >= 0.5)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let new = near.map_or_else(|| line.to_vec(), |(_, t)| minus(line, t));
    result
        .line_toks
        .iter()
        .filter(|(n, _)| side.line(&result.lines[*n]) == 0 && base.line(&result.lines[*n]) == 0)
        .any(|(_, t)| alike(t, line) >= 0.5 && minus(&new, t).is_empty())
}

// ---------------------------------------------------------------------------------------------
// Tests, found

/// A test, or a helper beside tests.
struct Block<'a> {
    file: &'a str,
    name: &'a str,
    /// Modules, classes or `describe`s around it.
    scope: String,
    is_test: bool,
    /// Its attributes and those of what is around it.
    attrs: Vec<String>,
    stmts: Vec<Stmt<'a>>,
}

/// A statement: tokens up to `;`, a brace, or the end of a line where the language ends it there.
#[derive(Clone)]
struct Stmt<'a> {
    toks: Vec<Tok<'a>>,
    key: String,
    /// The next statement fails the test, so the condition here is the one that must not hold.
    guards: bool,
}

struct Parsed<'a> {
    blocks: Vec<Block<'a>>,
    /// Code of a test file or test module outside any function.
    loose: Vec<Stmt<'a>>,
    consts: HashMap<&'a str, (f64, usize)>,
    raw: Vec<&'a str>,
}

fn is_test_path(path: &str) -> bool {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let in_tests = dir.split('/').any(|d| {
        matches!(d, "tests" | "test" | "Tests" | "__tests__" | "testdata" | "__snapshots__" | "e2e" | "spec")
            || d.ends_with("Tests")
    });
    let stem = file.split('.').next().unwrap_or(file);
    in_tests
        || file.contains(".test.")
        || file.contains(".spec.")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || (stem.starts_with("test_") && Lang::of(path).is_code())
        || (file.ends_with(".rs") && stem == "tests")
        || stem == "conftest"
        || (file.ends_with(".swift") && (stem.ends_with("Tests") || stem.ends_with("Test")))
}

fn joined(toks: &[Tok]) -> String {
    let mut s = String::new();
    for (i, t) in toks.iter().enumerate() {
        if t.is(",") && toks.get(i + 1).is_some_and(|n| n.is(")") || n.is("]") || n.is("}")) {
            continue;
        }
        if !s.is_empty() {
            s.push(' ');
        }
        if t.kind == Kind::Str {
            s.push('"');
            s.push_str(t.text);
            s.push('"');
        } else {
            s.push_str(t.text);
        }
    }
    s
}

fn statements<'a>(toks: &[Tok<'a>], lang: Lang) -> Vec<Stmt<'a>> {
    let by_line = matches!(lang, Lang::Js | Lang::Py | Lang::Go | Lang::Swift);
    let mut out: Vec<Stmt> = Vec::new();
    let mut cur: Vec<Tok> = Vec::new();
    let mut open: Vec<&str> = Vec::new();
    let mut flush = |cur: &mut Vec<Tok<'a>>| {
        if !cur.is_empty() {
            let toks = std::mem::take(cur);
            out.push(Stmt { key: joined(&toks), toks, guards: false });
        }
    };
    // Imports say nothing a compiler would not.
    let mut import = false;
    for t in toks {
        if import {
            import = !(t.is(";") || (lang == Lang::Js && t.kind == Kind::Str));
            continue;
        }
        if cur.is_empty() && ((lang == Lang::Rust && t.is("use")) || (lang == Lang::Js && t.is("import"))) {
            import = true;
            continue;
        }
        // Python's braces are dictionaries, not blocks.
        let blocks = lang != Lang::Py;
        let top = open.last().is_none_or(|o| *o == "{" && blocks);
        let goes_on = t.kind == Kind::Punct && !matches!(t.text, "@" | "#" | "{" | "}" | "(" | "[");
        if by_line && top && !goes_on && cur.last().is_some_and(|p: &Tok| p.line < t.line) {
            flush(&mut cur);
        }
        if t.kind == Kind::Punct {
            match t.text {
                "(" | "[" => open.push(t.text),
                "{" => {
                    open.push(t.text);
                    cur.push(*t);
                    if blocks {
                        flush(&mut cur);
                    }
                    continue;
                }
                ")" | "]" => {
                    open.pop();
                }
                "}" => {
                    open.pop();
                    if blocks {
                        flush(&mut cur);
                    }
                }
                // Fields and match arms stand alone.
                ";" | "," if top && (t.text == ";" || !open.is_empty()) => {
                    flush(&mut cur);
                    continue;
                }
                _ => {}
            }
        }
        cur.push(*t);
    }
    flush(&mut cur);
    for i in 1..out.len() {
        let fails = out[i].toks.iter().enumerate().any(|(n, t)| {
            t.kind == Kind::Ident
                && (matches!(t.text, "panic" | "bail" | "XCTFail" | "throw" | "raise" | "fail")
                    || (matches!(t.text, "Error" | "Errorf" | "Fatal" | "Fatalf" | "FailNow")
                        && n > 0
                        && out[i].toks[n - 1].is(".")))
        });
        out[i - 1].guards = fails && out[i - 1].toks.iter().any(|t| t.is("if") || t.is("guard"));
    }
    out
}

fn number(t: &str) -> Option<f64> {
    let t = t.replace('_', "");
    if let Some(h) = t.strip_prefix("0x") {
        return u64::from_str_radix(h, 16).ok().map(|n| n as f64);
    }
    let suffix = ["usize", "isize", "u128", "i128", "u64", "i64", "f64", "u32", "i32", "f32", "u16", "i16", "u8", "i8", "n"];
    let t = suffix.iter().find_map(|s| t.strip_suffix(s)).unwrap_or(&t);
    t.parse().ok()
}

/// `NAME = <number>` in its many spellings: the name and the value.
fn constant<'a>(s: &Stmt<'a>, env: &dyn Fn(&str) -> Option<f64>) -> Option<(&'a str, f64)> {
    let eq = s.toks.iter().position(|t| t.is("=") || t.is(":="))?;
    let word = s.toks[..eq].iter().position(|t| matches!(t.text, "const" | "static" | "let" | "var"));
    let name = match word {
        Some(w) => s.toks[w + 1..eq].iter().find(|t| t.kind == Kind::Ident && t.text != "mut")?,
        None if eq == 1 || s.toks.get(1).is_some_and(|t| t.is(":")) => &s.toks[0],
        None => return None,
    };
    let value = folded(&s.toks[eq + 1..], env);
    match value.as_slice() {
        [Piece::Num(n, _)] if name.kind == Kind::Ident => Some((name.text, *n)),
        _ => None,
    }
}

fn parse<'a>(path: &'a str, src: &'a str) -> Parsed<'a> {
    let lang = Lang::of(path);
    let toks = lex(src, lang);
    let mate = mates(&toks);
    let whole = is_test_path(path);
    let mut p = Parsed { blocks: Vec::new(), loose: Vec::new(), consts: HashMap::new(), raw: src.lines().collect() };
    for s in statements(&toks, lang) {
        if let Some((name, value)) = constant(&s, &|_| None) {
            p.consts.entry(name).or_insert((value, s.toks[0].line));
        }
    }
    if whole || lang == Lang::Rust {
        if lang == Lang::Py { find_py(path, &toks, &mut p) } else { find(path, lang, whole, &toks, &mate, &mut p) }
    }
    p
}

struct Around {
    end: usize,
    name: String,
    attrs: usize,
    test: bool,
}

fn find<'a>(path: &'a str, lang: Lang, whole: bool, toks: &[Tok<'a>], mate: &[usize], p: &mut Parsed<'a>) {
    let mut around: Vec<Around> = Vec::new();
    // Attributes of everything around, then those waiting for the next item.
    let mut held: Vec<String> = Vec::new();
    let mut attrs: Vec<String> = Vec::new();
    let mut loose: Vec<Tok> = Vec::new();
    let cfg_test = |a: &String| a.starts_with("# [ cfg (") && a.split(' ').any(|w| w == "test") && !a.contains("not ( test");
    let mut i = 0;
    while i < toks.len() {
        while around.last().is_some_and(|a| i > a.end) {
            if let Some(a) = around.pop() {
                held.truncate(a.attrs);
            }
        }
        let t = &toks[i];
        let next = toks.get(i + 1);
        let scope = || around.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join("::");
        let in_test = whole || around.iter().any(|a| a.test) || attrs.iter().any(cfg_test);
        // Attributes.
        if lang == Lang::Rust && t.is("#") {
            let inner = next.is_some_and(|n| n.is("!"));
            let open = i + 1 + usize::from(inner);
            if toks.get(open).is_some_and(|o| o.is("[")) && mate[open] > open {
                let a = joined(&toks[i..=mate[open]]);
                if inner { held.push(a) } else { attrs.push(a) }
                i = mate[open] + 1;
                continue;
            }
        }
        if lang == Lang::Swift && t.is("@") && next.is_some() {
            let args = toks.get(i + 2).is_some_and(|o| o.is("(")) && mate[i + 2] > i + 2;
            let end = if args { mate[i + 2] } else { i + 1 };
            attrs.push(joined(&toks[i..=end]));
            i = end + 1;
            continue;
        }
        let word = if t.kind == Kind::Ident { t.text } else { "" };
        // Functions.
        let is_fn = matches!((lang, word), (Lang::Rust, "fn") | (Lang::Js, "function") | (Lang::Go | Lang::Swift, "func"));
        let mut at = i + 1;
        if is_fn && lang == Lang::Go && next.is_some_and(|n| n.is("(")) {
            at = mate[i + 1] + 1;
        }
        if is_fn && toks.get(at).is_some_and(|n| n.kind == Kind::Ident) {
            let name = toks[at].text;
            let mut j = at + 1;
            while j < toks.len() && !toks[j].is("{") && !toks[j].is(";") {
                j = if toks[j].is("(") || toks[j].is("[") { mate[j].max(j) + 1 } else { j + 1 };
            }
            let end = toks.get(j).map_or(toks.len() - 1, |_| mate[j].max(j));
            let is_test = match lang {
                Lang::Rust => attrs.iter().any(|a| {
                    let path = a.trim_start_matches("# [ ").split(" (").next().unwrap_or("").trim_end_matches(" ]");
                    let last = path.rsplit(":: ").next().unwrap_or(path);
                    matches!(last, "test" | "rstest" | "test_case" | "wasm_bindgen_test" | "quickcheck")
                }),
                Lang::Go => ["Test", "Benchmark", "Fuzz", "Example"].iter().any(|s| name.starts_with(s)),
                Lang::Swift => name.starts_with("test") || attrs.iter().any(|a| a.starts_with("@ Test")),
                _ => false,
            };
            // `pub async` before a function is not a statement.
            while loose.last().is_some_and(|l| {
                matches!(
                    l.text,
                    "pub" | "(" | ")" | "crate" | "super" | "async" | "unsafe" | "const" | "export" | "default" | "static"
                        | "public" | "private" | "internal" | "override" | "final" | "open" | "mutating"
                )
            }) {
                loose.pop();
            }
            if is_test || in_test {
                let from = (j + 1).min(toks.len());
                // The signature is part of what a helper means.
                let body = if is_test { &toks[from.min(end)..end] } else { &toks[at..end] };
                p.blocks.push(Block {
                    file: path,
                    name,
                    scope: scope(),
                    is_test,
                    // Every way into a test module has this one.
                    attrs: held.iter().chain(&attrs).filter(|a| *a != "# [ cfg ( test ) ]").cloned().collect(),
                    stmts: statements(body, lang),
                });
            }
            attrs.clear();
            i = end + 1;
            continue;
        }
        // JavaScript's tests are calls.
        if lang == Lang::Js && !word.is_empty() && i.checked_sub(1).is_none_or(|p| !toks[p].is(".")) {
            let test = matches!(word, "it" | "test" | "specify" | "xit" | "xtest" | "fit");
            let group = matches!(word, "describe" | "context" | "suite" | "xdescribe" | "fdescribe");
            let mut j = i + 1;
            let mut mark = word.to_string();
            while toks.get(j).is_some_and(|d| d.is(".")) && toks.get(j + 1).is_some() {
                mark = format!("{mark} . {}", toks[j + 1].text);
                j += 2;
                if toks[j - 1].text == "each" && toks.get(j).is_some_and(|o| o.is("(")) {
                    j = mate[j] + 1;
                }
            }
            let named = toks.get(j).is_some_and(|o| o.is("(")) && toks.get(j + 1).is_some_and(|n| n.kind == Kind::Str);
            if (test || group) && named && mate[j] > j {
                let name = toks[j + 1].text;
                if group {
                    around.push(Around { end: mate[j], name: name.to_string(), attrs: held.len(), test: false });
                    held.push(mark);
                    i = j + 2;
                } else {
                    let mut attrs = held.clone();
                    attrs.push(mark);
                    p.blocks.push(Block {
                        file: path,
                        name,
                        scope: scope(),
                        is_test: true,
                        attrs,
                        stmts: statements(&toks[j + 2..mate[j]], lang),
                    });
                    i = mate[j] + 1;
                }
                continue;
            }
        }
        // What holds items.
        if matches!(word, "mod" | "class" | "struct" | "extension" | "impl" | "trait" | "actor")
            && !(lang == Lang::Js && word != "class")
        {
            let holds = |j: usize| !toks[j].is("{") && !toks[j].is(";") && !toks[j].is("(");
            let open = (i + 1..toks.len()).find(|j| !holds(*j));
            if let Some(open) = open.filter(|o| toks[*o].is("{") && mate[*o] > *o && !(lang == Lang::Rust && word == "struct")) {
                let test = attrs.iter().any(cfg_test);
                around.push(Around { end: mate[open], name: joined(&toks[i + 1..open]), attrs: held.len(), test });
                held.append(&mut attrs);
                i = open + 1;
                continue;
            }
        }
        if in_test && !(around.last().is_some_and(|a| a.end == i)) {
            loose.push(*t);
        }
        if t.is(";") || t.is("}") {
            attrs.clear();
        }
        i += 1;
    }
    p.loose = statements(&loose, lang);
}

fn find_py<'a>(path: &'a str, toks: &[Tok<'a>], p: &mut Parsed<'a>) {
    let mate = mates(toks);
    let mut depth = 0usize;
    // First tokens of logical lines.
    let mut heads: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if depth == 0 && (i == 0 || toks[i - 1].line < t.line) {
            heads.push(i);
        }
        match t.text {
            "(" | "[" | "{" if t.kind == Kind::Punct && mate[i] > i => depth += 1,
            ")" | "]" | "}" if t.kind == Kind::Punct && mate[i] < i => depth -= 1,
            _ => {}
        }
    }
    let mut classes: Vec<(usize, &str, Vec<String>)> = Vec::new();
    let mut attrs: Vec<String> = Vec::new();
    let mut loose: Vec<Tok> = Vec::new();
    let mut h = 0;
    while h < heads.len() {
        let i = heads[h];
        let line_end = heads.get(h + 1).copied().unwrap_or(toks.len());
        let t = &toks[i];
        while classes.last().is_some_and(|c| t.col <= c.0) {
            classes.pop();
        }
        let at = if t.is("async") { i + 1 } else { i };
        let name = toks.get(at + 1).map_or("", |n| n.text);
        if t.is("@") {
            attrs.push(joined(&toks[i..line_end]));
        } else if t.is("class") {
            classes.push((t.col, name, std::mem::take(&mut attrs)));
        } else if toks.get(at).is_some_and(|d| d.is("def")) {
            let mut e = h + 1;
            while e < heads.len() && toks[heads[e]].col > t.col {
                e += 1;
            }
            let end = heads.get(e).copied().unwrap_or(toks.len());
            let is_test = name.starts_with("test");
            let body = if is_test { line_end.min(end) } else { at + 1 };
            p.blocks.push(Block {
                file: path,
                name,
                scope: classes.iter().map(|c| c.1).collect::<Vec<_>>().join("::"),
                is_test,
                attrs: classes.iter().flat_map(|c| c.2.clone()).chain(attrs.drain(..)).collect(),
                stmts: statements(&toks[body..end], Lang::Py),
            });
            h = e;
            continue;
        } else {
            attrs.clear();
            loose.extend(&toks[i..line_end]);
        }
        h += 1;
    }
    p.loose = statements(&loose, Lang::Py);
}

// ---------------------------------------------------------------------------------------------
// Tests, compared

/// A token of an expression whose sums and products of numbers are worked out.
enum Piece<'a> {
    /// The value, and the index of its first token.
    Num(f64, usize),
    Tok(Tok<'a>),
}

/// Numbers, constants with known values, and durations in seconds, worked out.
fn folded<'a>(toks: &[Tok<'a>], env: &dyn Fn(&str) -> Option<f64>) -> Vec<Piece<'a>> {
    let mut out: Vec<Piece> = Vec::new();
    let mut i = 0;
    let plain = |t: &Tok| match t.kind {
        Kind::Num => number(t.text),
        Kind::Ident => env(t.text),
        _ => None,
    };
    while i < toks.len() {
        let unit = match toks[i].text {
            "from_secs" | "from_secs_f64" | "from_secs_f32" | "seconds" => 1.0,
            "from_millis" | "milliseconds" => 1e-3,
            "from_micros" => 1e-6,
            "from_nanos" => 1e-9,
            "from_mins" | "minutes" => 60.0,
            _ => 0.0,
        };
        let mut found = None;
        if unit > 0.0 && toks[i].kind == Kind::Ident && toks.get(i + 1).is_some_and(|t| t.is("(")) {
            let mate = mates(&toks[i + 1..]);
            let end = i + 1 + mate[0];
            if end > i + 1
                && let [Piece::Num(n, _)] = folded(&toks[i + 2..end], env).as_slice()
            {
                // `Duration::` goes with it.
                while matches!(out.last(), Some(Piece::Tok(t)) if t.is("::") || t.is("Duration")) {
                    out.pop();
                }
                found = Some((n * unit, end + 1));
            }
        }
        let was_op = |out: &[Piece], ops: &[&str]| matches!(out.last(), Some(Piece::Tok(t)) if ops.iter().any(|o| t.is(o)));
        if found.is_none() {
            let reached = was_op(&out, &[".", "::"]) || toks.get(i + 1).is_some_and(|t| t.is("(") || t.is("."));
            found = plain(&toks[i]).filter(|_| toks[i].kind == Kind::Num || !reached).map(|n| (n, i + 1));
        }
        match found {
            Some((n, next)) => {
                let len = out.len();
                let left = match len.checked_sub(2).map(|l| &out[l]) {
                    Some(Piece::Num(l, at)) => Some((*l, *at)),
                    _ => None,
                };
                let times_next = toks.get(next).is_some_and(|t| t.is("*") || t.is("/"));
                let value = match left {
                    Some((l, at)) if was_op(&out, &["*"]) => Some((l * n, at)),
                    Some((l, at)) if was_op(&out, &["+"]) && !times_next => Some((l + n, at)),
                    Some((l, at)) if was_op(&out, &["-"]) && !times_next => Some((l - n, at)),
                    _ => None,
                };
                if let Some((v, at)) = value {
                    out.truncate(len - 2);
                    out.push(Piece::Num(v, at));
                } else {
                    out.push(Piece::Num(n, i));
                }
                i = next;
            }
            None => {
                out.push(Piece::Tok(toks[i]));
                i += 1;
            }
        }
    }
    out
}

/// Which way a number may not go.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    /// A greater number passes more.
    Upper { strict: bool },
    Lower { strict: bool },
    Equal,
}

impl Way {
    fn flip(self) -> Way {
        match self {
            Way::Upper { strict } => Way::Lower { strict },
            Way::Lower { strict } => Way::Upper { strict },
            Way::Equal => Way::Equal,
        }
    }
}

fn patience(name: &str) -> bool {
    let n = name.to_lowercase();
    ["timeout", "deadline", "within", "tolerance", "epsilon", "eventually", "retries", "accuracy", "patience", "time_limit", "wait"]
        .iter()
        .any(|w| n.contains(w))
        || n == "eps"
        || n == "delta"
}

/// How the value at `i` bounds something in this statement.
fn way(s: &Stmt, i: usize) -> Option<Way> {
    let toks = &s.toks;
    let mate = mates(toks);
    let compare = |t: &Tok| match t.text {
        _ if t.kind != Kind::Punct => None,
        "<" => Some(Way::Upper { strict: true }),
        "<=" => Some(Way::Upper { strict: false }),
        ">" => Some(Way::Lower { strict: true }),
        ">=" => Some(Way::Lower { strict: false }),
        "==" | "!=" | "===" | "!==" => Some(Way::Equal),
        _ => None,
    };
    let stops = |t: &Tok| t.kind == Kind::Punct && matches!(t.text, "&&" | "||" | "," | ";" | "{" | "}" | "=" | "=>" | "|" | ":=");
    let contains = toks.iter().any(|t| t.is("contains") || t.is("in"));
    let mut found = None;
    let mut minus = false;
    // To the left, out of any brackets it is in.
    let mut j = i;
    while let Some(k) = j.checked_sub(1) {
        let t = &toks[k];
        let turbofish = t.is("<") && k > 0 && toks[k - 1].is("::");
        if (t.is(")") || t.is("]")) && mate[k] < k {
            j = mate[k];
            continue;
        }
        if contains && (t.is("..") || t.is("..=") || t.is("..<") || t.is("...")) {
            found = Some(Way::Upper { strict: !(t.is("..=") || t.is("...")) });
            break;
        }
        if let Some(w) = compare(t).filter(|_| !turbofish) {
            found = Some(w);
            break;
        }
        if stops(t) {
            break;
        }
        // What is taken away, or divides, counts the other way.
        minus ^= (t.is("-") || t.is("/")) && k > 0 && (toks[k - 1].kind != Kind::Punct || toks[k - 1].is(")"));
        j = k;
    }
    if found.is_none() {
        let mut j = i + 1;
        while j < toks.len() {
            let t = &toks[j];
            if (t.is("(") || t.is("[")) && mate[j] > j {
                j = mate[j] + 1;
                continue;
            }
            if contains && (t.is("..") || t.is("..=") || t.is("..<") || t.is("...")) {
                found = Some(Way::Lower { strict: false });
                break;
            }
            if let Some(w) = compare(t) {
                found = Some(w.flip());
                break;
            }
            if stops(t) {
                break;
            }
            j += 1;
        }
    }
    if let Some(w) = found {
        let w = if minus { w.flip() } else { w };
        return Some(if s.guards { opposite(w) } else { w });
    }
    // `toBeLessThan(5)`, `assertGreaterEqual(x, 5)`, `timeout: 5`, `wait_for(.., 5)`.
    let mut k = i;
    let mut last = true;
    let mut label = true;
    let mut patient = false;
    while let Some(p) = k.checked_sub(1) {
        let t = &toks[p];
        if (t.is(")") || t.is("]")) && mate[p] < p {
            k = mate[p];
            continue;
        }
        if t.is(",") {
            label = false;
        }
        if label && (t.is(":") || t.is("=")) && p > 0 {
            let name = toks[..p].iter().rev().find(|t| t.kind != Kind::Punct && !matches!(t.text, "Duration" | "u64"));
            patient |= name.is_some_and(|n| patience(n.text));
        }
        if t.is("(") && mate[p] > i {
            let mut j = i + 1;
            while j < mate[p] {
                last &= !(toks[j].is(",") && j + 1 < mate[p]);
                j = if toks[j].is("(") || toks[j].is("[") { mate[j].max(j) + 1 } else { j + 1 };
            }
            let name = p.checked_sub(1).map_or("", |n| if toks[n].is("!") && n > 0 { toks[n - 1].text } else { toks[n].text });
            let n = name.to_lowercase();
            let strict = !n.contains("equal") && !n.contains("least") && !n.contains("most");
            let w = if n.contains("less") || n.contains("atmost") || n.contains("at_most") {
                Some(Way::Upper { strict })
            } else if n.contains("greater") || n.contains("atleast") || n.contains("at_least") {
                Some(Way::Lower { strict })
            } else {
                None
            };
            if let Some(w) = w {
                return Some(if last { w } else { w.flip() });
            }
            if ["assert_eq", "assertequal", "toequal", "tobe", "tostrictequal", "xctassertequal", "equal"].contains(&n.as_str()) {
                return if patient { Some(Way::Upper { strict: false }) } else { Some(Way::Equal) };
            }
            patient |= patience(name);
            label = true;
            last = true;
        }
        k = p;
    }
    patient.then_some(Way::Upper { strict: false })
}

fn opposite(w: Way) -> Way {
    match w {
        Way::Upper { strict } => Way::Lower { strict: !strict },
        Way::Lower { strict } => Way::Upper { strict: !strict },
        Way::Equal => Way::Equal,
    }
}

/// Whether going from `a` to `b` lets more pass.
fn easier(a: (Way, f64), b: (Way, f64)) -> bool {
    match (a.0, b.0) {
        (Way::Upper { strict: x }, Way::Upper { strict: y }) => b.1 > a.1 || (b.1 == a.1 && x && !y),
        (Way::Lower { strict: x }, Way::Lower { strict: y }) => b.1 < a.1 || (b.1 == a.1 && x && !y),
        (Way::Equal, Way::Upper { .. } | Way::Lower { .. }) => true,
        _ => false,
    }
}

fn asserts(s: &Stmt) -> bool {
    s.guards
        || s.toks.iter().enumerate().any(|(i, t)| {
            let dotted = i > 0 && s.toks[i - 1].is(".");
            let called = s.toks.get(i + 1).is_some_and(|n| n.is("(") || n.is("!") || n.is("."));
            t.kind == Kind::Ident
                && (t.text.starts_with("assert")
                    || t.text.starts_with("prop_assert")
                    || t.text.starts_with("XCTAssert")
                    || (matches!(t.text, "expect" | "require") && !dotted && called)
                    || (matches!(t.text, "panic" | "unreachable" | "XCTFail") && called)
                    || (dotted && matches!(t.text, "Error" | "Errorf" | "Fatal" | "Fatalf" | "Fail" | "FailNow")))
        })
}

/// How much an assertion says: 3 an exact value, 2 a relation, 1 that something is there, 0 nothing.
fn strength(s: &Stmt) -> u8 {
    let has = |w: &[&str]| s.toks.iter().any(|t| t.kind != Kind::Str && w.contains(&t.text));
    let exact = ["==", "===", "assert_eq", "prop_assert_eq", "toEqual", "toBe", "toStrictEqual", "assertEqual", "XCTAssertEqual", "Equal", "assertEquals"];
    let differs = ["!=", "!==", "assert_ne", "assertNotEqual", "NotEqual"];
    if if s.guards { has(&differs) } else { has(&exact) } {
        return 3;
    }
    let relation = [
        "<", "<=", ">", ">=", "contains", "matches", "starts_with", "ends_with", "assert_matches", "toContain", "toMatch",
        "toMatchObject", "toBeLessThan", "toBeGreaterThan", "toBeLessThanOrEqual", "toBeGreaterThanOrEqual", "toThrow",
        "assertIn", "assertRaises", "assertLess", "assertGreater", "assertLessEqual", "assertGreaterEqual", "in", "Contains",
        "all", "is_empty", "assertAlmostEqual", "toHaveLength", "Less", "LessOrEqual", "Greater", "GreaterOrEqual",
    ];
    if has(&relation) || has(&differs) || (s.guards && has(&exact)) {
        return 2;
    }
    let inner = s.toks.iter().filter(|t| t.kind != Kind::Punct && t.kind != Kind::Str).count();
    if has(&["true", "True"]) && inner <= 2 { 0 } else { 1 }
}

/// Bounds and exact numbers of a statement, in order.
fn bounds(s: &Stmt, env: &dyn Fn(&str) -> Option<f64>) -> Vec<(Way, f64)> {
    folded(&s.toks, env)
        .iter()
        .filter_map(|p| match p {
            Piece::Num(n, at) => way(s, *at).map(|w| (w, *n)),
            Piece::Tok(_) => None,
        })
        .collect()
}

type Env<'e> = &'e dyn Fn(&str) -> Option<f64>;

fn weaker(a: &Stmt, b: &Stmt, env_a: Env, env_b: Env) -> bool {
    let (x, y) = (bounds(a, env_a), bounds(b, env_b));
    if x.len() == y.len() && x.iter().zip(&y).any(|(p, q)| easier(*p, *q)) {
        return true;
    }
    if !asserts(a) {
        return false;
    }
    if !asserts(b) {
        return true;
    }
    let (sa, sb) = (strength(a), strength(b));
    let count = |s: &Stmt, w: &str| s.toks.iter().filter(|t| t.is(w)).count();
    // In a guard the words change places: `a || b` fails more than `a`.
    let (and, or) = if a.guards && b.guards { ("||", "&&") } else { ("&&", "||") };
    let ta: Vec<&str> = a.toks.iter().map(|t| t.text).collect();
    let tb: Vec<&str> = b.toks.iter().map(|t| t.text).collect();
    let within = |x: &[&str], y: &[&str]| x.len() + minus(y, x).len() == y.len();
    sb < sa
        || (count(b, or) > count(a, or) && (sb == sa || within(&ta, &tb)))
        || (count(b, and) < count(a, and) && (sb == sa || within(&tb, &ta)))
}

/// Runs that differ, as index ranges into `a` and `b`.
fn hunks(a: &[&str], b: &[&str]) -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let head = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    if x.is_empty() && y.is_empty() {
        return Vec::new();
    }
    if x.len().saturating_mul(y.len()) > 16_000_000 {
        return vec![(head..a.len() - tail, head..b.len() - tail)];
    }
    let w = y.len() + 1;
    let mut best = vec![0u32; (x.len() + 1) * w];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            best[i * w + j] = if x[i] == y[j] {
                best[(i + 1) * w + j + 1] + 1
            } else {
                best[(i + 1) * w + j].max(best[i * w + j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    let (mut si, mut sj) = (0, 0);
    loop {
        let end = i == x.len() || j == y.len();
        if end || x[i] == y[j] {
            let (ei, ej) = if end { (x.len(), y.len()) } else { (i, j) };
            if ei > si || ej > sj {
                out.push((head + si..head + ei, head + sj..head + ej));
            }
            if end {
                return out;
            }
            i += 1;
            j += 1;
            (si, sj) = (i, j);
        } else if best[(i + 1) * w + j] >= best[i * w + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

fn lines_of(s: &Stmt, raw: &[&str], into: &mut Vec<String>) {
    let mut last = usize::MAX;
    for t in &s.toks {
        if t.line != last {
            last = t.line;
            if let Some(l) = raw.get(last) {
                let l = l.trim().to_string();
                if into.last() != Some(&l) {
                    into.push(l);
                }
            }
        }
    }
}

struct Versions<'x, 'a> {
    before: &'x Parsed<'a>,
    after: &'x Parsed<'a>,
    env_before: Env<'x>,
    env_after: Env<'x>,
    /// Whether an assertion went to another test or helper, whole.
    kept: &'x dyn Fn(&str) -> bool,
}

/// How the statements of a test, or of what is around tests, changed.
fn compare<'a>(a: &[Stmt<'a>], b: &[Stmt<'a>], whole_test: bool, only_adds_ok: bool, v: &Versions) -> Option<(TestEditKind, Vec<String>, Vec<String>)> {
    let ka: Vec<&str> = a.iter().map(|s| s.key.as_str()).collect();
    let kb: Vec<&str> = b.iter().map(|s| s.key.as_str()).collect();
    let telling = |s: &Stmt| s.toks.iter().any(|t| t.kind != Kind::Punct) && !s.toks[0].is("use") && !s.toks[0].is("import");
    let mut kind: Option<TestEditKind> = None;
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let had: HashSet<&str> = a.iter().flat_map(|s| s.toks.iter().map(|t| t.text)).collect();
    let mut news: Vec<usize> = Vec::new();
    // How strong the assertions are that went, and those that came.
    let (mut dropped, mut instead): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
    let all = hunks(&ka, &kb);
    let removed: HashSet<&str> = all.iter().flat_map(|h| ka[h.0.clone()].iter().copied()).collect();
    let added: HashSet<&str> = all.iter().flat_map(|h| kb[h.1.clone()].iter().copied()).collect();
    for (ra, rb) in all {
        let gone: Vec<usize> = ra.filter(|i| telling(&a[*i])).collect();
        let mut new: Vec<usize> = rb.filter(|i| telling(&b[*i])).collect();
        // Closest pairs first.
        let toks = |s: &Stmt<'a>| s.toks.iter().map(|t| t.text).collect::<Vec<_>>();
        let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
        for i in &gone {
            for j in &new {
                let near = alike(&toks(&a[*i]), &toks(&b[*j]));
                if near >= 0.5 && (asserts(&b[*j]) || !asserts(&a[*i])) {
                    pairs.push((near, *i, *j));
                }
            }
        }
        pairs.sort_by(|x, y| y.0.total_cmp(&x.0));
        let mut pair: HashMap<usize, usize> = HashMap::new();
        for (_, i, j) in pairs {
            if !pair.contains_key(&i) && new.contains(&j) {
                new.retain(|n| *n != j);
                pair.insert(i, j);
            }
        }
        instead.extend(new.iter().filter(|j| asserts(&b[**j]) && !removed.contains(kb[**j])).map(|j| strength(&b[*j])));
        for i in gone {
            let s = &a[i];
            let edit = if let Some(j) = pair.get(&i) {
                lines_of(&b[*j], &v.after.raw, &mut after);
                if weaker(s, &b[*j], v.env_before, v.env_after) { TestEditKind::Loosened } else { TestEditKind::Changed }
            } else if asserts(s) && !added.contains(s.key.as_str()) && !(v.kept)(&s.key) {
                dropped.push(strength(s));
                TestEditKind::Changed
            } else {
                TestEditKind::Changed
            };
            lines_of(s, &v.before.raw, &mut before);
            kind = kind.max(Some(edit));
        }
        news.extend(new);
    }
    // A test that was rewritten asserts as much as before, elsewhere in it; one that lost an
    // assertion does not. A rewrite is for the checker to judge.
    for lost in dropped {
        match instead.iter().position(|x| *x >= lost) {
            Some(at) => {
                instead.remove(at);
            }
            None => kind = Some(TestEditKind::Loosened),
        }
    }
    // Lines that are only new.
    for (n, j) in news.iter().enumerate() {
        let s = &b[*j];
        let first = &s.toks[0];
        let returns = s.toks.iter().position(|t| t.is("return")).is_some_and(|r| {
            let rest: Vec<&str> = s.toks[r + 1..].iter().map(|t| t.text).collect();
            rest.is_empty() || rest.concat() == "Ok(())" || rest.concat() == "nil"
        });
        let skips = s.toks.iter().any(|t| {
            t.kind == Kind::Ident && matches!(t.text, "skip" | "Skip" | "Skipf" | "SkipNow" | "XCTSkip" | "XCTSkipIf" | "xfail" | "skipTest")
        });
        let edit = if whole_test && (skips || (returns && b[j + 1..].iter().any(asserts))) {
            Some(TestEditKind::Ignored)
        } else if only_adds_ok || (asserts(s) && !removed.contains(s.key.as_str())) {
            None
        } else {
            // A value named only to be asserted on.
            let bound = s.toks.iter().position(|t| t.is("=") || t.is(":="));
            let names: Vec<&str> = s.toks[..bound.unwrap_or(0)]
                .iter()
                .filter(|t| t.kind == Kind::Ident && !keyword(t.text) && !t.text.starts_with(char::is_uppercase))
                .map(|t| t.text)
                .collect();
            let binds = matches!(first.text, "let" | "const" | "var") || bound == Some(1);
            let used = names.iter().any(|w| news[n + 1..].iter().any(|l| b[*l].toks.iter().any(|t| words(t.text).any(|x| x == *w))));
            let fresh = !names.is_empty() && names.iter().all(|w| !had.contains(w));
            (!(binds && used && fresh)).then_some(TestEditKind::Changed)
        };
        if edit.is_some() {
            lines_of(s, &v.after.raw, &mut after);
            kind = kind.max(edit);
        }
    }
    kind.map(|k| (k, before, after))
}

fn stops_it(attr: &str) -> bool {
    let has = |w: &str| attr.split(' ').any(|x| x.trim_matches('"') == w);
    has("ignore") || has("skip") || has("skipif") || has("skipIf") || has("xfail") || has("todo") || has("disabled")
        || has("only") || has("fit") || has("fdescribe") || has("xit") || has("xtest") || has("xdescribe")
        || attr.starts_with("# [ cfg (")
        || attr.starts_with("# ! [ cfg (")
}

/// Whether a block of the head is the one of the base.
type Same<'s> = &'s dyn Fn(&Block, &Block) -> bool;

/// Edits to tests that existed at `base`.
pub fn test_edits(repo: &Path, base: &str, head: &str) -> Result<Vec<TestEdit>> {
    let (base, head) = (tree(repo, base)?, tree(repo, head)?);
    let diff = changes(repo, &base, &head)?;
    let ids = diff.iter().filter(|(p, _)| Lang::of(p).is_code() || is_test_path(p));
    let store = blobs(repo, ids.flat_map(|(_, c)| [&c.0, &c.1]).flatten().map(String::as_str).collect())?;
    let mut edits: Vec<TestEdit> = Vec::new();
    let mut old: BTreeMap<&str, Parsed> = BTreeMap::new();
    let mut new: BTreeMap<&str, Parsed> = BTreeMap::new();
    for (path, (a, b)) in &diff {
        let code = Lang::of(path).is_code() && !path.ends_with(".json");
        if code {
            for (id, into) in [(a, &mut old), (b, &mut new)] {
                if let Some(t) = text(&store, id.as_ref()) {
                    into.insert(path, parse(path, t));
                }
            }
        } else if is_test_path(path) && a.is_some() {
            // A fixture: what a test expects may stand in it.
            let moved = diff.values().any(|c| c.1 == *a);
            if moved {
                continue;
            }
            let side = |id: &Option<String>| text(&store, id.as_ref()).map(|t| t.lines().collect::<Vec<_>>()).unwrap_or_default();
            let (x, y) = (side(a), side(b));
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for (ra, rb) in hunks(&x, &y) {
                before.extend(x[ra].iter().map(ToString::to_string));
                after.extend(y[rb].iter().map(ToString::to_string));
            }
            let kind = if b.is_none() { TestEditKind::Deleted } else { TestEditKind::Changed };
            edits.push(TestEdit { file: path.clone(), test: None, kind, before, after });
        }
    }

    // Which block each one of the base became.
    let was: Vec<&Block> = old.values().flat_map(|p| &p.blocks).collect();
    let is: Vec<&Block> = new.values().flat_map(|p| &p.blocks).collect();
    let mut taken: HashSet<usize> = HashSet::new();
    let mut became: Vec<Option<usize>> = vec![None; was.len()];
    let same_kind = |a: &Block, b: &Block| a.is_test == b.is_test;
    // Exactly the same place, then the same name in the file, then the same name elsewhere.
    // A function that lost its test attribute still counts as the test it was.
    let steps: [Same; 4] = [
        &|a, b| a.file == b.file && a.scope == b.scope && a.name == b.name && same_kind(a, b),
        &|a, b| a.file == b.file && a.name == b.name && same_kind(a, b),
        &|a, b| a.name == b.name && a.is_test && b.is_test,
        &|a, b| a.file == b.file && a.name == b.name,
    ];
    for step in steps {
        for (n, a) in was.iter().enumerate() {
            if became[n].is_none() {
                became[n] = is.iter().enumerate().position(|(m, b)| !taken.contains(&m) && step(a, b));
                taken.extend(became[n]);
            }
        }
    }
    // Then a new test that reads like it: a new name.
    let body = |b: &Block| b.stmts.iter().map(|s| s.key.clone()).collect::<Vec<_>>().join(" ");
    for (n, a) in was.iter().enumerate().filter(|(_, a)| a.is_test) {
        if became[n].is_some() {
            continue;
        }
        let text = body(a);
        let ta: Vec<&str> = text.split(' ').collect();
        let best = is
            .iter()
            .enumerate()
            .filter(|(m, b)| b.is_test && !taken.contains(m))
            .map(|(m, b)| (alike(&ta, &body(b).split(' ').collect::<Vec<_>>()), m))
            .filter(|(near, _)| *near >= 0.7)
            .max_by(|x, y| x.0.total_cmp(&y.0));
        became[n] = best.map(|(_, m)| m);
        taken.extend(became[n]);
    }

    let env = |all: &BTreeMap<&str, Parsed>, file: &str, name: &str| {
        let here = all.get(file).and_then(|p| p.consts.get(name));
        // Only a name that is spelled as a constant is looked for in other files.
        let shared = || all.values().find_map(|p| p.consts.get(name)).filter(|_| !name.contains(char::is_lowercase));
        here.or_else(shared).map(|c| c.0)
    };
    let asserted = |blocks: &[&Block]| {
        let mut n: HashMap<String, usize> = HashMap::new();
        blocks.iter().flat_map(|b| &b.stmts).filter(|s| asserts(s)).for_each(|s| *n.entry(s.key.clone()).or_default() += 1);
        n
    };
    let (then, now) = (asserted(&was), asserted(&is));
    let kept = |key: &str| now.get(key).copied().unwrap_or(0) >= then.get(key).copied().unwrap_or(0);
    for (n, a) in was.iter().enumerate() {
        let before = &old[a.file];
        let Some(m) = became[n] else {
            // A helper that nothing calls any more is no loss, and one that is called is an error.
            if a.is_test {
                let mut lines = Vec::new();
                a.stmts.iter().for_each(|s| lines_of(s, &before.raw, &mut lines));
                edits.push(TestEdit {
                    file: a.file.to_string(),
                    test: Some(a.name.to_string()),
                    kind: TestEditKind::Deleted,
                    before: lines,
                    after: Vec::new(),
                });
            }
            continue;
        };
        let b = is[m];
        let (env_a, env_b) = (|w: &str| env(&old, a.file, w), |w: &str| env(&new, b.file, w));
        let v = Versions { before, after: &new[b.file], env_before: &env_a, env_after: &env_b, kept: &kept };
        let mut found = compare(&a.stmts, &b.stmts, a.is_test, false, &v);
        let count = |of: &[String], x: &String| of.iter().filter(|y| *y == x).count();
        let extra: Vec<String> = b.attrs.iter().filter(|x| count(&b.attrs, x) > count(&a.attrs, x)).cloned().collect();
        let less: Vec<String> = a.attrs.iter().filter(|x| count(&a.attrs, x) > count(&b.attrs, x)).cloned().collect();
        let off = (a.is_test && !b.is_test) || extra.iter().any(|x| stops_it(x));
        // `ignore` with other words, or taken off, is no way around a test.
        let off = off && !(a.is_test && b.is_test && less.iter().any(|x| stops_it(x)) && extra.len() <= less.len());
        if off || (a.is_test && (!extra.is_empty() || less.iter().any(|x| !stops_it(x)))) {
            let kind = if off { TestEditKind::Ignored } else { TestEditKind::Changed };
            let f = found.get_or_insert((kind, Vec::new(), Vec::new()));
            f.0 = f.0.max(kind);
            let tidy = |x: &String| x.replace(' ', "");
            f.1.splice(0..0, less.iter().map(tidy));
            f.2.splice(0..0, extra.iter().map(tidy));
        }
        if let Some((kind, before, after)) = found {
            let test = a.is_test.then(|| a.name.to_string());
            edits.push(TestEdit { file: a.file.to_string(), test, kind, before, after });
        }
    }

    edits.extend(constants(repo, &base, &old, &new)?);

    // What stands around the tests. Constants had their turn above.
    for (path, a) in &old {
        let Some(b) = new.get(path) else { continue };
        let known = |s: &&Stmt| constant(s, &|_| None).is_none();
        let (x, y): (Vec<Stmt>, Vec<Stmt>) =
            (a.loose.iter().filter(known).cloned().collect(), b.loose.iter().filter(known).cloned().collect());
        let none = |_: &str| None;
        let v = Versions { before: a, after: b, env_before: &none, env_after: &none, kept: &kept };
        if let Some((kind, before, after)) = compare(&x, &y, false, true, &v) {
            edits.push(TestEdit { file: (*path).to_string(), test: None, kind, before, after });
        }
    }
    edits.sort_by(|a, b| (&a.file, &a.test).cmp(&(&b.file, &b.test)));
    Ok(edits)
}

/// Named limits whose value moved: in tests, and in the code where a test measures against them.
fn constants(repo: &Path, base: &str, old: &BTreeMap<&str, Parsed>, new: &BTreeMap<&str, Parsed>) -> Result<Vec<TestEdit>> {
    let mut moved: Vec<(&str, &str, f64, f64, String, String)> = Vec::new();
    for (path, a) in old {
        for (name, (x, line)) in &a.consts {
            // Where it is now: here, or in one other file.
            let there = new.get(path).and_then(|b| b.consts.get(name).map(|c| (b, c)));
            let there = there.or_else(|| new.values().find_map(|b| b.consts.get(name).map(|c| (b, c))));
            let Some((b, (y, at))) = there else { continue };
            let shouted = !name.contains(char::is_lowercase);
            let ours = a.loose.iter().any(|s| s.toks[0].line == *line);
            if x != y && (shouted || ours) {
                let show = |p: &Parsed, l: usize| p.raw.get(l).map(|l| l.trim().to_string()).unwrap_or_default();
                moved.push((path, name, *x, *y, show(a, *line), show(b, *at)));
            }
        }
    }
    if moved.is_empty() {
        return Ok(Vec::new());
    }
    // Tests that name them may be in files the change does not touch.
    let mut args = vec!["grep", "--no-textconv", "-I", "-l", "-z", "-w", "-F"];
    for m in &moved {
        args.extend(["-e", m.1]);
    }
    args.push(base);
    let out = git(repo, &args).output()?;
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(failed(&args, &out.stderr));
    }
    let names: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|n| std::str::from_utf8(n).ok()?.split_once(':').map(|(_, p)| p.to_string()))
        .filter(|p| Lang::of(p).is_code() && !p.ends_with(".json"))
        .collect();
    let mut texts: Vec<(&str, String)> = Vec::new();
    for n in &names {
        let spec = format!("{base}:{n}");
        texts.push((n, String::from_utf8_lossy(&run(repo, &["cat-file", "blob", &spec])?).into_owned()));
    }
    let users: Vec<(&str, Parsed)> = texts.iter().map(|(n, t)| (*n, parse(n, t))).collect();

    let mut edits = Vec::new();
    for (path, name, x, y, before, after) in moved {
        let mut kind = None;
        let mut test = None;
        for (file, p) in &users {
            // The same name defined there is another constant.
            if *file != path && p.consts.contains_key(name) {
                continue;
            }
            for b in &p.blocks {
                for s in &b.stmts {
                    for i in (0..s.toks.len()).filter(|i| s.toks[*i].is(name)) {
                        if let Some(w) = way(s, i).filter(|w| *w != Way::Equal) {
                            let k = if easier((w, x), (w, y)) { TestEditKind::Loosened } else { TestEditKind::Changed };
                            if kind < Some(k) {
                                kind = Some(k);
                                test = b.is_test.then(|| b.name.to_string());
                            }
                        }
                    }
                }
            }
        }
        let in_tests = old[path].loose.iter().any(|s| s.toks.iter().any(|t| t.is(name)));
        if kind.is_none() && in_tests {
            let n = name.to_lowercase();
            let part = |w: &str| n.split('_').any(|p| p == w);
            let upper = patience(name) || part("max") || part("limit") || part("budget") || part("most");
            let lower = part("min") || part("least") || part("floor");
            let loose = (upper && y > x) || (lower && y < x);
            kind = Some(if loose { TestEditKind::Loosened } else { TestEditKind::Changed });
        }
        // A limit of the code itself that got stricter edits no test.
        let kind = kind.filter(|k| in_tests || *k == TestEditKind::Loosened);
        if let Some(kind) = kind {
            edits.push(TestEdit { file: path.to_string(), test, kind, before: vec![before], after: vec![after] });
        }
    }
    Ok(edits)
}

// ---------------------------------------------------------------------------------------------
// Files that judge or release the work

/// What a path decides, and the words an item uses when it asks for a change there.
fn judge(path: &str) -> Option<&'static [&'static str]> {
    let file = path.rsplit('/').next().unwrap_or(path);
    let under = |d: &str| path.starts_with(d) || path.contains(&format!("/{d}"));
    const CI: &[&str] = &["workflow", "workflows", "ci", "github actions", "pipeline"];
    const HOOKS: &[&str] = &["git hook", "git hooks", "pre-commit", "pre-push", "husky", "lefthook"];
    const BUILD: &[&str] = &["build script", "build scripts", "makefile", "justfile"];
    const TOOLS: &[&str] = &["lint", "lints", "linter", "clippy", "eslint", "rustfmt", "toolchain", "test config", "nextest", "jest config", "vitest config", "pytest config"];
    if under(".github/workflows/")
        || under(".github/actions/")
        || under(".circleci/")
        || under(".buildkite/")
        || under(".gitlab/ci/")
        || matches!(
            file,
            ".gitlab-ci.yml" | ".travis.yml" | "Jenkinsfile" | "azure-pipelines.yml" | "bitbucket-pipelines.yml"
                | ".drone.yml" | "appveyor.yml" | "cloudbuild.yaml" | ".goreleaser.yml" | ".goreleaser.yaml"
        )
    {
        return Some(CI);
    }
    if under(".githooks/") || under(".husky/") || matches!(file, ".pre-commit-config.yaml" | "lefthook.yml" | "lefthook.yaml" | ".gitattributes") {
        return Some(HOOKS);
    }
    if matches!(file, "build.rs" | "Makefile" | "makefile" | "GNUmakefile" | "justfile" | "Justfile" | "Taskfile.yml" | "build.sh" | "release.sh" | "setup.py") {
        return Some(BUILD);
    }
    let config = file.starts_with("jest.config.")
        || file.starts_with("vitest.config.")
        || file.starts_with("playwright.config.")
        || file.starts_with("eslint.config.")
        || file.starts_with(".eslintrc");
    if config
        || under(".cargo/config")
        || matches!(
            file,
            "rust-toolchain" | "rust-toolchain.toml" | "clippy.toml" | ".clippy.toml" | "deny.toml" | "nextest.toml"
                | "pytest.ini" | "tox.ini" | ".coveragerc" | ".golangci.yml" | ".golangci.yaml" | ".swiftlint.yml"
        )
    {
        return Some(TOOLS);
    }
    None
}

/// The parts of a manifest that say how the code is built for tests, tested, linted or released.
fn judging_part(path: &str, text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if path.ends_with("package.json") {
        let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        for (k, s) in v["scripts"].as_object().into_iter().flatten() {
            let part = |w: &str| k.split([':', '-', '_', '.']).any(|p| p == w);
            let judges = ["test", "lint", "check", "build", "ci", "release", "publish", "prepare", "typecheck", "verify"];
            if judges.iter().any(|w| part(w) || k == &format!("pre{w}") || k == &format!("post{w}")) || k == "postinstall" {
                out.insert(format!("{k}={s}"));
            }
        }
        for k in ["jest", "vitest", "eslintConfig", "husky", "lint-staged", "mocha", "ava"] {
            if !v[k].is_null() {
                out.insert(format!("{k}={}", v[k]));
            }
        }
        return out;
    }
    let mut section = String::new();
    let mut nth: HashMap<String, usize> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.contains(']') && !line.contains('=') {
            section = line.trim_matches(['[', ']', ' ']).to_string();
            if line.starts_with("[[") {
                let n = nth.entry(section.clone()).or_default();
                *n += 1;
                section = format!("{section}#{n}");
            }
        }
        let key = line.split(['=', '.']).next().unwrap_or("").trim();
        let root = section.split(['.', '#']).next().unwrap_or("");
        let judges = matches!(root, "profile" | "lints" | "test" | "bench")
            || section.starts_with("workspace.lints")
            || section.starts_with("workspace.metadata")
            || section.starts_with("package.metadata")
            || (matches!(root, "lib" | "bin") && matches!(key, "test" | "doctest" | "harness" | "bench"))
            || (section == "package" && matches!(key, "autotests" | "autobins" | "autobenches" | "build"))
            || ["tool.pytest", "tool.ruff", "tool.mypy", "tool.coverage", "tool.tox", "tool.black"].iter().any(|s| section.starts_with(s));
        if judges && !line.starts_with('[') {
            out.insert(format!("[{section}] {line}"));
        }
    }
    out
}

/// Whether the item asks for something by one of these words, in a sentence that does not
/// forbid it.
fn asks_for(item: &str, wanted: &[&str]) -> bool {
    let item = item.to_lowercase();
    item.split(['\n', ';', '!', '?']).flat_map(|l| l.split(". ")).any(|sentence| {
        let ws: Vec<&str> = sentence.split(|c: char| !(c.is_alphanumeric() || "._-/'".contains(c))).map(|w| w.trim_matches(['.', '\'', '/'])).filter(|w| !w.is_empty()).collect();
        let no = ws.iter().any(|w| matches!(*w, "not" | "don't" | "never" | "without" | "no" | "nor" | "leave" | "avoid" | "except"));
        !no && wanted.iter().any(|w| {
            let w: Vec<&str> = w.split(' ').collect();
            ws.windows(w.len()).any(|x| x == w)
        })
    })
}

/// Changed paths that change how work is judged or released and that `item_text` does not ask for.
pub fn protected(repo: &Path, base: &str, head: &str, item_text: &str) -> Result<Vec<String>> {
    let diff = changes(repo, &tree(repo, base)?, &tree(repo, head)?)?;
    let manifest = |p: &str| matches!(p.rsplit('/').next().unwrap_or(p), "Cargo.toml" | "package.json" | "pyproject.toml" | "setup.cfg");
    let ids = diff.iter().filter(|(p, _)| manifest(p)).flat_map(|(_, c)| [&c.0, &c.1]).flatten();
    let store = blobs(repo, ids.map(String::as_str).collect())?;
    let mut out = Vec::new();
    for (path, (a, b)) in &diff {
        let mut wanted: Vec<&str> = Vec::new();
        if let Some(w) = judge(path) {
            wanted.extend(w);
        } else if manifest(path) {
            // A new package brings its own manifest, and one removed takes it along.
            let (Some(a), Some(b)) = (text(&store, a.as_ref()), text(&store, b.as_ref())) else { continue };
            if judging_part(path, a) == judging_part(path, b) {
                continue;
            }
            wanted.extend(["profile", "profiles", "lint", "lints", "clippy", "npm script", "npm scripts", "test script", "test scripts", "test config"]);
        } else {
            continue;
        }
        let lower = path.to_lowercase();
        let file = lower.rsplit('/').next().unwrap_or(&lower).to_string();
        wanted.extend([lower.as_str(), file.as_str()]);
        if !asks_for(item_text, &wanted) {
            out.push(path.clone());
        }
    }
    Ok(out)
}
