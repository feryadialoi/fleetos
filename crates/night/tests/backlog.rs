//! Reading the owner's list (specs/night-shift.md R-001).
#![allow(clippy::unwrap_used)]

use fleetos_night::Item;
use fleetos_night::backlog::read;

fn titles(text: &str) -> Vec<String> {
    read(text).unwrap_or_else(|e| panic!("{e}\n---\n{text}")).into_iter().map(|i| i.title).collect()
}

fn afters(text: &str) -> Vec<Vec<u32>> {
    read(text).unwrap_or_else(|e| panic!("{e}\n---\n{text}")).into_iter().map(|i| i.after).collect()
}

fn refused(text: &str) -> String {
    match read(text) {
        Ok(items) => panic!("read as {items:#?}"),
        Err(e) => e.to_string(),
    }
}

/// Every line that has the word `keep-<n>` is in exactly one item.
fn whole(text: &str) -> Vec<Item> {
    let items = read(text).unwrap();
    let mark = regex::Regex::new(r"keep-\d+").unwrap();
    let mut seen = 0;
    for l in text.lines() {
        for m in mark.find_iter(l) {
            let n = items.iter().filter(|i| i.text.split(|c: char| !c.is_alphanumeric() && c != '-').any(|w| w == m.as_str())).count();
            assert_eq!(n, 1, "{} is in {n} items of\n{text}\n{items:#?}", m.as_str());
            seen += 1;
        }
    }
    assert!(seen > 0);
    items
}

// spec: night-shift.AC-001
#[test]
fn nested_notes_belong_to_their_entry() {
    let items = whole(
        "# Backlog\n\nSome words first.\n\n\
         - Fix the login keep-1\n  - it breaks on an empty password keep-2\n    1. deeper keep-3\n\n  \
         A paragraph keep-4\n\n  ```rust\n  - not an item keep-5\n\n  # nor a heading keep-6\n  ```\n\
         * Add export keep-7\n\t- tabbed note keep-8\n\nA loose line keep-9\n- Last keep-10\n",
    );
    assert_eq!(items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), [
        "Fix the login keep-1",
        "Add export keep-7",
        "Last keep-10"
    ]);
    assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(items[0].text.contains("```rust\n- not an item keep-5\n\n# nor a heading keep-6\n```"), "{}", items[0].text);
    assert!(items[0].text.contains("Some words first."), "what the list says of all goes with each");
}

// spec: night-shift.AC-002
#[test]
fn ticked_entries_are_left_out() {
    let t = "- [x] done one\n  - its note\n- [ ] open one\n  - [x] half of it\n- [X] done two\n- [ ] open two (after 1, 2)\n";
    let items = read(t).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].text, "open one\n- [x] half of it");
    assert_eq!(items[1].after, [1], "entry 1 is ticked, so it counts as done; entry 2 is item 1");
    assert_eq!(titles("## [x] Old\nbody\n## [ ] New\nbody\n"), ["New"]);
    assert_eq!(titles("## Done\n- a\n- b\n## Todo\n- c\n"), ["c"]);
}

#[test]
fn an_open_box_below_a_ticked_one_is_still_work() {
    let items = read("- [x] Parser\n  - [x] a\n  - [ ] errors have lines\n- [ ] Next, after #1\n- [ ] More, after #2\n").unwrap();
    assert_eq!(items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["errors have lines", "Next, after #1", "More, after #2"]);
    assert!(items[0].text.contains("under: Parser"));
    assert_eq!(items[2].after, [2]);
}

// spec: night-shift.AC-003
#[test]
fn after_refers_to_the_numbers_the_owner_sees() {
    assert_eq!(afters("- a\n- b, after: 1\n- c after #2\n- d (after 1, 3)\n- e depends on #2 and #4\n"), [
        vec![],
        vec![1],
        vec![2],
        vec![1, 3],
        vec![2, 4]
    ]);
    assert_eq!(afters("10. a\n20. b\n30. c\n    after: 10, 20\n"), [vec![], vec![], vec![1, 2]]);
    assert_eq!(afters("1. a\n1. b\n1. c after #2\n"), [vec![], vec![], vec![2]]);
    assert_eq!(afters("## Bugs\n1. a\n2. b (after 1)\n## Features\n1. c\n2. d (after 1)\n"), [vec![], vec![1], vec![], vec![3]]);
    assert_eq!(afters("- a\n- b\n- c\n- d after: 1-3\n"), [vec![], vec![], vec![], vec![1, 2, 3]]);
    assert_eq!(afters("## 1. One\nx\n## 2. Two\nDepends on: #1\n"), [vec![], vec![1]]);
}

