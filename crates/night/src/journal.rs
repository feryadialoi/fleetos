//! The journal: one JSON line per event, appended and synced, never rewritten. A night's state
//! is the fold of it, so a crash loses nothing that was said to have happened.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Entry, Event, Result, State};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug)]
pub struct Journal {
    file: File,
}

impl Journal {
    /// Open the journal and read what it says. A last line cut short by a crash was never
    /// acted on: it is dropped.
    pub fn open(path: &Path) -> Result<(Journal, State)> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new().create(true).read(true).append(true).open(path)?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let whole = text.rfind('\n').map_or(0, |n| n + 1);
        if whole < text.len() {
            file.set_len(whole as u64)?;
            file.seek(SeekFrom::End(0))?;
        }
        Ok((Journal { file }, State::fold(&parse(&text[..whole])?)))
    }

    pub fn append(&mut self, event: Event) -> Result<Entry> {
        let entry = Entry { at: now_ms(), event };
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        Ok(entry)
    }
}

fn parse(text: &str) -> Result<Vec<Entry>> {
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| Ok(serde_json::from_str(l)?)).collect()
}

/// The entries of a journal another process may be writing.
pub fn read(path: &Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(path)?;
    parse(&text[..text.rfind('\n').map_or(0, |n| n + 1)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_cut_short_by_a_crash_is_dropped_and_the_journal_goes_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("v/journal.jsonl");
        let (mut j, _) = Journal::open(&path).expect("open");
        j.append(Event::Note { text: "one".into() }).expect("append");
        drop(j);
        OpenOptions::new().append(true).open(&path).expect("open").write_all(b"{\"at\":1,\"ev\":\"no").expect("write");
        let (mut j, s) = Journal::open(&path).expect("open again");
        assert_eq!(s.notes, ["one"]);
        j.append(Event::Note { text: "two".into() }).expect("append");
        assert_eq!(State::fold(&read(&path).expect("read")).notes, ["one", "two"]);
    }
}
