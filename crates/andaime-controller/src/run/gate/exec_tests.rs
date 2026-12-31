//! How the gate's calls reach a worker: sealed or in a sandbox, waited for while it is away, and given up with it.

use super::*;
use crate::run::host::{HubLink, LinkError, WorkerLink};
use crate::run::preflight::LinkExec;
use crate::run::{Caller, RunSettings};
use andaime_core::ToolOutput;
use andaime_proto::Network;
use async_trait::async_trait;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn the_gates_calls_run_as_the_worker_in_no_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let mut rx = hub.attach(&worker, caps);
    let call = ExecCall {
        worker: worker.clone(),
        id: "gate.T-001.merge".into(),
        tool: "repo".into(),
        input: json!({"action": "merge", "dir": "gate/demo"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let cancel = CancellationToken::new();
    let gate = HubExec::new(Arc::clone(&hub));
    let running = {
        let cancel = cancel.clone();
        tokio::spawn(async move { gate.exec(call, &cancel).await })
    };
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, sandbox, .. }) => {
            assert_eq!((exec_id.as_str(), sandbox), ("gate.T-001.merge", None));
        }
        other => panic!("expected the gate's exec, got {other:?}"),
    }
    cancel.cancel();
    assert!(matches!(running.await.unwrap(), Err(GateError::Stopped)));
}

#[tokio::test]
async fn a_revoked_workers_error_result_is_worker_gone_not_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let mut rx = hub.attach(&worker, caps);
    let gate = HubExec::new(Arc::clone(&hub));
    let call = ExecCall {
        worker: worker.clone(),
        id: "gate.T-001.1.0.check0".into(),
        tool: "shell".into(),
        input: json!({"command": "cargo test"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let running = tokio::spawn(async move { gate.exec(call, &CancellationToken::new()).await });
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, .. }) => {
            assert_eq!(exec_id, "gate.T-001.1.0.check0");
        }
        other => panic!("expected the gate's exec, got {other:?}"),
    }
    assert!(hub.revoke(&worker).await.unwrap());
    let out = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the gate stopped waiting").unwrap();
    assert!(matches!(out, Err(GateError::WorkerGone(_))), "a revoked worker's error result is WorkerGone: {out:?}");
}

