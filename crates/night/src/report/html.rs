//! The report as one page that needs nothing else.

use super::*;

/// The report as one self-contained page. Everything from the night is escaped; the page has no
/// script and forbids any.
pub fn html(m: &Morning) -> String {
    let mut o = String::from("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    o.push_str("<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n");
    o.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    o.push_str("<meta name=\"color-scheme\" content=\"light dark\">\n");
    o.push_str(&format!("<title>Night {}</title>\n<style>\n{}</style>\n</head>\n<body>\n<main>\n", esc(&m.id), include_str!("report.css")));
    o.push_str(&format!("<p class=\"id\">Night {}</p>\n<h1>{}</h1>\n", esc(&m.id), esc(&m.lead)));
    if !m.first.is_empty() {
        o.push_str("<div class=\"first\" role=\"note\">\n");
        m.first.iter().for_each(|f| o.push_str(&format!("<p>{}</p>\n", esc(f))));
        o.push_str("</div>\n");
    }
    if !m.needs_owner.is_empty() {
        o.push_str("<section>\n<h2>What needs you</h2>\n<ul class=\"needs\">\n");
        m.needs_owner.iter().for_each(|n| o.push_str(&format!("<li>{}</li>\n", esc(n))));
        o.push_str("</ul>\n</section>\n");
    }
    if let Some(a) = &m.accept {
        o.push_str(&format!(
            "<p class=\"accept\">Nothing is on <code>{}</code> yet. To move it to the final commit:</p>\n<pre>{}</pre>\n",
            esc(&m.target),
            esc(a)
        ));
    }

    o.push_str(&format!("<section>\n<h2>Shipped <span>{} of {}</span></h2>\n", m.shipped.len(), m.total));
    if m.shipped.is_empty() {
        o.push_str("<p>Nothing.</p>\n");
    }
    for s in &m.shipped {
        let good = s.probes.iter().filter(|p| p.before == Some(false) && p.after).count();
        let tag = if s.shown {
            (if s.gaps.is_empty() { "ok" } else { "weak" }, format!("shown by {}", many(good, "probe", "probes")))
        } else if s.probes.is_empty() {
            ("weak", "no probe".into())
        } else {
            ("weak", "not shown by its probe".into())
        };
        open(&mut o, &s.work, &tag.1, tag.0);
        s.gaps.iter().for_each(|g| o.push_str(&format!("<p class=\"gap\">{}</p>\n", esc(g))));
        if let Some(show) = &s.show {
            o.push_str(&format!("<h3>The change</h3>\n<pre>{}</pre>\n", esc(show)));
        }
        o.push_str(&format!("<h3>The suite on it</h3>\n<p>{}</p>\n", esc(&s.suite_says)));
        probes(&mut o, &s.probes);
        close(&mut o, &s.work);
    }
    o.push_str("</section>\n");

    if !m.set_aside.is_empty() {
        o.push_str(&format!("<section>\n<h2>Set aside <span>{}</span></h2>\n", m.set_aside.len()));
        for a in &m.set_aside {
            let tag = match a.kind {
                "attempts" => "out of tries",
                "refused" => "worker said no",
                "blocked" => "needs another item",
                "bounds" => "limit reached",
                "unchecked" => "not checked",
                "taken_out" => "taken out again",
                _ => "broken at the end",
            };
            open(&mut o, &a.work, tag, "bad");
            o.push_str(&format!("<h3>Why</h3>\n{}", prose(&a.why)));
            if let Some(show) = &a.show {
                o.push_str(&format!("<h3>The change</h3>\n<pre>{}</pre>\n", esc(show)));
            } else if let Some(c) = &a.work.commit {
                o.push_str(&format!("<h3>Last handed in</h3>\n<pre>{}</pre>\n", esc(c)));
            }
            probes(&mut o, &a.probes);
            close(&mut o, &a.work);
        }
        o.push_str("</section>\n");
    }
    if !m.unfinished.is_empty() {
        o.push_str(&format!("<section>\n<h2>Not ended <span>{}</span></h2>\n", m.unfinished.len()));
        for u in &m.unfinished {
            open(&mut o, &u.work, &u.stage, "wait");
            close(&mut o, &u.work);
        }
        o.push_str("</section>\n");
    }

    o.push_str("<section>\n<h2>The suite</h2>\n<dl>\n");
    for (name, run) in [("Before the night", &m.suite_before), ("On the final commit", &m.suite_after)] {
        let says = run.as_ref().map_or_else(|| "not run".into(), |r| suite_says(r, m.counts_tests));
        o.push_str(&format!("<dt>{name}</dt><dd>{}</dd>\n", esc(&says)));
    }
    o.push_str("</dl>\n");
    for (name, run) in [("before the night", &m.suite_before), ("on the final commit", &m.suite_after)] {
        let Some(r) = run else { continue };
        names(&mut o, &format!("Failed {name}"), &r.failed);
        if name.starts_with("on") {
            names(&mut o, "Failing since before the night", &r.known);
        }
        if !r.green && !r.tail.trim().is_empty() {
            o.push_str(&format!("<h3>End of its output {name}</h3>\n<pre class=\"log\">{}</pre>\n", esc(&r.tail)));
        }
    }
    names(&mut o, "Flaky: failed, then passed unchanged", &m.flaky);
    if let Some(c) = by_hand(m) {
        o.push_str(&format!("<h3>To test the final commit yourself</h3>\n<pre>{}</pre>\n", esc(&c)));
    }
    o.push_str("</section>\n");

    remarks(&mut o, "Edits to existing tests that the checker accepted", &m.accepted_edits);
    remarks(&mut o, "What the checker claimed and the engine did not see when it ran it", &m.claims_not_held);
    o.push_str("<section>\n<h2>Time and money</h2>\n<dl>\n");
    facts(m).iter().for_each(|(k, v)| o.push_str(&format!("<dt>{k}</dt><dd>{}</dd>\n", esc(v))));
    o.push_str("</dl>\n</section>\n");
    if !m.notes.is_empty() {
        o.push_str("<section>\n<h2>Notes of the night</h2>\n<ul>\n");
        m.notes.iter().for_each(|n| o.push_str(&format!("<li>{}</li>\n", prose(n))));
        o.push_str("</ul>\n</section>\n");
    }
    o.push_str("</main>\n</body>\n</html>\n");
    o
}

fn open(o: &mut String, w: &Work, tag: &str, class: &str) {
    o.push_str(&format!(
        "<details id=\"item-{}\">\n<summary><b>{}</b><span class=\"title\">{}</span><span class=\"tag {class}\">{}</span></summary>\n<div class=\"more\">\n",
        w.id,
        w.id,
        esc(&one_line(&w.title)),
        esc(tag)
    ));
}

fn close(o: &mut String, w: &Work) {
    if !w.notes.is_empty() {
        o.push_str("<h3>Notes of the check</h3>\n<ul>\n");
        w.notes.iter().for_each(|n| o.push_str(&format!("<li>{}</li>\n", prose(n))));
        o.push_str("</ul>\n");
    }
    if !w.sent_back.is_empty() {
        o.push_str(&format!(
            "<h3>Sent back {}, {} used</h3>\n<ol>\n",
            many(w.sent_back.len(), "time", "times"),
            many(w.attempts as usize, "try", "tries")
        ));
        w.sent_back.iter().for_each(|s| {
            o.push_str(&format!("<li><i>{}</i>{}</li>\n", esc(&one_line(&s.stage)), prose(&s.why)));
        });
        o.push_str("</ol>\n");
    }
    o.push_str(&format!("<h3>As you wrote it</h3>\n<pre class=\"text\">{}</pre>\n</div>\n</details>\n", esc(&w.text)));
}

fn probes(o: &mut String, list: &[Proof]) {
    if list.is_empty() {
        return;
    }
    o.push_str("<h3>Probes</h3>\n<ul class=\"probes\">\n");
    for p in list {
        let good = p.before == Some(false) && p.after && p.at_end != Some(false);
        o.push_str(&format!(
            "<li><span>{}</span><code>{}</code><small class=\"{}\">{}</small></li>\n",
            esc(&one_line(&p.claim)),
            esc(&one_line(&p.name)),
            if good { "ok" } else { "weak" },
            esc(&p.says)
        ));
    }
    o.push_str("</ul>\n");
}

fn names(o: &mut String, what: &str, list: &[String]) {
    if !list.is_empty() {
        o.push_str(&format!("<h3>{} ({})</h3>\n<ul class=\"names\">\n", esc(what), list.len()));
        list.iter().for_each(|n| o.push_str(&format!("<li><code>{}</code></li>\n", esc(&one_line(n)))));
        o.push_str("</ul>\n");
    }
}

fn remarks(o: &mut String, what: &str, list: &[Remark]) {
    if !list.is_empty() {
        o.push_str(&format!("<section>\n<h2>{} <span>{}</span></h2>\n<ul>\n", esc(what), list.len()));
        list.iter().for_each(|r| {
            o.push_str(&format!("<li><a href=\"#item-{}\">Item {}</a>{}</li>\n", r.item, r.item, prose(&r.text)));
        });
        o.push_str("</ul>\n</section>\n");
    }
}

/// Text of an agent, its lines kept.
fn prose(s: &str) -> String {
    format!("<p class=\"said\">{}</p>\n", esc(s.trim()))
}

fn esc(s: &str) -> String {
    clean(s)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
