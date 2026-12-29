//! Every read has an answer.

use super::*;
use crate::auth::Via;
use crate::run::live_rpc::testkit::{Rig, entry_seqs, frame, principal_with};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_requests_answer_ok_error_and_demo_shapes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let state = &rig.state;
    let owner = principal_with(state, Via::Bearer).await;
    let cookie_owner = principal_with(state, Via::Cookie).await;

    let agents = frame(&request_frame(state, false, &owner, "r1", "agents", &json!({})).await);
    assert_eq!(
        (agents["type"].as_str(), agents["id"].as_str(), agents["ok"].as_bool()),
        (Some("response"), Some("r1"), Some(true))
    );
    assert_eq!(agents["data"]["agents"][0]["id"], "builder-01");

    let detail = frame(&request_frame(state, false, &owner, "r2", "agent", &json!({"id": "builder-01"})).await);
    assert_eq!(detail["data"]["id"], "builder-01");
    assert_eq!(detail["data"]["layers"].as_array().unwrap().len(), 5);

    let tasks = frame(&request_frame(state, false, &owner, "r3", "tasks", &json!({"offset": 0, "limit": 1})).await);
    assert_eq!(tasks["data"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(tasks["data"]["counts"]["total"], 2);
    let task = frame(&request_frame(state, false, &owner, "r4", "task", &json!({"id": "T-001"})).await);
    assert_eq!(task["data"]["title"], "Checkout page");

    let messages = frame(
        &request_frame(state, false, &owner, "r5", "agent_messages", &json!({"id": "builder-01", "session": 1})).await,
    );
    assert_eq!(messages["data"]["agent"], "builder-01");
    assert_eq!(entry_seqs(&messages), [-1, 0]);
    let messages_after = frame(
        &request_frame(
            state,
            false,
            &owner,
            "r5b",
            "agent_messages",
            &json!({"id": "builder-01", "session": 1, "after": 0}),
        )
        .await,
    );
    assert!(entry_seqs(&messages_after).is_empty());
    let window = frame(&request_frame(state, false, &owner, "r6", "worker_agents", &json!({"id": "w-99"})).await);
    assert_eq!((window["ok"].as_bool(), window["status"].as_u64()), (Some(false), Some(404)));

    let missing = frame(&request_frame(state, false, &owner, "e1", "agent", &json!({"id": "nobody"})).await);
    assert_eq!((missing["ok"].as_bool(), missing["status"].as_u64()), (Some(false), Some(404)));
    assert_eq!(missing["error"], "no such agent");
    let unknown = frame(&request_frame(state, false, &owner, "e2", "no_such_op", &json!({})).await);
    assert_eq!((unknown["ok"].as_bool(), unknown["status"].as_u64()), (Some(false), Some(400)));
    let bad_args = frame(&request_frame(state, false, &owner, "e3", "agent", &json!({})).await);
    assert_eq!((bad_args["ok"].as_bool(), bad_args["status"].as_u64()), (Some(false), Some(400)));

    let notes = frame(&request_frame(state, false, &owner, "r7", "notes", &json!({"q": "links"})).await);
    assert_eq!(notes["data"], json!({"notes": []}));
    let status = frame(&request_frame(state, false, &owner, "r8", "status", &json!({})).await);
    assert_eq!(
        (status["data"]["configured"].as_bool(), status["data"]["project"].as_str()),
        (Some(true), Some("demo"))
    );

    let demo_agents = frame(&request_frame(state, true, &owner, "d1", "agents", &json!({})).await);
    assert_eq!(demo_agents["data"]["agents"].as_array().unwrap().len(), 14);
    let demo_overview = frame(&request_frame(state, true, &cookie_owner, "d2", "overview", &json!({})).await);
    assert_eq!(demo_overview["data"]["demo"], true);
    let demo_worker = frame(&request_frame(state, true, &owner, "d3", "worker_agents", &json!({"id": "w-01"})).await);
    assert_eq!(demo_worker["data"]["name"], "metal-01");
    let demo_missing = frame(&request_frame(state, true, &owner, "d4", "worker_agents", &json!({"id": "w-99"})).await);
    assert_eq!(demo_missing["status"], 404);
    let demo_playbook = frame(
        &request_frame(state, true, &owner, "d5", "playbook_text", &json!({"name": "build-web", "hash": "00000000"}))
            .await,
    );
    assert_eq!(demo_playbook["status"], 404);
    rig.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_pages_stay_empty_and_details_are_missing() {
    let rig = Rig::start(false).await;
    let state = &rig.state;
    let owner = principal_with(state, Via::Bearer).await;
    let agents = frame(&request_frame(state, false, &owner, "r1", "agents", &json!({})).await);
    assert_eq!(agents["ok"], true);
    assert_eq!(agents["data"]["agents"], json!([]));
    let detail = frame(&request_frame(state, false, &owner, "r2", "agent", &json!({"id": "builder-01"})).await);
    assert_eq!((detail["ok"].as_bool(), detail["status"].as_u64()), (Some(false), Some(404)));
    let status = frame(&request_frame(state, false, &owner, "r3", "status", &json!({})).await);
    assert_eq!((status["data"]["configured"].as_bool(), status["data"]["run"].is_null()), (Some(false), true));
}
