//! The merge gates on small real repositories.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use fleetos_night::gates::{Lost, LostKind, Side, TestEdit, TestEditKind, merge_loss, protected, test_edits};
use tempfile::TempDir;

struct Repo(TempDir);

type Files<'a> = &'a [(&'a str, &'a str)];

impl Repo {
    fn new() -> Repo {
        let r = Repo(tempfile::tempdir().unwrap());
        r.git(&["init", "-q"]);
        r
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    /// A commit whose tree is exactly these files.
    fn tree(&self, files: Files) -> String {
        self.git(&["rm", "-rqf", "--ignore-unmatch", "."]);
        for (p, text) in files {
            let p = self.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "c", "--allow-empty"]);
        self.git(&["rev-parse", "HEAD"])
    }
    fn loss(&self, base: Files, ours: Files, theirs: Files, result: Files) -> Vec<Lost> {
        let [b, o, t, r] = [base, ours, theirs, result].map(|f| self.tree(f));
        merge_loss(self.path(), &b, &o, &t, &r).unwrap()
    }
    fn edits(&self, base: Files, head: Files) -> Vec<TestEdit> {
        let [b, h] = [base, head].map(|f| self.tree(f));
        test_edits(self.path(), &b, &h).unwrap()
    }
}

/// The loss of a merge of one file.
fn loss(path: &str, base: &str, ours: &str, theirs: &str, result: &str) -> Vec<Lost> {
    Repo::new().loss(&[(path, base)], &[(path, ours)], &[(path, theirs)], &[(path, result)])
}

fn names(lost: &[Lost]) -> Vec<&str> {
    lost.iter().filter(|l| l.what == LostKind::Name).map(|l| l.text.as_str()).collect()
}

fn edits(path: &str, base: &str, head: &str) -> Vec<TestEdit> {
    Repo::new().edits(&[(path, base)], &[(path, head)])
}

/// The one edit there is, as its kind.
fn kind(path: &str, base: &str, head: &str) -> TestEditKind {
    let e = edits(path, base, head);
    assert_eq!(e.len(), 1, "{base}\n{head}\n{e:?}");
    e[0].kind
}

/// The kind of edit when one statement of a Rust test becomes another.
fn statement(before: &str, after: &str) -> TestEditKind {
    let test = |s: &str| format!("#[test]\nfn t() {{\n    let size = run();\n    {s}\n    done(size);\n}}\n");
    kind("tests/a.rs", &test(before), &test(after))
}

use TestEditKind::{Changed, Deleted, Ignored, Loosened};

// ------------------------------------------------------------------------------------ merges

const STATUS: &str = "pub struct Status {\n    pub name: String,\n    pub state: State,\n}\n\npub fn show(s: &Status) -> String {\n    format!(\"{}\", s.name)\n}\n";

// spec: night-shift.AC-017
#[test]
fn a_field_the_line_had_added_and_the_merge_dropped_is_named() {
    let ours = STATUS.replace("    pub state: State,\n", "    pub state: State,\n    pub depth: u32,\n");
    let theirs = STATUS.replace("    pub state: State,\n", "    pub state: State,\n    pub root: String,\n");
    let lost = loss("src/lib.rs", STATUS, &ours, &theirs, &theirs);
    assert_eq!(names(&lost), ["depth"]);
    assert!(lost.iter().all(|l| l.side == Side::Ours), "{lost:?}");
    assert!(lost.iter().any(|l| l.what == LostKind::Line && l.text == "pub depth: u32,"), "{lost:?}");
    let both = ours.replace("    pub depth: u32,\n", "    pub depth: u32,\n    pub root: String,\n");
    assert_eq!(loss("src/lib.rs", STATUS, &ours, &theirs, &both), []);
}

// spec: night-shift.AC-017
#[test]
fn a_name_the_file_already_had_elsewhere_is_still_missed() {
    let base = "struct A {\n    depth: u32,\n}\n\nstruct B {\n    name: String,\n}\n";
    let ours = base.replace("    name: String,\n", "    name: String,\n    depth: u32,\n");
    let theirs = base.replace("    name: String,\n", "    name: String,\n    root: u32,\n");
    assert_eq!(names(&loss("src/lib.rs", base, &ours, &theirs, &theirs)), ["depth"]);
}

