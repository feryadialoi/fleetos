//! Runs the merge gates over every merge commit of a repository: practice on real history.
//!
//! `cargo run --release -p fleetos-night --example replay_merges -- [repo] [out.json] [revs]`
//! where `revs` is what `git log` is asked for, `HEAD` if not given.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use fleetos_night::gates::{Lost, LostKind, TestEdit, TestEditKind, merge_loss, test_edits};
use serde_json::json;

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

struct Row {
    merge: String,
    subject: String,
    /// The first parent had not moved, so nothing could be lost.
    linear: bool,
    lost: Vec<Lost>,
    edits: Vec<TestEdit>,
}

fn look(repo: &Path, line: &str) -> Result<Row, String> {
    let mut f = line.splitn(4, ' ');
    let (Some(merge), Some(p1), Some(p2), Some(subject)) = (f.next(), f.next(), f.next(), f.next()) else {
        return Err(format!("not a merge of two: {line}"));
    };
    let base = git(repo, &["merge-base", p1, p2])?;
    let say = |e: fleetos_night::NightError| format!("{merge}: {e}");
    Ok(Row {
        merge: merge[..7].to_string(),
        subject: subject.to_string(),
        linear: base == p1,
        lost: merge_loss(repo, &base, p1, p2, merge).map_err(say)?,
        edits: test_edits(repo, p1, merge).map_err(say)?,
    })
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let repo = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let out = args.next();
    let revs = args.next().unwrap_or_else(|| "HEAD".into());
    let started = Instant::now();
    let mut ask = vec!["log", "--min-parents=2", "--max-parents=2", "--format=%H %P %s"];
    ask.extend(revs.split_whitespace());
    let log = git(&repo, &ask)?;
    let merges: Vec<&str> = log.lines().collect();
    let next = AtomicUsize::new(0);
    let rows: Mutex<Vec<(usize, Result<Row, String>)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(line) = merges.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let at = merges.iter().position(|m| m == line).unwrap_or(0);
                    let row = look(&repo, line);
                    if let Ok(mut r) = rows.lock() {
                        r.push((at, row));
                    }
                }
            });
        }
    });
    let mut rows = rows.into_inner().map_err(|e| e.to_string())?;
    rows.sort_by_key(|r| r.0);
    let rows: Vec<Row> = rows.into_iter().map(|r| r.1).collect::<Result<_, _>>()?;

    println!("{:8} {:>5} {:>5} {:>5} | {:>7} {:>8} {:>7} {:>7}  subject", "merge", "files", "names", "lines", "deleted", "loosened", "ignored", "changed");
    let mut sums = [0usize; 7];
    for r in &rows {
        let lost = |k| r.lost.iter().filter(|l| l.what == k).count();
        let edit = |k| r.edits.iter().filter(|e| e.kind == k).count();
        let n = [
            lost(LostKind::File),
            lost(LostKind::Name),
            lost(LostKind::Line),
            edit(TestEditKind::Deleted),
            edit(TestEditKind::Loosened),
            edit(TestEditKind::Ignored),
            edit(TestEditKind::Changed),
        ];
        sums.iter_mut().zip(n).for_each(|(s, n)| *s += n);
        let mark = if r.linear { "=" } else { " " };
        println!("{:7}{mark} {:5} {:5} {:5} | {:7} {:8} {:7} {:7}  {}", r.merge, n[0], n[1], n[2], n[3], n[4], n[5], n[6], r.subject);
        for l in r.lost.iter().filter(|l| l.what != LostKind::Line) {
            let by = l.undone_by.as_ref().map(|b| format!("  undone by {b}")).unwrap_or_default();
            println!("          lost {:?} {:?} {} in {}{by}", l.side, l.what, l.text, l.file);
        }
    }
    let n = sums;
    println!("{:8} {:5} {:5} {:5} | {:7} {:8} {:7} {:7}", "total", n[0], n[1], n[2], n[3], n[4], n[5], n[6]);
    let real = rows.iter().filter(|r| !r.linear).count();
    println!("{} merges, {real} of them (without `=`) of two sides that both moved, in {:.1} s", rows.len(), started.elapsed().as_secs_f64());
    if let Some(out) = out {
        let rows: Vec<_> = rows
            .iter()
            .map(|r| json!({ "merge": r.merge, "subject": r.subject, "linear": r.linear, "lost": r.lost, "test_edits": r.edits }))
            .collect();
        std::fs::write(&out, serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    }
    Ok(())
}
