//! What `look` tells about the pages it saw: one part per view, its problems worst first, and
//! what to do next.

use andaime_core::{Picture, ToolOutput};
use andaime_web::browse::look::{Kind, MAX_HEIGHT, Problem, Report, Seen, View};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

/// The most problems named per view; the rest are counted. When the answer would be too long with
/// so many, the next number is tried.
const NAMED: [usize; 5] = [12, 8, 5, 3, 1];
/// The longest line about one problem, in characters.
const LINE: usize = 500;
/// The most problems the metadata names one by one.
const FOUND: usize = 80;
/// Bytes of the answer kept free for its last two paragraphs.
const CLOSING: usize = 900;
/// What to do about a page that wants to know who asks.
const SIGN_IN_FIRST: &str = "Next: sign in, then look again.";
/// What to do about a page that is not for whoever asked.
const SIGN_IN_AS_ANOTHER: &str = "Next: sign in as somebody who may see this page, then look again. It is there, but not for whoever asked: \
     a customer's page needs a customer's account, say, and an administrator's page one of theirs, each in a call of its own.";
/// How to sign in.
const SIGN_IN: &str = " With `sign_in`: {\"page\": \"/login\", \"actions\": [{\"type\": \"#email\", \"text\": \
     \"ana@example.com\"}, .., {\"click\": \"button[type=submit]\"}]} the browser signs in once, on the project's own \
     form, and then opens every page. The account must be there: let `start` make it, or sign up on the form. A \
     session in `cookies` only works if the server that `start` starts knows it.";

/// The server the pages came from.
pub(super) struct Server {
    /// The end of what it printed.
    pub(super) said: String,
    /// Its exit code, when it stopped while the pages were shown.
    pub(super) stopped: Option<i32>,
    /// It is the project's own, so what it printed may explain a failure.
    pub(super) own: bool,
}

/// The answer of a call that asked for `views`, and for what was `left` out of them, and got
/// `report`: in `most` bytes, by naming fewer problems of each view.
pub(super) fn output(
    (views, left): (&[View], &[View]),
    report: &Report,
    server: &Server,
    (took, most): (Duration, usize),
) -> ToolOutput {
    let looked = report.seen.iter().any(Seen::shown);
    let images = report.seen.iter().enumerate().filter_map(|(n, seen)| {
        let shot = seen.shot.as_ref()?;
        Some(Picture::new(label(n + 1, seen), "image/jpeg", shot.jpeg.clone()))
    });
    let images = images.collect();
    let (mut text, mut counts) = (String::new(), BTreeMap::new());
    for (tries, named) in NAMED.into_iter().enumerate() {
        (text, counts) = seen_as(&report.seen, looked, named);
        if tries > 0 {
            text.push_str(
                "\n\nTo keep this short, not every problem is named: look at one page to see all of its own.",
            );
        }
        text.push_str(&aside(report, server));
        if text.len() + CLOSING <= most {
            break;
        }
    }
    if !left.is_empty() {
        let mut pages: Vec<&str> = left.iter().map(|v| v.path.as_str()).collect();
        pages.dedup();
        let (left, pages) = (self::views(left.len()), pages.join(", "));
        let _ = write!(text, "\n\nThat is as much as one call shows. Not shown yet: {left}, of {pages}.");
    }
    text.push_str(&next(&report.seen, server.own, looked, !counts.is_empty()));

    let distinct = |of: fn(&View) -> Value| {
        let mut kept = Vec::new();
        for value in views.iter().map(of) {
            if !kept.contains(&value) {
                kept.push(value);
            }
        }
        kept
    };
    let opened: BTreeSet<&str> = report.seen.iter().filter(|s| there(s)).map(|s| s.view.path.as_str()).collect();
    let mut metadata = json!({
        "pages": distinct(|v| json!(v.path)),
        "opened": opened,
        "widths": distinct(|v| json!(v.width)),
        "themes": distinct(|v| json!(v.theme)),
        "views": report.seen.len(),
        "problems": counts,
        "browser": report.browser,
        "duration_ms": u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
    });
    if looked && let Some(m) = metadata.as_object_mut() {
        m.insert("looked".to_owned(), json!(true));
        let found = found(&report.seen);
        if !found.is_empty() {
            m.insert("found".to_owned(), json!(found));
        }
    }
    let out = if looked { ToolOutput::ok(text) } else { ToolOutput::error(text) };
    out.with_metadata(metadata).with_images(images)
}

/// Whether the project has this page, and it was shown.
fn there(seen: &Seen) -> bool {
    seen.failed.is_none() && seen.status.is_none_or(|s| s < 400)
}

