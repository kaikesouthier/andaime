//! `look`'s driver and its measuring script against a real Chromium, on the small pages in
//! `tests/pages`: one that is fine, one where everything is wrong, one full of what only looks
//! wrong. Ignored by default, for they need a browser on the machine:
//!
//!   cargo test -p andaime-web --test look_browser -- --ignored
//!
//! `ANDAIME_TEST_BROWSER` names the browser; with `ANDAIME_TEST_PICTURES` set to a folder, every
//! picture is written there to be looked at.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stdout, clippy::indexing_slicing)]

mod common;

use andaime_web::browse::Action;
use andaime_web::browse::look::{Kind, Report, Seen, Theme, View, Visit, look};
use andaime_web::cdp::Cdp;
use base64::Engine as _;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::Instant;
use url::Url;

/// Serves `tests/pages` with clean addresses, as the tool's own static server does.
async fn serve() -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
                let path = path.split('?').next().unwrap_or_default().to_owned();
                let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pages");
                let signed_in =
                    head.lines().any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("session=test-1"));
                let path = if path == "account" && signed_in { "good".to_owned() } else { path };
                let file = [path.clone(), format!("{path}.html")].iter().map(|f| dir.join(f)).find(|f| f.is_file());
                let kind = match file.as_deref().and_then(Path::extension).and_then(|e| e.to_str()) {
                    Some("css") => "text/css",
                    Some("svg") => "image/svg+xml",
                    _ => "text/html; charset=utf-8",
                };
                if path == "account" && !signed_in {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let (status, body) = file.map_or(("404 Not Found", b"<h1>Not here</h1>".to_vec()), |f| {
                    ("200 OK", std::fs::read(f).unwrap())
                });
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    Url::parse(&base).unwrap()
}

fn view(path: &str, width: u32, theme: Theme) -> View {
    View { path: path.into(), width, theme }
}

async fn see(views: Vec<View>, actions: Vec<Action>, full_page: bool) -> Report {
    see_as(&[], views, actions, full_page).await
}

/// [`see`] with these cookies.
async fn see_as(cookies: &[(&str, &str)], views: Vec<View>, actions: Vec<Action>, full_page: bool) -> Report {
    let Some(browser) = common::browser() else { panic!("no browser found: set ANDAIME_TEST_BROWSER") };
    let (mut child, ws, _profile) = common::launch(&browser).await;
    let visit = Visit {
        origin: serve().await,
        views,
        cookies: cookies.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect(),
        wait_for: None,
        actions,
        full_page,
        load_timeout: Duration::from_secs(20),
        deadline: Instant::now() + Duration::from_secs(90),
    };
    let started = Instant::now();
    let report = look(Cdp::new(ws), &visit).await.unwrap();
    println!("{} views in {:?}, {}", report.seen.len(), started.elapsed(), report.browser);
    for seen in &report.seen {
        println!("\n{}: {:?} \"{}\", {} px, {:?}", seen.view, seen.status, seen.title, seen.height, seen.failed);
        for p in &seen.problems {
            println!("  {:?} ×{}: {}", p.kind, p.count, p.text);
        }
        println!("  notes: {:?}", seen.notes);
        if let (Some(shot), Some(dir)) = (&seen.shot, std::env::var_os("ANDAIME_TEST_PICTURES")) {
            let jpeg = base64::engine::general_purpose::STANDARD.decode(&shot.jpeg).unwrap();
            println!("  picture: {} bytes, {} columns, cut: {}", jpeg.len(), shot.columns, shot.cut);
            let name = seen.view.to_string().replace(['/', ' ', ',', '?', '='], "_");
            std::fs::write(Path::new(&dir).join(format!("{name}.jpg")), jpeg).unwrap();
        }
    }
    println!("hosts: {:?}, links left: {}", report.hosts, report.links_left);
    let _ = child.wait().await;
    report
}

fn kinds(seen: &Seen) -> Vec<Kind> {
    seen.problems.iter().map(|p| p.kind).collect()
}

