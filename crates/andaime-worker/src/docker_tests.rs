//! What a repository declares, and the gate's checkouts, against a real Docker and the real
//! internet. As the tests in `tests/sandbox/`, they run only with `ANDAIME_DOCKER_TESTS=1`, and
//! `ANDAIME_SANDBOX_IMAGE` names the image to use.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr, clippy::indexing_slicing)]

use crate::executor::{Call, Executor, Start};
use crate::repo::RepoTool;
use crate::sandbox::{DEFAULT_IMAGE, SandboxSettings};
use andaime_core::ToolOutput;
use andaime_proto::{Network, Sandbox, gate_sandbox_name};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn image() -> String {
    std::env::var("ANDAIME_SANDBOX_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned())
}

/// Whether the Docker tests run; says why not when they do not.
fn enabled() -> bool {
    let on = std::env::var("ANDAIME_DOCKER_TESTS").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set ANDAIME_DOCKER_TESTS=1 (it needs Docker, the image {} and the internet)", image());
    }
    on
}

fn run(program: &str, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(program)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn docker(args: &[&str]) -> String {
    run("docker", Path::new("."), args)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut all = vec!["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    all.extend(args);
    run("git", dir, &all)
}

/// A worker of its own, and a repository `demo` it can check out.
struct World {
    dir: tempfile::TempDir,
    ex: Executor,
    worker: String,
    commit: String,
    next: AtomicUsize,
}

static WORLDS: AtomicUsize = AtomicUsize::new(0);

impl World {
    /// A worker, and a repository with `files` and a second commit that adds `second.txt`.
    fn new(files: &[(&str, &str)]) -> Self {
        Self::with_image(files, &image())
    }

    fn with_image(files: &[(&str, &str)], image: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (src, remote) = (root.join("src"), root.join("remote"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&remote).unwrap();
        git(&src, &["init", "--quiet"]);
        write(&src, files);
        git(&src, &["add", "."]);
        git(&src, &["commit", "--quiet", "--allow-empty", "-m", "first"]);
        write(&src, &[("second.txt", "2\n")]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "--quiet", "-m", "second"]);
        let commit = git(&src, &["rev-parse", "HEAD"]);
        git(&remote, &["clone", "--quiet", "--bare", &src.to_string_lossy(), "demo.git"]);
        let worker = format!("helper-{}-{}", std::process::id(), WORLDS.fetch_add(1, Ordering::Relaxed));
        let settings = SandboxSettings { image: image.to_owned(), ..SandboxSettings::new(&worker) };
        let (data, ws) = (root.join("data"), root.join("ws"));
        let repo = RepoTool::new(&data, &ws, "unused").unwrap().with_remote(&remote.to_string_lossy());
        let ex = Executor::with_tools(&data, &ws, vec![std::sync::Arc::new(repo)]).unwrap().with_sandboxes(settings);
        Self { dir, ex, worker, commit, next: AtomicUsize::new(0) }
    }

    fn path(&self, rel: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap().join("ws").join(rel)
    }

    async fn call(&self, sandbox: Option<Sandbox>, cwd: Option<&str>, tool: &str, input: Value) -> ToolOutput {
        let exec_id = format!("t.{}", self.next.fetch_add(1, Ordering::Relaxed));
        let Ok(Start::New(cancel)) = self.ex.begin(&exec_id) else { panic!("{exec_id} is not new") };
        let call = Call {
            exec_id,
            tool: tool.to_owned(),
            input,
            cwd: cwd.map(str::to_owned),
            timeout: Duration::from_secs(240),
            sandbox,
            web_proxy: None,
            services: None,
        };
        self.ex.run(call, cancel, None).await.0
    }

    /// A gate checkout of the repository, in `dir`.
    async fn check_out(&self, dir: &str) {
        let input = json!({"action": "checkout_commit", "project": "demo", "dir": dir, "commit": self.commit});
        let out = self.call(None, None, "repo", input).await;
        assert!(!out.is_error, "{}", out.content);
    }

    /// A command as the merge gate runs it in the checkout `dir`.
    async fn gate(&self, dir: &str, command: &str) -> ToolOutput {
        self.call(Some(sandbox(&gate_sandbox_name(dir).unwrap(), dir)), Some(dir), "shell", json!({"command": command}))
            .await
    }

    /// A command as somebody runs it who must not get out of the checkout `dir`.
    async fn sealed(&self, dir: &str, command: &str) -> ToolOutput {
        let sandbox = Sandbox { network: Network::Sealed, ..sandbox(&gate_sandbox_name(dir).unwrap(), dir) };
        self.call(Some(sandbox), Some(dir), "shell", json!({"command": command})).await
    }

    /// A command as the agent `a` runs it in its checkout.
    async fn agent(&self, command: &str) -> ToolOutput {
        self.agent_tool("shell", json!({"command": command})).await
    }

    async fn agent_tool(&self, tool: &str, input: Value) -> ToolOutput {
        self.call(Some(sandbox("a", "agents/a")), Some("agents/a/T-1"), tool, input).await
    }

    /// Writes files into the checkout of the agent `a`.
    fn write(&self, files: &[(&str, &str)]) {
        let task = self.path("agents/a/T-1");
        std::fs::create_dir_all(&task).unwrap();
        write(&task, files);
    }

    fn containers(&self) -> Vec<String> {
        let filter = format!("label=andaime.worker={}", self.worker);
        docker(&["ps", "--all", "--filter", &filter, "--format", "{{.Names}}"]).lines().map(str::to_owned).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for name in self.containers() {
            docker(&["rm", "--force", "--volumes", &name]);
        }
        let filter = format!("label={}={}", crate::tools::LABEL_PACKAGES, self.worker);
        for id in docker(&["image", "ls", "--quiet", "--filter", &filter]).lines() {
            docker(&["image", "rm", id]);
        }
    }
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn sandbox(name: &str, dir: &str) -> Sandbox {
    Sandbox {
        name: name.to_owned(),
        dir: dir.to_owned(),
        image: image(),
        cpus: 4.0,
        memory_mb: 3072,
        pids: 1024,
        network: Network::Default,
        egress: None,
    }
}

/// The command's output, which must have exited 0.
fn passed(out: &ToolOutput) -> String {
    assert!(!out.is_error && out.content.ends_with("[exit code: 0]"), "{} {}", out.content, out.metadata);
    out.content.trim_end_matches("[exit code: 0]").trim_end().to_owned()
}

const NODE: [(&str, &str); 3] = [
    ("mise.toml", "[tools]\nnode = \"22.12.0\"\n"),
    (
        "package.json",
        r#"{"name":"demo","version":"1.0.0","scripts":{"test":"node --test"},"dependencies":{"is-odd":"3.0.1"}}"#,
    ),
    ("odd.test.js", "require('node:test')('odd', () => require('node:assert')(require('is-odd')(3)))\n"),
];

/// What a checkout declared when it was built is there once it is sealed; what somebody in it declares after
/// that is neither fetched nor looked up.
#[tokio::test]
async fn a_sealed_checkout_keeps_its_tools_and_gets_no_others() {
    if !enabled() {
        return;
    }
    let w = World::new(&[("mise.toml", "[tools]\nnode = \"22.12.0\"\n"), ("Aptfile", "jq\n")]);
    let dir = "preflight/demo/red-team/0123456789ab-01abc";
    w.check_out(dir).await;
    let there = "node --version; echo '{\"a\": 5}' | jq .a";
    let built = w.gate(dir, there).await;
    assert_eq!(passed(&built), "v22.12.0\n5");
    let ask = "printf 'cowsay\\n' >Aptfile; printf '[tools]\\nnode = \"20\"\\n' >mise.toml";
    assert_eq!(passed(&w.sealed(dir, ask).await), "");
    let out = w.sealed(dir, &format!("{there}; cat Aptfile; ls /usr/games 2>&1 | grep cowsay || echo none")).await;
    assert_eq!(passed(&out), "v22.12.0\n5\ncowsay\nnone");
    assert_eq!(out.metadata["environment_digest"], built.metadata["environment_digest"]);
    // One that never ran with a network has nothing, and gets nothing.
    let never = "preflight/demo/red-team/0123456789ab-02abc";
    std::fs::create_dir_all(w.path(never)).unwrap();
    std::fs::write(w.path(never).join("Aptfile"), "cowsay\n").unwrap();
    let out = w.sealed(never, "true").await;
    assert_eq!(out.metadata, json!({"environment": "unavailable"}), "{}", out.content);
}

#[tokio::test]
async fn a_gate_checkout_has_its_tools_and_working_git_and_goes_with_its_container() {
    if !enabled() {
        return;
    }
    let w = World::new(&NODE);
    let (one, two) = ("gate-attempts/demo/1.1.a", "gate-attempts/demo/1.2.b");
    w.check_out(one).await;
    w.check_out(two).await;
    // Both ask for the same tool at once: it is installed once, and neither waits for the other.
    let (first, second) = tokio::join!(w.gate(one, "pwd; node --version"), w.gate(two, "pwd; node --version"));
    for out in [&first, &second] {
        assert_eq!(passed(out), "/work\nv22.12.0");
        assert_eq!(out.metadata["tools"], json!({"node": "22.12.0"}));
    }
    assert_eq!(first.metadata["environment_digest"], second.metadata["environment_digest"]);
    assert_eq!(w.containers().len(), 2);
    let out = w
        .gate(
            one,
            "git diff --name-only HEAD~1 && git log --format=%s && git rev-list --count HEAD && git ls-files | wc -l",
        )
        .await;
    assert_eq!(passed(&out), "second.txt\nsecond\nfirst\n2\n4");
    // Its git directory is all it sees of the worker's, and it cannot change it.
    let hidden =
        "touch \"$(git rev-parse --absolute-git-dir)/x\" 2>&1; ls \"$(git rev-parse --absolute-git-dir)/..\" | wc -l";
    let seen = passed(&w.gate(one, hidden).await);
    assert!(seen.contains("Read-only file system") && seen.ends_with("\n1"), "{seen}");
    let out = w
        .gate(one, "npm install --package-lock-only --no-audit --no-fund && npm ci --no-audit --no-fund && npm test")
        .await;
    assert!(passed(&out).contains("pass 1"), "{}", out.content);

    let clean = json!({"action": "clean_gate", "dir": one, "min_age_secs": 0});
    let out = w.call(None, None, "repo", clean).await;
    assert!(!out.is_error, "{}", out.content);
    let two_left = w.ex.sandboxes().container_name(&gate_sandbox_name(two).unwrap());
    assert_eq!(w.containers(), std::slice::from_ref(&two_left), "the container goes with the checkout");
    // A checkout made again in the same place is what the next container shows.
    let input = json!({"action": "clean_gate", "dir": two, "min_age_secs": 0});
    std::fs::remove_dir_all(w.path(two)).unwrap();
    let _ = w.call(None, None, "repo", input).await;
    w.check_out(two).await;
    assert_eq!(passed(&w.gate(two, "cat second.txt").await), "2");
    assert_eq!(w.ex.sandboxes().sweep_gate_containers(Duration::ZERO).await, 1);
    assert!(w.containers().is_empty());
}

#[tokio::test]
async fn a_container_killed_under_a_check_is_the_workers_failure_and_is_made_again() {
    if !enabled() {
        return;
    }
    let w = World::new(&NODE);
    let dir = "gate-attempts/demo/1.1.a";
    w.check_out(dir).await;
    let container = w.ex.sandboxes().container_name(&gate_sandbox_name(dir).unwrap());
    for how in [["kill", container.as_str()], ["stop", container.as_str()]] {
        let mark = w.path(dir).join("started");
        let started = std::time::Instant::now();
        let killer = async {
            while !mark.exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            docker(&how);
        };
        let (out, ()) = tokio::join!(w.gate(dir, "echo begun; touch started; sleep 100; echo end"), killer);
        assert!(started.elapsed() < Duration::from_secs(90), "{how:?} took {:?}", started.elapsed());
        assert!(out.is_error && out.content.contains("begun"), "{how:?}: {}", out.content);
        assert!(out.content.starts_with("The sandbox was stopped from outside"), "{how:?}: {}", out.content);
        assert_eq!((&out.metadata["exit_code"], &out.metadata["signal"]), (&Value::Null, &Value::Null), "{how:?}");
        // The next check has a new one, with everything in it.
        let out = w.gate(dir, "rm started; pwd; node --version; git status --short").await;
        assert_eq!(passed(&out), "/work\nv22.12.0", "{how:?}");
        assert_eq!(w.containers(), std::slice::from_ref(&container));
    }
    // One that went between two checks is made again too.
    docker(&["rm", "--force", &container]);
    assert_eq!(passed(&w.gate(dir, "pwd").await), "/work");
}

/// Fills shared memory, which stays when its program ends, and stays smaller than the
/// container's own processes meanwhile: the kernel then kills one of those.
const USE_ALL_MEMORY: &str = "cat > /tmp/fill.c <<'C'
#include <string.h>
#include <sys/shm.h>
int main(void) {
    for (;;) {
        // Large ones: a system holds 4096, and with swap the memory lasts longer than that many small ones.
        int id = shmget(IPC_PRIVATE, 1 << 23, 0600 | IPC_CREAT);
        for (int i = 0; i < 1 << 23; i += 1 << 17) {
            char *at = shmat(id, 0, 0);
            if (id < 0 || at == (void *)-1) return 3;
            memset(at + i, 1, 1 << 17);
            shmdt(at);
        }
    }
}
C
cc -O2 -static -o /tmp/fill /tmp/fill.c && echo begun && exec /tmp/fill";

#[tokio::test]
async fn a_check_that_uses_up_the_memory_fails_by_itself() {
    if !enabled() {
        return;
    }
    let w = World::new(&NODE);
    let dir = "gate-attempts/demo/1.1.a";
    w.check_out(dir).await;
    let out = w.gate(dir, USE_ALL_MEMORY).await;
    assert!(out.content.contains("begun"), "{}", out.content);
    assert!(!out.content.contains("from outside"), "{}", out.content);
    assert_eq!(out.metadata["exit_code"], 137, "{}: {}", out.content, out.metadata);
    assert!(out.content.contains("ran out of memory"), "{}", out.content);
    assert_eq!(passed(&w.gate(dir, "pwd").await), "/work");
}

#[tokio::test]
async fn an_agent_fixes_a_wrong_version_and_gets_its_tools_and_packages() {
    if !enabled() {
        return;
    }
    let w = World::new(&[]);
    w.write(&[("mise.toml", "[tools]\nnode = \"99\"\n")]);
    let out = w.agent("node --version").await;
    assert!(out.is_error && out.content.contains("mise.toml, line 2"), "{}", out.content);
    assert_eq!(out.metadata, json!({"environment": "invalid"}));
    // Its file tools still work, so it can fix that itself.
    let input = json!({"path": "mise.toml", "content": "[tools]\nnode = \"22.12.0\"\n"});
    let out = w.agent_tool("write", input).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(passed(&w.agent("node --version").await), "v22.12.0");

    w.write(&[("Aptfile", "nosuchpackage\n")]);
    let out = w.agent("true").await;
    assert_eq!(out.metadata, json!({"environment": "invalid"}), "{}", out.content);
    assert!(out.content.contains("Aptfile, line 1"), "{}", out.content);
    w.write(&[("Aptfile", "# for the scripts\njq\n")]);
    let out = w.agent("echo '{\"a\": 5}' | jq .a; node --version; id -u").await;
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(w.path("agents/a")).unwrap());
    assert_eq!(passed(&out), format!("5\nv22.12.0\n{uid}"));
    assert_eq!(out.metadata["packages"], json!(["jq"]));
    let out = w.agent_tool("env", json!({})).await;
    assert!(out.content.contains("The repository declares: node 22.12.0, jq (Debian package)."), "{}", out.content);
    // Without the declarations everything is as it was.
    std::fs::remove_file(w.path("agents/a/T-1/mise.toml")).unwrap();
    std::fs::remove_file(w.path("agents/a/T-1/Aptfile")).unwrap();
    let out = w.agent_tool("env", json!({})).await;
    assert!(out.content.contains("The repository declares no tools. To have another"), "{}", out.content);
    let out = w.agent("command -v node jq || echo none").await;
    assert_eq!(passed(&out), "none");
    assert!(out.metadata.get("tools").is_none() && out.metadata["environment_digest"].is_string());
}

#[tokio::test]
async fn a_rust_project_is_built_and_tested() {
    if !enabled() {
        return;
    }
    let w = World::new(&[]);
    w.write(&[
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.83.0\"\ncomponents = [\"clippy\", \"rustfmt\"]\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nitoa = \"1\"\n",
        ),
        ("build.rs", "fn main() {}\n"),
        ("src/lib.rs", "#[test]\nfn five() {\n    assert_eq!(itoa::Buffer::new().format(5), \"5\");\n}\n"),
    ]);
    let out = w.agent("cargo --version && cargo test && cargo clippy && cargo fmt --check").await;
    let said = passed(&out);
    assert!(said.contains("cargo 1.83.0") && said.contains("1 passed"), "{said}");
    assert_eq!(out.metadata["tools"], json!({"rust": "1.83.0"}));
}

#[tokio::test]
async fn go_and_python_projects_are_tested() {
    if !enabled() {
        return;
    }
    let w = World::new(&[]);
    w.write(&[
        ("go.mod", "module demo\n\ngo 1.22.12\n"),
        (
            "a_test.go",
            "package demo\n\nimport \"testing\"\n\nfn TestA(t *testing.T) {}\n".replace("fn", "func").as_str(),
        ),
        (".python-version", "3.12.4\n"),
        ("test_a.py", "import six, sys\n\n\ndef test_a():\n    assert sys.version_info[:3] == (3, 12, 4)\n"),
    ]);
    let out = w.agent("go version && go test ./...").await;
    assert!(passed(&out).contains("go1.22.12") && out.content.contains("ok  \tdemo"), "{}", out.content);
    // Seen live: 15 finished pieces a day went back because the Python a project declared had no pytest.
    let script = "python3 -m pytest --version && head -2 \"$(command -v pytest)\" && pytest --version";
    let out = w.agent(script).await;
    assert!(passed(&out).contains("/python@3.12.4-pytest/") && !out.content.contains("No module"), "{}", out.content);
    let script =
        "python -m venv /tmp/v && /tmp/v/bin/pip install -q six pytest && /tmp/v/bin/python -m pytest -q test_a.py";
    assert!(passed(&w.agent(script).await).contains("1 passed"));
    let out = w.agent("pip install -q six pytest 2>&1 && pytest -q test_a.py").await;
    assert!(passed(&out).contains("1 passed"), "{}", out.content);
    assert_eq!(out.metadata["tools"], json!({"go": "1.22.12", "python": "3.12.4"}));
}

#[tokio::test]
async fn other_package_managers_and_languages_run_from_the_shared_store() {
    if !enabled() {
        return;
    }
    let w = World::new(&[]);
    w.write(&[
        NODE[2],
        ("package.json", &NODE[1].1.replace("\"name\"", "\"packageManager\":\"pnpm@9.15.9\",\"name\"")),
        (".tool-versions", "java 21\nbun 1.1.38\ndeno 2.1.4\nnode 22.12.0\n"),
        ("A.java", "class A { public static void main(String[] a) { System.out.println(\"java \" + (2 + 3)); } }\n"),
    ]);
    let out = w.agent("pnpm install --silent && pnpm test && pnpm --version").await;
    assert!(passed(&out).contains("pass 1") && passed(&out).ends_with("9.15.9"), "{}", out.content);
    let script = "java A.java && javac -d /tmp A.java && java -cp /tmp A && test -d \"$JAVA_HOME\" && bun -e 'console.log(1 + 1)' && deno eval 'console.log(2 + 2)'";
    assert_eq!(passed(&w.agent(script).await), "java 5\njava 5\n2\n4");
    // The store is read-only: what one repository runs cannot change another's tools.
    let out = w.agent("touch \"$(dirname \"$(command -v node)\")/x\"; npm install -g --silent is-odd@3.0.1 && ls \"$(npm root -g)\"").await;
    assert!(out.content.contains("Read-only file system") && passed(&out).ends_with("is-odd"), "{}", out.content);
    for (manager, version) in [("yarn@1.22.22", "1.22.22"), ("yarn@4.5.0", "4.5.0"), ("npm@10.2.0", "10.2.0")] {
        let name = manager.split('@').next().unwrap();
        w.write(&[("package.json", &format!("{{\"name\":\"demo\",\"packageManager\":\"{manager}\"}}"))]);
        assert_eq!(passed(&w.agent(&format!("{name} --version")).await), version, "{manager}");
    }
}

#[tokio::test]
async fn a_worker_builds_the_image_it_lacks() {
    if !enabled() {
        return;
    }
    // A name of its own: the images of this machine's real worker are left alone.
    let image = format!("helper-sandbox-self:{}", std::process::id());
    let w = World::with_image(&[], &image);
    let sandboxes = std::sync::Arc::clone(w.ex.sandboxes());
    let caps = sandboxes.probe().await;
    assert!(caps.gate && caps.preparing && !caps.ready, "{caps:?}");
    let told = std::sync::Mutex::new(None);
    let built =
        sandboxes.build_missing_image(&caps, async || *told.lock().unwrap() = Some(sandboxes.probe().await)).await;
    let caps = sandboxes.probe().await;
    let named = docker(&["image", "ls", "--format", "{{.Repository}}:{{.Tag}}", "helper-sandbox-self"]);
    docker(&["image", "rm", &image]);
    assert!(built && caps.ready && caps.gate && caps.egress && caps.problem.is_none(), "{caps:?}");
    assert_eq!(named, image, "the unchecked name is gone");
    let told = told.into_inner().unwrap().unwrap();
    assert!(told.preparing && told.problem.unwrap().contains("building the sandbox image"));
}