/// With sandboxes on, what the gate runs in a checkout runs in that checkout's sandbox; the repo
/// tool works on it from outside. A worker whose sandboxes are not ready, or an older worker that
/// cannot run gate checkouts in sandboxes, is no gate worker and never gets the check as the
/// worker itself.
#[tokio::test]
async fn a_check_runs_in_the_sandbox_of_its_checkout_on_workers_that_can() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let plan = sandbox_plan();
    let caps = |ready: bool, gate: bool| andaime_proto::Capabilities {
        sandbox: andaime_proto::SandboxCaps { ready, image: plan.image.clone(), gate, ..Default::default() },
        tools: vec!["repo".into(), "look".into()],
        ..Default::default()
    };
    let gate = Arc::new(HubExec::sandboxing(Arc::clone(&hub), plan.clone()));
    let checkout = "gate-attempts/demo/7.0.01abc";
    assert!(gate.sandboxed(&worker, checkout), "it is not back yet, and says nothing");
    let mut asked = 0;
    let mut sent = async |tool: &str, caps: andaime_proto::Capabilities| {
        asked += 1;
        let mut rx = hub.attach(&worker, caps);
        let call = ExecCall {
            worker: worker.clone(),
            id: format!("gate.T-001.7.0.step{asked}"),
            tool: tool.into(),
            input: json!({"command": "make check"}),
            cwd: Some(checkout.into()),
            timeout: Duration::from_secs(60),
        };
        let cancel = CancellationToken::new();
        let running = tokio::spawn({
            let (gate, cancel) = (Arc::clone(&gate), cancel.clone());
            async move { gate.exec(call, &cancel).await }
        });
        let got = match rx.recv().await {
            Some(andaime_proto::ControllerMsg::Exec { sandbox, .. }) => sandbox,
            other => panic!("expected the gate's exec, got {other:?}"),
        };
        cancel.cancel();
        assert!(matches!(running.await.unwrap(), Err(GateError::Stopped)));
        got
    };
    let own = sent("shell", caps(true, true)).await.expect("a check has a sandbox");
    assert_eq!((own.dir.as_str(), Some(own.name)), (checkout, andaime_proto::gate_sandbox_name(checkout)));
    assert!(sent("look", caps(true, true)).await.is_some());
    assert_eq!(sent("repo", caps(true, true)).await, None);
    assert!(gate.sandboxed(&worker, checkout) && gate.worker_info(&worker).unwrap().look);
    assert_eq!(gate.tidied(), std::slice::from_ref(&worker), "its finished tasks are still cleared away");

    // A worker that cannot run them now, and an older one that never could, is no gate worker:
    // nothing is sent to it as the worker itself, where the tools a repository declares are not brought.
    for (ready, gate_cap, why) in
        [(false, true, "cannot run a checkout in a sandbox"), (true, false, "older than gate sandboxes")]
    {
        let mut rx = hub.attach(&worker, caps(ready, gate_cap));
        assert_eq!(gate.workers(), Vec::<String>::new(), "ready={ready} gate={gate_cap}");
        assert!(!gate.sandboxed(&worker, checkout));
        assert!(!gate.worker_info(&worker).unwrap().look);
        assert_eq!(gate.tidied(), std::slice::from_ref(&worker), "cleanup needs no sandbox");
        let id = format!("gate.T-001.deny.{ready}.{gate_cap}");
        let call = ExecCall {
            worker: worker.clone(),
            id: id.clone(),
            tool: "shell".into(),
            input: json!({"command": "make check"}),
            cwd: Some(checkout.into()),
            timeout: Duration::from_secs(60),
        };
        let out = gate.exec(call, &CancellationToken::new()).await;
        assert!(matches!(&out, Err(GateError::Worker(message)) if message.contains(why)), "{out:?}");
        assert!(rx.try_recv().is_err(), "nothing ran as the worker itself");
        assert!(hub.open_gate_execs(&worker, &id).await.unwrap().is_empty(), "no exec row was left");
    }
    let _rx = hub.attach(&worker, caps(true, true));
    assert_eq!(gate.workers(), std::slice::from_ref(&worker));
}

#[tokio::test]
async fn tidying_continues_on_a_draining_or_quarantined_worker_that_can_clean() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities {
        tools: vec!["repo".into()],
        task_cleanup: true,
        task_cleanup_draining: true,
        ..Default::default()
    };
    let full = andaime_proto::Load { disk_free_mb: 512, disk_total_mb: 200 * 1024, ..Default::default() };
    let _rx = hub.attach_with_load(&worker, caps, full);
    hub.drain(&worker, true).await.unwrap();
    let gate = HubExec::new(Arc::clone(&hub));
    assert!(gate.workers().is_empty(), "a short worker takes no gate work");
    assert_eq!(gate.tidied(), std::slice::from_ref(&worker), "a short draining worker still gives back room");
    hub.record_worker_fault(&worker, "git_unreadable", true, "gate", "broken reflog").await;
    hub.record_worker_fault(&worker, "checkout_corrupt", true, "builder-01", "no usable git directory").await;
    assert!(hub.worker_quarantined(&worker).await);
    assert_eq!(gate.tidied(), std::slice::from_ref(&worker), "a quarantined worker still gives back room");
    hub.store().close().await;
}