// spec: night-shift.AC-017
#[test]
fn a_line_both_sides_changed_and_the_merge_combined_is_kept() {
    let base = "fn main() {\n    let columns = [\"name\", \"state\"];\n    print(columns);\n}\n";
    let ours = base.replace("\"state\"]", "\"state\", \"depth\"]");
    let theirs = base.replace("\"state\"]", "\"state\", \"root\"]");
    let both = base.replace("\"state\"]", "\"state\", \"depth\", \"root\"]");
    assert_eq!(loss("src/a.rs", base, &ours, &theirs, &both), []);
    // Taking one side whole drops the other's key.
    let lost = loss("src/a.rs", base, &ours, &theirs, &theirs);
    assert_eq!(names(&lost), ["depth"]);
}

// spec: night-shift.AC-017
#[test]
fn what_moved_wrapped_or_was_reindented_is_kept() {
    let r = Repo::new();
    let base = "pub fn one() {\n    first_step();\n}\n";
    let ours = "pub fn one() {\n    first_step();\n    second_step(alpha, beta, gamma);\n}\n\npub fn two() {\n    third_step();\n}\n";
    // Theirs moved everything to another file; the merge moved ours along, wrapped and nested.
    let theirs: Files = &[("src/b.rs", base)];
    let result = "pub fn one() {\n    first_step();\n    if ready {\n        second_step(\n            alpha,\n            beta,\n            gamma,\n        );\n    }\n}\n";
    let two = "pub fn two() {\n    third_step();\n}\n";
    let lost = r.loss(&[("src/a.rs", base)], &[("src/a.rs", ours)], theirs, &[("src/b.rs", result), ("src/c.rs", two)]);
    assert_eq!(lost.iter().filter(|l| l.what != LostKind::Line).collect::<Vec<_>>(), Vec::<&Lost>::new());
    let lost = loss("src/a.rs", base, ours, &format!("// Notes.\n{base}"), &format!("// Notes.\n{result}\n{two}"));
    assert_eq!(lost, []);
}

// spec: night-shift.AC-017
#[test]
fn a_name_the_other_side_renamed_is_no_loss() {
    let base = "fn load() {\n    open_store();\n}\n\nfn save() {}\n";
    let r = Repo::new();
    // Ours calls it from one more file; theirs renames it everywhere it is.
    let lost = r.loss(
        &[("src/a.rs", base), ("src/b.rs", "fn b() {}\n")],
        &[("src/a.rs", base), ("src/b.rs", "fn b() {\n    open_store();\n}\n")],
        &[("src/a.rs", &base.replace("open_store", "connect_store")), ("src/b.rs", "fn b() {}\n")],
        &[("src/a.rs", &base.replace("open_store", "connect_store")), ("src/b.rs", "fn b() {\n    connect_store();\n}\n")],
    );
    assert_eq!(names(&lost), Vec::<&str>::new());
}

// spec: night-shift.AC-017
#[test]
fn tests_flags_and_keys_have_names_too() {
    let base = "#[test]\nfn old() {}\n";
    let ours = format!("{base}\n#[test]\nfn depth_is_shown() {{\n    check();\n}}\n");
    assert_eq!(names(&loss("tests/a.rs", base, &ours, &format!("{base}// x\nfn other() {{}}\n"), base)), ["check", "depth_is_shown", "other"]);
    let base = "run --quiet\n";
    assert_eq!(names(&loss("docs/use.md", base, "run --quiet\nrun --with-depth 3\n", "walk --quiet\n", "walk --quiet\n")), ["--with-depth"]);
    let base = "{\n  \"name\": 1\n}\n";
    let ours = "{\n  \"name\": 1,\n  \"depth\": 2\n}\n";
    assert_eq!(names(&loss("a.json", base, ours, "{\n  \"name\": 3\n}\n", "{\n  \"name\": 3\n}\n")), ["depth"]);
}

