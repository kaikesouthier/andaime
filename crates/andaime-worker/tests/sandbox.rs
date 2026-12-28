//! Agent sandboxes against a real Docker. They run only with `ANDAIME_DOCKER_TESTS=1`, on a Linux
//! machine whose Docker the test user can reach and that has the sandbox image
//! (`deploy/build-sandbox-image.sh`; `ANDAIME_SANDBOX_IMAGE` names another one). Otherwise each
//! test says why it skipped and passes.

// A test crate: its helpers fail by panicking and report skips and what they saw, like the tests
// themselves (clippy.toml allows this inside `#[test]` functions only).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

use andaime_core::ToolOutput;
use andaime_proto::{EgressProfile, EgressTotals, Network, Sandbox, ServiceAccess, ServiceVar};
use andaime_tools::OutputSink;
use andaime_worker::executor::{Call, Executor, Start};
use andaime_worker::sandbox::{DEFAULT_IMAGE, SandboxSettings};
use andaime_worker::services::Relay;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

const SECRET: &str = "worker-private-key-material";

fn image() -> String {
    std::env::var("ANDAIME_SANDBOX_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned())
}

/// Whether the Docker tests run; says why not when they do not.
fn enabled(test: &str) -> bool {
    if std::env::var("ANDAIME_DOCKER_TESTS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!(
        "skipped {test}: set ANDAIME_DOCKER_TESTS=1 to run the Docker sandbox tests (they need Docker and the image {})",
        image()
    );
    false
}

fn sandbox(agent: &str) -> Sandbox {
    Sandbox {
        name: agent.to_owned(),
        dir: format!("agents/{agent}"),
        image: image(),
        cpus: 1.0,
        memory_mb: 512,
        pids: 128,
        network: Network::Disabled,
        egress: None,
    }
}

/// `agent`'s sandbox on the `proxy` network with a profile allowing `allow`.
fn proxied(agent: &str, profile: &str, allow: &[&str]) -> Sandbox {
    let egress = EgressProfile { name: profile.to_owned(), allow: allow.iter().map(|&r| r.to_owned()).collect() };
    Sandbox { network: Network::Proxy, egress: Some(egress), ..sandbox(agent) }
}

/// A worker with its data directory (holding a key), a workspace with agents `a` and `b`, and
/// its own name, so its containers are its own.
struct World {
    dir: tempfile::TempDir,
    ex: Executor,
    worker: String,
    next: AtomicUsize,
}

static WORLDS: AtomicUsize = AtomicUsize::new(0);

impl World {
    fn new() -> Self {
        Self::with(|_| {})
    }

    /// A world whose sandbox settings `change` adjusts.
    fn with(change: impl FnOnce(&mut SandboxSettings)) -> Self {
        Self::built(change, |ex| ex)
    }

    /// As [`World::with`], with an executor that `more` completes.
    fn built(change: impl FnOnce(&mut SandboxSettings), more: impl FnOnce(Executor) -> Executor) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = format!("t{}-{}", std::process::id(), WORLDS.fetch_add(1, Ordering::Relaxed));
        let mut settings = SandboxSettings { image: image(), ..SandboxSettings::new(&worker) };
        change(&mut settings);
        let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws")).unwrap().with_sandboxes(settings);
        let ex = more(ex);
        std::fs::write(dir.path().join("data/worker.key"), SECRET).unwrap();
        for agent in ["a", "b"] {
            let task = dir.path().join(format!("ws/agents/{agent}/T-1"));
            std::fs::create_dir_all(&task).unwrap();
            std::fs::write(task.join("notes.txt"), format!("notes of {agent}\n")).unwrap();
        }
        Self { dir, ex, worker, next: AtomicUsize::new(0) }
    }

    fn path(&self, rel: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap().join(rel)
    }

    fn call(&self, sandbox: Sandbox, tool: &str, input: Value) -> Call {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        Call {
            exec_id: format!("{}.{n}", sandbox.name),
            tool: tool.to_owned(),
            input,
            cwd: None,
            timeout: Duration::from_secs(120),
            sandbox: Some(sandbox),
            web_proxy: None,
            services: None,
        }
    }

    async fn run(&self, call: Call, output: Option<OutputSink>) -> ToolOutput {
        let Ok(Start::New(cancel)) = self.ex.begin(&call.exec_id) else { panic!("{} is not new", call.exec_id) };
        self.ex.run(call, cancel, output).await.0
    }

    async fn tool(&self, agent: &str, tool: &str, input: Value) -> ToolOutput {
        self.run(self.call(sandbox(agent), tool, input), None).await
    }

    /// A shell call in `sandbox`, which must have exited 0: its output and its result.
    async fn sh_in(&self, sandbox: Sandbox, command: &str) -> (String, ToolOutput) {
        let out = self.run(self.call(sandbox, "shell", json!({"command": command})), None).await;
        assert!(!out.is_error && out.content.ends_with("[exit code: 0]"), "{command}: {}", out.content);
        (out.content.trim_end_matches("[exit code: 0]").trim_end().to_owned(), out)
    }

    async fn shell(&self, agent: &str, command: &str) -> ToolOutput {
        self.tool(agent, "shell", json!({"command": command})).await
    }

    /// The command's output, which must have exited 0.
    async fn sh(&self, agent: &str, command: &str) -> String {
        let out = self.shell(agent, command).await;
        assert!(!out.is_error && out.content.ends_with("[exit code: 0]"), "{command}: {}", out.content);
        out.content.trim_end_matches("[exit code: 0]").trim_end().to_owned()
    }

    fn container(&self, agent: &str) -> String {
        self.ex.sandboxes().container_name(agent)
    }

    /// This world's containers, from Docker.
    fn containers(&self) -> Vec<String> {
        let filter = format!("label=andaime.worker={}", self.worker);
        let out = docker(&["ps", "--all", "--filter", &filter, "--format", "{{.Names}}"]);
        out.lines().map(str::to_owned).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let names = self.containers();
        if !names.is_empty() {
            let mut args = vec!["rm", "--force"];
            args.extend(names.iter().map(String::as_str));
            docker(&args);
        }
    }
}

fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Processes in the container whose command line starts with `prefix`, other than the check.
async fn processes(w: &World, agent: &str, prefix: &str) -> usize {
    let script = format!(
        "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null; echo; done | grep -c '^{prefix}' || true"
    );
    w.sh(agent, &script).await.trim().parse().unwrap()
}

#[tokio::test]
async fn the_worker_reports_sandboxes_ready() {
    if !enabled("the_worker_reports_sandboxes_ready") {
        return;
    }
    let w = World::new();
    let caps = w.ex.sandboxes().probe().await;
    assert!(caps.ready, "{caps:?}");
    assert!(!caps.docker.is_empty() && caps.problem.is_none(), "{caps:?}");
}

#[tokio::test]
async fn a_shell_cannot_read_the_worker_key_or_anything_outside_the_agents_folder() {
    if !enabled("a_shell_cannot_read_the_worker_key_or_anything_outside_the_agents_folder") {
        return;
    }
    let w = World::new();
    let key = w.path("data/worker.key");
    let workspace = w.path("ws");
    // The agent's folder is /work, and it is all the container has of the worker.
    assert_eq!(w.sh("a", "pwd; ls /work; cat /work/T-1/notes.txt").await, "/work\nT-1\nnotes of a");
    let out = w.shell("a", &format!("cat {}", key.display())).await;
    assert!(out.content.contains("No such file") && !out.content.contains(SECRET), "{}", out.content);
    let out = w.shell("a", &format!("ls {}", workspace.display())).await;
    assert!(out.content.contains("No such file"), "{}", out.content);
    // Nothing on the container's file system holds the key, wherever it might be mounted.
    assert_eq!(w.sh("a", &search_all(SECRET)).await, "", "the key is visible in the sandbox");
    assert_eq!(w.sh("a", "grep -c ' /work ' /proc/self/mounts").await, "1");
    // It runs as the folder's owner, never root, with no capabilities and a read-only root.
    let uid = w.sh("a", "id -u").await;
    assert_ne!(uid, "0");
    assert_eq!(uid, std::fs::metadata(w.path("ws/agents/a")).map(|m| uid_of(&m)).unwrap());
    assert_eq!(w.sh("a", "grep CapEff /proc/self/status").await, "CapEff:\t0000000000000000");
    let out = w.shell("a", "touch /etc/x").await;
    assert!(out.content.contains("Read-only file system"), "{}", out.content);
    w.sh("a", "touch /tmp/x /work/made-inside").await;
    assert!(w.path("ws/agents/a/made-inside").exists());
    // No network but loopback.
    assert_eq!(w.sh("a", "ls /sys/class/net").await, "lo");
}

/// A command that lists every file in the container holding `text`, skipping the kernel's
/// file systems and devices.
fn search_all(text: &str) -> String {
    format!(
        "grep -rlF -D skip --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -e '{text}' / 2>/dev/null || true"
    )
}

#[cfg(unix)]
fn uid_of(meta: &std::fs::Metadata) -> String {
    std::os::unix::fs::MetadataExt::uid(meta).to_string()
}

#[cfg(not(unix))]
fn uid_of(_meta: &std::fs::Metadata) -> String {
    String::new()
}

