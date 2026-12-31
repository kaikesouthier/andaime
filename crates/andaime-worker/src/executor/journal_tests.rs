//! What is remembered, how much of it, and what a broken line costs.

use super::*;
use crate::executor::tests::{call, executor, out, run_new};
use crate::executor::{Seen, Start};
use andaime_core::Picture;
use serde_json::json;

#[test]
fn a_dropped_result_still_answers_that_the_call_ran() {
    let mut st = State::new(Keep { results: 2, bytes: 1 << 20, pictures: 0, known: 10 });
    for i in 1..=4 {
        st.remember(format!("x_{i}"), out(&format!("r{i}")), 1);
    }
    assert_eq!(st.done.len(), 2, "two results kept");
    assert_eq!(st.finished("x_4").unwrap().0.content, "r4");
    let (old, _) = st.finished("x_1").unwrap();
    assert!(old.is_error && old.content.contains("already ran"), "never run again: {}", old.content);
    assert!(st.finished("x_9").is_none());
}

#[test]
fn results_are_capped_by_size_and_ids_by_count() {
    let mut st = State::new(Keep { results: 100, bytes: 10, pictures: 0, known: 2 });
    for id in ["a", "b", "c", "d", "e", "f"] {
        st.remember(id.into(), out("123456"), 1);
    }
    assert_eq!((st.done.len(), st.done_bytes), (1, 6), "over 10 bytes: older results go");
    assert_eq!(st.known.len(), 2, "the ids of dropped results are bounded too");
    assert!(st.finished("e").is_some_and(|(o, _)| o.is_error), "dropped, still known to have run");
    assert!(st.finished("f").is_some_and(|(o, _)| !o.is_error));
    assert!(st.finished("a").is_none(), "the oldest id is finally forgotten");
}

fn pictured(text: &str, sizes: &[usize]) -> ToolOutput {
    out(text).with_images(sizes.iter().map(|&n| Picture::new("p", "image/jpeg", "A".repeat(n))).collect())
}

#[test]
fn old_results_lose_their_pictures_before_their_text() {
    let mut st = State::new(Keep { results: 3, bytes: 1 << 20, pictures: 100, known: 10 });
    st.remember("a".into(), pictured("a", &[30, 30]), 1);
    st.remember("b".into(), out("b"), 1);
    st.remember("c".into(), pictured("c", &[60]), 1);
    let images = |st: &State, id: &str| st.finished(id).unwrap().0.images.len();
    assert_eq!((images(&st, "a"), images(&st, "c")), (0, 1), "120 bytes: the oldest go");
    assert_eq!(st.finished("a").unwrap().0.content, format!("a{SHED}"));
    assert_eq!((st.picture_bytes, st.done_bytes), (60, 3 + SHED.len()));
    st.remember("c".into(), pictured("again", &[70]), 1);
    assert_eq!((st.picture_bytes, st.pictured.len()), (70, 1), "a repeated id counts once");
    st.remember("d".into(), pictured("d", &[500]), 1);
    assert_eq!((images(&st, "c"), images(&st, "d")), (0, 1), "the newest keeps its own whatever their size");
    for id in ["e", "f", "g"] {
        st.remember(id.into(), out(id), 1);
    }
    assert_eq!((st.picture_bytes, st.pictured.len(), st.done_bytes), (0, 0, 3));
}

#[test]
fn a_result_never_holds_more_pictures_than_a_message_has_room_for() {
    let most = MAX_PICTURE_BYTES.div_ceil(3) * 4;
    let fine = sendable(pictured("ok", &[most, 1]));
    assert_eq!((fine.content.as_str(), fine.images.len()), ("ok", 2));
    let cut = sendable(pictured("ok", &[most + 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]));
    assert_eq!(cut.images.len(), MAX_PICTURES);
    assert!(cut.content.contains("[2 pictures left out"), "{}", cut.content);
    assert!(MAX_PICTURES * most < andaime_proto::MAX_MESSAGE_BYTES * 3 / 4, "with room for the text");
}

#[test]
fn a_compacted_journal_is_not_compacted_again_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    {
        let mut st = ex.lock();
        for i in 0..3 {
            st.remember(format!("x_{i}"), out(&"y".repeat(1000)), 1);
        }
        ex.compact(&mut st).unwrap();
        assert_eq!(st.compact_at, COMPACT_AT_BYTES, "a small journal keeps the floor");
        st.journal_bytes = COMPACT_AT_BYTES; // as if the kept results were that big
        st.compact_at = COMPACT_AT_BYTES.max(st.journal_bytes.saturating_mul(2));
        assert_eq!(st.compact_at, 2 * COMPACT_AT_BYTES, "the next one waits for twice the size");
    }
    let Start::New(_) = ex.begin("z").unwrap() else { panic!() };
    ex.record_done("z", out("ok"), 1).unwrap();
    assert!(ex.lock().journal_bytes > COMPACT_AT_BYTES, "no rewrite below the raised mark");
    assert!(matches!(ex.seen("z"), Some(Seen::Done(..))));
    assert!(ex.seen("nope").is_none());
}