/// What was said about `kind` in a view.
fn said(seen: &Seen, kind: Kind) -> String {
    seen.problems.iter().filter(|p| p.kind == kind).map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_good_page_has_no_problems_on_a_phone_or_a_desktop_by_day_or_night() {
    let views = [375, 1440].into_iter().flat_map(|w| [Theme::Light, Theme::Dark].map(|t| view("/good", w, t)));
    let report = see(views.collect(), Vec::new(), true).await;
    assert_eq!(report.seen.len(), 4);
    for seen in &report.seen {
        assert!(seen.problems.is_empty(), "{}: {:#?}", seen.view, seen.problems);
        assert!(seen.shown() && seen.title == "Tide tables you can read" && seen.at.is_none());
        assert!(seen.shot.as_ref().is_some_and(|s| !s.cut && s.jpeg.starts_with("/9j/") && s.jpeg.len() < 210_000));
    }
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn everything_wrong_with_a_bad_page_is_found_and_named() {
    let report = see(vec![view("/bad", 375, Theme::Light), view("/bad", 1440, Theme::Light)], Vec::new(), true).await;
    let [phone, desktop] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    for seen in [phone, desktop] {
        for (kind, what) in [
            (Kind::FailedRequest, "GET /gone.css answered 404"),
            (Kind::ConsoleError, "ReferenceError: plans is not defined"),
            (Kind::Overlap, "`div.over > p` \"Words that are under other words\""),
            (Kind::Overlap, "\"First button\" and"),
            (Kind::CutText, "`div.tight > p`"),
            (Kind::BrokenImage, "/no-such-picture.png"),
            (Kind::PlaceholderText, "Lorem ipsum"),
            (Kind::PlaceholderText, "[CONFIRM the price]"),
            (Kind::PlaceholderText, "\"undefined\" in `h1"),
            (Kind::Unstyled, "`body > button` \"Buy now\""),
            (Kind::LowContrast, "2.32:1 and needs 4.5:1: `p.pale`"),
            (Kind::NoName, "`select` has no label"),
            (
                Kind::Unstyled,
                "\"First button\" and 1 more are in the browser's own font for controls, not in the page's (Verdana)",
            ),
            (Kind::DefaultLink, "\"A link nobody styled\""),
            (Kind::DeadLink, "\"Start\" leads nowhere"),
            (Kind::MissingAlt, "has no alt text"),
            (Kind::Headings, "2 h1 headings"),
            (Kind::Headings, "an h3 right after an h1"),
            (Kind::SmallText, "9 px"),
            (Kind::LongLines, " characters; 60 to 80 read well"),
        ] {
            assert!(said(seen, kind).contains(what), "{}: {kind:?} `{what}` in {:#?}", seen.view, seen.problems);
        }
        assert!(kinds(seen).is_sorted(), "worst first: {:?}", kinds(seen));
    }
    assert!(said(phone, Kind::SidewaysScroll).contains("941 px past its 375 px"), "{:#?}", phone.problems);
    let narrower = said(desktop, Kind::SidewaysScroll);
    assert!(narrower.starts_with("in a window 1024 px wide"), "it fits on a desktop, and only there: {narrower}");
    assert!(said(phone, Kind::SmallTarget).contains("16×16 px"));
    assert!(said(desktop, Kind::LayoutShift).contains("moved by 300 px"), "{:#?}", desktop.problems);
    // Told once per call and per page, not with every view.
    let once = |kind| [phone, desktop].iter().filter(|s| !said(s, kind).is_empty()).count();
    assert_eq!((once(Kind::BrokenLink), once(Kind::NoFocusStyle)), (1, 1));
    assert!(said(phone, Kind::BrokenLink).contains("/missing-page, which answers 404"));
}

/// Hiding what does not fit ends the scrolling, not the problem: the words are gone.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_page_that_fits_because_it_is_cut_is_no_page_that_fits() {
    let report = see(vec![view("/cut", 375, Theme::Light), view("/cut", 1440, Theme::Light)], Vec::new(), true).await;
    let [phone, desktop] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    assert_eq!(kinds(phone), [Kind::CutText], "{:#?}", phone.problems);
    let told = said(phone, Kind::CutText);
    assert!(told.contains("`p.lead`") && told.contains("the right edge of `main.page`"), "{told}");
    assert!(desktop.problems.is_empty(), "it fits on a desktop: {:#?}", desktop.problems);
}

/// Seen live: a header with one entry too many. Its last button was cut off, "Sign in" stood on two
/// lines, and nothing was said. A row of cards that goes on behind the edge is no such thing.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_bar_with_more_than_fits_is_named() {
    let report = see(vec![view("/fullbar", 1440, Theme::Light)], Vec::new(), true).await;
    let seen = &report.seen[0];
    // In a narrower window what was cut is gone altogether.
    assert_eq!(kinds(seen), [Kind::CutText, Kind::BrokenWord, Kind::LostActions], "{:#?}", seen.problems);
    let cut = said(seen, Kind::CutText);
    assert!(
        cut.contains("\"Create your account\" is cut off by the right edge of `") && !cut.contains("office"),
        "{cut}"
    );
    let broken = said(seen, Kind::BrokenWord);
    assert!(broken.contains("\"Sign in\"") && broken.contains("has more in one row than fits"), "{broken}");
}