/// The problems of the pages that were shown, one by one, for the controller. Each is told once for
/// a page, with the first view that has it.
fn found(all: &[Seen]) -> Vec<Value> {
    let mut told = BTreeSet::new();
    let mut list = Vec::new();
    for seen in all.iter().filter(|s| there(s)) {
        let at = format!("{} px, {}", seen.view.width, json!(seen.view.theme).as_str().unwrap_or_default());
        for problem in &seen.problems {
            if list.len() < FOUND && told.insert((&seen.view.path, &problem.text)) {
                let says = cut(&problem.text, LINE);
                let mut one = json!({"page": seen.view.path, "at": at, "kind": kind(problem), "says": says});
                if let (Some(to), Some(fields)) = (&problem.to, one.as_object_mut()) {
                    fields.insert("to".to_owned(), json!(to));
                }
                list.push(one);
            }
        }
    }
    list
}

/// Every view with at most `named` of its problems, and how many there are of each kind.
fn seen_as(all: &[Seen], looked: bool, named: usize) -> (String, BTreeMap<String, u32>) {
    let mut text = heading(all, looked);
    let mut counts = BTreeMap::new();
    let mut told = BTreeSet::new();
    for (n, seen) in all.iter().enumerate() {
        let _ = write!(text, "\n\n{}. {}", n + 1, line(seen));
        text.push_str(&findings(seen, named, &mut told, &mut counts));
    }
    (text, counts)
}

fn heading(seen: &[Seen], looked: bool) -> String {
    let pictures = seen.iter().filter(|s| s.shot.is_some()).count();
    let pictures = match pictures {
        0 => "no picture could be taken".to_owned(),
        1 => "the picture follows".to_owned(),
        n => format!("the {n} pictures follow in this order"),
    };
    if looked {
        format!("What the pages look like; {pictures}.")
    } else {
        format!("No page was shown as it should be; {pictures}.")
    }
}

/// The view, and how its page answered.
fn line(seen: &Seen) -> String {
    if let Some(why) = &seen.failed {
        return format!("{}: not shown: {why}", seen.view);
    }
    let mut line = format!("{}: ", seen.view);
    match seen.status {
        Some(status) => {
            let _ = write!(line, "HTTP {status}");
        }
        None => line.push_str("no HTTP status"),
    }
    if let Some(at) = &seen.at {
        let _ = write!(line, ", ended at {at}");
    }
    let title = seen.title.trim();
    if !title.is_empty() {
        let _ = write!(line, ", \"{}\"", cut(title, 100));
    }
    let _ = write!(line, ", {} px high", seen.height);
    line
}

/// The view's notes and problems. A page's problems are told once, with the first view that has
/// them: `told` holds those.
fn findings(
    seen: &Seen,
    named: usize,
    told: &mut BTreeSet<(String, String)>,
    counts: &mut BTreeMap<String, u32>,
) -> String {
    let mut text = String::new();
    if !seen.notes.is_empty() {
        let _ = write!(text, "\n   Notes: {}", cut(&seen.notes.join("; "), LINE * 2));
    }
    let new: Vec<&Problem> =
        seen.problems.iter().filter(|p| told.insert((seen.view.path.clone(), p.text.clone()))).collect();
    for problem in &new {
        *counts.entry(kind(problem)).or_insert(0) += problem.count;
    }
    for problem in new.iter().take(named) {
        let _ = write!(text, "\n   - {}", cut(&problem.text, LINE));
    }
    let mut rest: BTreeMap<String, u32> = BTreeMap::new();
    for problem in new.iter().skip(named) {
        *rest.entry(kind(problem)).or_insert(0) += problem.count;
    }
    if !rest.is_empty() {
        let kinds: Vec<String> = rest.iter().map(|(kind, n)| format!("{n} {}", kind.replace('_', " "))).collect();
        let _ = write!(text, "\n   - and more: {}", kinds.join(", "));
    }
    match seen.problems.len() - new.len() {
        0 if new.is_empty() && seen.failed.is_none() => text.push_str("\n   No problem measured."),
        0 => {}
        n => {
            let _ = write!(text, "\n   - and {n} listed above for this page already");
        }
    }
    text
}

