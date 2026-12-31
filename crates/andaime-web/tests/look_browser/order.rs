//! What stands crooked, crowded, twice or in the wrong place.

use crate::rig::{kinds, said, see, view};
use andaime_web::browse::Action;
use andaime_web::browse::look::{Kind, Theme};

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

/// Seen live: five machines for sale, in cards of two sizes and with their buttons at different heights. Only the
/// owner saw it.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn offers_whose_cards_do_not_match_are_named() {
    let report = see([1440, 375].map(|width| view("/offers", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    let [desktop, phone] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
    let uneven = said(desktop, Kind::UnevenCards);
    for what in [
        "the price of \"Small\" stands ",
        "the button of \"Small\" stands ",
        "px higher than that of \"Middle\" beside it",
        "have two sizes: the row of \"Huge\" is ",
        "\"Middle\" has the most in it",
    ] {
        assert!(uneven.contains(what), "`{what}` in {:#?}", desktop.problems);
    }
    assert!(!uneven.contains("div.even"), "all of them have one size there: {uneven}");
    let squeezed = said(desktop, Kind::BrokenWord);
    assert!(squeezed.contains("\"Intel X520, 10 Gbps unmetered\" is squeezed into "), "{:#?}", desktop.problems);
    assert!(said(phone, Kind::UnevenCards).is_empty(), "none stands beside another: {:#?}", phone.problems);
}

/// Seen live: in a window 1,000 px wide nobody could sign in or up, and the tabs had a tiny scroll bar.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn what_is_lost_between_a_phone_and_a_desktop_is_named() {
    let views =
        ["/between", "/between-fine"].iter().flat_map(|p| [375, 1440].map(|width| view(p, width, Theme::Light)));
    let views = views.chain([view("/between-apart", 1440, Theme::Light)]);
    let report = see(views.collect(), Vec::new(), true).await;
    let [phone, desktop, _, fine, apart] = &report.seen[..] else { panic!("{} views", report.seen.len()) };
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
        // Seen live: the menu of a panel is a `details` between its header and its list of pages.
        assert!(said(apart, kind).is_empty(), "{:#?}", apart.problems);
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

/// Seen live: the "not found" page of a panel stood within its own frame, with two bars and two footers.
#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_page_within_the_frame_of_another_is_named() {
    let report = see([1440, 375].map(|width| view("/framed", width, Theme::Light)).to_vec(), Vec::new(), true).await;
    for seen in &report.seen {
        let twice = said(seen, Kind::ShownTwice);
        assert_eq!(twice.matches("stands on the page a second time, as `main").count(), 1, "{}: {twice}", seen.view);
        assert!(!twice.contains("article"), "each card leads somewhere else: {twice}");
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
        let left = said(seen, Kind::PlaceholderText);
        assert!(left.contains("deze mijlpaal") && left.contains("\"schedules.time_unknown\""), "{left}");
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
