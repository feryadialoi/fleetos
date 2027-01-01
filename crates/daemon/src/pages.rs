//! What a page must be, and how a client sends one (specs/pages.md). The daemon, the command
//! `fleetos publish` and the tool `fleetos_publish` all use it, so they cannot disagree.

use serde_json::{Value, json};

/// The most a page holds: one file with its styles, scripts and pictures inside.
pub const MAX_PAGE: usize = 5 << 20;
/// The most one call carries. A larger page goes in parts (a mesh frame holds 4 MiB).
pub const MAX_PART: usize = 1 << 20;
const MAX_NAME: usize = 64;
const MAX_TITLE: usize = 120;

/// Why `name` cannot name a page, none when it can.
pub fn check_name(name: &str) -> Result<(), String> {
    let rule = "a page name is 1 to 64 lowercase letters, digits, dots, dashes or underscores, \
                and starts with a letter or digit";
    let ok = name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
        && !name.contains("..");
    if ok { Ok(()) } else { Err(format!("\"{}\" is not a page name: {rule}", shorten(name, 40))) }
}

/// Why `html` cannot be a page, none when it can.
pub fn check_html(html: &str) -> Result<(), String> {
    if html.len() > MAX_PAGE {
        return Err(too_big(html.len()));
    }
    let head = html.trim_start_matches('\u{feff}').trim_start();
    if html.contains('\0') || !head.starts_with('<') {
        return Err("that is not HTML: a page starts with a tag, such as <!doctype html>".into());
    }
    Ok(())
}

/// Why `bytes` are too many for a page.
pub fn too_big(bytes: usize) -> String {
    format!(
        "the page is {:.1} MiB and a page holds at most 5 MiB: make its pictures smaller, or cut it",
        bytes as f64 / f64::from(1 << 20)
    )
}

/// The text of the first `<title>`, if it has one.
pub fn title_of(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let from = open + lower[open..].find('>')? + 1;
    let to = from + lower[from..].find("</title")?;
    let title = clean_title(&html[from..to]);
    (!title.is_empty()).then_some(title)
}

/// A title as one line of plain text, at most 120 characters.
pub fn clean_title(title: &str) -> String {
    let one: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let plain: String = one.chars().filter(|c| !c.is_control()).collect();
    shorten(&plain, MAX_TITLE)
}

fn shorten(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((i, _)) => text[..i].to_owned(),
        None => text.to_owned(),
    }
}

/// A page name made of any text, such as a file's name: `My Report.html` is `my-report`.
pub fn name_from(text: &str) -> String {
    let stem = text.rsplit_once('.').map_or(text, |(s, _)| s);
    let mut name = String::new();
    for c in stem.chars() {
        let c = c.to_ascii_lowercase();
        let keep = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
        match (keep, name.ends_with('-') || name.is_empty()) {
            (true, _) => name.push(c),
            (false, false) => name.push('-'),
            (false, true) => {}
        }
    }
    let name = name.trim_matches('-');
    if name.is_empty() { "page".to_owned() } else { shorten(name, MAX_NAME) }
}

/// Where `html` ends each part of at most `MAX_PART` bytes, never inside a character.
fn parts(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = html;
    while rest.len() > MAX_PART {
        let mut at = MAX_PART;
        while !rest.is_char_boundary(at) {
            at -= 1;
        }
        out.push(&rest[..at]);
        rest = &rest[at..];
    }
    out.push(rest);
    out
}

/// The calls that publish `html`, in the order to make them, each without `as`. A page of
/// at most one part is one call; a larger one is several that share an `id` and number their
/// `part` from 0, the last with `last` set. `id` must be new for each publish.
pub fn calls(name: &str, title: Option<&str>, html: &str, id: &str) -> Result<Vec<Value>, String> {
    check_name(name)?;
    check_html(html)?;
    let title = title.map(clean_title).filter(|t| !t.is_empty());
    let whole = parts(html);
    if whole.len() == 1 {
        return Ok(vec![json!({ "name": name, "title": title, "html": html })]);
    }
    let count = whole.len();
    Ok(whole
        .into_iter()
        .enumerate()
        .map(|(n, part)| json!({ "name": name, "title": title, "html": part, "id": id, "part": n, "last": n + 1 == count }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_a_plain_shape() {
        for good in ["report", "q4-plan.v2", "a_b", "7"] {
            assert_eq!(check_name(good), Ok(()), "{good}");
        }
        for bad in ["", "..", "a..b", "../x", "a/b", "A", "-a", ".a", "a b", "é", &"a".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_html_of_a_fitting_size_is_a_page() {
        assert_eq!(check_html("<!doctype html><p>hi"), Ok(()));
        assert_eq!(check_html("\u{feff}  <p>hi"), Ok(()));
        assert!(check_html("just words").expect_err("not html").contains("not HTML"));
        assert!(check_html("{\"a\":1}").is_err());
        assert!(check_html("<p>a\0b").is_err());
        let big = format!("<p>{}", "x".repeat(MAX_PAGE));
        assert!(check_html(&big).expect_err("too big").contains("5 MiB"));
    }

    #[test]
    fn the_title_is_the_pages_own_or_none() {
        assert_eq!(title_of("<head><TITLE> A  plan\n</TITLE>").as_deref(), Some("A plan"));
        assert_eq!(title_of("<p>no title"), None);
        assert_eq!(title_of("<title></title>"), None);
        assert_eq!(clean_title("a\u{7}b\nc"), "ab c");
    }

    #[test]
    fn a_file_name_becomes_a_page_name() {
        assert_eq!(name_from("My Report.html"), "my-report");
        assert_eq!(name_from("/x/y.html".rsplit('/').next().unwrap_or("")), "y");
        assert_eq!(name_from("..."), "page");
        assert_eq!(name_from("Ünï.html"), "n");
        assert!(check_name(&name_from(&"x".repeat(200))).is_ok());
    }

    #[test]
    fn a_large_page_goes_in_parts_of_whole_characters() {
        let small = calls("a", None, "<p>hi", "u").expect("calls");
        assert_eq!(small.len(), 1);
        assert!(small[0].get("id").is_none());
        // Two-byte characters, so a part cannot end on an even boundary by luck.
        let html = format!("<p>{}", "é".repeat(MAX_PART));
        let many = calls("a", Some("T"), &html, "u").expect("calls");
        assert!(many.len() >= 2);
        let joined: String = many.iter().map(|c| c["html"].as_str().expect("part")).collect();
        assert_eq!(joined, html);
        assert!(many.iter().all(|c| c["html"].as_str().expect("part").len() <= MAX_PART));
        assert!(many.iter().enumerate().all(|(n, c)| c["part"] == json!(n)));
        let last: Vec<bool> = many.iter().map(|c| c["last"] == json!(true)).collect();
        assert_eq!(last.iter().filter(|l| **l).count(), 1);
        assert!(last[last.len() - 1]);
    }
}
