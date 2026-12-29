//! Questions to the owner and their answers, for the tests of this folder.

use crate::run::overseer::tests::PATIENCE;
use crate::run::plan::{PlanAsk, PlanRequest, Queued};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Takes in the next plan request as the plan master does, and answers it.
pub(super) async fn answer(replans: &mut mpsc::Receiver<PlanAsk>, queued: Queued) -> PlanRequest {
    let ask = tokio::time::timeout(PATIENCE, replans.recv()).await.expect("a plan request").unwrap();
    let (request, answer) = ask.split();
    answer.send(queued);
    request
}

pub(super) const NEXT: Queued = Queued::Waiting { behind: 0 };

pub(super) fn question(matter: &str, question: &str, recommended: [bool; 2]) -> Value {
    json!({
        "matter": matter,
        "question": question,
        "options": [
            {"label": "Go on into M1", "consequence": "Planning starts on M1's tasks.", "recommended": recommended[0]},
            {"label": "Stop at M0", "consequence": "The run winds down after M0.", "recommended": recommended[1]}
        ],
        "waiting": "The next plan waits."
    })
}