/// Seen live: tests that began just after a restart of the controller, before the workers were back, ran for an
/// hour as the worker itself, and began anew at the next restart, for they were other calls then.
#[tokio::test]
async fn a_call_for_a_worker_that_is_not_back_yet_waits_with_its_sandbox() {
    let kit = crate::run::testkit::Kit::new().await;
    let settings = RunSettings { sandbox: Some(sandbox_plan()), ..(*kit.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let worker = crate::hub::testing::enroll_as(&ctx.store, "w-late").await;
    let link: Arc<dyn WorkerLink> = Arc::new(HubLink::of_run(&ctx));
    let caller = Caller { agent: "builder-01".into(), session: 1, role: andaime_agent::Role::Builder, task: None };
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let exec = LinkExec::new(&ctx, &link, &caller, &worker, until);
    let checkout = "preflight/demo/T-1/abc-def";
    assert!(exec.sandboxed(&worker, checkout));
    let call = ExecCall {
        worker: worker.clone(),
        id: "builder-01.1.1.0.exam.A.1".into(),
        tool: "shell".into(),
        input: json!({"command": "sh test.sh"}),
        cwd: Some(checkout.into()),
        timeout: Duration::from_secs(30),
    };
    let cancel = CancellationToken::new();
    let asked = async {
        loop {
            if let Some(row) = ctx.store.exec(&call.id).await.unwrap() {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let row = tokio::select! {
        out = exec.exec(call.clone(), &cancel) => panic!("nobody is there to answer: {out:?}"),
        row = asked => row,
    };
    assert_eq!(row.sandbox.map(|s| s.dir), Some(checkout.to_owned()));
}

/// A worker that reports no gate sandboxes when the link is made, and gains them while a preflight
/// or prove runs: from then on its calls carry the checkout's sandbox, never run as the worker.
#[tokio::test]
async fn a_worker_that_gains_gate_sandboxes_mid_run_runs_sandboxed() {
    struct FlipLink {
        worker: String,
        gate: std::sync::Mutex<bool>,
        sent: std::sync::Mutex<Vec<Option<andaime_proto::Sandbox>>>,
    }

    #[async_trait]
    impl WorkerLink for FlipLink {
        fn online(&self) -> Vec<String> {
            vec![self.worker.clone()]
        }

        fn worker_caps(&self, worker: &str) -> Option<andaime_proto::Capabilities> {
            (worker == self.worker).then(|| andaime_proto::Capabilities {
                sandbox: andaime_proto::SandboxCaps {
                    ready: true,
                    image: crate::sandbox::DEFAULT_IMAGE.into(),
                    gate: *self.gate.lock().unwrap(),
                    ..Default::default()
                },
                tools: vec!["shell".into()],
                ..Default::default()
            })
        }

        async fn run(
            &self,
            _exec: andaime_store::NewExec,
            sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            self.sent.lock().unwrap().push(sandbox);
            Ok(ToolOutput::ok("ok"))
        }

        fn changes(&self) -> futures::stream::BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    let kit = crate::run::testkit::Kit::new().await;
    let settings = RunSettings { sandbox: Some(sandbox_plan()), ..(*kit.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let worker = "w-gains".to_owned();
    let link = Arc::new(FlipLink {
        worker: worker.clone(),
        gate: std::sync::Mutex::new(false),
        sent: std::sync::Mutex::new(Vec::new()),
    });
    let dyn_link: Arc<dyn WorkerLink> = link.clone();
    let caller = Caller { agent: "builder-01".into(), session: 1, role: andaime_agent::Role::Builder, task: None };
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let exec = LinkExec::new(&ctx, &dyn_link, &caller, &worker, until);
    let checkout = "preflight/demo/T-1/abc-def";
    assert!(!exec.sandboxed(&worker, checkout), "it cannot run gate sandboxes yet");
    let call = ExecCall {
        worker: worker.clone(),
        id: "builder-01.1.1.0.exam.A.1".into(),
        tool: "shell".into(),
        input: json!({"command": "sh test.sh"}),
        cwd: Some(checkout.into()),
        timeout: Duration::from_secs(30),
    };
    let refused = exec.exec(call.clone(), &CancellationToken::new()).await;
    assert!(
        matches!(&refused, Err(GateError::Worker(why)) if why.contains("older than gate sandboxes")),
        "{refused:?}"
    );
    assert!(link.sent.lock().unwrap().is_empty(), "a call that needs a checkout's sandbox never runs as the worker");
    *link.gate.lock().unwrap() = true;
    assert!(exec.sandboxed(&worker, checkout), "its gate sandboxes came after the link was made");
    let out = exec.exec(call, &CancellationToken::new()).await.unwrap();
    assert_eq!(out.content, "ok");
    let sent = link.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let plan = sent[0].as_ref().expect("the call carries the checkout's sandbox");
    assert_eq!(plan.dir, checkout);
    assert_eq!(Some(plan.name.clone()), andaime_proto::gate_sandbox_name(checkout));
}

const TRIED: &str = "preflight/demo/red-team/0123456789ab-01abc";

fn sealed_call(worker: &str, id: &str, tool: &str, cwd: Option<&str>) -> ExecCall {
    ExecCall {
        worker: worker.into(),
        id: id.into(),
        tool: tool.into(),
        input: json!({"command": "python3 try.py"}),
        cwd: cwd.map(str::to_owned),
        timeout: Duration::from_secs(60),
    }
}

/// What a sealed call must never do: run as the worker itself, or with the network that the gate has.
/// Everywhere the gate's own calls would, it is refused, and nothing is sent or stored.
#[tokio::test]
async fn a_sealed_call_runs_sealed_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let plan = sandbox_plan();
    assert_eq!(plan.gate.profile, crate::sandbox::DIRECT, "the gate itself has a network");
    let caps = |ready: bool, gate: bool, sealed: bool| andaime_proto::Capabilities {
        sandbox: andaime_proto::SandboxCaps { ready, image: plan.image.clone(), gate, sealed, ..Default::default() },
        tools: vec!["repo".into(), "look".into(), "shell".into()],
        ..Default::default()
    };
    let stop = CancellationToken::new();
    let exec: Arc<dyn GateExec> = Arc::new(HubExec::sandboxing(Arc::clone(&hub), plan.clone()));
    let sealed = Sealed::new(&exec);
    assert!(
        !sealed.sandboxed(&worker, TRIED),
        "a worker that is not there seals nothing, for it may come back as another"
    );

    // Two older workers, one whose Docker is gone, and a project without sandboxes.
    for (n, (caps, exec)) in [
        (caps(true, false, false), Arc::clone(&exec)),
        (caps(true, true, false), Arc::clone(&exec)),
        (caps(false, true, true), Arc::clone(&exec)),
        (caps(true, true, true), Arc::new(HubExec::new(Arc::clone(&hub))) as Arc<dyn GateExec>),
    ]
    .into_iter()
    .enumerate()
    {
        let mut rx = hub.attach(&worker, caps);
        let sealed = Sealed::new(&exec);
        assert!(!sealed.sandboxed(&worker, TRIED) && !exec.seals(&worker, TRIED), "{n}");
        let id = format!("no.{n}");
        let out = sealed.exec(sealed_call(&worker, &id, "shell", Some(TRIED)), &stop).await;
        assert!(matches!(&out, Err(GateError::Worker(why)) if why.contains("cannot be sealed")), "{n}: {out:?}");
        assert!(
            rx.try_recv().is_err() && hub.open_gate_execs(&worker, &id).await.unwrap().is_empty(),
            "{n}: something was sent"
        );
    }

    // On a worker that can: another tool, no folder, and a folder that is somebody else's.
    let mut rx = hub.attach(&worker, caps(true, true, true));
    assert!(sealed.sandboxed(&worker, TRIED));
    for (n, (tool, cwd)) in [
        ("repo", Some(TRIED)),
        ("web_fetch", Some(TRIED)),
        ("browse", Some(TRIED)),
        ("write", Some(TRIED)),
        ("shell", None),
        ("shell", Some("gate-attempts/demo/7.0.01abc")),
        ("shell", Some("gate-main/demo/7")),
        ("shell", Some("agents/builder-01/T-1")),
        ("shell", Some("preflight/demo/../../agents")),
        ("shell", Some("/etc")),
        ("shell", Some("")),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("other.{n}");
        let out = sealed.exec(sealed_call(&worker, &id, tool, cwd), &stop).await;
        assert!(
            matches!(&out, Err(GateError::Worker(why)) if why.contains("cannot be sealed")),
            "{tool} {cwd:?}: {out:?}"
        );
        assert!(
            rx.try_recv().is_err() && hub.open_gate_execs(&worker, &id).await.unwrap().is_empty(),
            "{tool} {cwd:?} was sent"
        );
    }
}

/// The sandbox goes out with the call whatever the gate's profile says, and what was sealed once is never
/// opened again: neither the folder, nor a call that ran there with a network before.
#[tokio::test]
async fn what_is_sealed_has_no_network_and_stays_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    for profile in [crate::sandbox::DIRECT, crate::sandbox::OFFLINE, "nobody-knows-it"] {
        let mut plan = sandbox_plan();
        plan.gate.profile = profile.into();
        let caps = andaime_proto::Capabilities {
            sandbox: andaime_proto::SandboxCaps {
                ready: true,
                image: plan.image.clone(),
                gate: true,
                sealed: true,
                ..Default::default()
            },
            tools: vec!["repo".into(), "shell".into()],
            ..Default::default()
        };
        let exec: Arc<dyn GateExec> = Arc::new(HubExec::sandboxing(Arc::clone(&hub), plan));
        let sealed = Sealed::new(&exec);
        let mut rx = hub.attach(&worker, caps);
        let mut sent = async |exec: &dyn GateExec, id: &str, sent_as: &str| {
            let stop = CancellationToken::new();
            let running = exec.exec(sealed_call(&worker, id, "shell", Some(TRIED)), &stop);
            tokio::pin!(running);
            loop {
                tokio::select! {
                    out = &mut running => return Err(out),
                    got = rx.recv() => match got {
                        // What was sent before comes once more when the worker is back.
                        Some(andaime_proto::ControllerMsg::Exec { exec_id, .. }) if exec_id != sent_as => {}
                        Some(andaime_proto::ControllerMsg::Exec { sandbox, services, .. }) => {
                            assert!(services.is_none());
                            return Ok(sandbox);
                        }
                        other => panic!("expected an exec, got {other:?}"),
                    },
                }
            }
        };
        // The build comes first, with the gate's network.
        let build = format!("build.{profile}");
        if profile == crate::sandbox::DIRECT {
            let open = sent(exec.as_ref(), &build, &build).await.unwrap().unwrap();
            assert_eq!(open.network, Network::Default);
            // The same id is another call where it is sealed, though that one still runs.
            let own = sent(&sealed, &build, &format!("{build}.sealed")).await.unwrap().unwrap();
            assert_eq!(own.network, Network::Sealed);
        }
        let id = format!("try.{profile}");
        let own = sent(&sealed, &id, &format!("{id}.sealed")).await.unwrap().expect("never without a sandbox");
        assert_eq!((own.network, own.egress, own.dir.as_str()), (Network::Sealed, None, TRIED), "{profile}");
        assert_eq!(own.cpus, 2.0, "an agent's share");
        for id in [&format!("after.{profile}"), &build, &id] {
            let out = sent(exec.as_ref(), id, id).await.unwrap_err();
            assert!(matches!(&out, Err(GateError::Worker(why)) if why.contains("was sealed")), "{profile}: {out:?}");
        }
        let mut again = sealed_call(&worker, &format!("again.{profile}"), "repo", None);
        again.input = repo::checkout_commit_input("demo", TRIED, "0123");
        let out = exec.exec(again, &CancellationToken::new()).await;
        assert!(matches!(&out, Err(GateError::Worker(why)) if why.contains("was sealed")), "{profile}: {out:?}");
        // Nor does a call in another folder take over the id of one, and with it the network of its row.
        let other = sealed_call(&worker, &format!("{id}.sealed"), "shell", Some("preflight/demo/T-1/0123-02"));
        let out = exec.exec(other, &CancellationToken::new()).await;
        assert!(matches!(&out, Err(GateError::Worker(why)) if why.contains("is the id of a sealed call")), "{out:?}");
    }
}

/// An implementation that says nothing of sealing refuses, and whoever holds a [`Sealed`] never reaches its
/// open way.
#[tokio::test]
async fn whoever_does_not_say_how_seals_nothing() {
    struct Open;
    #[async_trait]
    impl GateExec for Open {
        fn workers(&self) -> Vec<String> {
            vec!["w".into()]
        }
        fn sandboxed(&self, _: &str, _: &str) -> bool {
            true
        }
        async fn exec(&self, call: ExecCall, _: &CancellationToken) -> Result<ToolOutput, GateError> {
            panic!("{} ran in the open", call.tool)
        }
    }
    let open: Arc<dyn GateExec> = Arc::new(Open);
    let sealed: Arc<dyn GateExec> = Arc::new(Sealed::new(&open));
    let twice = Sealed::new(&sealed);
    let stop = CancellationToken::new();
    for exec in [sealed.as_ref(), &twice] {
        assert_eq!(exec.workers(), ["w"]);
        assert!(!exec.sandboxed("w", TRIED) && !exec.seals("w", TRIED));
        for tool in ["shell", "read", "repo", "look"] {
            let call = sealed_call("w", "x", tool, Some(TRIED));
            assert!(matches!(exec.exec(call.clone(), &stop).await, Err(GateError::Worker(_))), "{tool}");
            assert!(matches!(exec.exec_sealed(call, &stop).await, Err(GateError::Worker(_))), "{tool}");
        }
        let cleaned = exec.clean_dir("w", TRIED, 0, &stop).await.unwrap();
        assert_eq!(cleaned, CleanOutcome::Unsupported, "it clears nothing away either");
    }
}

fn sandbox_plan() -> crate::sandbox::SandboxPlan {
    crate::sandbox::SandboxPlan {
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 4096,
        pids: 512,
        profiles: crate::sandbox::NetProfile::built_in(),
        gate: crate::sandbox::GateSandbox::default(),
    }
}

/// A worker that starts draining while a round is in flight takes no more work: the gate
/// gives the call up at once and its round moves to another worker, instead of waiting for
/// the drain to end or the exec to time out.
#[tokio::test]
async fn a_call_on_a_draining_worker_is_given_up_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let _rx = hub.attach(&worker, caps);
    let gate = HubExec::new(Arc::clone(&hub));
    hub.drain(&worker, true).await.unwrap();
    let call = ExecCall {
        worker,
        id: "gate.T-001.1.merge".into(),
        tool: "repo".into(),
        input: json!({"action": "merge", "dir": "gate/demo"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let out = gate.exec(call, &CancellationToken::new()).await;
    assert!(matches!(out, Err(GateError::WorkerGone(_))), "{out:?}");
}

/// A worker with too much to do says nothing for a minute or two and comes back with all it ran:
/// a check of many minutes is not begun again for that. One that stays away is given up.
#[tokio::test]
async fn a_call_on_a_worker_that_went_silent_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities { tools: vec!["repo".into()], ..Default::default() };
    let gate = Arc::new(HubExec::new(Arc::clone(&hub)));
    let call = |id: &str| {
        let call = ExecCall {
            worker: worker.clone(),
            id: id.into(),
            tool: "shell".into(),
            input: json!({"command": "make check"}),
            cwd: None,
            timeout: Duration::from_secs(900),
        };
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.exec(call, &CancellationToken::new()).await })
    };
    let mut rx = hub.attach(&worker, caps.clone());
    let running = call("gate.T-001.1.0.check0");
    assert!(matches!(rx.recv().await, Some(andaime_proto::ControllerMsg::Exec { .. })));

    let falls_silent = |secs: u64| {
        hub.hears_nothing(secs);
        assert!(hub.live_workers().is_empty() && gate.workers().is_empty(), "nothing new goes there");
    };
    falls_silent(36);
    // What is asked of it meanwhile goes out when it is back.
    let next = call("gate.T-001.1.0.check1");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!running.is_finished() && !next.is_finished() && gate.away(&worker));
    let mut rx = hub.attach(&worker, caps.clone());
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, .. }) => assert_eq!(exec_id, "gate.T-001.1.0.check1"),
        other => panic!("expected the second check, got {other:?}"),
    }
    for id in ["gate.T-001.1.0.check0", "gate.T-001.1.0.check1"] {
        hub.answered(&worker, id, ToolOutput::ok("ok")).await;
    }
    assert_eq!(running.await.unwrap().unwrap().content, "ok");
    assert_eq!(next.await.unwrap().unwrap().content, "ok");

    // It stays away, or is told to go: the round moves to another worker.
    let lost = call("gate.T-001.1.1.check0");
    assert!(rx.recv().await.is_some());
    falls_silent(36);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!lost.is_finished() && gate.away(&worker));
    hub.hears_nothing(300);
    let out = tokio::time::timeout(Duration::from_secs(30), lost).await.expect("not waited for for ever");
    assert!(matches!(out.unwrap(), Err(GateError::WorkerGone(_))));
    let _rx = hub.attach(&worker, caps);
    falls_silent(36);
    assert!(gate.away(&worker));
    hub.drain(&worker, true).await.unwrap();
    assert!(!gate.away(&worker));
}

