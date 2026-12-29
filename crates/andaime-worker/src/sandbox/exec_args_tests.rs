//! Nothing runs as root.

use super::*;
use crate::sandbox::settle::agents_processes;
use crate::sandbox::{INIT_USER, WEB_USER};

#[test]
fn exec_and_signal_arguments_run_as_the_agent_user() {
    let running = Running { container: "andaime-w-b".into(), user: "1000:1000".into() };
    let args = exec_args(&running, "/work/T-1", &[], &[], "echo 'hi' && ls");
    assert_eq!(&args[..6], ["exec", "--user", "1000:1000", "--workdir", "/work/T-1", "andaime-w-b"]);
    assert_eq!(&args[6..8], ["/bin/sh", "-c"]);
    assert_eq!(args[8], WRAPPER);
    assert!(WRAPPER.contains(andaime_core::LEFT_RUNNING), "the controller looks for it");
    // The command is an argument of its own: nothing quotes or splits it.
    assert_eq!(&args[9..], ["andaime-shell", "echo 'hi' && ls"]);
    assert!(!args.iter().any(|a| a == "--interactive" || a == "-i" || a == "--privileged"));
    let env = [("JAVA_HOME".to_owned(), "/opt/a b".to_owned())];
    let with_env = exec_args(&running, "/work", &env, &["TEST_API_URL"], "java");
    assert_eq!(&with_env[5..8], ["--env", "JAVA_HOME=/opt/a b", "--env"]);
    // A service's address is a secret of the call: docker finds its value in its environment.
    assert_eq!(&with_env[8..10], ["TEST_API_URL", "andaime-w-b"]);
    let term = signal_args(&running, false);
    assert_eq!(&term[..4], ["exec", "--user", "1000:1000", "andaime-w-b"]);
    assert!(term[6].starts_with("kill -s TERM -- -1"));
    assert!(signal_args(&running, true)[6].starts_with("kill -s KILL -- -1"));
}

#[test]
fn web_programs_run_as_their_own_user_with_their_input_open() {
    let web = Running { container: "andaime-w-b".into(), user: WEB_USER.into() };
    let argv = ["curl".to_owned(), "-q".to_owned(), "--url".to_owned(), "https://example.org/ x".to_owned()];
    let pidfile = "/tmp/.andaime-web-7.pid";
    let args = web_exec_args(&web, &argv, pidfile, None);
    assert_eq!(&args[..7], ["exec", "--interactive", "--user", "65533:65533", "--workdir", "/tmp", "andaime-w-b"]);
    assert_eq!(&args[7..10], ["/bin/sh", "-c", WEB_WRAPPER]);
    assert_eq!(&args[10..12], ["andaime-web", pidfile]);
    assert_eq!(&args[12..], argv, "each argument passes as it is");
    assert!(WEB_WRAPPER.contains("setsid --wait"));
    assert_ne!(WEB_USER, INIT_USER);
    let kill = web_kill_args(&web, pidfile);
    assert_eq!(&kill[..4], ["exec", "--user", "65533:65533", "andaime-w-b"]);
    assert_eq!(&kill[6..], [WEB_KILL, "andaime-web", pidfile]);
    assert!(kill[6].contains("kill -s KILL -- -\"$p\"") && kill[6].contains("rm -f \"$1\""));
    assert!(!kill[6].contains("kill -s KILL -- -1"), "one program's group, not every process of the user");
    // What the web user leaves counts as the agent's when the container is checked.
    let listing = "PID UID NLWP STAT\n1 65534 1 Ss\n7 65533 4 Sl\n";
    assert_eq!(agents_processes(listing).unwrap().as_deref(), Some("pid 7 uid 65533 Sl"));
}
