//! A sandbox's folder is its agent's own, `agents/<name>`: the worker does not take the
//! controller's word for it. Runs on any system, without Docker.

#![allow(clippy::unwrap_used, clippy::panic)]

use andaime_proto::{Network, Sandbox};
use andaime_worker::executor::{Call, Executor, Start};
use andaime_worker::sandbox::DEFAULT_IMAGE;
use serde_json::json;
use std::time::Duration;

fn sandbox(name: &str, dir: &str) -> Sandbox {
    Sandbox {
        name: name.into(),
        dir: dir.into(),
        image: DEFAULT_IMAGE.into(),
        cpus: 1.0,
        memory_mb: 512,
        pids: 128,
        network: Network::Disabled,
        egress: None,
    }
}

/// Agent `a` given `agents` (which holds every agent's folder) or `agents/b` would read and
/// write `b`'s files, its container would mount them, and since the lock is per name, `a`'s
/// shell could run while `b`'s file tools check and open paths in the same folder.
#[tokio::test]
async fn a_sandbox_never_reaches_another_agents_folder() {
    let dir = tempfile::tempdir().unwrap();
    let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap();
    for agent in ["a", "b"] {
        let task = dir.path().join(format!("ws/agents/{agent}/T-1"));
        std::fs::create_dir_all(&task).unwrap();
        std::fs::write(task.join("notes.txt"), format!("notes of {agent}")).unwrap();
    }
    for (n, (folder, path)) in [("agents", "b/T-1/notes.txt"), ("agents/b", "T-1/notes.txt")].into_iter().enumerate() {
        let call = Call {
            exec_id: format!("x{n}"),
            tool: "read".into(),
            input: json!({"path": path}),
            cwd: None,
            timeout: Duration::from_secs(30),
            sandbox: Some(sandbox("a", folder)),
            web_proxy: None,
            services: None,
        };
        let Ok(Start::New(cancel)) = ex.begin(&call.exec_id) else { panic!("new id") };
        let (out, _) = ex.run(call, cancel, None).await;
        assert!(
            out.is_error && !out.content.contains("notes of b"),
            "agent a, given the folder `{folder}`, read b's file: {}",
            out.content
        );
    }
}
