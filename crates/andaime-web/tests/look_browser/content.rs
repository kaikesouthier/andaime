//! What a page says and offers: words nobody translated, prices, and actions that lead nowhere.

use crate::rig::{kinds, said, see, view};
use andaime_web::browse::look::{Kind, Theme};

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
            (Kind::Unstyled, "`input#viewers` is drawn in the browser's own blue"),
            (Kind::Unstyled, "`input#yearly` is drawn in the browser's own blue"),
            (Kind::ShownTwice, "`p.none` begins with the words of the heading above it, \"No orders yet\""),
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