/// A worker whose disk is full takes no gate work until its heartbeat reports room again, and a
/// full-disk failure holds it out before the next heartbeat.
#[tokio::test]
async fn a_full_worker_takes_no_gate_work_until_its_disk_has_room_again() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities { tools: vec!["repo".into()], ..Default::default() };
    let full = andaime_proto::Load { disk_free_mb: 512, disk_total_mb: 200 * 1024, ..Default::default() };
    let room = andaime_proto::Load { disk_free_mb: 120 * 1024, disk_total_mb: 200 * 1024, ..Default::default() };
    let _rx = hub.attach_with_load(&worker, caps, full);
    let gate = HubExec::new(Arc::clone(&hub));
    assert!(gate.workers().is_empty(), "a worker with a full disk is not gate-capable");
    assert!(gate.worker_info(&worker).is_some_and(|w| w.short_of_disk));
    hub.beat(&worker, room);
    let eligible = gate.workers();
    assert_eq!(eligible.len(), 1, "room on its disk makes it eligible again");
    assert_eq!(eligible.first().map(String::as_str), Some(worker.as_str()));
    assert!(gate.worker_info(&worker).is_some_and(|w| !w.short_of_disk));
    // A failed write says the disk is full at once, before the next heartbeat.
    hub.record_worker_fault(&worker, "fs_full", true, "gate", "No space left on device").await;
    assert!(gate.workers().is_empty(), "a full-disk failure holds it out at once");
    hub.beat(&worker, room);
    let eligible = gate.workers();
    assert_eq!(eligible.len(), 1, "the heartbeat clears the hold");
    assert_eq!(eligible.first().map(String::as_str), Some(worker.as_str()));
    hub.store().close().await;
}