/// A problem's kind as metadata names it.
fn kind(problem: &Problem) -> String {
    serde_json::to_value(problem.kind).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The words above the picture of view `n`.
fn label(n: usize, seen: &Seen) -> String {
    let mut label = format!("{n}. {}", seen.view);
    if let Some(shot) = &seen.shot {
        if shot.columns > 1 {
            let _ = write!(label, ", in {} columns to read from left to right", shot.columns);
        }
        if shot.cut {
            let _ = write!(label, ", cut at {MAX_HEIGHT} of {} px", seen.height);
        }
    }
    label
}

/// What concerns all views: other hosts, what there was no time for, the server's troubles.
fn aside(report: &Report, server: &Server) -> String {
    let mut text = String::new();
    if !report.hosts.is_empty() {
        let hosts = report.hosts.iter().map(|(host, failed)| {
            if *failed { format!("{host} (what was asked from there did not load here)") } else { host.clone() }
        });
        let _ = write!(text, "\n\nLoads from another host: {}.", hosts.collect::<Vec<_>>().join(", "));
    }
    if report.left_out > 0 {
        let _ =
            write!(text, "\n\nThere was no time for {} more: look at them in another call.", views(report.left_out));
    }
    if report.links_left > 0 {
        let _ = write!(text, "\n\n{} links were not followed: too many for one call.", report.links_left);
    }
    let broken = report.seen.iter().any(|s| s.failed.is_some() || s.status.is_some_and(|s| s >= 500));
    if let Some(code) = server.stopped {
        let _ = write!(text, "\n\nThe server stopped while the pages were shown, with exit code {code}.");
    }
    if server.own && (broken || server.stopped.is_some()) && !server.said.is_empty() {
        let _ = write!(text, "\n\nThe end of what the server printed:\n\n{}", server.said);
    }
    text
}

fn views(n: usize) -> String {
    if n == 1 { "1 view".to_owned() } else { format!("{n} views") }
}

/// What to do next, in a sentence.
fn next(seen: &[Seen], own_server: bool, looked: bool, problems: bool) -> String {
    let refused = !looked && seen.iter().any(|s| s.status == Some(403));
    let missing = seen.iter().any(|s| s.status.is_some_and(|s| s == 404));
    let closed = |s: &Seen| s.status == Some(401) || s.problems.iter().any(|p| p.kind == Kind::SignIn);
    let closed = !looked && seen.iter().any(closed);
    let what = if closed {
        SIGN_IN_FIRST
    } else if refused {
        SIGN_IN_AS_ANOTHER
    } else if !looked && missing && !own_server {
        "Next: check the folder and the path; the folder has no such page. It must be the one the build writes, with \
         the pages as HTML files. A project that answers with a server of its own (Next.js, say) has none: give its \
         command as `start`, with its `port`."
    } else if !looked && missing {
        "Next: check the path; the server has no such page. If you meant to see its \"not found\" page, ask for a \
         page that exists in the same call."
    } else if !looked {
        "Next: make the page answer, then look again."
    } else if problems {
        "Next: fix these, worst first, then look again. The list holds only what can be measured: judge the rest in \
         the pictures, as someone who sees the page for the first time."
    } else {
        "Next: judge the pictures as someone who sees the page for the first time: what they read first, what is \
         crowded or out of line, what looks unfinished."
    };
    let dead = seen.iter().flat_map(|s| &s.problems).any(|p| p.kind == Kind::BrokenLink);
    let dead = if dead {
        " A link that answers 404 here is right when another part of the product has that page, such as an app beside \
         this site: leave it, and make no second page for it."
    } else {
        ""
    };
    let how = if closed || refused { SIGN_IN } else { "" };
    format!("\n\n{what}{how}{dead}")
}

/// `text` in at most `max` characters.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(max.saturating_sub(1)).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_web::browse::look::{Shot, Theme};

    fn seen(path: &str, width: u32, problems: &[(Kind, &str, u32)]) -> Seen {
        Seen {
            view: View { path: path.into(), width, theme: Theme::Light },
            at: None,
            status: Some(200),
            title: "Plans".into(),
            height: 9000,
            failed: None,
            problems: problems
                .iter()
                .map(|(kind, text, count)| Problem {
                    kind: *kind,
                    text: (*text).into(),
                    count: *count,
                    to: (*kind == Kind::BrokenLink).then(|| "/login".to_owned()),
                })
                .collect(),
            notes: Vec::new(),
            shot: Some(Shot { jpeg: "/9j/AA".into(), columns: 3, cut: true }),
        }
    }

    fn told(seen: Vec<Seen>) -> ToolOutput {
        let views: Vec<View> = seen.iter().map(|s| s.view.clone()).collect();
        let report = Report { browser: "Chrome/1".into(), seen, ..Report::default() };
        let server = Server { said: "boom at line 3".into(), stopped: None, own: true };
        output((&views, &[]), &report, &server, (Duration::from_millis(1500), 12_000))
    }

    #[test]
    fn each_view_has_its_line_its_problems_and_its_picture() {
        let wide = "the page scrolls sideways";
        let pale = "pale text";
        let out = told(vec![
            seen("/plans", 375, &[(Kind::SidewaysScroll, wide, 1), (Kind::LowContrast, pale, 4)]),
            seen("/plans", 1440, &[(Kind::LowContrast, pale, 4)]),
        ]);
        assert!(!out.is_error);
        assert!(out.content.contains("1. /plans at 375 px, light: HTTP 200, \"Plans\", 9000 px high\n   - the page"));
        assert_eq!(out.content.matches(pale).count(), 1, "told once for the page: {}", out.content);
        assert!(out.content.contains("and 1 listed above") && out.content.contains("Next: fix these"));
        assert!(!out.content.contains("boom"), "nothing failed: the server's words are not needed");
        assert_eq!(
            out.metadata,
            json!({"looked": true, "pages": ["/plans"], "opened": ["/plans"], "widths": [375, 1440], "themes": ["light"], "views": 2,
                   "problems": {"sideways_scroll": 1, "low_contrast": 4}, "browser": "Chrome/1", "duration_ms": 1500,
                   "found": [{"page": "/plans", "at": "375 px, light", "kind": "sideways_scroll", "says": wide},
                             {"page": "/plans", "at": "375 px, light", "kind": "low_contrast", "says": pale}]})
        );
        let labels: Vec<&str> = out.images.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(
            labels[0],
            "1. /plans at 375 px, light, in 3 columns to read from left to right, cut at 6000 of 9000 px"
        );
        assert_eq!((labels.len(), out.images[0].mime.as_str()), (2, "image/jpeg"));
    }

    #[test]
    fn a_dead_link_may_lead_to_another_part_of_the_product() {
        let out = told(vec![seen("/", 375, &[(Kind::BrokenLink, "`a` leads to /login, which answers 404", 1)])]);
        assert!(out.content.contains("make no second page for it"), "{}", out.content);
        assert_eq!(out.metadata["found"][0]["to"], "/login");
    }

    #[test]
    fn a_long_list_ends_in_a_count() {
        let texts: Vec<String> = (0..20).map(|n| format!("problem {n}")).collect();
        let problems: Vec<(Kind, &str, u32)> = texts.iter().map(|t| (Kind::SmallText, t.as_str(), 2)).collect();
        let out = told(vec![seen("/", 375, &problems)]);
        assert!(out.content.contains("problem 11\n") && !out.content.contains("problem 12"));
        assert!(out.content.contains("and more: 16 small text"), "{}", out.content);
        assert_eq!(out.metadata["problems"]["small_text"], 40);
    }

    #[test]
    fn many_long_problems_still_fit_an_agents_memory() {
        let texts: Vec<String> = (0..12).map(|n| format!("problem {n} {}", "x".repeat(450))).collect();
        let problems: Vec<(Kind, &str, u32)> = texts.iter().map(|t| (Kind::SmallText, t.as_str(), 1)).collect();
        let out = told((0..8).map(|n| seen(&format!("/{n}"), 375, &problems)).collect());
        assert!(out.content.len() <= 12_000, "{}", out.content.len());
        assert!(out.content.contains("8. /7 at 375 px") && out.content.contains("look at one page"));
        assert_eq!((out.images.len(), &out.metadata["problems"]["small_text"]), (8, &json!(96)));
        let one = told(vec![seen("/", 375, &problems)]);
        assert!(one.content.contains("problem 11 ") && !one.content.contains("look at one page"));
    }

    #[test]
    fn a_page_that_is_not_there_was_not_looked_at() {
        let mut missing = seen("/plan", 375, &[]);
        missing.status = Some(404);
        let out = told(vec![missing.clone()]);
        assert!(out.is_error && out.metadata.get("looked").is_none() && out.images.len() == 1);
        assert!(out.content.contains("no such page"), "{}", out.content);
        missing.problems = seen("/", 375, &[(Kind::LowContrast, "pale", 1)]).problems;
        let out = told(vec![missing, seen("/", 375, &[])]);
        assert!(!out.is_error && out.metadata["looked"] == true, "the not-found page was looked at on purpose");
        assert!(out.metadata.get("found").is_none(), "it is no page of the project: {}", out.metadata);
        assert_eq!(out.metadata["opened"], json!(["/"]));

        // Seen live: "make the page answer" sent builders to their server, which had answered.
        let mut closed = seen("/servers", 375, &[]);
        closed.status = Some(401);
        let out = told(vec![closed.clone()]);
        assert!(out.is_error && out.content.contains("sign in, then look again. With `sign_in`: "), "{}", out.content);
        // Seen live: who had signed in as the administrator was told to sign in, on a customer's page.
        closed.status = Some(403);
        let out = told(vec![closed]);
        assert!(out.is_error && out.content.contains("sign in as somebody who may see this page"), "{}", out.content);
        assert!(
            out.content.contains("own. With `sign_in`: ") && !out.content.contains("sign in, then"),
            "{}",
            out.content
        );

        let mut down = seen("/", 375, &[]);
        (down.failed, down.shot, down.status) = (Some("net::ERR_EMPTY_RESPONSE".into()), None, None);
        let out = told(vec![down]);
        assert!(out.is_error && out.content.contains("not shown: net::ERR_EMPTY_RESPONSE"));
        assert!(out.content.contains("boom at line 3"), "the server may say why: {}", out.content);
    }
}
