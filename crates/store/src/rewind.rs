//! What going back in a conversation needs (specs/rewind.md): the files of each turn as a commit,
//! what was gone back and can be undone, and the words a new session gets with its first prompt.

use rusqlite::{Connection, OptionalExtension, Row, params};
use uuid::Uuid;

use crate::{Result, Store};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turns (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    worker    TEXT NOT NULL,
    task      TEXT NOT NULL,
    step      TEXT NOT NULL,
    root      TEXT NOT NULL,
    commit_id TEXT,
    skipped   TEXT NOT NULL,
    why       TEXT,
    words     TEXT,
    at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS turns_worker ON turns (worker, id);
CREATE INDEX IF NOT EXISTS turns_root ON turns (root, id);
CREATE TRIGGER IF NOT EXISTS turns_forgotten AFTER DELETE ON tasks
    BEGIN DELETE FROM turns WHERE task = old.id; END;
CREATE TABLE IF NOT EXISTS rewinds (
    id      TEXT PRIMARY KEY,
    worker  TEXT NOT NULL,
    seq     INTEGER NOT NULL,
    session TEXT,
    files   TEXT NOT NULL,
    cut     INTEGER,
    open    INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS briefs (
    worker TEXT PRIMARY KEY,
    text   TEXT NOT NULL
);
";

/// The files of a worker's folder at one moment of a task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Turn {
    pub id: i64,
    pub worker: String,
    pub task: String,
    /// `start` of a turn, `end` of one, or `steer`: when something was said into it.
    pub step: String,
    /// The top folder of the git repository.
    pub root: String,
    /// The commit that holds them; none when they were not kept, and `why`.
    pub commit: Option<String>,
    /// Paths that are not in the commit though they are there: too large, or no text for a name.
    pub skipped: Vec<String>,
    pub why: Option<String>,
    /// What was said, for `steer`.
    pub words: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub at: i64,
}

/// One going back: what the files were before it, for undoing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewind {
    pub id: Uuid,
    pub worker: String,
    /// The event of the message gone back to.
    pub seq: i64,
    /// The session the worker had.
    pub session: Option<String>,
    /// The files that were changed, as the daemon wrote them down.
    pub files: String,
    /// The first moment that was gone back past, when files were kept then.
    pub cut: Option<i64>,
}

fn turn(r: &Row<'_>) -> rusqlite::Result<Turn> {
    let skipped: String = r.get(6)?;
    Ok(Turn {
        id: r.get(0)?,
        worker: r.get(1)?,
        task: r.get(2)?,
        step: r.get(3)?,
        root: r.get(4)?,
        commit: r.get(5)?,
        skipped: serde_json::from_str(&skipped).unwrap_or_default(),
        why: r.get(7)?,
        words: r.get(8)?,
        at: r.get(9)?,
    })
}

const TURNS: &str = "SELECT id, worker, task, step, root, commit_id, skipped, why, words, at FROM turns";