/// Seen live: in Portuguese the last entry of a bar that stays at the top lay under the choice of the language, and
/// two looks said that nothing was wrong. What stands in such a bar was left out, for the page goes on under it.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_lies_over_one_another_in_a_bar_that_stays_is_named() {
    let views = [view("/pinned", 1440, Theme::Light), view("/pinned?late", 1440, Theme::Light)];
    let report = see(views.to_vec(), Vec::new(), true).await;
    let [full, late] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    let over = said(full, Kind::Overlap);
    assert!(over.contains("\"Prices of all\"") && over.contains("\"Nederlands\""), "{:#?}", full.problems);
    assert!(!over.contains("goes on under") && !over.contains("in a window"), "{over}");
    // At this width the bar has room, and in a smaller window it has not.
    let over = said(late, Kind::Overlap);
    assert!(
        over.starts_with("in a window 1024 px wide \"Network and speed\" and \"Nederlands\" in the bar"),
        "{:#?}",
        late.problems
    );
    assert_eq!(over.lines().count(), 1, "{over}");
}

/// Letters in a drawing do not wrap, and no layout makes room for them.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn words_that_do_not_fit_a_drawing_are_named() {
    let report = see(vec![view("/drawing", 375, Theme::Light)], Vec::new(), true).await;
    let seen = &report.seen[0];
    assert_eq!(kinds(seen), [Kind::CutText, Kind::SmallText], "{:#?}", seen.problems);
    let small = said(seen, Kind::SmallText);
    assert!(small.contains("is shown so small that its words are only 4.4 px"), "{small}");
    assert!(small.contains("\"Amsterdam\"") && !small.contains("ornament"), "{small}");
    let cut = said(seen, Kind::CutText);
    assert!(
        cut.contains("\"For production workloads and teams\" is cut off by the edge of the drawing `svg.rack`"),
        "{cut}"
    );
    assert!(
        cut.contains("\"For side projects and small apps\" is ") && cut.contains("than the box drawn around it"),
        "{cut}"
    );
}

/// Seen live: a site in three languages whose rules were in English in all of them.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_nobody_translated_is_named() {
    let report = see(vec![view("/mixed", 1440, Theme::Light)], Vec::new(), true).await;
    let seen = &report.seen[0];
    assert_eq!(kinds(seen), [Kind::WrongLanguage], "{:#?}", seen.problems);
    let told = said(seen, Kind::WrongLanguage);
    assert!(told.contains("2 texts in English, though the page says it is in Portuguese"), "{told}");
    assert!(told.contains("\"We may stop") && told.contains("\"Read the full policy.\""), "{told}");
}

/// What looks unfinished at first sight, though nothing about it is broken.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn words_out_of_their_box_or_at_the_edge_of_the_screen_are_named() {
    let report =
        see(vec![view("/rough", 375, Theme::Light), view("/rough", 1440, Theme::Light)], Vec::new(), true).await;
    let [phone, desktop] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    for seen in [phone, desktop] {
        let cut = said(seen, Kind::CutText);
        for what in [
            "\"No room for all of these words\" runs out of its box `p.badge` on the right",
            "runs out of its box `div.low` at the bottom",
        ] {
            assert!(cut.contains(what), "{}: `{what}` in {:#?}", seen.view, seen.problems);
        }
        assert!(
            said(seen, Kind::NoMargin).contains("`h2.flush` \"Plans\" begins at the very edge"),
            "{:#?}",
            seen.problems
        );
        assert!(said(seen, Kind::Unstyled).contains("`fieldset`"), "{:#?}", seen.problems);
    }
    assert!(said(phone, Kind::TallHeader).contains("`header` takes "), "{:#?}", phone.problems);
    assert!(said(desktop, Kind::TallHeader).is_empty());
}

