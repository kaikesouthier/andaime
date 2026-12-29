//! A site is asked one page at a time, with a pause, whoever asks.

use super::*;

#[tokio::test]
async fn a_site_is_asked_one_page_at_a_time_with_a_pause_whoever_asks() {
    let world = world().await;
    let paths: Vec<String> = (0..6).map(|n| format!("/{n}")).collect();
    let mut reads = Vec::new();
    for (n, path) in paths.iter().enumerate() {
        let (reader, url) = (Arc::clone(&world.reader), world.url("a.test", path));
        let asks = who(if n % 2 == 0 { "one" } else { "two" });
        reads.push(tokio::spawn({
            let url = url.clone();
            async move { reader.read(&url, &asks, PATIENCE).await }
        }));
        // The next one comes once this one has its place.
        while !lock(&world.reader.asked).contains_key(url.as_str()) && !world.pages("a.test").contains(path) {
            tokio::time::sleep(ms(1)).await;
        }
    }
    for (n, got) in futures::future::join_all(reads).await.into_iter().enumerate() {
        assert_eq!(text(&got.unwrap().unwrap()), format!("this is /{n}"));
    }
    let asked = world.asked();
    assert_eq!(asked[0].target, "/robots.txt");
    assert_eq!(world.pages("a.test"), paths);
    one_by_one(&asked, SECOND);
    let site = world.of("a.test");
    assert_eq!((site.sent, site.from_store, site.waiting, site.failed), (7, 0, 0, 0));
}

#[tokio::test]
async fn one_site_does_not_wait_for_another() {
    let world = world().await;
    let began = Instant::now();
    let both = futures::future::join(world.read("one", "a.test", "/1"), world.read("one", "b.test", "/1"));
    let (a, b) = both.await;
    assert!(a.is_ok() && b.is_ok());
    let asked = world.asked();
    let first = |host: &str| asked.iter().find(|a| a.host == host).unwrap().from - began;
    assert!(first("a.test") < SECOND && first("b.test") < SECOND, "{asked:?}");
}

#[tokio::test]
async fn a_page_is_fetched_once_and_given_to_every_project() {
    let mut world = world().await;
    let (a, b) = futures::future::join(world.read("one", "a.test", "/p"), world.read("two", "a.test", "/p")).await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((text(&a), a.from_store != b.from_store), (text(&b), true), "one of them fetched it");
    assert!(world.read("two", "a.test", "/p#part").await.unwrap().from_store);
    world.restart().await;
    assert!(world.read("one", "a.test", "/p").await.unwrap().from_store);
    assert_eq!(world.pages("a.test"), ["/p"]);
    let site = world.of("a.test");
    assert_eq!((site.sent, site.from_store), (2, 3));

    // What may be another the next time is not kept.
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/broken").await.unwrap().page.said.status, 500);
    }
    assert_eq!(world.pages("a.test"), ["/p", "/broken", "/broken"]);
}

#[tokio::test]
async fn a_site_that_asks_for_a_pause_gets_it() {
    let world = world().await;
    assert_eq!(world.read("one", "a.test", "/later").await.unwrap().page.said.status, 503);
    world.read("one", "a.test", "/page").await.unwrap();
    let asked = world.asked();
    let [.., later, page] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(page.from - later.from >= ms(1000), "a second as the site means it");
}

#[tokio::test]
async fn what_a_robots_txt_asks_for_is_kept_to() {
    let mut world = world().await;
    let robots = "User-agent: *\nDisallow: /search\nCrawl-delay: 2\n\nUser-agent: OtherBot\nDisallow: /\n";
    *world.sites.robots.lock().unwrap() = Some(robots.into());
    for _ in 0..2 {
        let no = world.read("one", "a.test", "/search?q=x").await.unwrap_err();
        assert_eq!(no, No::Robots { host: "a.test".into(), path: "/search?q=x".into() });
    }
    assert_eq!(world.pages("a.test"), Vec::<String>::new(), "it was never asked for");
    world.read("one", "a.test", "/1").await.unwrap();
    world.restart().await;
    world.read("two", "a.test", "/2").await.unwrap();
    let asked = world.asked();
    assert_eq!(asked.iter().filter(|a| a.target == "/robots.txt").count(), 1);
    one_by_one(&asked, SECOND * 2);
    let site = world.of("a.test");
    assert_eq!((site.robots, site.crawl_delay_secs), (2, Some(2.0)));
}

#[tokio::test]
async fn a_shorter_delay_of_the_site_does_not_shorten_the_owners() {
    let mut world = world().await;
    world.section.hosts.insert("a.test".into(), 3);
    world.restart().await;
    *world.sites.robots.lock().unwrap() = Some("User-agent: TableBot\nCrawl-delay: 1\n".into());
    world.read("one", "a.test", "/1").await.unwrap();
    world.read("one", "a.test", "/2").await.unwrap();
    one_by_one(&world.asked(), SECOND * 3);
}

#[tokio::test]
async fn who_does_not_wait_finds_the_page_later() {
    let world = world().await;
    world.read("one", "a.test", "/1").await.unwrap();
    let url = world.url("a.test", "/2");
    let no = world.reader.read(&url, &who("one"), ms(1)).await.unwrap_err();
    assert!(matches!(no, No::Waiting { before: 0, .. }), "{no:?}");
    assert!(no.only_waits());
    let began = Instant::now();
    while world.pages("a.test").len() < 2 {
        assert!(began.elapsed() < PATIENCE);
        tokio::time::sleep(ms(20)).await;
    }
    tokio::time::sleep(ms(100)).await;
    assert!(world.read("two", "a.test", "/2").await.unwrap().from_store);
    assert_eq!(world.pages("a.test"), ["/1", "/2"]);
}

#[tokio::test]
async fn two_limits_ask_the_same_site_one_after_the_other() {
    let world = world().await;
    let turns = Turns::default();
    let mut readers = Vec::new();
    for (name, project) in [("tables", "one"), ("makers", "two")] {
        let section = ReadingSection { projects: vec![project.into()], ..world.section.clone() };
        let limit = settings::checked(&BTreeMap::from([(name.to_owned(), section)])).unwrap().remove(0);
        let reader = Reader::open(limit, world.dir.path(), world.store.clone(), how(), &turns).await.unwrap();
        reader.allow(project, &[format!("a.test:{}", world.port)]);
        readers.push((Arc::new(reader), who(project)));
    }
    let reads = (0..6).map(|n| {
        let (reader, asks) = &readers[n % 2];
        let url = world.url("a.test", &format!("/{n}"));
        async move { reader.read(&url, asks, PATIENCE).await.map(|_| ()) }
    });
    for got in futures::future::join_all(reads).await {
        got.unwrap();
    }
    let asked = world.asked();
    assert_eq!(asked.len(), 8, "six pages, and its robots.txt for each limit");
    one_by_one(&asked, SECOND);
}
