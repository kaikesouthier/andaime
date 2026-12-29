//! A container has what its settings give it, and nothing more.

use super::*;
use crate::repo::CONTAINER_GIT_DIRS;
use crate::sandbox::container::with_user;
use crate::sandbox::testkit::{sandbox, spec, value, values};
#[cfg(target_os = "linux")]
use crate::sandbox::{SandboxSettings, Sandboxes};

/// Docker may finish a start that took too long to be waited for: the next one takes its name back.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_container_nobody_waits_for_gives_its_name_back() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (bin, held) = (dir.path().join("docker"), dir.path().join("held"));
    let script = |worker: &str| {
        format!(
            "#!/bin/sh\nheld={held}\ncase \"$1\" in\n\
             run) [ -e $held ] && {{ echo 'The container name \"/x\" is already in use by container \"1\".' >&2; \
             exit 125; }}; echo made >> {log}; exit 0;;\n\
             rm) rm -f $held;;\n\
             container) echo '[{{\"State\":{{\"Running\":true}},\"Config\":{{\"Labels\":{{\"{LABEL_WORKER}\":\"{worker}\"}}}}}}]';;\n\
             esac\n",
            held = held.display(),
            log = dir.path().join("log").display(),
        )
    };
    let settings = SandboxSettings { docker: bin.clone(), ..SandboxSettings::new("w-01") };
    let sandboxes = Sandboxes::new(settings, dir.path(), dir.path());
    for (worker, taken_back) in [("w-01", true), ("w-02", false)] {
        std::fs::write(&bin, script(worker)).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&held, "").unwrap();
        let made = sandboxes.create(&spec()).await;
        assert_eq!(made.is_ok(), taken_back, "{made:?}");
        assert_eq!(held.exists(), !taken_back, "what another worker made stays");
    }
    assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "made\n");
}

#[test]
fn the_run_arguments_lock_the_container_down() {
    let args = spec().args().unwrap();
    assert_eq!(args[0], "run");
    for flag in ["--detach", "--init", "--read-only"] {
        assert!(args.iter().any(|a| a == flag), "{flag} missing: {args:?}");
    }
    assert_eq!(value(&args, "--name"), Some("andaime-w-01-builder-03"));
    assert_eq!(value(&args, "--user"), Some("65534:65534"), "the container's own processes run as nobody");
    assert_eq!(value(&args, "--cap-drop"), Some("ALL"));
    assert!(values(&args, "--cap-add").is_empty(), "no capability at all");
    assert_eq!(value(&args, "--entrypoint"), Some(""), "the image's entrypoint never runs");
    assert_eq!(value(&args, "--security-opt"), Some("no-new-privileges"));
    assert_eq!(value(&args, "--pull"), Some("never"));
    assert_eq!(value(&args, "--ulimit"), Some("core=0"), "no crash dumps");
    assert_eq!(value(&args, "--pids-limit"), Some("512"));
    assert_eq!(value(&args, "--memory"), Some("2048m"));
    assert_eq!(value(&args, "--memory-swap"), Some("3072m"), "half as much again in swap");
    assert_eq!(value(&args, "--cpus"), Some("2.00"));
    assert_eq!(value(&args, "--network"), Some("bridge"));
    assert_eq!(value(&args, "--tmpfs"), Some("/tmp:rw,exec,nosuid,nodev,size=1024m,mode=1777"));
    // The agent's folder is the only mount.
    assert_eq!(
        values(&args, "--mount"),
        ["type=bind,source=/var/lib/andaime-workspace/agents/builder-03,target=/work"]
    );
    assert!(!args.iter().any(|a| a == "-v" || a == "--volume" || a == "--privileged"));
    let labels = values(&args, "--label");
    assert_eq!(labels[0], "andaime.agent=builder-03");
    assert_eq!(labels[1], "andaime.worker=w-01");
    assert!(labels[2].starts_with("andaime.spec=v8 image=sha256:abc "), "{}", labels[2]);
    // The image by its id, then the command.
    assert_eq!(&args[args.len() - 3..], ["sha256:abc", "sleep", "infinity"]);
}

