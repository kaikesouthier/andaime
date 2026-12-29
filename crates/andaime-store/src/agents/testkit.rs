//! A store with an agent, for the tests of this folder.

use super::NewAgent;
use crate::Store;
use crate::testing::store;

pub(super) async fn with_agent() -> (tempfile::TempDir, Store, i64) {
    let (d, s) = store().await;
    let run = s.current_run("p").await.unwrap();
    s.upsert_agent(NewAgent {
        id: "builder-01".into(),
        run_id: run.id,
        cluster: "build".into(),
        role: "builder".into(),
    })
    .await
    .unwrap();
    (d, s, run.id)
}