#[test]
fn other_uses_of_after_are_not_dependencies() {
    for t in [
        "retry after 3 seconds",
        "retry (after 3 seconds)",
        "give up after: 30s",
        "stop after 5 tries",
        "say `after: 9` in the docs",
        "the bug shows after 2026-01-02",
        "it hangs after 100",
        "bump to be after: 1.2",
        "hereafter: 9",
        "do it\n  ```\n  after: 9\n  ```",
    ] {
        assert_eq!(afters(&format!("- a\n- {t}\n")), [Vec::<u32>::new(), Vec::new()], "{t}");
    }
    assert_eq!(afters("- a\n- b after #1, 4 tests must pass\n"), [vec![], vec![1]]);
}

#[test]
fn a_list_that_cannot_run_is_refused() {
    assert!(refused("").contains("empty"));
    assert!(refused(" \n\n").contains("empty"));
    assert!(refused("[]").contains("empty"));
    assert!(refused("# Backlog\n\n## Bugs\n").contains("empty"));
    assert!(refused("- [x] a\n- [x] b\n").contains("all 2 entries"));
    let e = refused("- a\n- b after #7\n");
    assert!(e.contains("entry 2 (b after #7) comes after 7") && e.contains("1 to 2"), "{e}");
    let e = refused("- a\n- b after #3\n- c after #4\n- d after #2\n");
    assert!(e.contains("wait for each other") && e.contains("entry 4") && !e.contains("entry 1"), "{e}");
    assert!(refused("- a after #1\n").contains("after itself"));
    assert!(refused("## A thing\n1. a\n2. b\n## B thing\n1. c\n2. d\n## C thing\n1. e\n3. f after #2\n").contains("2 entries"));
}

#[test]
fn headings_are_items_or_groups_as_the_document_has_them() {
    // Groups.
    let items = whole("# Tonight\n\nBe quick.\n\n## Bugs\nThe worst first.\n- a keep-1\n- b keep-2\n\n## Features\n- c keep-3\n  more keep-4\n");
    assert_eq!(items.len(), 3);
    assert!(items[0].text.contains("under: Tonight > Bugs") && items[0].text.contains("The worst first."));
    assert!(!items[2].text.contains("The worst first.") && items[2].text.contains("Be quick."));
    // Items with bodies, one with only bullets.
    let items = whole("# Backlog\n## Fix login keep-1\nIt breaks keep-2\n- when empty keep-3\n## Add export keep-4\n- csv keep-5\n- json keep-6\n## Faster start keep-7\nNow 3 s keep-8\n");
    assert_eq!(items.len(), 3, "{items:#?}");
    // Items with parts, in groups.
    let items = whole("# Bugs\n## Crash keep-1\n### Steps\n1. open keep-2\n### Expected\nno crash keep-3\n# Features\n## Export keep-4\n### Why\nasked keep-5\n");
    assert_eq!(items.len(), 2, "{items:#?}");
    assert!(items[1].text.contains("under: Features"));
    // Only headings.
    assert_eq!(titles("## Fix login\n## Add export\n"), ["Fix login", "Add export"]);
    // Bold or colon lines as headings.
    let items = read("**Bugs**\n- a\n- b\n\nFeatures:\n\n- c\n").unwrap();
    assert_eq!(items.len(), 3);
    assert!(items[2].text.contains("under: Features") && items[0].text.contains("under: Bugs"));
    assert_eq!(titles("Fix login\n=========\n\nbody\n\nAdd export\n==========\n\nbody\n").len(), 2);
}

#[test]
fn rules_beside_the_items_go_with_all_of_them() {
    let items = read("## Bugs\n- a\n- b\n## Notes\n- keep the API\n").unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.text.contains("keep the API")));
}

#[test]
fn numbered_lists_keep_loose_notes() {
    let items = whole("Tonight:\n\n1. Fix login keep-1\n\nIt breaks keep-2\n\n- when empty keep-3\n- when long keep-4\n\n2. Add export keep-5\nExpected:\n- csv keep-6\n3) Last keep-7\n");
    assert_eq!(items.len(), 3, "{items:#?}");
    assert!(items[0].text.contains("under: Tonight") || items[0].text.contains("Tonight:"));
}

#[test]
fn plain_lines_and_paragraphs() {
    assert_eq!(titles("Fix login\nAdd export\n\nFaster start\n").len(), 2, "a block is one entry where blocks have more lines");
    assert_eq!(titles("Fix login\nAdd export\n  as csv\nFaster start\n"), ["Fix login", "Add export", "Faster start"]);
    assert_eq!(titles("Please do:\nFix login\nAdd export\n"), ["Fix login", "Add export"]);
    let items = whole("Fix login keep-1\nIt breaks keep-2\n\nAdd export keep-3\n```\n\nx keep-4\n```\n");
    assert_eq!(items.len(), 2);
    let long = "The start takes three seconds since it loads all of the plugins before it draws\nand it should not. keep-1\n";
    assert_eq!(whole(long).len(), 1);
    let items = whole("Fix login keep-1\n- when empty keep-2\n- when long keep-3\n\nAdd export keep-4\n- csv keep-5\n");
    assert_eq!(items.len(), 2, "{items:#?}");
    let items = whole("One keep-1\n\nmore keep-2\n\n---\n\nTwo keep-3\n\nmore keep-4\n");
    assert_eq!(items.len(), 2, "{items:#?}");
    assert_eq!(afters("#12 a\n#13 b after #12\n"), [vec![], vec![1]]);
}