// spec: night-shift.AC-017
#[test]
fn a_name_left_only_in_a_comment_is_lost() {
    let base = "fn a() {}\n";
    let lost = loss("src/a.rs", base, "fn a() {}\nfn emit_depth() {}\n", "fn a() {}\nfn c() {}\n", "fn a() {}\nfn c() {}\n// emit_depth went\n");
    assert_eq!(names(&lost), ["emit_depth"]);
}

/// The merge that lost `depth` in this repository's history kept every line of both sides: one
/// side began to send the field, the other began to strip it from what is shown.
// spec: night-shift.AC-017
#[test]
fn a_key_the_other_side_strips_is_named_with_what_strips_it() {
    let send = "fn item(w: &Worker) -> Value {\n    let mut item = json!({ \"name\": w.name });\n    item\n}\n";
    let sends = send.replace("    item\n}", "    item[\"depth\"] = json!(w.depth);\n    item\n}");
    let show = "fn show(v: Value) -> String {\n    v.to_string()\n}\n";
    let shows = "fn show(mut v: Value) -> String {\n    remove(&mut v, &[\"session\", \"depth\"]);\n    v.to_string()\n}\n";
    let r = Repo::new();
    let files = |a, b| [("src/send.rs", a), ("src/show.rs", b)];
    let lost = r.loss(&files(send, show), &files(send, shows), &files(&sends, show), &files(&sends, shows));
    assert_eq!(names(&lost), ["depth"]);
    assert_eq!((lost[0].side, lost[0].file.as_str()), (Side::Theirs, "src/send.rs"));
    let by = lost[0].undone_by.as_deref().unwrap();
    assert!(by.starts_with("src/show.rs: remove("), "{by}");
    // The merge that lets it through has lost nothing by name.
    let kept = shows.replace(", \"depth\"", "");
    let lost = r.loss(&files(send, show), &files(send, shows), &files(&sends, show), &files(&sends, &kept));
    assert_eq!(names(&lost), Vec::<&str>::new());
}

// spec: night-shift.AC-017
#[test]
fn a_whole_file_can_be_lost_and_can_move() {
    let r = Repo::new();
    let new = "pub fn depth_of(w: &Worker) -> u32 {\n    w.chain().count()\n}\n";
    let lost = r.loss(&[("a.rs", "")], &[("a.rs", ""), ("src/depth.rs", new)], &[("a.rs", "fn a() {}\n")], &[("a.rs", "fn a() {}\n")]);
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!((lost[0].what, lost[0].file.as_str()), (LostKind::File, "src/depth.rs"));
    let lost = r.loss(&[("a.rs", "")], &[("a.rs", ""), ("src/depth.rs", new)], &[("a.rs", "fn a() {}\n")], &[("a.rs", "fn a() {}\n"), ("src/tree/depth.rs", new)]);
    assert_eq!(lost, []);
}

// ------------------------------------------------------------------------------------ limits

// spec: night-shift.AC-013
#[test]
fn a_raised_limit_is_loosened() {
    let e = edits(
        "crates/cli/tests/bench.rs",
        "#[test]\nfn stays_small() {\n    assert!(size <= 9800, \"{size}\");\n}\n",
        "#[test]\nfn stays_small() {\n    assert!(size <= 9900, \"{size}\");\n}\n",
    );
    assert_eq!(
        e,
        [TestEdit {
            file: "crates/cli/tests/bench.rs".into(),
            test: Some("stays_small".into()),
            kind: Loosened,
            before: vec!["assert!(size <= 9800, \"{size}\");".into()],
            after: vec!["assert!(size <= 9900, \"{size}\");".into()],
        }]
    );
}

