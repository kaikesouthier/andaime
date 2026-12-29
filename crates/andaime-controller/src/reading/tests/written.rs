//! What is written down of each request.

use super::*;

#[tokio::test]
async fn each_request_is_written_down() {
    let world = world().await;
    world.read("one", "a.test", "/page?x=1").await.unwrap();
    world.read("two", "a.test", "/page?x=1").await.unwrap();
    stopped(world.read("two", "a.test", "/busy").await);
    let log = String::from_utf8(world.reader.requests().await.unwrap()).unwrap();
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('\t').collect()).collect();
    let short: Vec<(&str, &str, &str, &str)> = lines.iter().map(|l| (l[1], l[2], l[5], l[6])).collect();
    let expected =
        [("a.test", "404", "one", "one-01"), ("a.test", "200", "one", "one-01"), ("a.test", "429", "two", "two-01")];
    assert_eq!(short, expected, "{log}");
    assert_eq!(lines[1][3], "this is /page?x=1".len().to_string());
    assert!(lines[1][7].ends_with("/page?x=1"));
    assert!(lines[0][0].len() == "2026-12-28 00:31:05.250".len() && lines[0][0].starts_with("20"));
}

#[tokio::test]
async fn a_page_that_nobody_got_to_see_is_told_from_one_that_was_read() {
    let world = world().await;
    world.read("one", "a.test", "/page?x=1").await.unwrap();
    stopped(world.read("one", "b.test", "/busy").await);
    let page = |host: &str, path: &str| world.url(host, path).to_string();
    let named =
        [page("a.test", "/page?x=1#row-7"), page("b.test", "/busy"), page("a.test", "/other"), "http://".into()];
    let never = world.reader.never_opened(named.to_vec()).await.unwrap();
    assert_eq!(never, named[1..], "one was refused, one nobody asked for, and one is no address");
    std::fs::remove_file(&world.reader.log).unwrap();
    let never = world.reader.never_opened(named[..1].to_vec()).await.unwrap();
    assert!(never.is_empty(), "it is in the store still");
}

#[test]
fn a_time_as_people_read_it() {
    assert_eq!(clock(0), "1970-01-01 00:00:00.000");
    assert_eq!(clock(1_798_416_665_250), "2026-12-28 00:11:05.250");
}
