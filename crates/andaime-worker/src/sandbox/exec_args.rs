//! What `docker exec` and its like are told, for a call and for what ends it.

use super::Running;
use super::run_spec::WRAPPER;
use super::settle::TOP_COLUMNS;

/// `docker exec` arguments that run `script` through [`WRAPPER`] as `user` in `workdir`, with the
/// variables `env` of the tools its checkout declares. Those in `secret` are only named: `docker`
/// takes their values from its own environment, so no list of processes shows them, and only this
/// command has them, not the container.
pub(crate) fn exec_args(
    running: &Running,
    workdir: &str,
    env: &[(String, String)],
    secret: &[&str],
    script: &str,
) -> Vec<String> {
    let mut args: Vec<String> = ["exec", "--user", &running.user, "--workdir", workdir].map(str::to_owned).to_vec();
    for (name, value) in env {
        args.extend(["--env".to_owned(), format!("{name}={value}")]);
    }
    for name in secret {
        args.extend(["--env".to_owned(), (*name).to_owned()]);
    }
    args.extend([&running.container, "/bin/sh", "-c", WRAPPER, "andaime-shell", script].map(str::to_owned));
    args
}

/// Each web program runs in its own session and process group, with its leader's pid written
/// to a small file (below). Cleaning up after one program must not touch another program running
/// for the same agent or worker.
const WEB_WRAPPER: &str = r#"pidfile=$1
shift
exec setsid --wait /bin/sh -c 'printf "%s\n" "$$" > "$1"; shift; exec "$@"' andaime-web "$pidfile" "$@"
"#;

/// The pid file name for the next web program, unique within the container.
pub(super) fn next_web_pidfile() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("/tmp/.andaime-web-{}.pid", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// `docker exec` arguments that run a web tool's program, `argv`, as `running.user` (the
/// [`WEB_USER`]) in `/tmp`, with its standard input open (the browser reads its protocol there)
/// and in a session of its own whose pid is recorded at `pidfile`.
pub(crate) fn web_exec_args(running: &Running, argv: &[String], pidfile: &str, proxy: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> =
        ["exec", "--interactive", "--user", &running.user, "--workdir", "/tmp"].map(str::to_owned).to_vec();
    if let Some(proxy) = proxy {
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            args.push("--env".to_owned());
            args.push(format!("{name}={proxy}"));
        }
    }
    args.extend([&running.container, "/bin/sh", "-c", WEB_WRAPPER, "andaime-web", pidfile].map(str::to_owned));
    args.extend(argv.iter().cloned());
    args
}

/// Stops the web program whose session leader's pid is in `$1`, if it is still there, and
/// removes the pid file. Every process that program started is in its process group.
const WEB_KILL: &str = r#"p=$(cat "$1" 2>/dev/null)
if [ -n "$p" ]; then
  kill -s TERM -- -"$p" 2>/dev/null
  sleep 0.1
  kill -s KILL -- -"$p" 2>/dev/null
fi
rm -f "$1""#;

/// `docker exec` arguments that run [`WEB_KILL`] as `running.user` for the program recorded in
/// `pidfile`.
pub(crate) fn web_kill_args(running: &Running, pidfile: &str) -> Vec<String> {
    ["exec", "--user", &running.user, &running.container, "/bin/sh", "-c", WEB_KILL, "andaime-web", pidfile]
        .map(str::to_owned)
        .to_vec()
}

/// `docker exec` arguments that send SIGTERM (or SIGKILL) to every process of the agent's
/// user in the container.
pub(crate) fn signal_args(running: &Running, kill: bool) -> Vec<String> {
    let script = if kill { "kill -s KILL -- -1 2>/dev/null; exit 0" } else { "kill -s TERM -- -1 2>/dev/null; exit 0" };
    ["exec", "--user", &running.user, &running.container, "/bin/sh", "-c", script].map(str::to_owned).to_vec()
}

/// `docker top` arguments that list every process the container's cgroup holds, with
/// [`TOP_COLUMNS`].
pub(crate) fn top_args(container: &str) -> Vec<String> {
    ["top", container, "-e", "-o", TOP_COLUMNS].map(str::to_owned).to_vec()
}

#[cfg(test)]
#[path = "exec_args_tests.rs"]
mod tests;
