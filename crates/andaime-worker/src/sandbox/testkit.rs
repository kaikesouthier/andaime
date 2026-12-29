//! A sandbox and its container's settings, for the tests of this folder.

use super::container::ImageInfo;
use super::run_spec::RunSpec;
use super::{Host, SandboxSettings, Sandboxes};
use andaime_proto::{DEFAULT_IMAGE, Network, Sandbox};
use std::path::{Path, PathBuf};

pub(super) fn sandbox() -> Sandbox {
    Sandbox {
        name: "builder-03".into(),
        dir: "agents/builder-03".into(),
        image: DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 2048,
        pids: 512,
        network: Network::Default,
        egress: None,
    }
}

pub(super) fn spec() -> RunSpec {
    let image = ImageInfo { id: "sha256:abc".into(), read_only: true, relay: true };
    RunSpec::new(
        &sandbox(),
        "andaime-w-01-builder-03",
        "w-01",
        &image,
        PathBuf::from("/var/lib/andaime-workspace/agents/builder-03"),
        Host { cpus: 8, memory_mb: 16_384 },
    )
}

/// The value after `flag`, for flags given once.
pub(super) fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|a| a == flag)?;
    args.get(at + 1).map(String::as_str)
}

pub(super) fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect()
}

pub(super) fn sandboxes(dir: &Path) -> Sandboxes {
    let ws = dir.join("ws");
    let data = dir.join("data");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    Sandboxes::new(SandboxSettings::new("w-01"), &std::fs::canonicalize(&ws).unwrap(), &data)
}