#[test]
fn json_and_tables() {
    assert_eq!(titles(r#"["a", "b\nmore"]"#), ["a", "b"]);
    let items = read(
        r##"{"items":[{"id":"L-1","title":"Login","body":"It breaks","priority":"high"},
            {"id":"L-2","title":"Old","status":"done"},
            {"id":"L-3","text":"Export","after":["L-1","L-2"]}]}"##,
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].text, "Login\n\nIt breaks\n\npriority: high");
    assert_eq!(items[1].after, [1]);
    assert_eq!(afters(r##"[{"title":"a"},{"title":"b","after":1},{"title":"c","after":"#1, 2"}]"##), [vec![], vec![1], vec![1, 2]]);
    assert_eq!(titles("{\"title\":\"a\"}\n{\"title\":\"b\"}\n"), ["a", "b"]);
    assert!(refused(r#"[{"title": "a"},"#).contains("JSON"));
    assert!(refused(r#"[{"titel": "a"}]"#).contains("entry 1 has no title"));
    assert!(refused("[1, 2]").contains("neither"));
    assert_eq!(titles("[ ] a\n[x] b\n[ ] c\n"), ["a", "c"]);
    assert_eq!(titles("[ui] a\n[core] b\n").len(), 2);

    let items = read("id,title,description,status\n4,Login,\"breaks, \"\"badly\"\"\nand often\",open\n5,Old,,Done\n6,Export,after #4,\n").unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].text, "Login\n\nbreaks, \"badly\"\nand often\n\nstatus: open");
    assert_eq!(items[1].after, [1]);
    assert_eq!(titles("| # | Title |\n|---|:--|\n| 1 | a |\n| 2 | b |\n"), ["a", "b"]);
    assert_eq!(titles("Fix the title, name and summary\nAdd b\n").len(), 2);
}

#[test]
fn titles_are_plain_and_short() {
    assert_eq!(titles("- **Fix** the [login](http://x/y) of `a_b_c` *now*\n"), ["Fix the login of a_b_c now"]);
    let t = &titles(&format!("- {}\n", "word ".repeat(60)))[0];
    assert!(t.chars().count() <= 100 && t.ends_with("word..."), "{t}");
    let t = &titles(&format!("- {}\n", "é".repeat(300)))[0];
    assert!(t.chars().count() <= 100);
}

/// Lists made at random from every kind of line: nothing of an open entry is lost or doubled.
#[test]
fn no_line_of_an_entry_is_lost() {
    let mut seed = 7u64;
    let mut roll = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for round in 0..3000 {
        let style = roll(4);
        let mut text = String::new();
        let mut n = 0;
        if roll(2) == 0 {
            text.push_str(["# Backlog\n\n", "Tonight:\n\n", "Some words.\n\n"][roll(3) as usize]);
        }
        for item in 1..=roll(5) + 1 {
            let mut keep = || {
                n += 1;
                format!("keep-{n}")
            };
            let done = style == 1 && roll(3) == 0;
            let head = match style {
                0 => format!("- word {}\n", keep()),
                1 if done => "- [x] old\n".into(),
                1 => format!("- [ ] word {}\n", keep()),
                2 => format!("{item}. word {}\n", keep()),
                _ => format!("## {item}. word {}\nprose {}\n", keep(), keep()),
            };
            text.push_str(&head);
            for _ in 0..roll(5) {
                let k = if done { "gone".to_string() } else { keep() };
                text.push_str(&match roll(8) {
                    0 => format!("    - note {k}\n"),
                    1 => format!("\n    para {k}\n"),
                    2 => format!("    ```\n    - code {k}\n\n    # {}\n    ```\n", if done { "gone".into() } else { keep() }),
                    3 => format!("    1. step {k}\n"),
                    4 => format!("\nloose words {k}\n\n"),
                    5 => format!("    - [x] ticked note {k}\n"),
                    6 => format!("  two {k}\n\n"),
                    _ => format!("\t* tab {k}\n"),
                });
            }
        }
        if n > 0 {
            let items = whole(&text);
            let heads = text.lines().filter(|l| l.starts_with(['-', '1', '2', '3', '4', '5', '6']) && !l.contains("[x]") || l.starts_with("##")).count();
            assert_eq!(items.len(), heads, "round {round}:\n{text}\n{items:#?}");
        }
    }
}
