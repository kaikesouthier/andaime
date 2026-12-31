//! Several places share what an exam has to try again.

use super::*;
use crate::run::gate::ExecCall;
use crate::run::prove::loop_tests::Bench;
use andaime_core::ToolOutput;
use andaime_store::{OutcomeData, OutcomeState, OutcomeStep};
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A worker that is gone after so many calls.
struct Leaves {
    bench: Arc<Bench>,
    after: AtomicUsize,
}

#[async_trait]
impl GateExec for Leaves {
    fn workers(&self) -> Vec<String> {
        self.bench.workers()
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        tokio::task::yield_now().await;
        if self.after.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1)).is_err() {
            return Err(GateError::WorkerGone(call.worker));
        }
        self.bench.exec(call, cancel).await
    }
}

fn other(id: &str, minutes: i64) -> Other {
    let steps = vec![OutcomeStep { says: "it works".into(), ..OutcomeStep::default() }; 3];
    let row = OutcomeRow {
        project: "p".into(),
        id: id.into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData { says: format!("{id} works"), steps, ..OutcomeData::default() },
        best: 3,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    };
    let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
    Other { row, proof, green: 3, ms: minutes * 60_000 }
}

/// What an exam finds out about `others`, where each of `places` is gone after so many calls.
async fn try_all(bench: &Arc<Bench>, others: &[Other], places: &[(&str, usize)]) -> Exam {
    let mut exam = Exam::default();
    go_on(&mut exam, bench, others, places, &|_| Box::pin(async {})).await.unwrap();
    exam
}

/// The same for an exam that knows something already, and keeps what it finds out with `keeps`.
async fn go_on(
    exam: &mut Exam,
    bench: &Arc<Bench>,
    others: &[Other],
    places: &[(&str, usize)],
    keeps: &(dyn Fn(BTreeMap<String, Past>) -> BoxFuture<'static, ()> + Send + Sync),
) -> Result<(), GateError> {
    let on = |after: usize| Leaves { bench: Arc::clone(bench), after: AtomicUsize::new(after) };
    let recipe = Recipe { build: "make".into(), build_secs: 60, start_secs: 10, ..Recipe::default() };
    let (own, cancel) = (on(usize::MAX), CancellationToken::new());
    let site = Site { exec: &own, cancel: &cancel, worker: "w-1", dir: "here", ids: "x" };
    let give = |wanted: usize| {
        let place = |(worker, after): &(&str, usize)| Place {
            exec: Box::new(on(*after)),
            worker: (*worker).to_owned(),
            dir: format!("on-{worker}"),
            ids: format!("x.{worker}"),
            room: None,
        };
        places.iter().take(wanted).map(place).collect()
    };
    let elsewhere = Elsewhere { project: "p", commit: "c0", places: &give, keeps };
    exam.all_go_on(&site, others, Recipes { new: &recipe, before: None }, &elsewhere).await
}

/// The outcomes that the report names, in its order, and those whose test was run by `worker`.
fn named(exam: &Exam) -> Vec<&str> {
    exam.report.lines().filter_map(|line| line.strip_prefix("- [")?.split_once("] ")?.1.split(' ').next()).collect()
}

fn tried_by(calls: &[String], worker: &str, ids: &[&str]) -> usize {
    ids.iter().filter(|id| calls.iter().any(|call| call.starts_with(&format!("x{worker}.{id}.1")))).count()
}

#[tokio::test]
async fn several_places_share_them_and_what_one_loses_another_tries() {
    let ids = ["A", "B", "C", "D", "E", "F"];
    let others: Vec<Other> = ids.iter().map(|id| other(id, 4)).collect();
    let bench = Arc::<Bench>::default();
    (*bench.green.lock().unwrap(), *bench.more.lock().unwrap()) = (3, &["w-2", "w-3", "w-4"]);

    // The second place never gets ready, and the third is gone before it is through with its first outcome.
    let exam = try_all(&bench, &others, &[("w-2", usize::MAX), ("w-3", 1), ("w-4", 3)]).await;
    assert_eq!((exam.bad, named(&exam), exam.past.len()), (0, ids.to_vec(), 6), "{}", exam.report);
    assert!(!exam.report.contains("could not be tried"), "{}", exam.report);
    let calls = bench.calls();
    let (here, there) = (tried_by(&calls, "", &ids), tried_by(&calls, ".w-2", &ids));
    assert!(here >= 2 && there >= 2 && tried_by(&calls, ".w-3", &ids) == 0, "{here} {there} {calls:?}");

    // One that stops there is told, whoever finds it.
    bench.of.lock().unwrap().push(("C", 1));
    let exam = try_all(&bench, &others, &[("w-2", usize::MAX)]).await;
    assert_eq!((exam.bad, named(&exam)), (1, ids.to_vec()), "{}", exam.report);
    assert!(exam.report.contains("[NOT RIGHT] C (\"C works\"), which works today"), "{}", exam.report);
}

/// Seen live: two updates of workers moved an exam of an hour twice, and it began with nothing each time.
#[tokio::test]
async fn an_exam_that_ends_in_the_middle_goes_on_with_what_it_found_out() {
    let ids = ["A", "B", "C", "D"];
    let others: Vec<Other> = ids.iter().zip(1..).map(|(id, minutes)| other(id, minutes)).collect();
    let (bench, kept) = (Arc::<Bench>::default(), Arc::<Mutex<BTreeMap<String, Past>>>::default());
    *bench.green.lock().unwrap() = 3;
    let keeps = |past: BTreeMap<String, Past>| -> BoxFuture<'static, ()> {
        let kept = Arc::clone(&kept);
        Box::pin(async move { kept.lock().unwrap().extend(past) })
    };
    *bench.stops_in.lock().unwrap() = "B.1";
    let mut exam = Exam::default();
    assert!(go_on(&mut exam, &bench, &others, &[], &keeps).await.is_ok(), "one that has no answer says nothing");
    let known = || kept.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(known(), ["A", "C", "D"], "all but the one that was not tried");

    // It begins again with what is known, and tries what is not.
    (*bench.stops_in.lock().unwrap(), _) = ("", bench.calls());
    let mut exam = Exam { past: kept.lock().unwrap().clone(), ..Exam::default() };
    go_on(&mut exam, &bench, &others, &[], &keeps).await.unwrap();
    assert_eq!((tried_by(&bench.calls(), "", &ids), known().len(), exam.bad), (1, 4, 0), "{}", exam.report);
    assert!(exam.report.contains("A, C, D: tried with this same recipe"), "{}", exam.report);
}

