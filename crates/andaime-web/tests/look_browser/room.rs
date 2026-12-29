//! What is cut, lies over something else or does not fit where it stands.

use crate::rig::{kinds, said, see, view};
use andaime_web::browse::look::{Kind, Theme};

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