pub(crate) fn prepare(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

impl Store {
    /// Keep one moment; `id` is chosen here.
    pub fn add_turn(&self, t: &Turn) -> Result<()> {
        self.conn.execute(
            "INSERT INTO turns (worker, task, step, root, commit_id, skipped, why, words, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![t.worker, t.task, t.step, t.root, t.commit, serde_json::json!(t.skipped).to_string(), t.why, t.words, t.at],
        )?;
        Ok(())
    }

    /// The moments of one worker, oldest first.
    pub fn turns(&self, worker: &str) -> Result<Vec<Turn>> {
        let mut stmt = self.conn.prepare(&format!("{TURNS} WHERE worker = ?1 ORDER BY id"))?;
        let rows = stmt.query_map(params![worker], turn)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The moments of other workers in the repository at `root`, oldest first.
    pub fn turns_beside(&self, root: &str, worker: &str) -> Result<Vec<Turn>> {
        let mut stmt = self.conn.prepare(&format!("{TURNS} WHERE root = ?1 AND worker != ?2 ORDER BY id"))?;
        let rows = stmt.query_map(params![root, worker], turn)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The going back of `worker` that can still be undone.
    pub fn open_rewind(&self, worker: &str) -> Result<Option<Rewind>> {
        self.find_rewind("worker = ?1", worker)
    }

    pub fn rewind_by_id(&self, id: Uuid) -> Result<Option<Rewind>> {
        self.find_rewind("id = ?1", &id.to_string())
    }

    fn find_rewind(&self, by: &str, value: &str) -> Result<Option<Rewind>> {
        let found = self
            .conn
            .query_row(
                &format!("SELECT id, worker, seq, session, files, cut FROM rewinds WHERE open = 1 AND {by}"),
                params![value],
                |r| {
                    let id: String = r.get(0)?;
                    Ok(Rewind {
                        id: id.parse().unwrap_or_default(),
                        worker: r.get(1)?,
                        seq: r.get(2)?,
                        session: r.get(3)?,
                        files: r.get(4)?,
                        cut: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(found)
    }

    /// Keep a going back, which can be undone, and the words its new session gets.
    pub fn add_rewind(&self, r: &Rewind, brief: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE rewinds SET open = 0 WHERE worker = ?1", params![r.worker])?;
        tx.execute(
            "INSERT INTO rewinds (id, worker, seq, session, files, cut) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![r.id.to_string(), r.worker, r.seq, r.session, r.files, r.cut],
        )?;
        set_brief(&tx, &r.worker, brief)?;
        tx.commit()?;
        Ok(())
    }

    /// It was undone: no words are due any more, unless `brief` has some.
    pub fn end_rewind(&self, r: &Rewind, brief: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE rewinds SET open = 0 WHERE worker = ?1", params![r.worker])?;
        set_brief(&tx, &r.worker, brief)?;
        tx.commit()?;
        Ok(())
    }

    /// A prompt goes to `worker`: what was gone back stays so, the moments after it are
    /// forgotten, and the words due with this prompt are given, once.
    pub fn take_brief(&self, worker: &str) -> Result<Option<String>> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM turns WHERE worker = ?1 AND id >= (SELECT cut FROM rewinds WHERE worker = ?1 AND open = 1)",
            params![worker],
        )?;
        tx.execute("UPDATE rewinds SET open = 0 WHERE worker = ?1", params![worker])?;
        let brief: Option<String> = tx
            .query_row("SELECT text FROM briefs WHERE worker = ?1", params![worker], |r| r.get(0))
            .optional()?;
        tx.execute("DELETE FROM briefs WHERE worker = ?1", params![worker])?;
        tx.commit()?;
        Ok(brief)
    }

    /// `worker` has no session: its next process starts a new one.
    pub fn worker_no_session(&self, worker: &str) -> Result<()> {
        self.conn.execute("UPDATE workers SET session = NULL WHERE name = ?1", params![worker])?;
        Ok(())
    }

    /// Forget everything of `worker`, and give the repositories it kept files in.
    pub fn forget_turns(&self, worker: &str) -> Result<Vec<String>> {
        let roots = self
            .conn
            .prepare("SELECT DISTINCT root FROM turns WHERE worker = ?1")?
            .query_map(params![worker], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for table in ["turns", "rewinds", "briefs"] {
            self.conn.execute(&format!("DELETE FROM {table} WHERE worker = ?1"), params![worker])?;
        }
        Ok(roots)
    }
}

fn set_brief(conn: &Connection, worker: &str, text: &str) -> Result<()> {
    if text.is_empty() {
        conn.execute("DELETE FROM briefs WHERE worker = ?1", params![worker])?;
    } else {
        conn.execute("INSERT OR REPLACE INTO briefs (worker, text) VALUES (?1, ?2)", params![worker, text])?;
    }
    Ok(())
}
