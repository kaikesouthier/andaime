//! A check that reads only what was read before.

use super::*;

const HOUR: i64 = 3600 * 1000;

impl World {
    async fn stored(&self, project: &str, host: &str, path: &str) -> Result<Read, No> {
        self.reader.stored_only(&self.url(host, path), &who(project)).await
    }

    /// The answer of the site at `path` was kept so long ago.
    async fn was_kept(&self, path: &str, status: u16, hours: i64) {
        let said = kept::Said {
            url: self.url("a.test", path).into(),
            status,
            location: (status == 302).then(|| self.url("a.test", "/p").into()),
            content_type: Some("text/html".into()),
            dropped: None,
            at: now_ms() - hours * HOUR,
        };
        self.reader.kept.put(&Page { said, body: "old".into() }).await;
    }
}

fn not_stored(got: Result<Read, No>) -> u64 {
    match got {
        Err(No::NotStored { days, .. }) => days,
        other => panic!("not missing: {other:?}"),
    }
}

#[tokio::test]
async fn who_asks_only_the_store_sends_nothing_to_a_site() {
    let world = world().await;
    assert_eq!(not_stored(world.stored("one", "a.test", "/p").await), 30);
    assert!(world.asked().is_empty());
    world.read("one", "a.test", "/p").await.unwrap();
    let read = world.stored("two", "a.test", "/p#entry").await.unwrap();
    assert_eq!((text(&read).as_str(), read.from_store), ("this is /p", true));
    assert!(matches!(world.stored("one", "elsewhere.test", "/").await, Err(No::NotListed { .. })));

    // A site that is left alone does not matter to who asks nothing of it.
    stopped(world.read("one", "a.test", "/busy").await);
    stopped(world.read("one", "a.test", "/q").await);
    assert!(world.stored("one", "a.test", "/p").await.is_ok());
    not_stored(world.stored("one", "a.test", "/q").await);
    assert_eq!(world.pages("a.test"), ["/p", "/busy"]);
}

#[tokio::test]
async fn an_old_answer_that_is_no_page_is_told_from_the_store_as_long_as_a_page() {
    let world = world().await;
    for (path, status, days, there) in
        [("/moved-on", 302, 20, true), ("/lost", 404, 29, true), ("/page", 200, 29, true), ("/older", 200, 31, false)]
    {
        world.was_kept(path, status, days * 24).await;
        let got = world.stored("one", "a.test", path).await;
        assert_eq!(got.as_ref().map(|read| read.page.said.status).ok(), there.then_some(status), "{path}");
        if !there {
            not_stored(got);
        }
    }
    assert!(world.asked().is_empty());
    // Who can have the site asked again gets what it says today.
    assert_eq!(text(&world.read("one", "a.test", "/lost").await.unwrap()), "this is /lost");
}
