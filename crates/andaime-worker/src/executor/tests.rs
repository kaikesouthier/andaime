//! A call runs once.

use super::*;
use andaime_tools::ToolCtx;
use serde_json::json;

pub(super) fn out(text: &str) -> ToolOutput {
    ToolOutput::ok(text)
}

pub(super) fn executor(dir: &Path) -> Executor {
    Executor::new(&dir.join("data"), &dir.join("ws")).unwrap()
}

pub(super) fn call(exec_id: &str, tool: &str, input: Value) -> Call {
    Call {
        exec_id: exec_id.into(),
        tool: tool.into(),
        input,
        cwd: None,
        timeout: Duration::from_secs(30),
        sandbox: None,
        web_proxy: None,
        services: None,
    }
}

pub(super) async fn run_new(ex: &Executor, c: Call) -> ToolOutput {
    let Ok(Start::New(cancel)) = ex.begin(&c.exec_id) else { panic!("{} is not new", c.exec_id) };
    ex.run(c, cancel, None).await.0
}

#[tokio::test]
async fn a_call_runs_once_per_id_and_is_remembered_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    std::fs::write(dir.path().join("ws/hello.txt"), "hi there\n").unwrap();
    let Ok(Start::New(cancel)) = ex.begin("x_1") else { panic!("new id") };
    assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyRunning)));
    assert_eq!(ex.running_ids(), ["x_1"]);
    let (out, _) = ex.run(call("x_1", "read", json!({"path": "hello.txt"})), cancel, None).await;
    assert!(!out.is_error && out.content.contains("hi there"), "{}", out.content);
    assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(ref again, _)) if *again == out));
    assert_eq!(ex.running_count(), 0);
    drop(ex);
    let ex = executor(dir.path());
    assert!(matches!(ex.begin("x_1"), Ok(Start::AlreadyDone(..))), "the journal survives a restart");
}

#[tokio::test]
async fn a_call_interrupted_by_a_crash_is_never_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let Ok(Start::New(_)) = ex.begin("x_crash") else { panic!("new id") };
    drop(ex); // the worker dies mid-call
    let ex = executor(dir.path());
    let Ok(Start::AlreadyDone(out, _)) = ex.begin("x_crash") else { panic!("must not run again") };
    assert!(out.is_error && out.content.contains("not run again"), "{}", out.content);
}

#[tokio::test]
async fn a_call_cancelled_before_it_starts_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let Ok(Start::New(cancel)) = ex.begin("x_c") else { panic!("new id") };
    cancel.cancel();
    let (out, _) = ex.run(call("x_c", "write", json!({"path": "made.txt", "content": "x"})), cancel, None).await;
    assert!(out.is_error && out.content.contains("Cancelled"), "{}", out.content);
    assert!(!dir.path().join("ws/made.txt").exists());
}

#[tokio::test]
async fn a_call_whose_start_cannot_be_kept_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let Ok(Start::New(cancel)) = ex.begin("x_1") else { panic!("new id") };
    std::fs::remove_file(dir.path().join("data/execs.jsonl")).unwrap();
    let write = call("x_1", "write", json!({"path": "made.txt", "content": "a"}));
    let (out, _) = ex.run(write, cancel, None).await;
    assert!(out.is_error && out.content.contains("did not run"), "{}", out.content);
    assert!(!dir.path().join("ws/made.txt").exists());
}

#[tokio::test]
async fn the_data_directory_is_off_limits() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let key = dir.path().join("data/worker.key");
    std::fs::write(&key, "secret").unwrap();
    let out = run_new(&ex, call("x_2", "read", json!({"path": key.to_string_lossy()}))).await;
    assert!(out.is_error && !out.content.contains("secret"), "{}", out.content);
    let mut in_data = call("x_3", "list", json!({}));
    in_data.cwd = Some(dir.path().join("data").to_string_lossy().into_owned());
    let out = run_new(&ex, in_data).await;
    assert!(out.is_error && out.content.contains("not allowed"), "{}", out.content);
}

#[tokio::test]
async fn an_unknown_tool_is_an_error_output() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    assert!(ex.tool_names().iter().any(|t| t == "shell"));
    let out = run_new(&ex, call("x_4", "task", json!({}))).await;
    assert!(out.is_error, "{}", out.content);
}

pub(super) fn sandbox(name: &str) -> Sandbox {
    Sandbox {
        name: name.into(),
        dir: format!("agents/{name}"),
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 1.0,
        memory_mb: 1024,
        pids: 256,
        network: andaime_proto::Network::Disabled,
        egress: None,
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_call_past_its_time_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let mut c = call("x_5", "shell", json!({"command": "sleep 600", "timeout_secs": 3600}));
    c.timeout = Duration::from_secs(1);
    let out = run_new(&ex, c).await;
    assert!(out.is_error && out.content.contains("did not finish within 1 s"), "{}", out.content);
}

#[test]
fn live_paths_cover_cwds_and_repo_dirs_but_never_clean_gate_itself() {
    let mut c = call("r1", "repo", json!({"action": "merge", "dir": "gate-attempts/demo/1.0.a"}));
    c.cwd = Some("gate-attempts/demo/1.0.a".into());
    assert_eq!(
        live_paths_for_call(&c),
        vec!["gate-attempts/demo/1.0.a".to_owned(), "gate-attempts/demo/1.0.a".to_owned()]
    );
    let mut clean = call("g1", "repo", json!({"action": "clean_gate", "dir": "gate-attempts/demo/1.0.a"}));
    clean.cwd = Some("gate-attempts/demo/1.0.a".into());
    assert!(live_paths_for_call(&clean).is_empty(), "a clean_gate call never registers its own target");
    let shell = call("s1", "shell", json!({"command": "pwd"}));
    let mut shell = shell;
    shell.cwd = Some("gate-attempts/demo/1.0.a".into());
    assert_eq!(live_paths_for_call(&shell), vec!["gate-attempts/demo/1.0.a".to_owned()]);
}

struct LiveProbe;

#[async_trait::async_trait]
impl andaime_tools::Tool for LiveProbe {
    fn spec(&self) -> andaime_core::ToolSpec {
        andaime_core::ToolSpec { name: "liveprobe".into(), description: "probe".into(), parameters: json!({}) }
    }

    async fn run(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
        ToolOutput::ok(format!(
            "self={} child={} other={}",
            ctx.live.overlaps("x"),
            ctx.live.overlaps("x/sub"),
            ctx.live.overlaps("y")
        ))
    }
}

#[tokio::test]
async fn a_running_call_registers_its_paths_and_releases_them_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("ws/x")).unwrap();
    let ex = Executor::with_tools(&dir.path().join("data"), &dir.path().join("ws"), vec![Arc::new(LiveProbe)]).unwrap();
    let mut c = call("p1", "liveprobe", json!({}));
    c.cwd = Some("x".into());
    let out = run_new(&ex, c).await;
    assert_eq!(out.content, "self=true child=true other=false");
    assert!(!ex.live.overlaps("x"), "released when the call ended");
    assert!(!ex.live.overlaps("x/sub"));
}
