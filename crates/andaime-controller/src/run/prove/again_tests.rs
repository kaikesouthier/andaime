//! What was given up, and when it is tried again.

use super::*;
use crate::run::prove::loop_tests::{Loop, asked_for};
use andaime_store::TaskState;

impl Loop {
    /// The machine gives `id` up.
    async fn gives_up(&self, id: &str) {
        let end =
            End { why: "no".into(), title: format!("{id} rests"), details: String::new(), waiting: String::new() };
        self.prover.rest(&self.row(id).await, end).await.unwrap();
        assert_eq!(self.row(id).await.state, OutcomeState::Stuck);
    }

    async fn rests(&self, id: &str) -> Rest {
        Rest::of(&self.kit.ctx, &self.row(id).await).await.unwrap().unwrap()
    }

    /// `minutes` pass since `id` was given up.
    async fn waits(&self, id: &str, minutes: u32) {
        let mut rest = self.rests(id).await;
        rest.at -= i64::from(minutes) * MINUTE_MS;
        let text = serde_json::to_string(&rest).unwrap();
        self.kit.ctx.store.set_meta(&key(&self.row(id).await), &text).await.unwrap();
    }

    async fn is_stuck(&self, id: &str) -> bool {
        self.row(id).await.state == OutcomeState::Stuck
    }

    async fn news(&self, title: &str) -> bool {
        self.kit.ctx.store.recent_events(50).await.unwrap().iter().any(|e| e.title == title)
    }
}

/// Seen live: seven outcomes were stuck for up to 26 hours, 23 builders had nothing to do, and one click
/// of the owner each would have set them going.
#[tokio::test]
async fn what_is_stuck_is_tried_again_by_itself_after_longer_and_longer_pauses() {
    let mut l = Loop::new(&["A"]).await;
    let first = l.look().await.remove(0).task.id;
    l.merge(&first).await;
    let piece = l.look().await.remove(0).task.id;
    l.kit.ctx.store.set_task_state(&piece, TaskState::Replaced, None).await.unwrap();
    for (n, minutes) in [(1, 30), (2, 60), (3, 120), (4, 240), (5, 480), (6, 480)] {
        l.gives_up("A").await;
        assert_eq!((l.rests("A").await.times, pause(n)), (n, minutes));
        l.waits("A", minutes - 1).await;
        assert!(l.look().await.is_empty() && l.is_stuck("A").await, "not after {minutes} minutes yet");
        l.waits("A", 1).await;
        let mut asked = l.look().await;
        assert!(asked.is_empty() && !l.is_stuck("A").await, "it is taken up last");
        asked = l.look().await;
        assert_eq!(asked_for(&asked), ["A"]);
        assert!(asked[0].text.contains("Take another way"), "{}", asked[0].text);
        assert_eq!(l.row("A").await.approach, n + 1);
        assert!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().is_empty(), "the card is gone");
        l.kit.ctx.store.set_task_state(&asked[0].task.id, TaskState::Replaced, None).await.unwrap();
    }
    assert!(l.news("A is tried again: it was left for a while").await);
}

#[tokio::test]
async fn what_changed_since_it_was_given_up_ends_the_pause() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 0)]);
    assert_eq!(asked_for(&l.look().await), ["B"]);
    l.gives_up("B").await;
    assert!(l.look().await.is_empty() && l.is_stuck("B").await);

    l.new_test("B", 31).await;
    l.look().await;
    assert!(!l.is_stuck("B").await && l.news("B is tried again: its test is another one").await);

    l.gives_up("B").await;
    assert_eq!(l.rests("B").await.times, 1, "a new test is a new beginning");
    let recipe = crate::run::prove::recipe(&l.kit.ctx).await.unwrap().unwrap().1;
    let recipe = crate::run::prove::Recipe { start_secs: 11, ..recipe };
    store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
    l.look().await;
    assert!(!l.is_stuck("B").await && l.news("B is tried again: the product is started in another way").await);

    // What it needs was broken when it was given up, and is repaired.
    l.bench.of.lock().unwrap().push(("A", 1));
    crate::run::prove::ask_now(&l.kit.ctx).await.unwrap();
    l.git.land("src/x.rs", "x = 9\n").await;
    assert_eq!(asked_for(&l.look().await), ["A"]);
    l.gives_up("B").await;
    assert!(l.look().await.is_empty() && l.is_stuck("B").await);
    l.bench.of.lock().unwrap().push(("A", 3));
    l.land("A").await;
    l.look().await;
    assert!(!l.is_stuck("B").await && l.news("B is tried again: more works of what it needs").await);
}

/// Seen live: the sign-in of the staff was given up, and five outcomes stood still for it all night.
#[tokio::test]
async fn what_others_wait_for_is_taken_up_at_once() {
    let mut l = Loop::new(&["A", "B"]).await;
    l.gives_up("A").await;
    l.look().await;
    assert!(!l.is_stuck("A").await && l.news("A is tried again: others wait for it").await);
    assert_eq!(asked_for(&l.look().await), ["A"]);
}

#[tokio::test]
async fn nobody_works_on_what_the_owner_left_alone_until_they_say_so() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    l.gives_up("A").await;
    let card = store.open_cards(l.kit.ctx.run_id).await.unwrap().remove(0);
    let labels: Vec<String> = card_options(&card).into_iter().map(|o| o.label).collect();
    assert_eq!(labels, ["Try now", "Leave it alone"]);
    assert!(store.answer_card(card.id, "b").await.unwrap());
    l.waits("A", 10_000).await;
    l.look().await;
    assert!(l.is_stuck("A").await);
    // On the outcome's own page.
    store.set_outcome_state("demo", "A", OutcomeState::Active, "").await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
}

#[tokio::test]
async fn what_is_stuck_takes_no_builder_from_other_work() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    l.gives_up("A").await;
    l.waits("A", 30).await;
    let busy = [l.kit.add_task("one").await, l.kit.add_task("two").await];
    l.look().await;
    assert!(l.is_stuck("A").await, "both builders have work");
    store.set_task_state(&busy[0], TaskState::Gate, None).await.unwrap();
    l.look().await;
    assert!(!l.is_stuck("A").await, "whose work waits for the merge gate has none");
}

/// Without a test, and without anything else that could be tried.
#[tokio::test]
async fn a_test_that_nobody_could_write_is_tried_again_too() {
    let mut l = Loop::new(&[]).await;
    l.untested("A", 1, &[]).await;
    l.gives_up("A").await;
    l.look().await;
    assert!(l.is_stuck("A").await && l.writers().await.is_empty());
    l.waits("A", 30).await;
    l.look().await;
    l.look().await;
    assert_eq!((l.writers().await.len(), l.row("A").await.approach), (1, 1), "no approach failed yet");
}