/// A worker that is about to be updated holds every new call until it is back: nobody waits there for one that
/// another place can do.
#[tokio::test]
async fn no_try_waits_for_a_worker_that_takes_no_new_work() {
    let ids = ["A", "B", "C", "D"];
    let others: Vec<Other> = ids.iter().map(|id| other(id, 9)).collect();
    let bench = Arc::<Bench>::default();
    *bench.green.lock().unwrap() = 3;
    let exam = try_all(&bench, &others, &[("w-2", usize::MAX)]).await;
    let calls = bench.calls();
    assert_eq!((exam.bad, tried_by(&calls, "", &ids)), (0, 4), "{}", exam.report);
    assert!(!calls.iter().any(|call| call.contains("w-2")), "{calls:?}");
}

/// A place costs a checkout and a build: little work goes on without one.
#[tokio::test]
async fn short_ones_are_tried_in_one_place() {
    let some = |minutes: &[i64]| minutes.iter().map(|m| other("A", *m)).collect::<Vec<_>>();
    for (minutes, places) in [(&[][..], 0), (&[30], 0), (&[1, 1, 1], 0), (&[3, 3, 3], 2), (&[9; 9], MOST)] {
        assert_eq!(worth(&some(minutes).iter().collect::<Vec<_>>()), places, "{minutes:?}");
    }
    let (bench, line) = (Arc::<Bench>::default(), [other("A", 1), other("B", 1)]);
    *bench.green.lock().unwrap() = 3;
    let exam = try_all(&bench, &line, &[("w-2", usize::MAX)]).await;
    assert_eq!((exam.bad, named(&exam)), (0, vec!["A", "B"]));
    assert!(!bench.calls().iter().any(|call| call.contains("w-2")));

    // The longest is begun first.
    let order = [other("A", 1), other("B", 5), other("C", 3)];
    let line = Line::new(order.iter().collect(), &Elsewhere::nowhere());
    let next = || line.next().map(|other| other.row.id.as_str());
    assert_eq!([next(), next(), next(), next()], [Some("B"), Some("C"), Some("A"), None]);
    assert_eq!(Elsewhere::nowhere().project, "");
}
