use super::*;
use crate::sandbox::Sandboxes;
use crate::sandbox_care::{DOUBT_EVERY, DOUBTS, look_at_sandboxes};
#[cfg(target_os = "linux")]
use crate::sandbox_care::{SANDBOXES_EVERY, look_after_sandboxes};

fn addr(s: &str) -> Result<(String, u16), WorkerError> {
    Address::parse(s).map(|a| (a.host, a.port))
}

#[test]
fn controller_addresses_parse() {
    assert_eq!(addr("10.0.0.1:7301").unwrap(), ("10.0.0.1".into(), 7301));
    assert_eq!(addr("wss://ctl.example:9000/").unwrap(), ("ctl.example".into(), 9000));
    assert_eq!(addr("controller").unwrap(), ("controller".into(), DEFAULT_PORT));
    assert_eq!(addr("[::1]:7400").unwrap(), ("::1".into(), 7400));
    assert_eq!(addr("[::1]").unwrap(), ("::1".into(), DEFAULT_PORT));
    for bad in ["host:notaport", "::1:7301", "", "a b:1", "[::1]x", "user@host:1"] {
        assert!(addr(bad).is_err(), "{bad}");
    }
    assert_eq!(Address::parse("[::1]:1").unwrap().authority(), "[::1]:1");
}

fn config() -> WorkerConfig {
    let base = std::env::temp_dir();
    WorkerConfig {
        controller: "ctl:7301".into(),
        token: None,
        data_dir: base.join("data"),
        workspace: base.join("ws"),
        name: "w-test".into(),
        labels: vec!["nl".into()],
        slots: 4,
        services_port: 0,
    }
}

#[test]
fn settings_are_checked() {
    assert!(config().validate().is_ok());
    let bad = [
        WorkerConfig { slots: 0, ..config() },
        WorkerConfig { name: "has space".into(), ..config() },
        WorkerConfig { labels: vec![String::new()], ..config() },
        WorkerConfig { data_dir: "relative".into(), ..config() },
        WorkerConfig { controller: "a:b:c".into(), ..config() },
    ];
    for c in bad {
        assert!(matches!(c.validate(), Err(WorkerError::Config(_))), "{c:?}");
    }
}

#[test]
fn debug_redacts_the_enrollment_token() {
    let with_token = WorkerConfig { token: Some("secret-token".into()), ..config() };
    let shown = format!("{with_token:?}");
    assert!(!shown.contains("secret-token"), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
    assert!(format!("{:?}", config()).contains("token: None"));
}

#[test]
fn jitter_stays_in_range() {
    for _ in 0..100 {
        assert!(jitter(Duration::from_millis(10)) <= Duration::from_millis(10));
    }
    assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn sandboxes_that_worked_are_not_given_up_after_one_look() {
    let dir = tempfile::tempdir().unwrap();
    let settings = SandboxSettings { docker: dir.path().join("no-docker"), ..SandboxSettings::new("w") };
    let sandboxes = Sandboxes::new(settings, dir.path(), &dir.path().join("data"));
    let took = async |ready: bool| {
        let started = Instant::now();
        let caps = look_at_sandboxes(&sandboxes, &SandboxCaps { ready, ..SandboxCaps::default() }).await;
        assert!(!caps.ready && !caps.gate && caps.problem.is_some(), "{caps:?}");
        started.elapsed()
    };
    assert_eq!(took(false).await, Duration::ZERO, "that is no news");
    assert_eq!(took(true).await, DOUBT_EVERY * DOUBTS);
}

/// A `docker` that has no image until one is built, and fails the first build.
#[cfg(target_os = "linux")]
const FAKE_DOCKER: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >>"$d/calls"
case "$1 $2" in
  "version "*) echo 27.0 ;;
  "image inspect")
    [ -e "$d/named" ] || { echo "Error response from daemon: No such image: $3" >&2; exit 1; }
    echo '[{"Id":"sha256:1","Config":{"Labels":{"andaime.sandbox.egress-relay":"socat"}}}]' ;;
  "build "*) [ -e "$d/tried" ] || { touch "$d/tried"; echo "no route to deb.debian.org" >&2; exit 1; } ;;
  "tag "*) touch "$d/named" ;;
esac
"#;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_worker_without_the_image_builds_it_and_says_how_far_it_is() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let dir = tempfile::tempdir().unwrap();
    if std::fs::metadata(dir.path()).unwrap().uid() == 0 {
        // Root's sandboxes never are ready.
        return;
    }
    let docker = dir.path().join("docker");
    std::fs::write(&docker, FAKE_DOCKER).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = SandboxSettings { docker, ..SandboxSettings::new("w") };
    let sandboxes = Sandboxes::new(settings, dir.path(), &dir.path().join("data"));
    let known = watch::Sender::new(SandboxCaps::default());
    let says = |problem: &Option<String>, text: &str| problem.as_deref().is_some_and(|p| p.contains(text));

    let about = sandboxes.probe().await;
    assert!(about.gate && about.preparing && !about.ready && says(&about.problem, "about to be built"), "{about:?}");

    // The first look starts building; the build fails.
    assert!(look_after_sandboxes(&sandboxes, &known).await, "a build was tried");
    let building = known.borrow().clone();
    assert!(
        building.gate && building.preparing && !building.ready && says(&building.problem, "building the sandbox image"),
        "{building:?}"
    );

    // The next look says why it failed and when the next try is.
    assert!(!look_after_sandboxes(&sandboxes, &known).await, "a failed build waits a minute");
    let failed = known.borrow().clone();
    assert!(
        failed.gate
            && failed.preparing
            && !failed.ready
            && says(&failed.problem, "could not be built")
            && says(&failed.problem, "no route to deb"),
        "{failed:?}"
    );

    // No `docker` runs now, so its time may be skipped: past the wait, the next try works.
    tokio::time::pause();
    tokio::time::advance(SANDBOXES_EVERY * 2).await;
    tokio::time::resume();
    assert!(look_after_sandboxes(&sandboxes, &known).await, "the build is tried again");
    let again = known.borrow().clone();
    assert!(
        again.gate && again.preparing && !again.ready && says(&again.problem, "building the sandbox image"),
        "{again:?}"
    );
    assert!(!look_after_sandboxes(&sandboxes, &known).await, "the built image needs no more tries");
    let last = known.borrow().clone();
    assert!(last.ready && last.gate && last.egress && !last.preparing && last.problem.is_none(), "{last:?}");
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    let named = |c: &&str| c.starts_with("tag ") && c.ends_with(andaime_proto::DEFAULT_IMAGE);
    assert_eq!(calls.lines().filter(named).count(), 1, "{calls}");
    assert_eq!(calls.lines().filter(|c| c.starts_with("run --rm")).count(), 2, "checked before it is named: {calls}");
}
