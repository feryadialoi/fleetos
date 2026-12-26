//! The journal: one JSON line per event, appended and synced, never rewritten. A night's state
//! is the fold of it, so a crash loses nothing that was said to have happened.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Entry, Event, Result, State, other};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug)]
pub struct Journal {
    file: File,
    /// An append failed: what the file ends with is not known, so nothing more is written.
    broken: bool,
}

impl Journal {
    /// Open the journal and read what it says. A last line cut short by a crash was never
    /// acted on: it is dropped.
    pub fn open(path: &Path) -> Result<(Journal, State)> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new().create(true).read(true).append(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let whole = whole(&bytes);
        if whole.len() < bytes.len() {
            file.set_len(whole.len() as u64)?;
            file.seek(SeekFrom::End(0))?;
        }
        Ok((Journal { file, broken: false }, State::fold(&parse(whole)?)))
    }

    /// Say that `event` happened. When this fails nothing was said, and the journal takes no
    /// more until it is opened again: an entry after half a line would make both unreadable.
    pub fn append(&mut self, event: Event) -> Result<Entry> {
        if self.broken {
            return Err(other("the journal could not be written before"));
        }
        let entry = Entry { at: now_ms(), event };
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        let end = self.file.metadata()?.len();
        if let Err(e) = self.file.write_all(&line).and_then(|()| self.file.sync_data()) {
            self.broken = true;
            let _ = self.file.set_len(end);
            return Err(e.into());
        }
        Ok(entry)
    }
}

/// The whole lines: a crash may cut the last one anywhere, also inside a character.
fn whole(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1)]
}

fn parse(lines: &[u8]) -> Result<Vec<Entry>> {
    lines.split(|b| *b == b'\n').filter(|l| !l.trim_ascii().is_empty()).map(|l| Ok(serde_json::from_slice(l)?)).collect()
}

/// The entries of a journal another process may be writing.
pub fn read(path: &Path) -> Result<Vec<Entry>> {
    parse(whole(&std::fs::read(path)?))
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

    #[test]
    fn a_line_cut_inside_a_character_is_dropped_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        Journal::open(&path).expect("open").0.append(Event::Note { text: "one".into() }).expect("append");
        let mut cut = "{\"at\":1,\"ev\":\"note\",\"text\":\"é".as_bytes().to_vec();
        cut.pop();
        OpenOptions::new().append(true).open(&path).expect("open").write_all(&cut).expect("write");
        assert_eq!(read(&path).expect("read").len(), 1);
        assert_eq!(Journal::open(&path).expect("open again").1.notes, ["one"]);
    }

    #[test]
    fn nothing_is_written_after_an_append_that_failed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let (mut j, _) = Journal::open(&path).expect("open");
        let good = std::mem::replace(&mut j.file, File::open(&path).expect("read only"));
        assert!(j.append(Event::Resumed).is_err());
        j.file = good;
        assert!(j.append(Event::Resumed).is_err(), "it went on after a failure");
        assert!(read(&path).expect("read").is_empty());
    }

    /// Entries as an earlier version wrote them.
    #[test]
    fn an_older_journal_still_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let run = r#"{"commit":"m1","green":true,"passed":1,"known":["t old"],"seconds":1}"#;
        let lines = [
            r#"{"at":1,"ev":"opened","plan":{"id":"n","repo":"/r","target":"main","base":"b","items":[{"id":1,"title":"a","text":"a"}],"settings":{}}}"#.to_owned(),
            r#"{"at":2,"ev":"baseline","run":{"commit":"b","green":false,"passed":1,"known":["t fixed","t old"],"seconds":1}}"#.to_owned(),
            r#"{"at":3,"ev":"checked","item":1,"commit":"c","probes":[],"notes":[],"accepted":[]}"#.to_owned(),
            format!(r#"{{"at":4,"ev":"landed","item":1,"commit":"c","merge":"m1","run":{run}}}"#),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").expect("write");
        let s = Journal::open(&path).expect("open").1;
        assert_eq!((s.tip.as_str(), s.items[&1].stage.clone()), ("m1", crate::Stage::Landed));
        assert_eq!(s.known.iter().collect::<Vec<_>>(), ["t old"]);
        assert_eq!(s.items[&1].repaired, ["t fixed"]);
    }
}