#[tokio::test]
async fn a_shell_cannot_see_another_agents_folder() {
    if !enabled("a_shell_cannot_see_another_agents_folder") {
        return;
    }
    let w = World::new();
    let theirs = w.path("ws/agents/b/T-1/notes.txt");
    let out = w.shell("a", &format!("cat {} /work/../b/T-1/notes.txt", theirs.display())).await;
    assert!(!out.content.contains("notes of b"), "{}", out.content);
    assert_eq!(w.sh("a", "ls /work/..").await.lines().filter(|l| *l == "b" || *l == "agents").count(), 0);
    assert_eq!(w.sh("a", &search_all("notes of b")).await, "");
    // And b sees its own folder, not a's.
    assert_eq!(w.sh("b", "cat /work/T-1/notes.txt").await, "notes of b");
    assert_ne!(w.container("a"), w.container("b"));
    assert_eq!(w.containers().len(), 2);
}

#[tokio::test]
async fn the_timeout_kills_the_command_and_everything_it_started() {
    if !enabled("the_timeout_kills_the_command_and_everything_it_started") {
        return;
    }
    let w = World::new();
    let started = std::time::Instant::now();
    let out = w
        .tool(
            "a",
            "shell",
            json!({"command": "sleep 1001 & setsid sleep 1002 & echo started; sleep 1003", "timeout_secs": 2}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.starts_with("started\n[still running when the time was over: ")
            && ["sleep 1001 (", "sleep 1002 (", "sleep 1003 ("].iter().all(|one| out.content.contains(one))
            && !out.content.contains("sh -c")
            && out.content.ends_with("[timed out after 2 s; the command and the processes it started were killed]"),
        "{}",
        out.content
    );
    assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
    // Nothing survived, not even the process that left the group.
    assert_eq!(processes(&w, "a", "sleep 100").await, 0);

    // The worker's own deadline stops it too, and so does a cancel.
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "sleep 1004"}));
    call.timeout = Duration::from_secs(2);
    let out = w.run(call, None).await;
    assert!(out.is_error && out.content.contains("did not finish within 2 s"), "{}", out.content);
    let call = w.call(sandbox("a"), "shell", json!({"command": "echo go; sleep 1005"}));
    let id = call.exec_id.clone();
    let Ok(Start::New(cancel)) = w.ex.begin(&id) else { panic!("new") };
    let (tx, mut rx) = mpsc::channel(8);
    let running = w.ex.run(call, cancel, Some(OutputSink::new(tx)));
    let cancelling = async {
        assert_eq!(rx.recv().await.as_deref(), Some("go\n"), "output streams while it runs");
        w.ex.cancel(&id);
    };
    let ((out, _), ()) = tokio::join!(running, cancelling);
    assert!(out.is_error && out.content.contains("[cancelled;"), "{}", out.content);
    assert_eq!(processes(&w, "a", "sleep 100").await, 0);
}

#[tokio::test]
async fn shell_results_keep_their_shape() {
    if !enabled("shell_results_keep_their_shape") {
        return;
    }
    let w = World::new();
    let out = w.shell("a", "echo out; echo err >&2; exit 3").await;
    assert!(!out.is_error);
    assert!(out.content.contains("out\n") && out.content.contains("err\n"), "{}", out.content);
    assert!(out.content.ends_with("[exit code: 3]"), "{}", out.content);
    assert_eq!(out.metadata["exit_code"], 3);
    // The output cap holds: the beginning and the end are kept.
    let out = w.shell("a", "seq 1 200000").await;
    assert!(out.truncated && out.content.len() <= 64 * 1024, "{}", out.content.len());
    assert!(out.content.starts_with("1\n2\n") && out.content.ends_with("200000\n[exit code: 0]"));
    // What a command leaves running is killed when it ends.
    let started = std::time::Instant::now();
    let out = w.shell("a", "sleep 1006 & echo left").await;
    assert!(
        out.content
            .ends_with("left\n[processes the command left running in the background were killed]\n[exit code: 0]"),
        "{}",
        out.content
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(processes(&w, "a", "sleep 1006").await, 0);
    // One that took much is named. `tail` keeps what has no line break, and waits for the end of it.
    let out = w.shell("a", "(head -c 314572800 /dev/zero; sleep 1006) | tail >/dev/null & sleep 3; exit 4").await;
    let said = out.content.split_once("were killed; the greediest of them: tail (").map(|(_, said)| said);
    let said = said.unwrap_or_else(|| panic!("{}", out.content));
    let megabytes = said.split_once("processor time, ").and_then(|(_, mb)| mb.split_once(" MB)]\n[exit code: 4]"));
    let megabytes: u32 = megabytes.unwrap_or_else(|| panic!("{said}")).0.parse().unwrap();
    assert!((300..400).contains(&megabytes), "{}", out.content);
    // The working directory maps into the container; one outside the folder is refused.
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "pwd"}));
    call.cwd = Some("agents/a/T-1".into());
    assert!(w.run(call, None).await.content.starts_with("/work/T-1\n"));
    let mut call = w.call(sandbox("a"), "shell", json!({"command": "pwd"}));
    call.cwd = Some("agents/b".into());
    let out = w.run(call, None).await;
    assert!(out.is_error && out.content.contains("not allowed"), "{}", out.content);
}

