use super::*;
use crate::run::gate::{ExecCall, GateExec};
use andaime_core::ToolOutput;
use andaime_store::{OutcomeData, OutcomeState};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

/// A worker whose build never ends in time.
struct Slow;

#[async_trait]
impl GateExec for Slow {
    fn workers(&self) -> Vec<String> {
        vec!["w".into()]
    }
    async fn exec(&self, _call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        Ok(ToolOutput::error("compiling the product\n").with_metadata(serde_json::json!({"timed_out": true})))
    }
}

/// Seen live: a build that ran past its 600 s was not done, and the exam said it was fine, so the recipe stayed
/// at 600 s and every round timed out.
#[tokio::test]
async fn a_build_that_does_not_end_in_time_is_not_right_and_names_build_secs() {
    let recipe = Recipe { build: "true".into(), build_secs: 10, ..Recipe::default() };
    let proof = Proof::default();
    let pretend = Pretend::default();
    let row = OutcomeRow {
        project: "p".into(),
        id: "B1".into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData::default(),
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    };
    let (exec, cancel) = (Slow, CancellationToken::new());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    let paper = Paper {
        row: &row,
        proof: &proof,
        recipe: &recipe,
        before: None,
        others: &[],
        past: BTreeMap::new(),
        elsewhere: Elsewhere::nowhere(),
        only: Some(MAIN),
    };
    let done = examine(&site, &paper, &pretend).await.unwrap();
    assert_eq!(done.bad, 1, "{}", done.report);
    assert!(done.report.contains("[NOT RIGHT] the product as it is on main today"), "{}", done.report);
    assert!(done.report.contains("build_secs") && done.report.contains("10 s"), "{}", done.report);
    assert!(done.report.contains("compiling the product"), "the captured output is kept: {}", done.report);
}
