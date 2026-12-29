//! The Overview's clusters and its mesh, and the Fleet page beside them.

use crate::rig::{Rig, ids};
use crate::schema::{S, arr, null, obj, opt, valid};
use crate::shapes::{mesh_schema, token_row, workers_schema};
use andaime_store::{AgentState, NewTask, TaskData, TaskState};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overview_clusters_name_their_own_workers_and_open_tasks() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let task = |key: &str, cluster: &str, title: &str| NewTask {
        key: key.into(),
        cluster: cluster.into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let ids = rig
        .store
        .add_tasks(
            rig.run_id,
            vec![
                task("a", "store", "Checkout page"),
                task("b", "store", "Receipts"),
                task("c", "store", "Merged one"),
                task("d", "store", "Fourth open"),
                task("e", "store", "Fifth open"),
                task("f", "bill", "Invoices"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    rig.store.set_task_state(&ids[2], TaskState::Merged, None).await.unwrap();

    let overview = rig.ok("/api/overview").await;
    let clusters = overview["clusters"].as_array().unwrap();
    let of = |id: &str| clusters.iter().find(|c| c["id"] == id).unwrap();
    assert_eq!(of("store")["workers"], "w-02", "only the workers its own agents run on");
    assert_eq!(
        of("store")["tasks"],
        json!(["Checkout page", "Receipts", "Fourth open"]),
        "open tasks in plan order, bounded to three"
    );
    assert_eq!(of("bill")["workers"], "none online", "no agent has a worker yet");
    assert_eq!(of("bill")["tasks"], json!(["Invoices"]));
    assert_eq!(of("audit")["tasks"], json!([]));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fleet_reads_and_the_overview_mesh_have_the_panels_shapes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    rig.post("/api/tokens", json!({"label": "", "uses": 1, "ttl_hours": 1})).await;
    let workers = rig.ok("/api/workers").await;
    valid(&workers, &workers_schema());
    let tokens = rig.ok("/api/tokens").await;
    valid(&tokens, &arr(token_row()));
    assert_eq!(tokens.as_array().unwrap().len(), 1);

    rig.store.set_agent_hold("builder-02", AgentState::Paused, "watchdogs: stuck").await.unwrap();
    let overview = rig.ok("/api/overview").await;
    valid(&overview["mesh"], &mesh_schema());
    let event = obj(&[
        ("id", S::Num),
        ("at", S::Num),
        ("level", S::OneOf(&["info", "note", "warn", "bad"])),
        ("kind", S::Str),
        ("subject", S::Str),
        ("title", S::Str),
        ("detail", S::Str),
        ("link", S::Str),
    ]);
    valid(&overview["recent"], &arr(event));
    let titles: Vec<&str> =
        overview["recent"].as_array().unwrap().iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert!(
        titles.ends_with(&["let continue", "builder-01 paused by the watchdogs"]),
        "the latest events, newest first and of any level, for the panel's pops: {titles:?}"
    );
    let spend = obj(&[
        ("provider", S::Str),
        ("dollars", S::Num),
        ("balance", null(S::Num)),
        ("balance_shared", opt(S::Bool)),
        ("balance_floor", opt(S::Num)),
        ("state", S::OneOf(&["normal", "warn", "capped"])),
    ]);
    valid(&overview["spend"], &arr(spend));
    assert_eq!(ids(&overview["spend"], "provider"), ["deepseek"], "the paid accounts' day, as on Providers");
    let mut agents = overview["mesh"]["agents"].as_array().unwrap().clone();
    agents.sort_by_key(|a| a["id"].as_str().unwrap().to_owned());
    assert_eq!(
        agents,
        [
            json!({"id": "builder-01", "cluster_id": "store", "state": "tool", "worker": "w-02", "task": "T-001"}),
            json!({"id": "builder-02", "cluster_id": "bill", "state": "paused", "worker": null, "task": null,
                   "reason": "watchdogs: stuck"}),
        ],
        "the overseer and the masters of the center are not the mesh's agents"
    );
    assert_eq!(overview["mesh"]["workers"], json!([]));
    assert!(overview["mesh"].get("handoffs").is_none(), "hand-offs are not recorded yet");
    let demo = rig.ok("/api/overview?demo=1").await;
    assert!(demo.get("mesh").is_none(), "the panel simulates the demo's mesh");
    assert!(demo.get("recent").is_none(), "and the demo's pops");
    rig.stop().await;
}
