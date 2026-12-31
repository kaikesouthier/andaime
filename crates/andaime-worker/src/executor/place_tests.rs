//! A call of an agent stays in the agent's folder.

use super::*;
use crate::executor::tests::{call, executor, run_new, sandbox};
use crate::sandbox::SandboxSettings;
use andaime_tools::ToolCtx;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

/// A workspace with two agents' folders, a file in each, and the worker's key.
fn agents(dir: &Path) -> Executor {
    let ex = executor(dir);
    for (agent, text) in [("a", "mine"), ("b", "theirs")] {
        std::fs::create_dir_all(dir.join(format!("ws/agents/{agent}/T-1"))).unwrap();
        std::fs::write(dir.join(format!("ws/agents/{agent}/T-1/notes.txt")), text).unwrap();
    }
    std::fs::write(dir.join("ws/top.txt"), "workspace").unwrap();
    std::fs::write(dir.join("data/worker.key"), "secret").unwrap();
    ex
}

fn sandboxed(exec_id: &str, tool: &str, input: Value, cwd: Option<&str>) -> Call {
    Call { cwd: cwd.map(str::to_owned), sandbox: Some(sandbox("a")), ..call(exec_id, tool, input) }
}

#[tokio::test]
async fn sandboxed_file_tools_stay_in_the_agents_folder() {
    let dir = tempfile::tempdir().unwrap();
    let ex = agents(dir.path());
    let ok = |out: &ToolOutput, want: &str| assert!(!out.is_error && out.content.contains(want), "{}", out.content);
    let out = run_new(&ex, sandboxed("s1", "read", json!({"path": "T-1/notes.txt"}), None)).await;
    ok(&out, "mine");
    let out = run_new(&ex, sandboxed("s2", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1"))).await;
    ok(&out, "mine");
    // `/work` names the agent's folder, as it does in the container.
    let out = run_new(&ex, sandboxed("s3", "read", json!({"path": "/work/T-1/notes.txt"}), None)).await;
    ok(&out, "mine");
    let out = run_new(&ex, sandboxed("s4", "list", json!({}), Some("/work/T-1"))).await;
    ok(&out, "notes.txt");
    let out = run_new(&ex, sandboxed("s5", "write", json!({"path": "new.txt", "content": "x"}), None)).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(dir.path().join("ws/agents/a/new.txt").exists());

    let key = dir.path().join("data/worker.key");
    let theirs = dir.path().join("ws/agents/b/T-1/notes.txt");
    for (n, path) in [
        "../b/T-1/notes.txt".to_owned(),
        "../../top.txt".to_owned(),
        "/work/../b/T-1/notes.txt".to_owned(),
        theirs.to_string_lossy().into_owned(),
        key.to_string_lossy().into_owned(),
    ]
    .into_iter()
    .enumerate()
    {
        let out = run_new(&ex, sandboxed(&format!("out{n}"), "read", json!({"path": path}), None)).await;
        assert!(out.is_error, "{path}: {}", out.content);
        assert!(
            !out.content.contains("theirs") && !out.content.contains("secret") && !out.content.contains("workspace")
        );
    }
    let out = run_new(&ex, sandboxed("g1", "grep", json!({"pattern": "theirs", "path": ".."}), None)).await;
    assert!(out.is_error && out.content.contains("only folder"), "{}", out.content);
    // The working directory must be in the agent's folder too.
    for (n, cwd) in ["agents/b", ".", "agents"].into_iter().enumerate() {
        let out = run_new(&ex, sandboxed(&format!("cwd{n}"), "list", json!({}), Some(cwd))).await;
        assert!(out.is_error && out.content.contains("not allowed"), "{cwd}: {}", out.content);
    }
}

/// A long call marks its container used when it ends, not when it began: the idle hour counts
/// from then.
#[tokio::test]
async fn a_call_ending_marks_its_sandbox_used_again() {
    use crate::sandbox::AGENT_IDLE;
    let dir = tempfile::tempdir().unwrap();
    let ex = agents(dir.path());
    let sb = ex.sandboxes();
    let old = tokio::time::Instant::now() - AGENT_IDLE * 2;
    sb.set_used_at("a", old);
    let out = run_new(&ex, sandboxed("s_used", "read", json!({"path": "T-1/notes.txt"}), None)).await;
    assert!(!out.is_error, "{}", out.content);
    let at = sb.used_at("a").expect("the call's end recorded");
    assert!(at > old && at.elapsed() < AGENT_IDLE, "the idle hour counts from the call's end");
}

#[tokio::test]
async fn a_bad_sandbox_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ex = agents(dir.path());
    let mut c = sandboxed("bad1", "write", json!({"path": "x.txt", "content": "x"}), None);
    if let Some(s) = c.sandbox.as_mut() {
        s.dir = "../outside".into();
    }
    let out = run_new(&ex, c).await;
    assert!(out.is_error && out.content.contains("sandbox.dir"), "{}", out.content);
    let mut c = sandboxed("bad2", "list", json!({}), None);
    if let Some(s) = c.sandbox.as_mut() {
        s.network = andaime_proto::Network::Unknown("proxy:x".into());
    }
    let out = run_new(&ex, c).await;
    assert!(out.is_error && out.content.contains("sandbox.network"), "{}", out.content);
    // The proxy network without a profile, or with a bad one.
    let mut c = sandboxed("bad3", "list", json!({}), None);
    if let Some(s) = c.sandbox.as_mut() {
        s.network = andaime_proto::Network::Proxy;
    }
    let out = run_new(&ex, c).await;
    assert!(out.is_error && out.content.contains("sandbox.egress"), "{}", out.content);
    let mut c = sandboxed("bad4", "list", json!({}), None);
    if let Some(s) = c.sandbox.as_mut() {
        s.network = andaime_proto::Network::Proxy;
        s.egress = Some(andaime_proto::EgressProfile { name: "p".into(), allow: vec!["10.0.0.0/8".into()] });
    }
    let out = run_new(&ex, c).await;
    assert!(out.is_error && out.content.contains("sandbox.egress.allow"), "{}", out.content);
}

#[test]
fn egress_counts_join_the_tools_metadata() {
    let usage = EgressUse { profile: "p".into(), allowed: 2, blocked: 1, blocked_hosts: vec!["x.org:443".into()] };
    let out = with_egress(ToolOutput::ok("done").with_metadata(json!({"exit_code": 0})), &usage);
    assert_eq!(out.metadata["exit_code"], 0);
    assert_eq!(
        out.metadata["egress"],
        json!({"profile": "p", "allowed": 2, "blocked": 1, "blocked_hosts": ["x.org:443"]})
    );
    let out = with_egress(ToolOutput::ok("done"), &usage);
    assert_eq!(out.metadata["egress"]["allowed"], 2);
    let out = with_egress(ToolOutput::ok("done").with_metadata(json!([1])), &usage);
    assert_eq!(out.metadata, json!([1]), "metadata of another shape is left alone");
}

#[tokio::test]
async fn a_sandboxed_shell_never_falls_back_to_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = SandboxSettings::new("w-test");
    settings.docker = dir.path().join("no-docker-here");
    let ex = agents(dir.path()).with_sandboxes(settings);
    let out = run_new(&ex, sandboxed("sh1", "shell", json!({"command": "touch escaped"}), None)).await;
    assert!(out.is_error, "{}", out.content);
    assert!(!dir.path().join("ws/agents/a/escaped").exists(), "the command ran outside a sandbox");
    if cfg!(unix) {
        assert!(out.content.contains("sandbox could not start"), "{}", out.content);
    }
}