/// Pages of a real project that were passed with "No problem measured", though a person saw at once
/// what was wrong with them.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_a_person_sees_at_once_on_a_crowded_page_is_named() {
    let report =
        see(vec![view("/crowded", 375, Theme::Light), view("/crowded", 1440, Theme::Light)], Vec::new(), true).await;
    let [phone, desktop] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    for seen in [phone, desktop] {
        for (kind, what) in [
            (Kind::GluedText, "\"Servers\" and \"Research Servers\""),
            (Kind::GluedText, "\"Debit card\" and \"iDEAL\""),
            (Kind::BrokenWord, "\"198.51.100.42\" in `dl.facts > dd` is broken over "),
            (Kind::NoPadding, "\"Invoices\" touches the edge of the box `div.box`"),
            (Kind::NoPadding, "\"Choose this plan\" is only 18 px high"),
            (Kind::PlainHeading, "\"Growth\" is a heading in the size, weight and color of plain text"),
            (Kind::MissingFont, "\"Tidebook Sans\" is named first, but the page brings no file for it"),
            (Kind::Unstyled, "\"32.00\" is still 40 px to the side"),
            (Kind::UnevenLines, "\"Read the policy\" in it is taller than a line"),
        ] {
            assert!(said(seen, kind).contains(what), "{}: {kind:?} `{what}` in {:#?}", seen.view, seen.problems);
        }
        assert!(!said(seen, Kind::PlainHeading).contains("Plans"), "{:#?}", seen.problems);
    }
    let columns = said(phone, Kind::HiddenColumns);
    assert!(
        columns.contains("of the 4 columns of the table in `div.wrap`") && columns.contains("\"Status\""),
        "{columns}"
    );
    assert!(said(desktop, Kind::HiddenColumns).is_empty(), "it fits on a desktop");
    assert!(said(phone, Kind::TallHeader).contains("the bars `header` and `nav` take "), "{:#?}", phone.problems);
}

