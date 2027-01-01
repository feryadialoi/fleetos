//! The functions of the web console that need no page, run with `node` (page_code.js). What needs
//! a browser is in web_console.rs.

use std::path::Path;
use std::process::Command;

/// Run one check. Without `node` it is skipped, but never in CI, where it would go unseen.
fn check(name: &str) {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = match Command::new("node").arg(here.join("tests/page_code.js")).arg(here.join("web")).arg(name).output() {
        Ok(out) => out,
        Err(e) => {
            assert!(std::env::var_os("CI").is_none(), "node: {e}");
            eprintln!("SKIPPED {name}: no node on this computer");
            return;
        }
    };
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

// spec: conversation.AC-011
#[test]
fn time_that_two_calls_share_counts_once() {
    check("time");
}

// spec: conversation.AC-012
#[test]
fn notes_follow_their_lines_and_go_as_one_message() {
    check("notes");
}

// spec: conversation.AC-013
#[test]
fn words_stand_before_the_call_they_came_with() {
    check("order");
}

#[test]
fn a_place_and_its_address_are_the_same() {
    check("places");
}

#[test]
fn no_two_nodes_of_the_graph_lie_on_each_other() {
    check("graph");
}

#[test]
fn a_browser_that_changed_its_push_address_signs_up_again() {
    check("alerts");
}

#[test]
fn options_are_split_as_a_shell_splits_them() {
    check("options");
}