#[tokio::test]
async fn the_container_is_reused_and_made_again_after_docker_rm() {
    if !enabled("the_container_is_reused_and_made_again_after_docker_rm") {
        return;
    }
    let w = World::new();
    assert!(!w.sh("a", "whoami").await.is_empty(), "whoever runs the commands has a name");
    let first = w.sh("a", "hostname; echo kept > /tmp/state").await;
    assert_eq!(w.sh("a", "hostname; cat /tmp/state").await, format!("{first}\nkept"), "the same container");
    assert_eq!(w.containers(), [w.container("a")]);

    docker(&["rm", "--force", &w.container("a")]);
    let again = w.sh("a", "hostname; cat /tmp/state 2>/dev/null || echo fresh").await;
    assert_ne!(again.lines().next(), Some(first.as_str()), "a new container");
    assert!(again.ends_with("fresh"), "{again}");

    // A stopped container is made again too.
    docker(&["kill", &w.container("a")]);
    assert!(w.sh("a", "cat /tmp/state 2>/dev/null || echo fresh").await.ends_with("fresh"));

    // So is one whose settings changed.
    let before = w.sh("a", "hostname").await;
    let call = w.call(Sandbox { memory_mb: 768, ..sandbox("a") }, "shell", json!({"command": "hostname"}));
    let out = w.run(call, None).await;
    assert!(!out.is_error && !out.content.starts_with(&before), "{}", out.content);

    // Removing it leaves the agent's folder.
    w.ex.sandboxes().remove("a").await.unwrap();
    assert!(w.containers().is_empty());
    assert!(w.path("ws/agents/a/T-1/notes.txt").exists());
    w.sh("a", "true").await;
    w.sh("b", "true").await;
    assert_eq!(w.ex.sandboxes().remove_all().await.unwrap(), 2);
    assert!(w.containers().is_empty());
}

#[tokio::test]
async fn a_link_to_the_key_made_in_the_sandbox_is_refused_by_the_file_tools() {
    if !enabled("a_link_to_the_key_made_in_the_sandbox_is_refused_by_the_file_tools") {
        return;
    }
    let w = World::new();
    let key = w.path("data/worker.key");
    let b = w.path("ws/agents/b");
    // The links point at worker paths that do not exist in the container, so making them works.
    w.sh("a", &format!("ln -s {} /work/key && ln -s / /work/root && ln -s {} /work/b", key.display(), b.display()))
        .await;
    let root_key = format!("root{}", key.display());
    for path in ["key", "/work/key", root_key.as_str(), "b/T-1/notes.txt"] {
        let out = w.tool("a", "read", json!({"path": path})).await;
        assert!(out.is_error, "{path}: {}", out.content);
        assert!(!out.content.contains(SECRET) && !out.content.contains("notes of b"), "{}", out.content);
    }
    let out = w.tool("a", "write", json!({"path": "key", "content": "overwritten"})).await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(std::fs::read_to_string(&key).unwrap(), SECRET);
    let out = w.tool("a", "grep", json!({"pattern": format!("{SECRET}|notes of b")})).await;
    assert!(out.content.starts_with("No matches"), "{}", out.content);
    // The agent's own files are fine.
    let out = w.tool("a", "read", json!({"path": "/work/T-1/notes.txt"})).await;
    assert!(!out.is_error && out.content.contains("notes of a"), "{}", out.content);
    assert!(Path::new(&w.path("ws/agents/a/key")).is_symlink());
}