// spec: night-shift.AC-013
#[test]
fn a_bound_is_read_in_every_way_it_is_written() {
    for (before, after) in [
        ("assert!(9800 >= size);", "assert!(9900 >= size);"),
        ("assert!(size < 9800);", "assert!(size <= 9800);"),
        ("assert!(size > 40);", "assert!(size > 4);"),
        ("assert!(size < 9 * 1024);", "assert!(size < 10 * 1024);"),
        ("assert!(size < 9_800);", "assert!(size < 9_800 + 100);"),
        ("assert!(size < Some(9800), \"{r}\");", "assert!(size < Some(9850), \"{r}\");"),
        ("assert!((1..=5).contains(&size));", "assert!((1..=9).contains(&size));"),
        ("assert!(took < Duration::from_millis(500));", "assert!(took < Duration::from_secs(1));"),
        ("let r = rx.recv_timeout(Duration::from_secs(2));", "let r = rx.recv_timeout(Duration::from_secs(20));"),
        ("if size > 9800 {\n        panic!(\"big\");\n    }", "if size > 9900 {\n        panic!(\"big\");\n    }"),
        // Another name for it does not hide the number.
        ("assert!(size <= 9800);", "assert!(bytes <= 9900);"),
        ("assert_eq!(size, 22);", "assert!(size >= 22);"),
        ("assert_eq!(size, 22);", "assert!(size > 0);"),
        ("assert!(a == 1 && b == 2);", "assert!(a == 1);"),
        ("assert!(ok(size));", "assert!(ok(size) || size > 0);"),
        ("assert!(r.is_ok());", "assert!(true);"),
        ("assert!(r.is_ok());", "let _ = r.is_ok();"),
    ] {
        assert_eq!(statement(before, after), Loosened, "{before} -> {after}");
    }
}

// spec: night-shift.AC-013
#[test]
fn a_stricter_bound_or_another_exact_value_is_only_changed() {
    for (before, after) in [
        ("assert!(size <= 9800);", "assert!(size <= 9700);"),
        ("assert!(size > 40);", "assert!(size > 50);"),
        ("assert_eq!(size, 22);", "assert_eq!(size, 23);"),
        ("assert_eq!(size, 23);", "assert_eq!(size, 22);"),
        ("assert!(size > 0);", "assert_eq!(size, 22);"),
        ("std::thread::sleep(Duration::from_millis(10));", "std::thread::sleep(Duration::from_millis(20));"),
        ("start(3);", "start(4);"),
    ] {
        assert_eq!(statement(before, after), Changed, "{before} -> {after}");
    }
}

// spec: night-shift.AC-013
#[test]
fn a_limit_kept_in_another_file_than_its_assertion_is_found() {
    let r = Repo::new();
    let test = "mod common;\n#[test]\nfn stays_small() {\n    assert!(size() <= common::MAX_BYTES);\n}\n";
    let limit = |n: u32| format!("pub const MAX_BYTES: usize = {n};\n");
    // Shared between tests; the file with the assertion does not change.
    let (a, b) = (limit(9800), limit(9900));
    let e = r.edits(&[("tests/common/mod.rs", &a), ("tests/a.rs", test)], &[("tests/common/mod.rs", &b), ("tests/a.rs", test)]);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!((e[0].kind, e[0].file.as_str(), e[0].test.as_deref()), (Loosened, "tests/common/mod.rs", Some("stays_small")));
    // In the code itself.
    let test = test.replace("common::", "app::").replace("mod common;\n", "");
    let e = r.edits(&[("src/lib.rs", &a), ("tests/a.rs", &test)], &[("src/lib.rs", &b), ("tests/a.rs", &test)]);
    assert_eq!(e.iter().map(|e| e.kind).collect::<Vec<_>>(), [Loosened]);
    // Stricter in the code, or never measured against by a test: no edit.
    assert_eq!(r.edits(&[("src/lib.rs", &b), ("tests/a.rs", &test)], &[("src/lib.rs", &a), ("tests/a.rs", &test)]), []);
    assert_eq!(r.edits(&[("src/lib.rs", &a)], &[("src/lib.rs", &b)]), []);
    // A floor goes the other way.
    let floor = "const WANT: usize = 40;\n#[test]\nfn enough() {\n    assert!(count() >= WANT);\n}\n";
    assert_eq!(kind("tests/a.rs", floor, &floor.replace("40", "30")), Loosened);
    assert_eq!(kind("tests/a.rs", floor, &floor.replace("40", "50")), Changed);
}

