//! No folder but the agent's own is mounted.

use super::*;
use crate::sandbox::SandboxSettings;
use crate::sandbox::testkit::sandboxes;

#[test]
fn working_directories_map_into_the_container() {
    let root = Path::new("/ws/agents/b3");
    assert_eq!(container_path(root, root).as_deref(), Some("/work"));
    assert_eq!(container_path(root, &root.join("T-001")).as_deref(), Some("/work/T-001"));
    assert_eq!(container_path(root, &root.join("T-001").join("src")).as_deref(), Some("/work/T-001/src"));
    assert_eq!(container_path(root, &root.join("dir with space")).as_deref(), Some("/work/dir with space"));
    assert_eq!(container_path(root, Path::new("/ws/agents/b4")), None);
    assert_eq!(container_path(root, Path::new("/ws/agents")), None);
    assert_eq!(container_path(root, Path::new("/ws/agents/b3x")), None, "a shared prefix is not inside");
}

#[test]
fn an_agent_gets_its_own_folder_only() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandboxes(dir.path());
    let own = Sandbox { name: "a".into(), dir: "agents/a".into(), ..placeholder() };
    assert_eq!(sb.folder_of(&own).unwrap(), sb.workspace.join("agents").join("a"));
    for dir in ["agents", "agents/b", "agents/a/T-1", "a", "other/a"] {
        let err = sb.folder_of(&Sandbox { dir: dir.into(), ..own.clone() }).unwrap_err();
        assert!(matches!(err, SandboxError::NotItsFolder { .. }), "{dir}: {err}");
    }
}

#[test]
fn agent_folders_are_made_inside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandboxes(dir.path());
    let root = sb.agent_root("agents/builder-03").unwrap();
    assert!(root.is_dir());
    assert!(root.starts_with(&sb.workspace) && root.ends_with(Path::new("agents").join("builder-03")));
    assert_eq!(sb.agent_root("agents/builder-03").unwrap(), root, "and found again");
    for bad in ["", "../x", "/abs", "a/../../b", "a//b"] {
        assert!(matches!(sb.agent_root(bad), Err(SandboxError::Invalid(_))), "{bad:?}");
    }
    assert_eq!(sb.container_name("builder-03"), "andaime-w-01-builder-03");
}

#[test]
fn a_workspace_holding_the_data_directory_cannot_be_mounted() {
    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(ws.join("agents/a/data")).unwrap();
    let sb = Sandboxes::new(SandboxSettings::new("w"), &ws, &ws.join("agents/a/data"));
    assert!(matches!(sb.agent_root("agents/a"), Err(SandboxError::Folder { .. })), "it holds the data dir");
    assert!(matches!(sb.agent_root("agents/a/data/x"), Err(SandboxError::Folder { .. })), "it is inside");
    assert!(sb.agent_root("agents/b").is_ok());
}

#[cfg(unix)]
#[test]
fn an_agent_folder_that_is_a_link_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandboxes(dir.path());
    std::fs::create_dir_all(sb.workspace.join("agents")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("data"), sb.workspace.join("agents/evil")).unwrap();
    let err = sb.agent_root("agents/evil").unwrap_err();
    assert!(matches!(err, SandboxError::Folder { .. }), "{err}");
    assert!(err.to_string().contains("is a link"), "{err}");
}