#[tokio::test]
async fn worker_info_maps_capabilities_and_attaches_to_hub_exec() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities {
        boot_id: "0123456789abcdef0123456789abcdef".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        os: "linux".into(),
        arch: "x86_64".into(),
        cpus: 8,
        memory_mb: 16_384,
        slots: 4,
        labels: vec!["heavy".into()],
        tools: vec!["repo".into()],
        ..Default::default()
    };
    let _rx = hub.attach(&worker, caps.clone());
    let gate = HubExec::new(Arc::clone(&hub));
    let info = gate.worker_info(&worker).expect("the connected worker has info");
    assert_eq!(
        info,
        GateWorker {
            id: worker.clone(),
            boot_id: caps.boot_id.clone(),
            os: caps.os.clone(),
            arch: caps.arch.clone(),
            shell_env_digest: caps.shell_env_digest.clone(),
            image: caps.sandbox.image.clone(),
            cpus: 8,
            memory_mb: 16_384,
            slots: 4,
            running: 0,
            labels: vec!["heavy".into()],
            checkout_commit: true,
            verify_checkout: true,
            gate_cleanup: true,
            task_cleanup: false,
            look: false,
            pressure: 0,
            strained: false,
            short_of_disk: false,
            leaves: false,
        }
    );
    assert_eq!(gate.worker_info("w-99"), None);
    assert!(gate.supports_cleanup(&worker));
}

/// The worker never cleans a path it does not know as a gate checkout: that answer is final. A
/// fault of the moment is an error, and the clean-up is tried again.
#[test]
fn a_path_the_worker_refuses_to_clean_is_told_from_a_fault() {
    let answer = |why: &str| super::exec::final_clean_answer(why);
    let refused = answer("Error: `gate-odd/demo/1` is not a gate checkout path Andaime cleans");
    assert!(matches!(&refused, Some(CleanOutcome::Refused(why)) if why.contains("gate-odd/demo/1")), "{refused:?}");
    let old = answer("Error: bad repo input: unknown variant `clean_gate`");
    assert_eq!(old, Some(CleanOutcome::Unsupported), "an older worker may be updated: its rows stay");
    assert_eq!(answer("Error: could not remove gate-attempts/demo/1: the disk is read-only"), None);
}