#[test]
fn the_run_arguments_follow_the_settings() {
    let mut s = spec();
    s.network = Network::Disabled;
    s.read_only = false;
    s.memory_mb = 100;
    let args = s.args().unwrap();
    assert_eq!(value(&args, "--network"), Some("none"));
    assert!(!args.iter().any(|a| a == "--read-only" || a == "--tmpfs"));
    // An unknown network never gets a network, nor does one that is sealed.
    for network in [Network::Unknown("vpn:office".into()), Network::Sealed] {
        s.network = network;
        assert_eq!(value(&s.args().unwrap(), "--network"), Some("none"));
    }
    // More CPUs than the worker has are clamped: Docker refuses them. So is more than half of
    // its memory.
    let image = ImageInfo { id: "sha256:x".into(), read_only: true, relay: false };
    let big = Sandbox { cpus: 64.0, memory_mb: 12_288, ..sandbox() };
    let on = |memory_mb| RunSpec::new(&big, "c", "w", &image, PathBuf::from("/w/a"), Host { cpus: 4, memory_mb });
    let s = on(7947);
    assert_eq!(value(&s.args().unwrap(), "--cpus"), Some("4.00"));
    assert_eq!(value(&s.args().unwrap(), "--memory"), Some("3973m"));
    assert_eq!((on(28_068).memory_mb, on(0).memory_mb), (12_288, 12_288), "room enough, or not known");
    // The gate's container goes first on the processors, and its label says so.
    assert_eq!(value(&s.args().unwrap(), "--cpu-shares"), None);
    let gate = RunSpec { gate: true, ..on(7947) };
    assert_eq!(value(&gate.args().unwrap(), "--cpu-shares"), Some(GATE_SHARES));
    assert_ne!(gate.fingerprint(), s.fingerprint());
    assert!(goes_first("gate-attempts/shop/12.0") && goes_first("gate-batches/shop/3"));
    for dir in ["agents/builder-03", "preflight/shop/T-1/abc", "gate-attempts", "gate-other/shop/1"] {
        assert!(!goes_first(dir), "{dir}");
    }
    let s = RunSpec { memory_mb: 128, ..s };
    assert_eq!(value(&s.args().unwrap(), "--tmpfs"), Some("/tmp:rw,exec,nosuid,nodev,size=64m,mode=1777"));
}

#[test]
fn the_git_directories_are_mounted_read_only_where_the_git_files_say() {
    let git_dirs = PathBuf::from("/var/lib/andaime-worker/git-dirs/agents/builder-03");
    let tools = PathBuf::from("/var/lib/andaime-worker/tools/units");
    let shown = Some((git_dirs, CONTAINER_GIT_DIRS.to_owned()));
    let args = RunSpec { git_dirs: shown, tools: Some(tools), ..spec() }.args().unwrap();
    // Under paths of the container's own: the worker's data directory never shows.
    assert_eq!(
        values(&args, "--mount"),
        [
            "type=bind,source=/var/lib/andaime-workspace/agents/builder-03,target=/work",
            "type=bind,source=/var/lib/andaime-worker/git-dirs/agents/builder-03,target=/run/andaime-git,readonly",
            "type=bind,source=/var/lib/andaime-worker/tools/units,target=/opt/andaime/tools,readonly",
        ]
    );
    assert_eq!(&args[args.len() - 2..], ["sleep", "infinity"]);
    let env = values(&args, "--env");
    assert!(!env.iter().any(|e| e.to_lowercase().contains("proxy")));
    assert!(env.contains(&"HOSTNAME="), "a server that listens on $HOSTNAME answers on localhost: {env:?}");
}

#[test]
fn npm_and_pip_are_sent_to_the_mirror_by_their_settings() {
    let without = spec().args().unwrap();
    assert!(!without.iter().any(|arg| arg.contains("NPM_CONFIG") || arg.contains("pip.conf")), "{without:?}");
    let s = RunSpec { packages: Some("/var/lib/w/packages/settings/at".into()), ..spec() };
    assert_ne!(s.fingerprint(), spec().fingerprint(), "a sandbox made without is made again");
    let args = s.args().unwrap();
    for (file, target) in [("npmrc", "/opt/andaime/packages/npmrc"), ("pip.conf", "/etc/pip.conf")] {
        let mount = format!("type=bind,source=/var/lib/w/packages/settings/at/{file},target={target},readonly");
        assert!(values(&args, "--mount").contains(&mount.as_str()), "{args:?}");
    }
    assert!(values(&args, "--env").contains(&"NPM_CONFIG_GLOBALCONFIG=/opt/andaime/packages/npmrc"));
}

