//! What heads the list, and where its lines lead.

use super::*;
use crate::overview::demo::demo;
use crate::overview::tests::spend;
use serde_json::json;

#[test]
fn a_balance_below_its_floor_heads_the_attention_list_while_it_lasts() {
    let v = serde_json::to_value(demo().with_spend(vec![spend(Some(9.8), Some(15.0))])).unwrap();
    let first = &v["attention"][0];
    assert_eq!(first["level"], "warn");
    assert_eq!(first["title"], "the deepseek account's balance is below $15");
    assert!(first["detail"].as_str().unwrap().contains("$9.80"), "{first}");
    assert_eq!(first["links"], json!([{"label": "Open", "href": "/providers"}]));
    assert_eq!(v["attention"].as_array().unwrap().len(), 2, "the alarm, then the demo's one item");
    assert_eq!(v["spend"][0]["balance_shared"], true);
    assert_eq!(v["spend"][0]["balance_floor"], 15.0);
    // Above the floor, unread, or no floor: nothing to warn of.
    for (balance, floor) in [(Some(15.0), Some(15.0)), (None, Some(15.0)), (Some(1.0), None)] {
        let v = serde_json::to_value(demo().with_spend(vec![spend(balance, floor)])).unwrap();
        assert_ne!(v["attention"][0]["title"], "the deepseek account's balance is below $15");
    }
    let v = serde_json::to_value(demo().with_spend(vec![spend(Some(1.0), None)])).unwrap();
    assert!(v["spend"][0].get("balance_floor").is_none(), "no floor: the field is left out");
    assert!(serde_json::to_value(demo()).unwrap().get("spend").is_none(), "no budget: no spend");
}

#[test]
fn an_events_link_opens_a_panel_page_and_overview_is_the_root() {
    let event = |link: &str| EventRow {
        run_id: None,
        id: 1,
        at: 0,
        level: Level::Warn,
        kind: "run".into(),
        subject: "demo".into(),
        title: "A warning".into(),
        detail: String::new(),
        link: link.into(),
    };
    let hrefs = |link: &str| attention_from_event(event(link)).links.into_iter().map(|l| l.href).collect::<Vec<_>>();
    assert_eq!(hrefs("overview"), ["/"]);
    assert_eq!(hrefs("/overview"), ["/"]);
    assert_eq!(hrefs("tasks"), ["/tasks"]);
    assert_eq!(hrefs("/providers/"), ["/providers"]);
    assert!(hrefs("").is_empty());
    assert!(hrefs("no-such-page").is_empty(), "an unknown link is not offered");
}

#[test]
fn rates_print_whole_numbers_plainly() {
    assert_eq!(fmt_rate(6.0), "6");
    assert_eq!(fmt_rate(0.5), "0.5");
}