/// A worker tool that reports where it ran and which folders it may use.
struct WhereTool;

#[async_trait::async_trait]
impl andaime_tools::Tool for WhereTool {
    fn spec(&self) -> andaime_core::ToolSpec {
        andaime_core::ToolSpec { name: "where".into(), description: "where".into(), parameters: json!({}) }
    }

    async fn run(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
        let may = |p: &str| ctx.guard.resolve(&ctx.cwd, p).is_ok();
        ToolOutput::ok(format!(
            "{} sandboxed={} own={} other={} top={}",
            ctx.cwd.display(),
            ctx.shell_host.is_some(),
            may("agents/a/T-1"),
            may("agents/b/T-1"),
            may("top.txt"),
        ))
    }
}

fn with_where(dir: &Path) -> Executor {
    let ex = Executor::with_tools(&dir.join("data"), &dir.join("ws"), vec![Arc::new(WhereTool)]).unwrap();
    for agent in ["a", "b"] {
        std::fs::create_dir_all(dir.join(format!("ws/agents/{agent}/T-1"))).unwrap();
    }
    ex
}

#[tokio::test]
async fn the_workers_own_tools_run_in_the_worker_but_only_in_the_agents_folder() {
    let dir = tempfile::tempdir().unwrap();
    let ex = with_where(dir.path());
    let out = run_new(&ex, sandboxed("w1", "where", json!({}), None)).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.ends_with("sandboxed=false own=true other=false top=false"), "{}", out.content);
    assert!(!out.content.contains("agents"), "from the workspace, where its paths start: {}", out.content);
    // Without a sandbox (the gate): the whole workspace.
    let out = run_new(&ex, call("w2", "where", json!({}))).await;
    assert!(out.content.ends_with("sandboxed=false own=true other=true top=true"), "{}", out.content);
}

