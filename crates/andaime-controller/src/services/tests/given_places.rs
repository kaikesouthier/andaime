//! The places of a service: one call has one, until it ends and its place is tidied up.

use super::*;

#[tokio::test]
async fn a_place_is_one_calls_until_it_ends_and_is_tidied_up() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    let mine = w.get(&one, "api/.place").await;
    assert_eq!((mine.status, mine.json()), (200, json!({"place": 1, "ids": "9100-9119", "until": places::UNTIL})));
    assert_eq!(w.get(&one, "api/.place").await.json(), mine.json(), "asked again, the same");
    let uses = w.uses();
    assert_eq!((uses.places, uses.places_taken), (1, 1));

    let none = w.get(&two, "api/.place").await;
    assert_eq!(none.refusal(), (503, "no_free_place".into()));
    assert!(none.headers.contains_key("retry-after"));
    assert_eq!(w.ask("POST", &two, "api/.place").await.refusal(), (405, "bad_method".into()));
    assert_eq!(w.ask("DELETE", &two, "api/.place").await.json(), json!({"given_back": false}), "it has none");

    // One waits while the other ends: it gets the place, tidied up.
    let (_, ()) = tokio::join!(w.get(&two, "api/.place"), w.end("builder-01.1.1.0"));
    until("the other call gets it", async || w.get(&two, "api/.place").await.status == 200).await;
    assert_eq!(w.get(&two, "api/.place").await.json(), mine.json());
    let url = w.config.services["api"].url.clone();
    assert_eq!(released(&scripts), [format!("1 9100-9119 api {url}")]);

    // Given back early, it is no longer the call's.
    assert_eq!(w.ask("DELETE", &two, "api/.place").await.json(), json!({"given_back": true}));
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 2);
    assert_eq!(w.asked(), 0, "none of this is the service's business");
}

/// Seen live: three workers stood behind a wall of their own. Each new server took three minutes there to turn out
/// unreachable, and those who wrote tests for them gave up.
#[tokio::test]
async fn a_place_is_refused_where_it_cannot_be_reached() {
    let places = "[[services.api.places]]\nids = '1-9'\n";
    let mut w = world(&format!("workers = ['w-77']\n{places}")).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.place").await.refusal(), (403, "not_from_here".into()));
    assert_eq!(w.uses().places_taken, 0);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201, "the service itself is there for all");
    assert_eq!(w.services.place_workers("mine"), Some(["w-77".to_owned()].into()));
    assert_eq!(w.services.place_workers("other"), None);

    let own = w.worker.clone();
    let mut w = world(&format!("workers = ['{own}']\n{places}")).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
}

#[tokio::test]
async fn a_place_that_cannot_be_tidied_up_is_not_given_out() {
    let (log, _guard) = Log::start();
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let broken = scripts.path().join("broken");
    std::fs::write(&broken, "").unwrap();
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
    w.end("builder-01.1.1.0").await;
    until("it was tried often", async || released(&scripts).len() >= 5).await;
    assert_eq!(w.get(&two, "api/.place").await.refusal(), (503, "no_free_place".into()));
    let told = async |w: &World| w.hub.store().notable_events_of(vec!["service".into()], 50).await.unwrap();
    let events = told(&w).await;
    assert_eq!(events.len(), 1, "the owner hears of it once: {events:?}");
    assert!(events[0].title.contains("Place 1 of api"), "{events:?}");
    // The program printed the key.
    assert!(events[0].detail.contains("Authorization: ****"), "{events:?}");

    std::fs::remove_file(&broken).unwrap();
    until("the other call gets it", async || w.get(&two, "api/.place").await.status == 200).await;
    assert_eq!(told(&w).await.len(), 1);
    let written = w.written().await;
    assert!(!holds(&written, SECRET) && !log.text().contains(SECRET));
}

#[tokio::test]
async fn a_restart_forgets_no_place() {
    let (mut w, scripts) = world_with_places(&["9100-9119", "9120-9139"]).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.json()["place"], 1);
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
    w.restart().await;
    // The calls go on: their addresses hold, and so do their places.
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201);
    assert_eq!(w.uses().allowed, 1);
    assert!(released(&scripts).is_empty());

    // One ends while nobody looks after the places.
    w.stop().await;
    w.end("builder-01.1.1.0").await;
    w.restart().await;
    until("its place is free", async || w.uses().places_taken == 1).await;
    assert_eq!(released(&scripts).len(), 1);
    assert_eq!(w.uses().allowed, 1, "the counts are there as well");
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
}

#[tokio::test]
async fn a_worker_that_stays_away_loses_the_places_of_its_calls() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let token = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/.place").await.status, 200);
    w.hub.hears_nothing(100);
    tokio::time::sleep(ms(150)).await;
    assert_eq!(w.uses().places_taken, 1, "not at once: it may come back");
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 1);
    // It comes back with the call still running, which must not go on in a place it lost.
    w.session = w.hub.attach(&w.worker, relays());
    assert_eq!(w.get(&token, "api/api/x").await.refusal(), (409, "place_taken_back".into()));
    assert_eq!(w.get(&token, "api/.place").await.refusal(), (409, "place_taken_back".into()));
    w.restart().await;
    assert_eq!(w.get(&token, "api/api/x").await.refusal().0, 409, "after a restart too");
    assert_eq!(w.asked(), 0);
}

#[tokio::test]
async fn a_place_waits_for_what_its_call_still_asks() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let token = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/.place").await.status, 200);
    // The caller hangs up on a slow request, and its call ends.
    let asked = tokio::time::timeout(ms(150), w.get(&token, "api/api/hang")).await;
    assert!(asked.is_err());
    w.end("builder-01.1.1.0").await;
    tokio::time::sleep(ms(150)).await;
    assert!(released(&scripts).is_empty(), "what is on its way could still make something in it");
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 1);
}

#[tokio::test]
async fn places_without_a_program_are_free_at_once() {
    let mut w = world("[[services.api.places]]\nids = '1'\n").await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
    w.end("builder-01.1.1.0").await;
    until("the other gets it", async || w.get(&two, "api/.place").await.status == 200).await;
}