#[test]
fn the_proxy_network_has_no_network_but_the_relay_to_the_workers_proxy() {
    let egress = PathBuf::from("/var/lib/andaime-worker/egress/0123456789abcdef");
    let s = RunSpec { network: Network::Proxy, egress: Some(egress), ..spec() };
    let args = s.args().unwrap();
    assert_eq!(value(&args, "--network"), Some("none"), "no route out but the relay");
    assert_eq!(value(&args, "--user"), Some("65534:65534"), "the relay runs as nobody");
    assert!(values(&args, "--mount").contains(
        &"type=bind,source=/var/lib/andaime-worker/egress/0123456789abcdef,target=/run/andaime-egress,readonly"
    ));
    let env = values(&args, "--env");
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        assert!(env.contains(&format!("{name}=http://127.0.0.1:3128").as_str()), "{name}: {env:?}");
    }
    assert!(env.contains(&"no_proxy=localhost,127.0.0.1,::1"));
    let at = args.iter().position(|a| a == "sha256:abc").unwrap();
    assert_eq!(
        &args[at + 1..],
        [
            "socat",
            "TCP-LISTEN:3128,bind=127.0.0.1,reuseaddr,fork,max-children=64",
            "UNIX-CONNECT:/run/andaime-egress/proxy.sock"
        ]
    );
}

#[test]
fn a_folder_that_cannot_be_mounted_is_refused() {
    for bad in ["/w/a,readonly=false", "/w/a\"b", "relative/a", "/w/a\nb"] {
        let s = RunSpec { source: PathBuf::from(bad), ..spec() };
        assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
        let s = RunSpec { git_dirs: Some((PathBuf::from(bad), "/g".into())), ..spec() };
        assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
        let s = RunSpec { tools: Some(PathBuf::from(bad)), ..spec() };
        assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
        let s = RunSpec { egress: Some(PathBuf::from(bad)), ..spec() };
        assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
    }
}

#[test]
fn whoever_runs_the_commands_has_a_name_in_every_image() {
    let listed = "root:x:0:0:root:/root:/bin/bash\nagent:x:1000:1000::/tmp:/bin/bash\n";
    assert_eq!(with_user(listed, 1000, 1000), None, "the image has them");
    let more = with_user(listed, 999, 989).unwrap();
    assert_eq!(more, format!("{listed}builder:x:999:989::/tmp:/bin/bash\n"));
    assert_eq!(with_user(&more, 999, 989), None);
    assert_eq!(with_user("cat: /etc/passwd: No such file\n", 999, 989), None, "that is no list of users");
    let args = RunSpec { users: Some(PathBuf::from("/data/users/abc-999")), ..spec() }.args().unwrap();
    assert!(values(&args, "--mount").contains(&"type=bind,source=/data/users/abc-999,target=/etc/passwd,readonly"));
}

#[test]
fn the_fingerprint_changes_with_every_setting_that_shapes_the_container() {
    let base = spec();
    let changed = [
        RunSpec { image_id: "sha256:new".into(), ..base.clone() },
        RunSpec { source: PathBuf::from("/elsewhere"), ..base.clone() },
        RunSpec { cpus: 1.0, ..base.clone() },
        RunSpec { memory_mb: 4096, ..base.clone() },
        RunSpec { pids: 64, ..base.clone() },
        RunSpec { network: Network::Disabled, ..base.clone() },
        RunSpec { network: Network::Proxy, ..base.clone() },
        RunSpec { read_only: false, ..base.clone() },
        RunSpec { git_dirs: Some((PathBuf::from("/g"), "/g".into())), ..base.clone() },
        RunSpec { tools: Some(PathBuf::from("/t")), ..base.clone() },
        RunSpec { folder_id: "made again".into(), ..base.clone() },
        RunSpec { egress: Some(PathBuf::from("/e")), ..base.clone() },
        RunSpec { users: Some(PathBuf::from("/u")), ..base.clone() },
    ];
    for other in changed {
        assert_ne!(other.fingerprint(), base.fingerprint(), "{other:?}");
    }
    assert_eq!(spec().fingerprint(), base.fingerprint(), "and it is stable");
}