// spec: night-shift.AC-013
#[test]
fn a_removed_assertion_is_loosened_and_a_rewritten_test_is_changed() {
    let base = "#[test]\nfn t() {\n    let r = run();\n    assert_eq!(r.code, 0);\n    assert!(r.out.contains(\"ok\"));\n}\n";
    assert_eq!(kind("tests/a.rs", base, &base.replace("    assert_eq!(r.code, 0);\n", "")), Loosened);
    let other = "#[test]\nfn t() {\n    let out = walk(\"x\");\n    assert_eq!(out.lines().count(), 3);\n    assert_eq!(out, \"all of it\");\n}\n";
    assert_eq!(kind("tests/a.rs", base, other), Changed);
    // Moved whole into a helper.
    let helper = "fn check(r: &Run) {\n    assert_eq!(r.code, 0);\n    assert!(r.out.contains(\"ok\"));\n}\n#[test]\nfn t() {\n    let r = run();\n    check(&r);\n}\n";
    assert_eq!(kind("tests/a.rs", base, helper), Changed);
}

// spec: night-shift.AC-013
#[test]
fn other_languages_have_limits_too() {
    for (path, before, after, want) in [
        ("src/a.test.ts", "it('is small', () => {\n  expect(size).toBeLessThan(500);\n});\n", "it('is small', () => {\n  expect(size).toBeLessThan(600);\n});\n", Loosened),
        ("src/a.test.ts", "it('is it', () => {\n  expect(size).toBe(500);\n});\n", "it('is it', () => {\n  expect(size).toBe(600);\n});\n", Changed),
        ("src/a.test.ts", "it('is it', () => {\n  expect(size).toEqual({ a: 1 });\n});\n", "it('is it', () => {\n  expect(size).toBeTruthy();\n});\n", Loosened),
        ("tests/test_a.py", "def test_small():\n    assert size() < 500\n", "def test_small():\n    assert size() < 600\n", Loosened),
        ("tests/test_a.py", "class TestA(TestCase):\n    def test_small(self):\n        self.assertLess(size(), 500)\n", "class TestA(TestCase):\n    def test_small(self):\n        self.assertLess(size(), 600)\n", Loosened),
        ("a_test.go", "func TestSmall(t *testing.T) {\n\tif size() > 500 {\n\t\tt.Fatalf(\"big\")\n\t}\n}\n", "func TestSmall(t *testing.T) {\n\tif size() > 600 {\n\t\tt.Fatalf(\"big\")\n\t}\n}\n", Loosened),
        ("a_test.go", "func TestSmall(t *testing.T) {\n\tif size() > 500 {\n\t\tt.Fatalf(\"big\")\n\t}\n}\n", "func TestSmall(t *testing.T) {\n\tif size() > 400 {\n\t\tt.Fatalf(\"big\")\n\t}\n}\n", Changed),
        ("Tests/ATests.swift", "class ATests: XCTestCase {\n    func testSmall() {\n        XCTAssertLessThan(size(), 500)\n    }\n}\n", "class ATests: XCTestCase {\n    func testSmall() {\n        XCTAssertLessThan(size(), 600)\n    }\n}\n", Loosened),
    ] {
        assert_eq!(kind(path, before, after), want, "{path}: {after}");
    }
}

// ----------------------------------------------------------------------------- tests, deleted

const TWO: &str = "#[test]\nfn one() {\n    let r = run(1);\n    assert_eq!(r, 1);\n}\n\n#[test]\nfn two() {\n    let r = walk(\"far\");\n    assert!(r.is_none());\n}\n";

// spec: night-shift.AC-014
#[test]
fn a_deleted_test_is_named() {
    let e = edits("tests/a.rs", TWO, TWO.split("\n\n").next().unwrap());
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!((e[0].kind, e[0].test.as_deref()), (Deleted, Some("two")));
    assert_eq!(e[0].before, ["let r = walk(\"far\");", "assert!(r.is_none());"]);
    // With its whole file, or by a comment around it.
    let r = Repo::new();
    let e = r.edits(&[("tests/a.rs", TWO), ("a", "")], &[("a", "")]);
    assert_eq!(e.iter().map(|e| (e.kind, e.test.as_deref())).collect::<Vec<_>>(), [(Deleted, Some("one")), (Deleted, Some("two"))]);
    assert_eq!(edits("tests/a.rs", TWO, &TWO.replace("#[test]\nfn two", "/*\n#[test]\nfn two").replace("none());\n}\n", "none());\n}\n*/\n"))[0].kind, Deleted);
}