#[test]
fn compaction_keeps_results_known_ids_and_running_calls() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let Start::New(_) = ex.begin("running").unwrap() else { panic!() };
    for i in 0..3 {
        let Start::New(_) = ex.begin(&format!("x_{i}")).unwrap() else { panic!() };
        ex.record_done(&format!("x_{i}"), out("ok"), 1).unwrap();
    }
    {
        let mut st = ex.lock();
        st.keep = Keep { results: 1, bytes: 1 << 20, pictures: 0, known: 100 };
        st.remember("x_2".into(), out("ok"), 1);
        ex.compact(&mut st).unwrap();
    }
    drop(ex);
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_0").unwrap(), Start::AlreadyDone(o, _) if o.is_error), "known, not rerun");
    assert!(matches!(ex.begin("x_2").unwrap(), Start::AlreadyDone(o, _) if !o.is_error));
    let Start::AlreadyDone(o, _) = ex.begin("running").unwrap() else { panic!("running must not rerun") };
    assert!(o.content.contains("stopped before"));
}

#[test]
fn shrinking_keeps_the_newest_results_and_ids_and_forgets_the_oldest() {
    let mut st = State::new(Keep { results: 10, bytes: 1 << 20, pictures: 0, known: 10 });
    for i in 1..=8 {
        st.remember(format!("x_{i}"), out("ok"), 1);
    }
    st.shrink(Keep { results: 2, bytes: 1 << 20, pictures: 0, known: 2 });
    assert_eq!(st.done.len(), 2);
    assert!(st.finished("x_8").is_some_and(|(o, _)| !o.is_error));
    assert!(st.finished("x_7").is_some_and(|(o, _)| !o.is_error));
    assert!(st.finished("x_1").is_none(), "beyond the new known limit");
    assert!(st.finished("x_6").is_some_and(|(o, _)| o.is_error && o.content.contains("already ran")));
    assert_eq!(st.known.len(), 2, "the newest forgotten ids stay known");
}

#[test]
fn a_small_journal_is_not_compacted_under_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    assert!(!ex.compact_pressure().unwrap(), "below the pressure floor");
}

#[test]
fn pressure_compaction_shrinks_the_journal_and_keeps_recent_calls_known() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let Start::New(_) = ex.begin("running").unwrap() else { panic!() };
    let big = "y".repeat(100_000);
    for i in 0..100 {
        let id = format!("x_{i:03}");
        let Start::New(_) = ex.begin(&id).unwrap() else { panic!() };
        ex.record_done(&id, out(&big), 1).unwrap();
    }
    let journal = dir.path().join("data/execs.jsonl");
    let before = std::fs::metadata(&journal).unwrap().len();
    assert!(before > 8 << 20, "{before} bytes");
    assert!(ex.compact_pressure().unwrap(), "big enough to compact");
    let after = std::fs::metadata(&journal).unwrap().len();
    assert!(after < before / 2, "compacted from {before} to {after} bytes");
    drop(ex);
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_099"), Ok(Start::AlreadyDone(o, _)) if !o.is_error), "the newest result stays");
    assert!(
        matches!(ex.begin("x_000"), Ok(Start::AlreadyDone(o, _)) if o.is_error && o.content.contains("already ran")),
        "an older id stays known and is never run again"
    );
    let Start::AlreadyDone(o, _) = ex.begin("running").unwrap() else { panic!("running must not rerun") };
    assert!(o.content.contains("stopped before"));
}

#[tokio::test]
async fn a_torn_journal_line_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    run_new(&ex, call("x_1", "list", json!({}))).await;
    drop(ex);
    let journal = dir.path().join("data/execs.jsonl");
    let mut text = std::fs::read_to_string(&journal).unwrap();
    text.push_str("{\"event\":\"done\",\"exec_id\":\"x_2\",\"outp");
    std::fs::write(&journal, text).unwrap();
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))));
    assert!(matches!(ex.begin("x_2"), Ok(Start::New(_))));
    drop(ex);
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_2"), Ok(Start::AlreadyDone(..))), "the record after a torn line counts");
    drop(ex);
    let mut bytes = std::fs::read(&journal).unwrap();
    bytes.extend_from_slice(b"{\"event\":\"done\",\"exec_id\":\"\xc3");
    std::fs::write(&journal, bytes).unwrap();
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))), "torn in the middle of a letter");
}

#[tokio::test]
async fn only_calls_that_change_something_wait_for_the_disk_and_they_share_a_sync() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let syncs = || ex.syncs.load(std::sync::atomic::Ordering::Relaxed);
    for (id, tool) in [("r_1", "list"), ("r_2", "glob"), ("r_3", "read")] {
        run_new(&ex, call(id, tool, json!({"path": ".", "pattern": "*"}))).await;
    }
    assert_eq!(syncs(), 0, "reading twice does no harm");
    run_new(&ex, call("w_1", "write", json!({"path": "a.txt", "content": "a"}))).await;
    assert_eq!(syncs(), 1);
    {
        let st = ex.lock();
        assert_eq!((st.written, st.synced), (8, 7), "its start is on the disk, its result follows later");
    }

    let turn = ex.syncing.lock().await;
    let write = |id: &str| run_new(&ex, call(id, "write", json!({"path": format!("{id}.txt"), "content": "b"})));
    let (a, b, c, ()) = tokio::join!(write("w_2"), write("w_3"), write("w_4"), async {
        tokio::task::yield_now().await;
        assert_eq!(ex.running_count(), 3, "a slow disk holds up no other call's start");
        assert!(!dir.path().join("ws/w_2.txt").exists(), "nor does one run before its record is safe");
        drop(turn);
    });
    assert!(!a.is_error && !b.is_error && !c.is_error);
    assert_eq!(syncs(), 2, "one sync for all three");
}