/// The plans of a real project: its heading stood where the first card belongs, for ten hours of work.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn cards_that_stand_crooked_are_named() {
    let report =
        see([1440, 1000, 375].map(|width| view("/cards", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    let heading = "`h2` \"Plans\" takes the place of a card in `section.plans`, so its 3 cards, which fit in one row, stand in two";
    for seen in &report.seen {
        let crooked = said(seen, Kind::UnevenCards);
        // On a phone they stand one below the other anyway.
        assert_eq!(crooked.contains(heading), seen.view.width > 375, "{}: {:#?}", seen.view, seen.problems);
        assert!(crooked.contains("\"For personal projects\" stands in the middle and"), "{}: {crooked}", seen.view);
        assert!(crooked.contains("\"For growing businesses with a shop that…\" begins at the left"), "{crooked}");
        // Seen live: two changes, each right alone, put three plans into the first of three columns.
        let stacked = "the 2 cards in `div.inner` stand one below the other, ";
        let cause = "The columns are on `section.terms`, whose only child is one box around the cards";
        for what in [stacked, cause] {
            assert_eq!(crooked.contains(what), seen.view.width > 375, "{}: {crooked}", seen.view);
        }
        assert!(!crooked.contains("feed"), "a column in the middle is meant to be one: {crooked}");
    }
}

/// Seen live: two looks called a dashboard fine where the credit hung in the middle of its card.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn cards_whose_first_lines_begin_at_different_heights_are_named() {
    let report = see([1440, 375].map(|width| view("/hanging", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    let [desktop, phone] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    let low = said(desktop, Kind::UnevenCards);
    assert!(low.contains("px below `section:nth-of-type(1) > h3` \"Account\" and "), "{:#?}", desktop.problems);
    assert!(low.contains("\"Credit\": let all begin at the same height"), "{low}");
    assert!(!low.contains("\"Events\""), "one line in the middle of an empty card is meant: {low}");
    assert!(said(phone, Kind::UnevenCards).is_empty(), "none stands beside another: {:#?}", phone.problems);
}

/// Seen live: in a window 1,000 px wide nobody could sign in or up, and the tabs had a tiny scroll bar.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_is_lost_between_a_phone_and_a_desktop_is_named() {
    let views =
        ["/between", "/between-fine"].iter().flat_map(|p| [375, 1440].map(|width| view(p, width, Theme::Light)));
    let report = see(views.collect(), Vec::new(), true).await;
    let [phone, desktop, _, fine] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    let lost = said(desktop, Kind::LostActions);
    let names =
        "in a window 1024 or 800 px wide the bar at the top no longer offers \"Sign in\", \"Create an account\", which";
    assert!(lost.contains(names), "{:#?}", desktop.problems);
    let sideways = said(desktop, Kind::SidewaysScroll);
    assert!(
        sideways.contains("in a window 800 px wide the page scrolls sideways, ") && !sideways.contains("1024"),
        "{sideways}"
    );
    let stray = said(desktop, Kind::StrayScroll);
    assert!(stray.contains("`div.tabs` scrolls up and down by ") && stray.contains("`overflow-y: hidden`"), "{stray}");
    // Once per page, and a scroll bar on a phone floats.
    assert!([Kind::LostActions, Kind::StrayScroll].iter().all(|k| said(phone, *k).is_empty()), "{:#?}", phone.problems);
    // A menu button has the rest, and a box with more than it shows is meant to scroll.
    for kind in [Kind::LostActions, Kind::StrayScroll, Kind::SidewaysScroll] {
        assert!(said(fine, kind).is_empty(), "{:#?}", fine.problems);
    }
}

/// Seen live: the cheapest plan cost "€0.00 /hr", and the way to the page stood there as "1. Home 2. Pricing".
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_price_rounded_away_and_a_numbered_way_are_named() {
    let report = see([375, 1440].map(|width| view("/rates", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let zero = said(seen, Kind::ZeroPrice);
        for what in [
            "\"€0.00 /hr\" stands beside \"€4.99 /mo\" in `",
            "\"0,00 € per hour\" stands beside \"1.049,00 € per month\"",
        ] {
            assert!(zero.contains(what), "{}: {zero}\n{:#?}", seen.view, seen.problems);
        }
        assert_eq!(zero.matches("stands beside").count(), 3, "a trial, a gift and a use of nothing are true: {zero}");
        let unstyled = said(seen, Kind::Unstyled);
        assert!(unstyled.contains("`nav.trail` shows the way to this page as a numbered list"), "{:#?}", seen.problems);
        assert_eq!(unstyled.matches("as a numbered list").count(), 1, "{unstyled}");
    }
}

/// Seen live: the repair of such a page gave its heading half of the row, and six plans the other half.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_heading_that_takes_half_the_room_of_its_cards_is_named() {
    let report = see([1440, 375].map(|width| view("/beside", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let crooked = said(seen, Kind::UnevenCards);
        let beside = "\"Offers\" stands beside its 4 cards in `section.offers`, with ";
        assert_eq!(crooked.contains(beside), seen.view.width > 375, "{}: {:#?}", seen.view, seen.problems);
        assert!(!crooked.contains("Story"), "a narrow column for the heading is meant: {crooked}");
    }
}

/// The same page of a real project once its cards stood right: headings of one rank in three sizes, a
/// section shrunk to its words, and on a phone a table of values that say no more whose they are.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn sections_that_do_not_agree_and_cells_without_a_name_are_named() {
    let widths = [1440, 1000, 375];
    let report = see(widths.map(|width| view("/sections", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let (odd, phone) = (said(seen, Kind::UnevenSections), seen.view.width == 375);
        assert!(odd.contains("come in 3 sizes: "), "{}: {:#?}", seen.view, seen.problems);
        assert!(odd.contains("\"Compare plans\" 40 px, ") && odd.contains("\"Plans\" 20 px. "), "{}: {odd}", seen.view);
        assert_eq!(odd.contains("\"What every plan has\" begins"), !phone, "{}: {odd}", seen.view);
        assert!(!odd.contains("\"How you pay\" begins"), "{}: {odd}", seen.view);
        let nameless = said(seen, Kind::NamelessCells);
        let which = "a cell says \"4 GB\" and nothing says for which of \"Entry\", \"Growth\", \"Large\"";
        assert_eq!(nameless.contains(which), phone, "{}: {:#?}", seen.view, seen.problems);
    }
    let fine = see(widths.map(|width| view("/sections-fine", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &fine.seen {
        assert!(seen.problems.is_empty(), "{}: {:#?}", seen.view, seen.problems);
    }
}

/// Seen live: a front page whose right half stayed empty over two sections, that named its two cities
/// in a drawing and in a list below it, and that had some headings at the left and some in the middle.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn an_empty_half_and_things_shown_twice_are_named() {
    let widths = [1440, 1100, 375];
    let report = see(widths.map(|width| view("/halves", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let (odd, phone) = (said(seen, Kind::UnevenSections), seen.view.width == 375);
        assert_eq!(
            odd.contains("from \"Made for small teams\" down to \"Add credit once,"),
            !phone,
            "{}: {odd}",
            seen.view
        );
        assert_eq!(odd.contains("begin at the left, such as \"Made for small teams\""), !phone, "{}: {odd}", seen.view);
        assert!(!odd.contains("Racks for rent") && !odd.contains("\"Begin\""), "{}: {odd}", seen.view);
        assert!(phone || odd.contains("2 stand in the middle, such as \"Two cities\""), "{}: {odd}", seen.view);
        let twice = said(seen, Kind::ShownTwice);
        assert_eq!(twice.contains("both show \"Amsterdam\", \"Lisbon\": show each of them once"), !phone, "{twice}");
    }
    let fine = see(widths.map(|width| view("/halves-fine", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &fine.seen {
        assert!(seen.problems.is_empty(), "{}: {:#?}", seen.view, seen.problems);
    }
}

/// Seen live: pages of a real project on which nothing was broken, and a person saw at once that nobody had
/// finished them.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_sticks_together_or_stands_in_the_wrong_place_is_named() {
    let views = vec![view("/stuck", 1440, Theme::Light), view("/stuck", 375, Theme::Light)];
    let report = see(views, Vec::new(), true).await;
    let [wide, phone] = &report.seen[..] else { panic!("two views") };
    for seen in [wide, phone] {
        let stuck = said(seen, Kind::StuckTogether);
        for pair in [
            "`div.box.alarm` \"De gegevens van de haven konden niet wo…\" and `div.box.details`",
            "beside it are two boxes with no room",
            "\"Vastgeplakt\" in `h3.tight` stands right below the edge of",
            "\"Diepte\" stands 8 px below `input#port` and 17 px above its own field",
            "the heading `h3.tight` \"Vastgeplakt\" stands 2 px below",
        ] {
            assert!(stuck.contains(pair), "{}: no {pair}: {stuck}", seen.view);
        }
        assert!(said(seen, Kind::GluedText).contains("\"Huidig tegoed\" and \"€5.01\""), "{:#?}", seen.problems);
        let torn = said(seen, Kind::BrokenWord);
        assert!(
            torn.contains("\"an de overeenkomst (\" ends a line") && torn.contains("\")\" begins the next"),
            "{torn}"
        );
        assert!(said(seen, Kind::ShownTwice).contains("`ul.dots` has two marks"), "{:#?}", seen.problems);
        assert!(said(seen, Kind::NamelessCells).contains("\"Soort\""), "{:#?}", seen.problems);
        assert!(said(seen, Kind::PlaceholderText).contains("deze mijlpaal"), "{:#?}", seen.problems);
        let words = said(seen, Kind::WrongLanguage);
        assert!(words.contains("\"Sign out\", \"Recent events\" stand in English on a page in Dutch"), "{words}");
        assert!(words.contains("\"€5.01\" is written the English way"), "{words}");
        assert!(said(seen, Kind::ErrorShown).contains("nobody has seen yet"), "{:#?}", seen.problems);
    }
    let stuck = said(wide, Kind::StuckTogether);
    assert!(stuck.contains("\"De gegevens van de server\" in `div.line > span` stands against"), "{stuck}");
    assert!(said(wide, Kind::Stretched).contains("`button.wide` \"Verversen\" is 9"), "{:#?}", wide.problems);
    let lost = said(wide, Kind::OutOfLine);
    assert!(lost.contains("in `p.lost` stands 8 px from the edge"), "{lost}");
    assert!(said(phone, Kind::NoMargin).contains("`div.edge`"), "{:#?}", phone.problems);

    // Whoever did something first may have come to see just that error.
    let press = Action::Click("button.wide".into());
    let after = see(vec![view("/stuck", 1440, Theme::Light)], vec![press], true).await;
    assert!(!kinds(&after.seen[0]).contains(&Kind::ErrorShown), "{:#?}", after.seen[0].problems);
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_only_a_careless_page_has_is_named() {
    let report = see([1440, 375].map(|width| view("/loose", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        for (kind, what) in [
            (Kind::GluedText, "\"Netherlands\" and \"European hub\" ("),
            (Kind::GluedText, "\"Brazil\" and \"South American hub\" ("),
            (Kind::PlaceholderText, "\"/places/nl\" in `p"),
            (Kind::PlaceholderText, "\"{\"error\":{\"code\":\"upstream_error\""),
            (Kind::PlaceholderText, "\"Inline SVG showing\" in `figcaption`"),
            (
                Kind::OutOfLine,
                "the sign and the word of `a.logo` \"Rackworks\" are not in line: the word hangs 8 px lower",
            ),
            (Kind::OutOfLine, "\"Home\" and \"/ Prices\" stand side by side in `ol`, and one hangs 12 px lower"),
            (Kind::OutOfLine, "in the list `ul.perks` the second line of \"A machine of your own"),
            (Kind::OutOfLine, "begin 4 px right of their heading \"Products\": nearly in line with it"),
            (Kind::PlainAction, "\"read how we chose them\" is a link in a sentence"),
            (Kind::FarApart, "130 px lie empty between `input#hours` \"730\" and `input#disks` \"1\", two fields of"),
            (Kind::NamelessCells, "\"2 GB\" and \"20 GB\" stand below each other in `"),
            (Kind::NamelessCells, "` and in 2 more like it, and nothing says what each of them is of"),
        ] {
            assert!(said(seen, kind).contains(what), "{}: {kind:?} `{what}` in {:#?}", seen.view, seen.problems);
        }
        // A phone shows neither all of the menu nor a note from side to side with room beside it.
        let wide = seen.view.width == 1440;
        let past = "\"Create an account\" stands 258 px past the end of `div.bar`, the column of the header";
        assert_eq!(said(seen, Kind::OutOfLine).contains(past), wide, "{}: {:#?}", seen.view, seen.problems);
        let note = "`p.note` \"All prices are in euro and before tax,…\" goes from one side of the screen to the other";
        assert_eq!(said(seen, Kind::NoMargin).contains(note), wide, "{}: {:#?}", seen.view, seen.problems);
    }
}

/// Seen live: the first page behind a sign-in. Its cards had two heights in one row, "Sign out" was a word
/// among others, and "Create your first server" stood there without a button.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_panel_with_dead_ends_is_named() {
    let report = see([1440, 375].map(|width| view("/panel", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let act = said(seen, Kind::PlainAction);
        assert!(act.contains("\"Sign out\" can be pressed but looks like plain text"), "{:#?}", seen.problems);
        assert!(act.contains("begins 16 px to the right of \"ana@example.org\" above it"), "{act}");
        let ends = said(seen, Kind::DeadEnd);
        for what in ["\"No servers\" stands over \"Create your first server", "\"No sites yet\" stands over"] {
            assert!(ends.contains(what), "{}: {ends}", seen.view);
        }
        assert!(!ends.contains("No recent activity"), "nobody can make that happen: {ends}");
        assert!(said(seen, Kind::OutOfLine).contains("the word hangs 6 px lower"), "{:#?}", seen.problems);
        // On a phone the cards stand one below the other, and the menu is no bar at the side.
        let wide = seen.view.width == 1440;
        let cards = "the cards \"Account\" and \"Credit\" stand in one row of `div.boxes`, but one is ";
        assert_eq!(said(seen, Kind::UnevenCards).contains(cards), wide, "{}: {:#?}", seen.view, seen.problems);
        let menu = "the names of the groups in the menu `nav.side` (\"Compute\", \"Account\") are a little larger";
        assert_eq!(said(seen, Kind::PlainHeading).contains(menu), wide, "{}: {:#?}", seen.view, seen.problems);
    }
}

/// Seen live: "Create ticket" beside "New ticket", both to the same form, and a front page whose
/// heading stood at the left over a text and buttons in the middle.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn an_action_offered_twice_and_a_heading_beside_its_text_are_named() {
    let widths = [1440, 375];
    let report = see(widths.map(|width| view("/twins", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let twins = said(seen, Kind::TwinActions);
        let same = "\"New ticket\" stand next to each other and both lead to /tickets/new: keep one";
        assert!(
            twins.contains("\"Create ticket\" and ") && twins.contains(same),
            "{}: {:#?}",
            seen.view,
            seen.problems
        );
        assert!(
            !twins.contains("web-1") && !twins.contains("Prices") && !twins.contains("Read"),
            "{}: {twins}",
            seen.view
        );
        let odd = said(seen, Kind::UnevenSections);
        assert!(
            odd.contains("\"Your island\" stands ") && odd.contains("\"In a box\" stands "),
            "{}: {:#?}",
            seen.view,
            seen.problems
        );
        // The list has room beside it only on a wide screen.
        let list = "\"From zero to running\" begins 354 px to the left of what stands below it, `ol.narrow`";
        assert_eq!(odd.contains(list), seen.view.width == 1440, "{}: {odd}", seen.view);
        let boxes = said(seen, Kind::UnevenCards);
        assert!(boxes.contains("the 2 boxes one below the other in `div.shelf` have their words "), "{boxes}");
        assert!(!odd.contains("\"In the middle\"") && !odd.contains("\"At the left\""), "{}: {odd}", seen.view);
    }
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_sign_in_page_is_not_the_page_that_was_asked_for() {
    let report =
        see(vec![view("/account", 375, Theme::Light), view("/login", 375, Theme::Light)], Vec::new(), true).await;
    let [account, login] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    assert_eq!(
        (kinds(account), account.at.as_deref()),
        (vec![Kind::SignIn], Some("/login")),
        "{:#?}",
        account.problems
    );
    assert!(said(account, Kind::SignIn).contains("not /account"), "{:#?}", account.problems);
    assert!(login.problems.is_empty(), "asked for by its own name: {:#?}", login.problems);

    // With the cookie of a test session it is that page, in every view.
    let views = vec![view("/account", 375, Theme::Light), view("/account", 1440, Theme::Dark)];
    let report = see_as(&[("session", "test-1"), ("lang", "en")], views, Vec::new(), true).await;
    for seen in &report.seen {
        assert_eq!(
            (seen.at.as_deref(), seen.title.as_str(), kinds(seen)),
            (None, "Tide tables you can read", Vec::new()),
            "{seen:#?}"
        );
    }
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_only_looks_wrong_is_no_problem() {
    for page in ["/traps", "/tidy", "/stuck-fine"] {
        let views = [320, 375, 768, 1440].map(|width| view(page, width, Theme::Light));
        let report = see(views.to_vec(), Vec::new(), true).await;
        assert_eq!(report.seen.len(), 4);
        for seen in &report.seen {
            assert!(seen.problems.is_empty(), "{}: {:#?}", seen.view, seen.problems);
            assert!(seen.notes.is_empty(), "it was not measured: {:?}", seen.notes);
        }
    }
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn tall_pages_are_shown_in_columns_and_cut_and_missing_ones_are_not_shown() {
    let views = vec![
        view("/tall", 375, Theme::Light),
        view("/tall", 1440, Theme::Dark),
        view("/app", 375, Theme::Light),
        view("/nope", 800, Theme::Light),
    ];
    let report = see(views, Vec::new(), true).await;
    let shape = |n: usize| report.seen[n].shot.as_ref().map(|s| (s.columns, s.cut));
    assert_eq!((shape(0), shape(1)), (Some((4, true)), Some((2, true))));
    assert!(report.seen[0].height > 12_000, "the height is the page's own: {}", report.seen[0].height);
    assert_eq!(shape(2), Some((3, false)), "what scrolls inside an app's window is shown whole");
    assert!(report.seen[2].height > 3000 && report.seen[2].problems.is_empty(), "{:#?}", report.seen[2]);
    assert_eq!(report.seen[3].status, Some(404));
    assert!(!report.seen[3].shown() && report.seen[3].shot.is_some());
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_page_without_a_viewport_or_anything_to_see() {
    let report = see(vec![view("/old", 375, Theme::Light), view("/blank", 375, Theme::Light)], Vec::new(), true).await;
    let old = &report.seen[0];
    assert!(said(old, Kind::NoViewport).contains("laid out 980 px wide"), "{:#?}", old.problems);
    let hosts: Vec<(&str, bool)> = report.hosts.iter().map(|(h, failed)| (h.as_str(), *failed)).collect();
    assert_eq!(hosts, [("pictures.invalid", true)]);
    let lost = [Kind::FailedRequest, Kind::ConsoleError, Kind::BrokenImage].map(|kind| said(old, kind));
    assert!(lost.iter().all(String::is_empty), "another host may answer elsewhere: {:#?}", old.problems);
    let blank = &report.seen[1];
    assert_eq!(blank.problems[0].kind, Kind::Blank, "{:#?}", blank.problems);
    assert!(said(blank, Kind::ConsoleError).contains("null"), "and why: {:#?}", blank.problems);
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn actions_come_before_the_picture() {
    let actions = vec![
        Action::Type { selector: "#mail".into(), text: "ana@example.org".into(), submit: false },
        Action::Click("form button".into()),
        Action::Wait(Duration::from_millis(100)),
    ];
    let report = see(vec![view("/good", 375, Theme::Light)], actions, false).await;
    let seen = &report.seen[0];
    assert!(seen.shown() && seen.problems.is_empty(), "{:#?}", seen.problems);
    assert_eq!(seen.notes.len(), 3, "{:?}", seen.notes);
    let shot = seen.shot.as_ref().unwrap();
    assert_eq!((shot.columns, shot.cut), (1, false));

    let report =
        see(vec![view("/good", 375, Theme::Light)], vec![Action::Click("#no-such-button".into())], false).await;
    let seen = &report.seen[0];
    let told = format!("{:?} {:?}", seen.failed, seen.notes);
    assert!(told.contains("#no-such-button"), "an action that finds nothing is told: {told}");
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_page_whose_data_comes_later_is_waited_for_but_not_for_ever() {
    let views = vec![
        view("/late", 375, Theme::Light),
        view("/late?never", 375, Theme::Light),
        view("/late?never", 1440, Theme::Light),
    ];
    let started = Instant::now();
    let report = see(views, Vec::new(), true).await;
    assert!(report.seen[0].problems.is_empty(), "{:#?}", report.seen[0].problems);
    for seen in &report.seen[1..] {
        assert_eq!(kinds(seen), [Kind::StillLoading]);
        assert!(said(seen, Kind::StillLoading).contains("`div#orders`"), "{:#?}", seen.problems);
    }
    assert!(started.elapsed() < Duration::from_secs(30), "the second view waits less: {:?}", started.elapsed());
}
