//! Which pages may be read, how many of them, and under which name.

use super::*;

#[tokio::test]
async fn every_request_carries_the_one_name_and_nothing_of_who_asked() {
    let world = world().await;
    world.read("one", "a.test", "/1").await.unwrap();
    world.read("two", "a.test", "/packed").await.unwrap();
    for asked in world.asked() {
        assert_eq!(asked.headers[header::USER_AGENT], AGENT, "{}", asked.target);
        let mut names: Vec<&str> = asked.headers.keys().map(header::HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["accept", "accept-encoding", "host", "user-agent"]);
    }
    let packed = world.read("one", "a.test", "/packed").await.unwrap();
    assert_eq!((text(&packed).as_str(), packed.from_store), ("unpacked", true));
}

#[tokio::test]
async fn only_the_sites_of_the_project_are_asked() {
    let world = world().await;
    let no = world.read("one", "elsewhere.test", "/").await.unwrap_err();
    assert_eq!(no.code(), "not_on_the_list");
    assert!(no.told().contains("a.test"), "{}", no.told());
    assert_eq!(world.read("three", "a.test", "/").await.unwrap_err(), No::NotYet);
    world.reader.allow("three", &[]);
    assert_eq!(world.read("three", "a.test", "/").await.unwrap_err().code(), "not_on_the_list");
    let file = Url::parse("file:///etc/passwd").unwrap();
    assert_eq!(world.reader.read(&file, &who("one"), PATIENCE).await.unwrap_err().code(), "bad_address");
    assert!(world.asked().is_empty());
    assert_eq!(
        world.reader.record().not_listed,
        BTreeMap::from([("a.test".to_owned(), 1), ("elsewhere.test".to_owned(), 1)])
    );
}

#[tokio::test]
async fn a_name_that_leads_into_our_own_network_is_not_followed() {
    let world = world().await;
    let sections = BTreeMap::from([("open".to_owned(), world.section.clone())]);
    let limit = settings::checked(&sections).unwrap().remove(0);
    let strict = How { private: false, ..how() };
    let reader = Reader::open(limit, world.dir.path(), world.store.clone(), strict, &Turns::default()).await;
    let reader = Arc::new(reader.unwrap());
    reader.allow("one", &[format!("a.test:{}", world.port)]);
    let got = reader.read(&world.url("a.test", "/1"), &who("one"), PATIENCE).await;
    assert!(got.is_err(), "{got:?}");
    assert!(world.asked().is_empty());
}

#[tokio::test]
async fn a_site_is_asked_for_so_many_pages_and_no_more_whoever_asks() {
    let mut world = strict_world(4).await;
    // Both at once, for more than there are.
    let reads = (0..6).map(|n| {
        let project = if n % 2 == 0 { "one" } else { "two" };
        let url = world.url("a.test", &format!("/{n}"));
        let reader = Arc::clone(&world.reader);
        async move { reader.read(&url, &who(project), PATIENCE).await }
    });
    let got = futures::future::join_all(reads).await;
    let spent = No::Spent { host: "a.test".into(), most: 4 };
    assert_eq!(got.iter().filter(|got| got.as_ref().is_err_and(|no| *no == spent)).count(), 2, "{got:?}");
    let pages = world.pages("a.test");
    assert_eq!(pages.len(), 4, "its robots.txt is none of them");
    let site = world.of("a.test");
    assert_eq!((site.pages, site.sent, site.held_back), (Some(4), 5, 2));

    // Neither a new start nor a release makes it more, and what was read is still there.
    world.restart().await;
    world.reader.release(Some("a.test"), None).await;
    assert_eq!(world.read("one", "a.test", "/more").await.unwrap_err(), spent);
    assert!(world.read("two", "a.test", &pages[0]).await.unwrap().from_store);
    assert_eq!(world.pages("a.test").len(), 4);
    assert!(spent.told().contains("it was asked for 4") && spent.code() == "no_pages_left");
    assert!(world.read("one", "b.test", "/1").await.is_ok(), "each site has its own");
}

#[tokio::test]
async fn a_page_that_leads_on_or_is_not_there_counts_once() {
    let mut world = strict_world(3).await;
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/moved").await.unwrap().page.said.status, 302);
        assert_eq!(world.read("two", "a.test", "/gone").await.unwrap().page.said.status, 404);
        world.restart().await;
    }
    assert_eq!((world.pages("a.test"), world.of("a.test").pages), (vec!["/moved".into(), "/gone".into()], Some(2)));
    // One that broke counts as well, and is asked for again only while there are any left.
    assert_eq!(world.read("one", "a.test", "/broken").await.unwrap().page.said.status, 500);
    assert_eq!(world.read("one", "a.test", "/broken").await.unwrap_err().code(), "no_pages_left");
}

#[tokio::test]
async fn nothing_but_web_pages_is_passed_on() {
    let mut world = strict_world(20).await;
    for _ in 0..2 {
        for (path, is) in [("/data.pdf", "`application/pdf`"), ("/untyped", "without a type"), ("/fw.bin", "no text")] {
            let no = world.read("one", "a.test", path).await.unwrap_err();
            assert!(no.code() == "not_a_web_page" && no.told().contains(is), "{no:?}");
        }
        world.restart().await;
    }
    assert_eq!(world.pages("a.test"), ["/data.pdf", "/untyped", "/fw.bin"], "each once");
    assert_eq!(text(&world.read("one", "a.test", "/page").await.unwrap()), "this is /page");
    let accepts = |a: &Asked| a.headers[header::ACCEPT].to_str().unwrap().contains("*/*");
    let asked = world.asked();
    assert!(asked.iter().all(|a| accepts(a) == (a.target == "/robots.txt")), "{asked:?}");
    let log = String::from_utf8(world.reader.requests().await.unwrap()).unwrap();
    let dropped = log.lines().find(|line| line.ends_with("/data.pdf")).unwrap();
    assert!(dropped.contains("\t200 dropped: `application/pdf`\t0\t"), "{dropped}");

    // Without the rule they are pages like any other, and one that was dropped is fetched after all.
    world.section.web_pages_only = false;
    world.restart().await;
    assert_eq!(text(&world.read("one", "a.test", "/data.pdf").await.unwrap()), "%PDF");
}

#[tokio::test]
async fn a_file_that_is_no_web_page_is_not_read_to_its_end() {
    let world = strict_world(20).await;
    // It would go on for ever: the headers are enough.
    let no = world.read("one", "a.test", "/endless.zip").await.unwrap_err();
    assert_eq!(no.code(), "not_a_web_page", "{no:?}");
    assert!(world.read("one", "a.test", "/page").await.is_ok());
}
