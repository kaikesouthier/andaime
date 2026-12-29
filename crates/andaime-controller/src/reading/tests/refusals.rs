//! A site that refuses or does not answer is left alone.

use super::*;

#[tokio::test]
async fn a_site_that_refuses_is_left_alone_until_it_is_released() {
    for (path, says) in [("/busy", "429"), ("/forbidden", "403"), ("/check", "bot check")] {
        let mut world = world().await;
        world.read("one", "a.test", "/kept").await.unwrap();
        // The one that is refused, and others that wait behind it.
        let refused = world.read("one", "a.test", path);
        let behind = async {
            tokio::time::sleep(ms(20)).await;
            world.read("two", "a.test", "/behind").await
        };
        let (refused, behind) = futures::future::join(refused, behind).await;
        assert!(stopped(refused).contains(says));
        assert!(stopped(behind).contains(says), "for both projects");
        world.restart().await;
        stopped(world.read("two", "a.test", "/more").await);
        assert!(world.read("two", "a.test", "/kept").await.unwrap().from_store, "what was read stays");
        assert!(world.read("two", "b.test", "/other").await.is_ok(), "the other sites go on");
        assert_eq!(world.pages("a.test"), ["/kept", path]);
        let site = world.of("a.test");
        assert_eq!((site.refused, site.held_back), (1, 2));
        assert!(site.stopped.unwrap().url.ends_with(path));

        assert_eq!(world.reader.release(Some("b.test"), None).await.again, ["b.test"]);
        stopped(world.read("two", "a.test", "/more").await);
        assert_eq!(world.reader.release(None, Some(3)).await.again, ["a.test"]);
        world.restart().await;
        assert!((world.of("a.test").every_secs - 0.6).abs() < 1e-9, "the owner's three seconds");
        world.read("two", "a.test", "/more").await.unwrap();
        world.read("two", "a.test", "/again").await.unwrap();
        let last: Vec<Asked> = world.asked().into_iter().filter(|a| a.host == "a.test").rev().take(2).collect();
        assert!(last[0].from - last[1].from + ms(40) >= SECOND * 3);
        assert_eq!(world.of("a.test").stopped, None);
    }
}

#[tokio::test]
async fn a_site_that_cannot_be_reached_is_left_alone() {
    let world = world().await;
    let url = Url::parse("http://closed.test:1/page").unwrap();
    // Some systems try a closed port for two seconds before they say so.
    let sections = BTreeMap::from([("patient".to_owned(), world.section.clone())]);
    let limit = settings::checked(&sections).unwrap().remove(0);
    let patient = How { connect: ms(8000), answer: ms(20_000), ..how() };
    let world = World {
        reader: Arc::new(
            Reader::open(limit, world.dir.path(), world.store.clone(), patient, &Turns::default()).await.unwrap(),
        ),
        ..world
    };
    world.allow();
    let one = who("one");
    let read = || world.reader.read(&url, &one, PATIENCE);
    assert!(stopped(read().await).starts_with("it does not connect"));
    stopped(read().await);
    let site = world.of("closed.test");
    assert_eq!((site.sent, site.refused, site.held_back), (1, 1, 1));
}

#[tokio::test]
async fn a_site_that_answers_nothing_three_times_is_left_alone() {
    let world = world().await;
    for _ in 0..2 {
        let no = world.read("one", "a.test", "/hang").await.unwrap_err();
        assert_eq!(no.code(), "no_answer", "{no:?}");
    }
    assert!(world.read("one", "a.test", "/page").await.is_ok());
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/hang").await.unwrap_err().code(), "no_answer");
    }
    assert!(stopped(world.read("one", "a.test", "/hang").await).starts_with("3 requests in a row"));
    assert_eq!(world.of("a.test").failed, 5);
}

#[tokio::test]
async fn a_refusal_that_is_final_outlives_every_release() {
    for (path, says) in [
        ("/busy", "429"),
        ("/forbidden", "403"),
        ("/check", "bot check"),
        ("/check-as-a-page", "bot check"),
        ("/members", "401"),
        ("/to-login", "sign-in page"),
        ("/form", "sign-in page"),
    ] {
        let mut world = strict_world(20).await;
        world.read("one", "a.test", "/kept").await.unwrap();
        assert!(stopped(world.read("one", "a.test", path).await).contains(says), "{path}");
        for host in [Some("a.test"), None] {
            let released = world.reader.release(host, Some(5)).await;
            assert_eq!(released, Released { again: vec![], closed: vec!["a.test".into()] });
        }
        world.restart().await;
        let no = world.read("two", "a.test", "/more").await.unwrap_err();
        assert!(matches!(no, No::Stopped { for_good: true, .. }), "{no:?}");
        assert!(world.read("two", "a.test", "/kept").await.unwrap().from_store, "what was read stays");
        assert_eq!(world.pages("a.test"), ["/kept", path]);
        assert!(world.of("a.test").stopped.unwrap().refused);
    }
}

#[tokio::test]
async fn a_site_that_only_gave_no_answer_can_be_released_all_the_same() {
    let world = strict_world(20).await;
    for _ in 0..3 {
        world.read("one", "a.test", "/hang").await.unwrap_err();
    }
    assert!(!world.of("a.test").stopped.unwrap().refused);
    assert_eq!(world.reader.release(None, None).await.again, ["a.test"]);
    assert!(world.read("one", "a.test", "/page").await.is_ok());
}

#[tokio::test]
async fn a_sign_in_is_no_refusal_where_that_was_not_asked_for() {
    let world = world().await;
    for (path, status) in [("/members", 401), ("/to-login", 302), ("/form", 200)] {
        assert_eq!(world.read("one", "a.test", path).await.unwrap().page.said.status, status);
    }
    assert_eq!(world.of("a.test").pages, None);
}
