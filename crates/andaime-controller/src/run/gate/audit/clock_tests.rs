use super::super::{AUDIT_WALL_BUDGET, FOR_THE_VERDICT, TIME_IS_UP};
use super::*;
use crate::run::gate::audit::AuditJournal;
use crate::run::testkit::Kit;
use andaime_core::StreamEvent;

fn time() -> Time {
    Time::new(AUDIT_WALL_BUDGET, AUDIT_WALL_BUDGET / FOR_THE_VERDICT, TIME_IS_UP)
}

/// When it is told that its time is nearly over, and when it is over, in seconds.
async fn ends(time: &Time) -> (u64, u64) {
    let (inbox, mut rx) = mpsc::channel(1);
    let began = Instant::now();
    let (told_at, ()) = tokio::join!(
        async {
            let told: String = rx.recv().await.unwrap();
            assert!(told.contains("call `verdict` now"), "{told}");
            began.elapsed().as_secs()
        },
        time.until_the_end(&inbox),
    );
    (told_at, began.elapsed().as_secs())
}

#[tokio::test(start_paused = true)]
async fn an_auditor_is_told_when_only_the_time_for_its_verdict_is_left() {
    assert_eq!(ends(&time()).await, (300, 450));
}

/// Seen live: 71 finished pieces a day went back because their auditors had stood in line for most of their time.
#[tokio::test]
async fn what_it_waits_for_a_model_is_not_its_time() {
    let kit = Kit::new().await;
    let models = Arc::clone(&kit.ctx.models);
    tokio::time::pause();
    let time = time();
    let journal = time.over(Arc::new(AuditJournal { models, asker: None }));
    let reads = async {
        // Each question waits 30 s in both lines; its answer takes 10 s, and a tool 5 s.
        loop {
            journal.activity(Activity::Queued).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            journal.activity(Activity::Thinking { model: "m" }).await;
            tokio::time::sleep(Duration::from_secs(25)).await;
            journal.streaming(Streaming::Event(&StreamEvent::TextDelta { text: "It".into() }));
            tokio::time::sleep(Duration::from_secs(10)).await;
            journal.activity(Activity::Tool { name: "read", detail: "" }).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    let (told, over) = tokio::select! {
        ends = ends(&time) => ends,
        () = reads => return,
    };
    assert_eq!((told, over), (20 * 45, 30 * 45), "300 and 450 s of its own");
}

/// It holds a place at the gate, so it does not wait for ever.
#[tokio::test]
async fn one_that_never_gets_an_answer_ends_all_the_same() {
    let kit = Kit::new().await;
    let models = Arc::clone(&kit.ctx.models);
    tokio::time::pause();
    let time = time();
    time.over(Arc::new(AuditJournal { models, asker: None })).activity(Activity::Queued).await;
    assert_eq!(ends(&time).await, (1650, 1800));
}