#[tokio::test]
async fn the_workers_own_tools_wait_until_nothing_else_of_the_agent_runs() {
    let dir = tempfile::tempdir().unwrap();
    let ex = with_where(dir.path());
    let file_tool = ex.sandboxes().hold("a", false, &CancellationToken::new()).await.unwrap();
    let run = run_new(&ex, sandboxed("w3", "where", json!({}), None));
    tokio::pin!(run);
    assert!(tokio::time::timeout(Duration::from_secs(5), &mut run).await.is_err(), "it waits for the lock");
    drop(file_tool);
    let out = run.await;
    assert!(!out.is_error, "{}", out.content);
}

#[tokio::test(start_paused = true)]
async fn a_file_call_waits_for_the_lock_before_checking_its_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let ex = agents(dir.path());
    let held = ex.sandboxes().hold("a", true, &CancellationToken::new()).await.unwrap().unwrap();
    let work = dir.path().join("ws/agents/a/T-1");
    let parked = dir.path().join("ws/agents/a/T-1.parked");
    std::fs::rename(&work, &parked).unwrap();
    let run = run_new(&ex, sandboxed("w4", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1")));
    tokio::pin!(run);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut run).await.is_err(),
        "the read must wait for the lock, not fail with a missing working directory while a repo call holds it"
    );
    std::fs::rename(&parked, &work).unwrap();
    drop(held);
    let out = run.await;
    assert!(!out.is_error && out.content.contains("mine"), "{}", out.content);
    // With no lock held, a genuinely missing checkout is still reported.
    std::fs::rename(&work, &parked).unwrap();
    let out = run_new(&ex, sandboxed("w5", "read", json!({"path": "notes.txt"}), Some("agents/a/T-1"))).await;
    assert!(out.is_error && out.content.contains("does not exist"), "{}", out.content);
    std::fs::rename(&parked, &work).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_to_the_key_in_the_agents_folder_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ex = agents(dir.path());
    let a = dir.path().join("ws/agents/a");
    std::os::unix::fs::symlink(dir.path().join("data/worker.key"), a.join("key")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("ws/agents/b"), a.join("b")).unwrap();
    for (n, path) in ["key", "/work/key", "b/T-1/notes.txt"].into_iter().enumerate() {
        let out = run_new(&ex, sandboxed(&format!("l{n}"), "read", json!({"path": path}), None)).await;
        assert!(out.is_error && !out.content.contains("secret") && !out.content.contains("theirs"), "{}", out.content);
    }
    // A walk never follows the links.
    let out = run_new(&ex, sandboxed("l9", "grep", json!({"pattern": "secret|theirs"}), None)).await;
    assert!(out.content.starts_with("No matches"), "{}", out.content);
}