/// A web server on the worker's loopback answering every request with `body`.
async fn web_server(body: &'static str) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).await.unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let reply =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn the_proxy_network_reaches_only_what_the_profile_allows() {
    if !enabled("the_proxy_network_reaches_only_what_the_profile_allows") {
        return;
    }
    // Names may lead to this machine here: the allowed host is the test's own server.
    let w = World::with(|s| s.egress_private_names = true);
    let caps = w.ex.sandboxes().probe().await;
    assert!(caps.ready && caps.egress, "the image has the relay: {caps:?}");
    let server = web_server("hello from the allowed host").await;
    let port = server.port();
    let allowed = format!("localhost:{port}");
    let sb = || proxied("a", "web", &[&allowed]);
    // `no_proxy` is emptied so that even loopback names go through the proxy, as any host does.
    let via = "no_proxy= NO_PROXY= curl -sS --max-time 20";

    // The allowed name, by plain HTTP forwarding and through a CONNECT tunnel.
    let (out, result) = w
        .sh_in(sb(), &format!("{via} http://localhost:{port}/; echo; {via} --proxytunnel http://localhost:{port}/"))
        .await;
    assert_eq!(out, "hello from the allowed host\nhello from the allowed host");
    assert_eq!(result.metadata["egress"], json!({"profile": "web", "allowed": 2, "blocked": 0}));

    // The same server by its address, another address, another name, and HTTPS to it: refused.
    let code = format!("{via} -o /dev/null -w '%{{http_code}}\\n'");
    let (out, result) = w
        .sh_in(
            sb(),
            &format!(
                "{code} http://127.0.0.1:{port}/; {code} http://192.0.2.1/; {code} http://example.com/; \
                 {via} https://example.com/ 2>&1 | grep -o 'CONNECT tunnel failed, response 403' || true"
            ),
        )
        .await;
    assert_eq!(out, "403\n403\n403\nCONNECT tunnel failed, response 403", "{out}");
    let egress = &result.metadata["egress"];
    assert_eq!((egress["allowed"].as_u64(), egress["blocked"].as_u64()), (Some(0), Some(4)), "{egress}");
    assert_eq!(
        egress["blocked_hosts"],
        json!([format!("127.0.0.1:{port}"), "192.0.2.1:80", "example.com:80", "example.com:443"])
    );

    // Around the proxy there is nothing: no route, no name service, only loopback.
    let started = std::time::Instant::now();
    let (out, _) = w
        .sh_in(sb(), "curl -sS --noproxy '*' --max-time 10 http://192.0.2.1/ >/dev/null 2>&1 && echo reached || echo no-route; getent hosts example.com || echo no-dns; ls /sys/class/net")
        .await;
    assert_eq!(out, "no-route\nno-dns\nlo");
    assert!(started.elapsed() < Duration::from_secs(10), "it failed at once, not by timing out");

    // A new profile applies to the next request, in the same container.
    let host = w.sh_in(sb(), "hostname").await.0;
    let (out, _) =
        w.sh_in(proxied("a", "closed", &["example.org"]), &format!("hostname; {code} http://localhost:{port}/")).await;
    assert_eq!(out, format!("{host}\n403"));
    assert_eq!(w.ex.sandboxes().egress().usage_of("a"), Some(EgressTotals { allowed: 2, blocked: 5 }));
    assert_eq!(w.ex.sandboxes().egress().totals(), EgressTotals { allowed: 2, blocked: 5 });

    // Back to no network: the proxy stops, and with it the folder the container mounted.
    let dir = w.ex.sandboxes().egress().dir_of("a");
    assert!(dir.join("proxy.sock").exists());
    let out = w.shell("a", &format!("{code} http://localhost:{port}/")).await;
    assert!(out.content.contains("000"), "{}", out.content);
    assert!(out.metadata.get("egress").is_none());
    assert!(!dir.exists());
}