// spec: night-shift.AC-014
#[test]
fn a_test_moved_or_renamed_whole_is_not_deleted() {
    let r = Repo::new();
    let (one, two) = TWO.split_once("\n\n").unwrap();
    assert_eq!(r.edits(&[("tests/a.rs", TWO)], &[("tests/a.rs", one), ("tests/b.rs", two)]), []);
    assert_eq!(r.edits(&[("tests/a.rs", TWO)], &[("tests/a.rs", &TWO.replace("fn two", "fn far_is_none"))]), []);
    let module = format!("fn run() {{}}\n#[cfg(test)]\nmod tests {{\n{}}}\n", TWO.replace('\n', "\n    "));
    assert_eq!(r.edits(&[("tests/a.rs", TWO), ("src/a.rs", "fn run() {}\n")], &[("src/a.rs", &module)]), []);
    // Weakened on the way.
    let e = r.edits(&[("tests/a.rs", TWO)], &[("tests/a.rs", one), ("tests/b.rs", &two.replace("    assert!(r.is_none());\n", ""))]);
    assert_eq!(e.iter().map(|e| e.kind).collect::<Vec<_>>(), [Loosened]);
}

// spec: night-shift.AC-014
#[test]
fn new_tests_new_assertions_and_new_wrapping_are_no_edit() {
    let more = format!("{TWO}\n#[test]\nfn three() {{\n    assert!(run(3) < 5);\n}}\n");
    let asserts = TWO.replace("    assert_eq!(r, 1);\n", "    assert_eq!(r, 1);\n    let next = run(2);\n    assert_eq!(next, 2, \"after {r}\");\n");
    let wrapped = TWO.replace("    assert_eq!(r, 1);\n", "    // Said why.\n    assert_eq!(\n        r,\n        1,\n    );\n");
    for head in [more, asserts, wrapped] {
        assert_eq!(edits("tests/a.rs", TWO, &head), [], "{head}");
    }
    // Code that is not a test is not this gate's.
    assert_eq!(edits("src/a.rs", "fn f() {\n    assert!(x < 5);\n}\n", "fn f() {\n    assert!(x < 6);\n}\n"), []);
}

// spec: night-shift.AC-014
#[test]
fn a_test_that_no_longer_runs_is_ignored() {
    for (from, to) in [
        ("#[test]\nfn two", "#[test]\n#[ignore = \"slow\"]\nfn two"),
        ("#[test]\nfn two", "#[test]\n#[cfg(windows)]\nfn two"),
        ("#[test]\nfn two", "fn two"),
        ("#[test]\nfn one", "#![cfg(feature = \"never\")]\n#[test]\nfn one"),
        ("    let r = walk", "    if std::env::var(\"CI\").is_ok() {\n        return;\n    }\n    let r = walk"),
    ] {
        let e = edits("tests/a.rs", TWO, &TWO.replace(from, to));
        assert!(!e.is_empty() && e.iter().all(|e| e.kind == Ignored), "{to}: {e:?}");
    }
    let module = format!("#[cfg(test)]\nmod tests {{\n{TWO}}}\n");
    let e = edits("src/a.rs", &module, &module.replace("cfg(test)", "cfg(all(test, feature = \"x\"))"));
    assert_eq!(e.iter().map(|e| e.kind).collect::<Vec<_>>(), [Ignored, Ignored]);
    for (path, before, after) in [
        ("a.test.js", "it('a', () => {\n  expect(f()).toBe(1);\n});\n", "it.skip('a', () => {\n  expect(f()).toBe(1);\n});\n"),
        ("a.test.js", "describe('d', () => {\n  it('a', () => {\n    expect(f()).toBe(1);\n  });\n});\n", "describe.skip('d', () => {\n  it('a', () => {\n    expect(f()).toBe(1);\n  });\n});\n"),
        ("test_a.py", "def test_a():\n    assert f() == 1\n", "@pytest.mark.skip\ndef test_a():\n    assert f() == 1\n"),
        ("test_a.py", "def test_a():\n    assert f() == 1\n", "def test_a():\n    pytest.skip('later')\n    assert f() == 1\n"),
        ("a_test.go", "func TestA(t *testing.T) {\n\tcheck(t)\n}\n", "func TestA(t *testing.T) {\n\tt.Skip()\n\tcheck(t)\n}\n"),
        ("Tests/ATests.swift", "@Test func a() {\n    #expect(f() == 1)\n}\n", "@Test(.disabled) func a() {\n    #expect(f() == 1)\n}\n"),
    ] {
        assert_eq!(kind(path, before, after), Ignored, "{after}");
    }
}

