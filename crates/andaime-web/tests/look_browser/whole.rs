//! Whole pages: good ones, a bad one, and ones that come late, that are something else or that show nothing.

use crate::rig::{kinds, said, see, see_as, see_signed_in, view};
use andaime_web::browse::Action;
use andaime_web::browse::look::{Kind, Theme};
use std::time::Duration;
use tokio::time::Instant;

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

/// Seen live: a third of the agents that looked at the pages of a panel were turned away, up to four times in a row,
/// with the cookie of a session that the server they had started did not know.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn who_signs_in_once_sees_every_page_behind_it() {
    let form = |mail: &str| {
        vec![
            Action::Type { selector: "#mail".into(), text: mail.into(), submit: false },
            Action::Click("button[type=submit]".into()),
        ]
    };
    let views = || vec![view("/account", 375, Theme::Light), view("/account?tab=2", 1440, Theme::Dark)];
    let report = see_signed_in("/signin", form("ana@example.com"), views()).await;
    assert_eq!(report.seen.len(), 2, "{:#?}", report.seen);
    for seen in &report.seen {
        assert_eq!((seen.title.as_str(), kinds(seen)), ("Tide tables you can read", Vec::new()), "{seen:#?}");
    }

    let report = see_signed_in("/signin", form("nobody@example.com"), views()).await;
    let [refused] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    assert!(!refused.shown() && refused.failed.as_deref().is_some_and(|why| why.contains("no page was opened")));
    assert!(said(refused, Kind::SignIn).contains("still at /signin, which says: Sign in to Tidebook"), "{refused:#?}");

    let missing = vec![Action::Click("#send".into())];
    let report = see_signed_in("/signin", missing, views()).await;
    assert!(report.seen[0].notes.iter().any(|note| note.contains("no element matches `#send`")), "{:#?}", report.seen);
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