/// The relay answers by itself while no controller has welcomed its worker, which is enough to see
/// who reaches it.
#[tokio::test]
async fn a_command_reaches_its_services_from_its_network_and_only_it_has_their_address() {
    const CODE: &str = "c0de-of-this-one-call";
    if !enabled("a_command_reaches_its_services_from_its_network_and_only_it_has_their_address") {
        return;
    }
    let mirror = tempfile::tempdir().unwrap();
    let relay = Relay::new("127.0.0.1:1", 0, mirror.path());
    let w = World::built(|_| {}, |ex| ex.with_relay(std::sync::Arc::clone(&relay)));
    let access = || {
        let vars = vec![ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }];
        Some(Box::new(ServiceAccess { token: format!("x_1.{CODE}"), vars }))
    };
    let with_services = |sandbox: Sandbox, command: &str| Call {
        services: access(),
        ..w.call(sandbox, "shell", json!({"command": command}))
    };
    let on_bridge = || Sandbox { network: Network::Default, ..sandbox("a") };
    let by_proxy = || proxied("b", "closed", &["example.org"]);
    let gateway = docker(&["network", "inspect", "bridge", "--format", "{{(index .IPAM.Config 0).Gateway}}"]);
    // npm and pip are sent to the worker's package mirror, where the sandbox has it.
    let told = r#"cat "$NPM_CONFIG_GLOBALCONFIG" /etc/pip.conf; pip3 config list"#;
    let said = w.run(w.call(on_bridge(), "shell", json!({"command": told})), None).await.content;
    for line in ["registry=http://GW:", "index-url = http://GW:", "global.index-url='http://GW:"] {
        assert!(said.contains(&line.replace("GW", &gateway)), "{line}: {said}");
    }
    let said = w.run(w.call(by_proxy(), "shell", json!({"command": told})), None).await.content;
    assert!(!said.contains("registry=") && !said.contains("index-url"), "{said}");
    let ask = "echo \"$TEST_API_URL\"; curl -sS --max-time 20 \"$TEST_API_URL/v1/x\"; echo";
    for (sandbox, at) in [(on_bridge(), gateway.as_str()), (by_proxy(), "127.0.0.1:3128")] {
        let agent = sandbox.name.clone();
        let said = w.run(with_services(sandbox.clone(), ask), None).await.content;
        assert!(said.contains(&format!("http://{at}")), "{agent}: {said}");
        assert!(said.contains(r#""code":"no_controller""#), "{agent} reaches the relay: {said}");
        assert!(said.contains("/x_1.***") && !said.contains(CODE), "{agent}: the code is not printed: {said}");
        // The container knows nothing of it, so neither does the next command.
        let inspected = docker(&["inspect", &w.container(&agent)]);
        assert!(!inspected.contains(CODE) && !inspected.contains("TEST_API_URL"), "{agent}");
        let next = w.run(w.call(sandbox, "shell", json!({"command": "echo \"[${TEST_API_URL-unset}]\""})), None).await;
        assert!(next.content.contains("[unset]"), "{agent}: {}", next.content);
    }
    // The relay's port on the bridge is not open on the machine's other addresses.
    let said = w.run(with_services(on_bridge(), "echo \"port=${TEST_API_URL##*:}\""), None).await.content;
    let port = said.split("port=").nth(1).and_then(|p| p.split('/').next()).unwrap().to_owned();
    assert!(tokio::net::TcpStream::connect(format!("{gateway}:{port}")).await.is_ok());
    assert!(tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await.is_err());
    // Without a network there is no way, and the call says why.
    let none = w.run(with_services(sandbox("c"), "echo \"[${TEST_API_URL-unset}]\""), None).await.content;
    assert!(none.contains("[unset]") && none.contains("could not set $TEST_API_URL"), "{none}");
    relay.close().await;
}

/// npm, pip, pnpm and Yarn install real packages through the mirror, the second time from the worker's disk, and
/// no lock file says so. It asks the real registries, so it runs by hand.
#[tokio::test]
#[ignore = "needs the internet"]
async fn real_packages_come_through_the_mirror() {
    if !enabled("real_packages_come_through_the_mirror") {
        return;
    }
    let mirror = tempfile::tempdir().unwrap();
    let relay = Relay::new("127.0.0.1:1", 0, mirror.path());
    let w = World::built(|_| {}, |ex| ex.with_relay(std::sync::Arc::clone(&relay)));
    let installs = r#"set -e
        export HOME=$(mktemp -d); cd $(mktemp -d)
        curl -sSL https://nodejs.org/dist/v22.16.0/node-v22.16.0-linux-x64.tar.gz | tar -xz -C "$HOME" --strip-components=1
        export PATH="$HOME/bin:$PATH"
        echo '{"name":"t","version":"1.0.0","dependencies":{"is-odd":"3.0.1","esbuild":"0.21.5"}}' > package.json
        npm install --no-fund --no-audit > npm.log 2>&1 || { cat npm.log; exit 1; }
        cp package-lock.json lock.json; rm -rf node_modules; npm ci --no-fund --no-audit > npm.log 2>&1
        cmp lock.json package-lock.json
        npm audit --json > audit.json || true; grep -q vulnerabilities audit.json
        pip3 install -q --break-system-packages --target py ruff==0.6.9 six; py/bin/ruff --version
        rm -rf node_modules; npx --yes pnpm@10 install --reporter=silent
        rm -rf node_modules; npx --yes yarn@1.22.22 install --silent
        node -e 'require("is-odd")(3) || process.exit(1)'
        if grep "http://[0-9]" package-lock.json pnpm-lock.yaml yarn.lock; then exit 1; fi
        echo WELL"#;
    let on_bridge = |agent: &str| Sandbox { network: Network::Default, memory_mb: 2048, pids: 512, ..sandbox(agent) };
    for agent in ["a", "b"] {
        let begun = std::time::Instant::now();
        let call = Call {
            timeout: Duration::from_secs(300),
            ..w.call(on_bridge(agent), "shell", json!({"command": installs, "timeout_secs": 280}))
        };
        let said = w.run(call, None).await.content;
        eprintln!("{agent}: {:?}", begun.elapsed());
        assert!(said.contains("WELL"), "{agent}: {said}");
    }
    let kept = std::fs::read_dir(mirror.path().join("packages")).unwrap().count();
    assert!(kept > 10, "the worker keeps what was fetched: {kept}");
    relay.close().await;
}

#[tokio::test]
async fn a_name_that_leads_to_a_private_address_is_refused() {
    if !enabled("a_name_that_leads_to_a_private_address_is_refused") {
        return;
    }
    let w = World::new();
    let server = web_server("private").await;
    let port = server.port();
    let (out, result) = w
        .sh_in(
            proxied("a", "web", &[&format!("localhost:{port}")]),
            &format!("no_proxy= NO_PROXY= curl -sS -o /dev/null -w '%{{http_code}}' http://localhost:{port}/"),
        )
        .await;
    assert_eq!(out, "403");
    assert_eq!(result.metadata["egress"]["blocked"], 1);
}

#[tokio::test]
async fn the_agent_reads_its_checkouts_git_directory_but_cannot_change_it() {
    if !enabled("the_agent_reads_its_checkouts_git_directory_but_cannot_change_it") {
        return;
    }
    let w = World::new();
    // A checkout as the repo tool makes it for a sandboxed agent: the git directory in the
    // worker's data directory, among the agent's, and a `.git` file in the work tree pointing
    // where the sandbox mounts them.
    let git_dir = w.path("data/git-dirs/agents/a/T-1.git");
    let work = w.path("ws/agents/a/T-1");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg(format!("--git-dir={}", git_dir.display()))
            .arg(format!("--work-tree={}", work.display()))
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    std::fs::create_dir_all(git_dir.parent().unwrap()).unwrap();
    let init =
        std::process::Command::new("git").args(["init", "--quiet", "--bare", "--template="]).arg(&git_dir).status();
    assert!(init.unwrap().success());
    git(&["config", "core.bare", "false"]);
    git(&["add", "notes.txt"]);
    git(&["commit", "--quiet", "-m", "first"]);
    std::fs::write(work.join(".git"), "gitdir: /run/andaime-git/T-1.git\n").unwrap();

    let out = w.sh("a", "cd /work/T-1 && git log --format=%s && echo more >> notes.txt && git status --short").await;
    assert_eq!(out, "first\n M notes.txt");
    let out =
        w.shell("a", "cd /work/T-1 && git commit -qam second 2>&1; touch \"$(git rev-parse --git-dir)/x\" 2>&1").await;
    assert!(out.content.matches("Read-only file system").count() >= 2, "{}", out.content);
    assert_eq!(w.sh("a", "cd /work/T-1 && git log --format=%s").await, "first");
    // The worker's data directory is not where the git directories are seen from.
    let out = w.sh("a", &format!("ls -d '{}' 2>&1 || true", w.path("data").display())).await;
    assert!(out.contains("No such file"), "{out}");
}

/// A sandbox with room for a browser: the size agents get by default, without a network.
fn viewer(agent: &str) -> Sandbox {
    Sandbox { cpus: 2.0, memory_mb: 2048, pids: 512, ..sandbox(agent) }
}

/// The pages `look`'s driver is tested on, written into the task folder of agent `a`.
fn site(w: &World) {
    let dir = w.path("ws/agents/a/T-1/site");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("index.html", include_str!("../../andaime-web/tests/pages/good.html")),
        ("good.css", include_str!("../../andaime-web/tests/pages/good.css")),
        ("icon.svg", include_str!("../../andaime-web/tests/pages/icon.svg")),
        ("good.html", include_str!("../../andaime-web/tests/pages/good.html")),
        ("traps.html", include_str!("../../andaime-web/tests/pages/traps.html")),
        ("bad.html", include_str!("../../andaime-web/tests/pages/bad.html")),
        ("tall.html", include_str!("../../andaime-web/tests/pages/tall.html")),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

/// A `look` call of agent `a` in its task folder. Its pictures go to `ANDAIME_TEST_PICTURES`, for
/// people to look at.
async fn look(w: &World, sandbox: Sandbox, input: Value) -> ToolOutput {
    let started = std::time::Instant::now();
    let call = Call {
        cwd: Some("agents/a/T-1".to_owned()),
        timeout: Duration::from_secs(420),
        ..w.call(sandbox, "look", input)
    };
    let name = call.exec_id.clone();
    let out = w.run(call, None).await;
    println!("\n{name} took {:?}\n{}\n{}", started.elapsed(), out.content, out.metadata);
    for (n, picture) in out.images.iter().enumerate() {
        println!("{name}-{n}: {}, {} KB", picture.label, picture.data_base64.len() * 3 / 4 / 1024);
        assert!(picture.mime == "image/jpeg" && picture.data_base64.starts_with("/9j/"), "{}", picture.label);
        if let Some(dir) = std::env::var_os("ANDAIME_TEST_PICTURES") {
            std::fs::write(Path::new(&dir).join(format!("{}-{name}-{n}.b64", w.worker)), &picture.data_base64).unwrap();
        }
    }
    out
}

/// Asserts that neither a server nor a browser of a `look` call is left in `agent`'s container.
async fn nothing_runs(w: &World, agent: &str) {
    let names = w.sh(agent, "cat /proc/[0-9]*/comm 2>/dev/null | sort -u").await;
    let left = names.lines().find(|name| ["chrom", "python", "Xvfb", "http"].iter().any(|p| name.contains(p)));
    assert_eq!(left, None, "still running: {names}");
}

#[tokio::test]
async fn look_shows_a_good_page_on_a_phone_and_a_desktop_by_day_and_night() {
    if !enabled("look_shows_a_good_page_on_a_phone_and_a_desktop_by_day_and_night") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"build": "cp -r site dist", "root": "dist", "pages": ["/"], "themes": ["light", "dark"]});
    let out = look(&w, viewer("a"), input).await;
    assert!(!out.is_error && out.metadata["looked"] == true, "{}", out.content);
    assert_eq!((out.images.len(), &out.metadata["problems"]), (4, &json!({})), "{}", out.content);
    assert_eq!(out.content.matches("No problem measured").count(), 4);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_tells_what_is_wrong_with_a_bad_page_and_cuts_a_tall_one() {
    if !enabled("look_tells_what_is_wrong_with_a_bad_page_and_cuts_a_tall_one") {
        return;
    }
    let w = World::new();
    site(&w);
    let out = look(&w, viewer("a"), json!({"root": "site", "pages": ["/bad", "/tall"]})).await;
    assert!(!out.is_error && out.metadata["looked"] == true, "{}", out.content);
    let problems = out.metadata["problems"].as_object().unwrap();
    for kind in ["sideways_scroll", "low_contrast", "broken_image", "broken_link", "unstyled", "console_error"] {
        assert!(problems.contains_key(kind), "{kind}: {problems:?}");
    }
    assert!(out.images[2].label.contains("cut at 6000 of"), "{}", out.images[2].label);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_starts_the_projects_own_server_and_acts_on_its_page() {
    if !enabled("look_starts_the_projects_own_server_and_acts_on_its_page") {
        return;
    }
    let w = World::new();
    site(&w);
    let out = look(
        &w,
        viewer("a"),
        json!({"start": "cd site && python3 -m http.server $PORT --bind 127.0.0.1", "port": 4173, "pages": ["/bad.html"],
               "widths": [375], "full_page": false, "actions": [{"hover": "nav a"}, {"key": "Tab"}]}),
    )
    .await;
    assert!(!out.is_error && out.content.contains("HTTP 200"), "{}", out.content);
    assert_eq!(out.images.len(), 1);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_says_what_a_failed_build_or_a_failed_server_printed() {
    if !enabled("look_says_what_a_failed_build_or_a_failed_server_printed") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"build": "echo cannot find module left-pad; exit 2", "root": "site", "pages": ["/"]});
    let out = look(&w, viewer("a"), input).await;
    assert!(out.is_error && out.content.contains("left-pad") && out.images.is_empty(), "{}", out.content);
    assert_eq!((out.metadata.get("looked"), &out.metadata["stopped"]), (None, &json!("build")));

    let out =
        look(&w, viewer("a"), json!({"start": "echo no such script; exit 1", "port": 4174, "pages": ["/"]})).await;
    assert!(out.is_error && out.content.contains("no such script") && out.metadata["stopped"] == "server");

    let silent = json!({"start": "echo thinking; sleep 600", "port": 4175, "pages": ["/"]});
    let started = std::time::Instant::now();
    let out = look(&w, viewer("a"), silent).await;
    assert!(out.is_error && out.content.contains("within 90 s") && out.content.contains("thinking"), "{}", out.content);
    assert!(started.elapsed() < Duration::from_secs(110), "{:?}", started.elapsed());
    assert_eq!(processes(&w, "a", "sleep 600").await, 0);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn a_cancelled_look_leaves_nothing_running() {
    if !enabled("a_cancelled_look_leaves_nothing_running") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"root": "site", "pages": ["/", "/tall"], "wait_for": "#never"});
    let call = Call { cwd: Some("agents/a/T-1".to_owned()), ..w.call(viewer("a"), "look", input) };
    let Ok(Start::New(cancel)) = w.ex.begin(&call.exec_id) else { panic!("not new") };
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        stop.cancel();
    });
    let out = w.ex.run(call, cancel, None).await.0;
    assert!(out.is_error && out.images.is_empty(), "{}", out.content);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_reaches_the_projects_page_past_the_worker_s_proxy() {
    if !enabled("look_reaches_the_projects_page_past_the_worker_s_proxy") {
        return;
    }
    let w = World::new();
    site(&w);
    let sandbox = Sandbox { cpus: 2.0, memory_mb: 2048, pids: 512, ..proxied("a", "look", &["example.org"]) };
    let out = look(&w, sandbox, json!({"root": "site", "pages": ["/"], "widths": [1440]})).await;
    assert!(!out.is_error && out.metadata["problems"] == json!({}), "{}", out.content);
}

/// Copies the folder `from` to `to`, links left out.
fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (kind, target) = (entry.file_type().unwrap(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy_folder(&entry.path(), &target);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// `look` by hand on a project of your own: `ANDAIME_LOOK_PROJECT` is its folder and
/// `ANDAIME_LOOK_INPUT` the call's input as JSON; what was seen is printed.
#[tokio::test]
async fn look_shows_the_project_you_name() {
    let asked = (std::env::var("ANDAIME_LOOK_PROJECT"), std::env::var("ANDAIME_LOOK_INPUT"));
    let (true, (Ok(project), Ok(input))) = (enabled("look_shows_the_project_you_name"), asked) else { return };
    let w = World::new();
    copy_folder(Path::new(&project), &w.path("ws/agents/a/T-1"));
    let out = look(&w, viewer("a"), serde_json::from_str(&input).unwrap()).await;
    assert!(!out.is_error, "{}", out.content);
    nothing_runs(&w, "a").await;
}