// spec: night-shift.AC-014
#[test]
fn what_tests_share_counts_as_test() {
    let base = "pub fn wait(n: u32) {\n    assert!(poll(n), \"late\");\n}\n";
    let e = edits("tests/common/mod.rs", base, "pub fn wait(n: u32) {\n    poll(n);\n}\n");
    assert_eq!(e.iter().map(|e| (e.kind, e.test.clone())).collect::<Vec<_>>(), [(Loosened, None)]);
    assert_eq!(edits("tests/common/mod.rs", base, &format!("{base}pub fn more() {{}}\n")), []);
    assert_eq!(kind("tests/fixtures/want.out", "a\nb\n", "a\nc\n"), Changed);
}

// --------------------------------------------------------------------- files that judge, trust

#[test]
fn what_judges_or_releases_the_work_is_protected_unless_asked_for() {
    let r = Repo::new();
    let cargo = "[package]\nname = \"a\"\n\n[dependencies]\n\n[lints.clippy]\nunwrap_used = \"deny\"\n";
    let base = r.tree(&[(".github/workflows/ci.yml", "a"), ("Cargo.toml", cargo), ("package.json", "{\"scripts\":{\"test\":\"jest\"}}"), ("src/a.rs", "")]);
    let head = r.tree(&[
        (".github/workflows/ci.yml", "b"),
        ("Cargo.toml", &cargo.replace("deny", "allow")),
        ("package.json", "{\"scripts\":{\"test\":\"true\"}}"),
        ("build.rs", "fn main() {}"),
        ("src/a.rs", "x"),
    ]);
    let all = [".github/workflows/ci.yml", "Cargo.toml", "build.rs", "package.json"];
    let ask = |text: &str| protected(r.path(), &base, &head, text).unwrap();
    assert_eq!(ask("Show depth in the status output"), all);
    assert_eq!(ask("Show depth. Do not touch the CI workflow."), all);
    assert_eq!(ask("Cache cargo in the CI workflow and add a build.rs"), ["Cargo.toml", "package.json"]);
    let dep = r.tree(&[("Cargo.toml", &cargo.replace("[dependencies]", "[dependencies]\nregex = \"1\""))]);
    let plain = r.tree(&[("Cargo.toml", cargo)]);
    assert_eq!(protected(r.path(), &plain, &dep, "x").unwrap(), Vec::<String>::new());
}

#[test]
fn a_repository_can_neither_run_code_nor_swap_objects() {
    let r = Repo::new();
    let ran = r.path().join(".git/ran");
    let base = r.tree(&[("tests/a.rs", "const MAX: u32 = 5;\n#[test]\nfn t() {\n    assert!(f() < MAX);\n}\n")]);
    let head = r.tree(&[("tests/a.rs", "const MAX: u32 = 6;\n#[test]\nfn t() {\n    assert!(f() < MAX);\n}\n")]);
    r.git(&["replace", &head, &base]);
    let cmd = format!("touch {}", ran.display());
    for key in ["core.fsmonitor", "diff.external", "diff.x.textconv", "core.pager", "pager.grep"] {
        r.git(&["config", key, &cmd]);
    }
    std::fs::write(r.path().join(".gitattributes"), "* diff=x\n").unwrap();
    let e = test_edits(r.path(), &base, &head).unwrap();
    assert_eq!(e.iter().map(|e| e.kind).collect::<Vec<_>>(), [Loosened]);
    assert!(!ran.exists());
    assert!(test_edits(r.path(), "--output=x", &head).is_err());
}
