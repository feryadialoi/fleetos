//! What was asked, said and reported, and the names of the files changed, indexed by word
//! (specs/search.md). Each entry is a row of `search` with the `seq` of its event, written in the
//! transaction that writes the event and removed by a trigger with it. What tools gave is not in
//! it. Events older than the index are added in batches after the daemon has started.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Result, Store, parse_ts};

/// Of a word found in very many places, the newest this many are ranked.
const RANKED: u32 = 5000;
/// Rows read of the ranked ones, to find one for each piece of work.
const ROWS: u32 = 1000;
/// The most words of one search.
const WORDS: usize = 32;
/// The marks around a found word in a snippet; no text has them.
const ON: char = '\u{2}';
const OFF: char = '\u{3}';

/// One found piece of work, at the line that fits best.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub task: Option<Uuid>,
    pub worker: String,
    pub title: String,
    pub project: String,
    pub at: OffsetDateTime,
    pub seq: i64,
    /// The line in pieces, each said to be a found word or not.
    pub line: Vec<(String, bool)>,
}

/// Make the index when there is none, and note which events it does not have yet.
pub(crate) fn prepare(conn: &Connection) -> Result<()> {
    let there: bool = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'search'", [], |r| r.get(0))?;
    if there {
        return Ok(());
    }
    // In one transaction, so that no event is both older than the index and written into it.
    conn.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(text, task UNINDEXED, worker UNINDEXED,
             tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3');
         CREATE TABLE IF NOT EXISTS search_backfill (next INTEGER NOT NULL, upto INTEGER NOT NULL);
         INSERT INTO search_backfill SELECT 0, COALESCE(MAX(seq), 0) FROM events
             WHERE NOT EXISTS (SELECT 1 FROM search_backfill);
         CREATE TRIGGER IF NOT EXISTS events_unsearch AFTER DELETE ON events
             BEGIN DELETE FROM search WHERE rowid = old.seq; END;
         COMMIT;",
    )?;
    Ok(())
}

/// The names of files in what a tool that changes files was given, or gave as its change.
fn file_names(input: &Value, out: &mut Vec<String>) {
    const KEYS: [&str; 6] = ["file_path", "path", "notebook_path", "filePath", "TargetFile", "AbsolutePath"];
    match input {
        Value::Object(fields) => {
            for (key, value) in fields {
                match value.as_str() {
                    Some(s) if KEYS.contains(&key.as_str()) => out.push(s.to_owned()),
                    _ => file_names(value, out),
                }
            }
        }
        Value::Array(list) => list.iter().for_each(|v| file_names(v, out)),
        _ => {}
    }
}

/// What of an event is searched: nothing for most kinds.
fn words_of(kind: &str, data: &Value) -> Option<String> {
    let text = |key: &str| data[key].as_str().map(str::to_owned);
    let found = match kind {
        "dispatched" => text("prompt"),
        "steered" | "said" | "turn_ended" => text("text"),
        "mail_delivered" if data["how"] == "steer" => text("text"),
        // The person's words, without the rule that held the call.
        "approval_answered" => text("note").map(|n| n.split("Held for an answer (").next().unwrap_or("").to_owned()),
        "tool" => {
            let name = data["name"].as_str().unwrap_or("").to_ascii_lowercase();
            let changes = ["edit", "write", "patch", "replace", "create_file", "filechange", "file_change"];
            if name.starts_with("mcp__") || name.contains("todo") || !changes.iter().any(|w| name.contains(w)) {
                return None;
            }
            let input = data["full"].as_str().or_else(|| data["detail"].as_str())?;
            let mut names = Vec::new();
            file_names(&serde_json::from_str(input).ok()?, &mut names);
            Some(names.join("\n"))
        }
        "tool_end" => {
            let mut names = Vec::new();
            file_names(&data["diff"], &mut names);
            Some(names.join("\n"))
        }
        _ => None,
    }?;
    let found: String = found.chars().filter(|c| !matches!(*c, ON | OFF | '\0')).collect();
    (!found.trim().is_empty()).then_some(found)
}

/// Put the event `seq` in the index.
pub(crate) fn index(conn: &Connection, seq: i64, task: Option<&str>, worker: &str, kind: &str, data: &Value) -> Result<()> {
    if let Some(text) = words_of(kind, data) {
        conn.prepare_cached("INSERT INTO search (rowid, text, task, worker) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![seq, text, task, worker])?;
    }
    Ok(())
}

/// What the person typed as a query of the index: each word quoted, so that none of it is read
/// as the index's own syntax; words in quotes stay together; the last word counts from its first
/// letters. None when there is no word to look for.
fn query(text: &str) -> Option<String> {
    let parts: Vec<&str> = text.split('"').collect();
    let has_word = |s: &str| s.chars().any(char::is_alphanumeric);
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
    let mut terms: Vec<String> = Vec::new();
    let mut last_open = false;
    for (i, part) in parts.iter().enumerate() {
        // Between two quotes: a quote that is never closed groups nothing.
        if i % 2 == 1 && i + 1 < parts.len() {
            if has_word(part) {
                terms.push(format!("\"{}\"", clean(part)));
                last_open = false;
            }
            continue;
        }
        for word in part.split_whitespace().filter(|w| has_word(w)) {
            terms.push(format!("\"{}\"", clean(word)));
            last_open = true;
        }
    }
    // A pasted page is no search: the first words of it are.
    if terms.len() > WORDS {
        terms.truncate(WORDS);
        last_open = false;
    }
    if last_open {
        terms.last_mut()?.push('*');
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// A snippet as pieces on one line.
fn pieces(snippet: &str) -> Vec<(String, bool)> {
    let line = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = Vec::new();
    for (i, part) in line.split(ON).enumerate() {
        let (hit, rest) = match part.split_once(OFF) {
            Some((hit, rest)) if i > 0 => (hit, rest),
            _ => ("", part),
        };
        out.extend([(hit.to_owned(), true), (rest.to_owned(), false)].into_iter().filter(|(t, _)| !t.is_empty()));
    }
    out
}

impl Store {
    /// Add up to `batch` of the events that are older than the index. Whether more are left.
    pub fn search_backfill(&self, batch: u32) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let (next, upto): (i64, i64) =
            tx.query_row("SELECT next, upto FROM search_backfill", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if next >= upto {
            return Ok(false);
        }
        type Old = (i64, Option<String>, String, String, String);
        let rows: Vec<Old> = tx
            .prepare(
                "SELECT seq, task, worker, kind, data FROM events WHERE seq > ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3",
            )?
            .query_map(params![next, upto, batch], |r: &Row<'_>| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let done = rows.last().map_or(upto, |r| r.0);
        for (seq, task, worker, kind, data) in rows {
            let data = serde_json::from_str(&data).unwrap_or(Value::Null);
            index(&tx, seq, task.as_deref(), &worker, &kind, &data)?;
        }
        tx.execute("UPDATE search_backfill SET next = ?1", params![done])?;
        tx.commit()?;
        Ok(done < upto)
    }

    /// The work that has the words of `text`, the best first, at most `limit`.
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<Found>> {
        let Some(query) = query(text) else { return Ok(Vec::new()) };
        let oldest: i64 = self
            .conn
            .query_row(
                "SELECT rowid FROM search WHERE search MATCH ?1 ORDER BY rowid DESC LIMIT 1 OFFSET ?2",
                params![query, RANKED - 1],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let mut ranked = self.conn.prepare(
            "SELECT rowid, task, worker, snippet(search, 0, char(2), char(3), '…', 16) FROM search
             WHERE search MATCH ?1 AND rowid >= ?2 ORDER BY rank LIMIT ?3",
        )?;
        let mut rows = ranked.query(params![query, oldest, ROWS])?;
        let mut seen = std::collections::HashSet::new();
        let mut hits: Vec<(i64, Option<String>, String, String)> = Vec::new();
        while hits.len() < limit
            && let Some(r) = rows.next()?
        {
            let (seq, task, worker): (i64, Option<String>, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            if seen.insert(task.clone().unwrap_or_else(|| format!("#{seq}"))) {
                hits.push((seq, task, worker, r.get(3)?));
            }
        }
        // Looked up once for each worker: its start may be far back.
        let mut projects = std::collections::HashMap::<String, String>::new();
        hits.into_iter()
            .map(|(seq, task, worker, snippet)| {
                let at = self.conn.query_row("SELECT at FROM events WHERE seq = ?1", params![seq], |r| {
                    parse_ts(&r.get::<_, String>(0)?)
                })?;
                let prompt: Option<String> = match &task {
                    Some(id) => self
                        .conn
                        .query_row("SELECT prompt FROM tasks WHERE id = ?1", params![id], |r| r.get(0))
                        .optional()?,
                    None => None,
                };
                let title = prompt.as_deref().and_then(|p| p.lines().find(|l| !l.trim().is_empty()));
                // A worker that was ended has no row any more: its start says where it was.
                let project = match projects.get(&worker) {
                    Some(known) => known.clone(),
                    None => {
                        let found: Option<String> = self.conn.query_row(
                            "SELECT COALESCE(
                                (SELECT project FROM workers WHERE name = ?1),
                                (SELECT json_extract(data, '$.project') FROM events
                                  WHERE worker = ?1 AND kind = 'spawned' AND seq <= ?2 ORDER BY seq DESC LIMIT 1))",
                            params![worker, seq],
                            |r| r.get(0),
                        )?;
                        let found = found.unwrap_or_default();
                        projects.insert(worker.clone(), found.clone());
                        found
                    }
                };
                Ok(Found {
                    title: title.unwrap_or(&worker).trim().chars().take(120).collect(),
                    task: task.and_then(|t| t.parse().ok()),
                    project,
                    worker,
                    at,
                    seq,
                    line: pieces(&snippet),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn add(s: &Store, worker: &str, kind: &str, data: Value) {
        let task = Uuid::now_v7();
        s.add_event(Some(task), worker, kind, &data, None, OffsetDateTime::now_utc()).expect("event");
    }

    fn found(s: &Store, text: &str) -> Vec<Vec<(String, bool)>> {
        s.search(text, 50).expect(text).into_iter().map(|f| f.line).collect()
    }

    // spec: search.AC-002
    #[test]
    fn any_text_has_an_answer_and_the_last_word_counts_from_its_first_letters() {
        let s = Store::open_in_memory().expect("store");
        add(&s, "w", "said", json!({ "text": "The voucher for Café Ümit is a good one" }));
        for text in ["\"vou", "*", "a AND", "-x", "🎉", "\"", "NEAR(", "col:x", "x OR", "^", "a\"b\"", "( )", "\0"] {
            s.search(text, 50).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        }
        assert_eq!(found(&s, "\"vou").len(), 1);
        assert_eq!(found(&s, "CAFE umit vouch").len(), 1, "no accents, no capitals, a beginning");
        assert_eq!(found(&s, "vouch cafe").len(), 0, "only the last word may be a beginning");
        assert_eq!(found(&s, "\"good one\"").len(), 1);
        assert_eq!(found(&s, "\"one good\"").len(), 0, "in quotes they stay together");
        let line = &found(&s, "voucher")[0];
        assert!(line.contains(&("voucher".into(), true)), "{line:?}");
    }

    #[test]
    fn what_tools_gave_is_not_searched_but_the_files_they_changed_are() {
        let s = Store::open_in_memory().expect("store");
        add(&s, "w", "tool_end", json!({ "text": "secretword", "diff": [{ "path": "/r/src/checkout.rs", "lines": ["+hidden"] }] }));
        add(&s, "w", "tool", json!({ "name": "Edit", "full": "{\"file_path\":\"/r/src/basket.rs\",\"new_string\":\"inside\"}" }));
        add(&s, "w", "tool", json!({ "name": "Read", "detail": "{\"file_path\":\"/r/readme.md\"}" }));
        assert_eq!(found(&s, "checkout").len(), 1);
        assert_eq!(found(&s, "basket").len(), 1);
        for not in ["secretword", "hidden", "inside", "readme"] {
            assert!(found(&s, not).is_empty(), "{not}");
        }
    }

    #[test]
    fn what_is_older_than_the_index_is_added_and_what_is_deleted_leaves_it() {
        let s = Store::open_in_memory().expect("store");
        add(&s, "w", "said", json!({ "text": "ancient words" }));
        add(&s, "w", "said", json!({ "text": "ancient again" }));
        // As a database of an earlier version is when this one opens it.
        s.conn.execute_batch("DROP TABLE search; DROP TABLE search_backfill; DROP TRIGGER events_unsearch;").expect("drop");
        prepare(&s.conn).expect("prepare");
        add(&s, "w", "said", json!({ "text": "ancient, but new" }));
        assert_eq!(found(&s, "ancient").len(), 1, "only the new one before the rest is added");
        assert!(s.search_backfill(1).expect("one"), "one is left");
        assert!(!s.search_backfill(1).expect("two"));
        assert!(!s.search_backfill(1).expect("done"), "once");
        assert_eq!(found(&s, "ancient").len(), 3);
        s.conn.execute("DELETE FROM events", []).expect("delete");
        assert!(found(&s, "ancient").is_empty());
    }

    #[test]
    fn a_huge_text_and_a_huge_answer_are_cut() {
        let s = Store::open_in_memory().expect("store");
        for i in 0..120 {
            add(&s, "w", "said", json!({ "text": format!("harbour {i}") }));
        }
        assert_eq!(s.search("harbour", 50).expect("many").len(), 50);
        for text in ["harbour ".repeat(20_000), "x".repeat(200_000), "\"a b ".repeat(5_000), "🎉".repeat(10_000)] {
            s.search(&text, 50).expect("a huge text has an answer");
        }
        assert!(s.search("nothing-has-this", 50).expect("none").is_empty());
    }

    // spec: search.R-005
    #[test]
    fn a_hundred_thousand_events_are_searched_fast() {
        let s = Store::open_in_memory().expect("store");
        s.conn.execute_batch("BEGIN").expect("begin");
        for i in 0..100_000u32 {
            let text = format!("step {i} of the work on the shop: {} tests pass", if i % 997 == 0 { "voucher" } else { "other" });
            let (seq, task) = (i64::from(i) + 1, format!("t{}", i / 20));
            s.conn
                .prepare_cached("INSERT INTO events (seq, task, worker, kind, data, at) VALUES (?1, ?2, 'w', 'said', '{}', '2027-01-01T00:00:00Z')")
                .and_then(|mut st| st.execute(params![seq, task]))
                .expect("event");
            index(&s.conn, seq, Some(&task), "w", "said", &json!({ "text": text })).expect("index");
        }
        s.conn.execute_batch("COMMIT").expect("commit");
        let time = |text: &str| {
            let start = std::time::Instant::now();
            let n: usize = s
                .conn
                .prepare("SELECT rowid, snippet(search, 0, '', '', '', 16) FROM search WHERE search MATCH ?1 ORDER BY rank LIMIT 50")
                .and_then(|mut st| st.query_map([query(text).expect("query")], |_| Ok(()))?.collect::<rusqlite::Result<Vec<()>>>())
                .expect("search")
                .len();
            (n, start.elapsed())
        };
        let (n, rare) = time("voucher");
        assert_eq!(n, 50);
        assert!(rare.as_millis() < 100, "{rare:?}");
        // The whole search, with a word that is in every event. SQLite in a debug build is not
        // optimized, so the limit is the spec's only in a release build.
        for text in ["the shop", "te"] {
            let start = std::time::Instant::now();
            let _ = s.search(text, 50).expect("search");
            let took = start.elapsed();
            eprintln!("{text:?} over 100,000 events: {took:?}");
            assert!(took.as_millis() < if cfg!(debug_assertions) { 2000 } else { 100 }, "{text:?}: {took:?}");
        }
    }
}
