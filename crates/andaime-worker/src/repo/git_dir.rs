//! A checkout's git directory: where it is, how it is made, and what it must hold before git reads it.

use super::GIT_DIRS;
use super::git::{Checkout, Git, arg};
use super::remove::remove_entry;
use super::shape::{plain, valid_branch, valid_project};
use std::path::{Component, Path, PathBuf};

/// The largest configuration a checkout's git directory may hold, as `git config --list`
/// prints it: a few hundred bytes, and a hundred more for each branch checked out in it.
pub(super) const MAX_CONFIG: usize = 1 << 20;

/// The git directories of the checkouts in the folder of `agent` (`agents/<agent>` in the
/// workspace): what its sandbox mounts read-only.
#[must_use]
pub fn agent_git_dirs(data_dir: &Path, agent: &str) -> PathBuf {
    data_dir.join(GIT_DIRS).join("agents").join(agent)
}

/// The git directory of the checkout `work` of the worker with this data directory and workspace
/// (all full, real paths). It need not be there.
#[must_use]
pub(crate) fn git_dir_of(data_dir: &Path, workspace: &Path, work: &Path) -> PathBuf {
    git_dir_for_sync(&plain(workspace), &data_dir.join(GIT_DIRS), &plain(work))
}

/// A hash of the work tree `work` (a full, real path): the same however the path is spelled
/// (`a/b` or `a\b`), since its parts are hashed.
pub(super) fn work_tree_hash(work: &Path) -> String {
    use sha2::Digest as _;
    let parts: Vec<_> = work.components().map(|c| c.as_os_str().to_string_lossy()).collect();
    let digest = sha2::Sha256::digest(parts.join("/").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The name of the git directory of the work tree `work` (a full, real path).
pub(super) fn git_dir_name(work: &Path) -> String {
    format!("{}.git", work_tree_hash(work))
}

/// How the name of a git directory ends while it is made ([`RepoTool::prepare`]).
pub(super) const HALF_MADE: &str = "git.partial";
/// Where those of an earlier run lie until they are removed, in [`GIT_DIRS`].
const LEFT_HALF_MADE: &str = "half-made";

/// Takes away the git directories an earlier run of the worker left half made: a checkout that was cut
/// short leaves up to a whole copy of its repository, and nobody asks for it again. For the
/// worker's start, before any call: then nobody makes one. The names are free at once; the folder this
/// returns, if any, is to be removed when there is time.
#[must_use]
pub fn set_half_made_aside(data_dir: &Path) -> Option<PathBuf> {
    let root = data_dir.join(GIT_DIRS);
    let aside = root.join(LEFT_HALF_MADE);
    let folders = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok);
        entries.filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir())).map(|e| e.path()).collect::<Vec<_>>()
    };
    let agents = folders(&root.join("agents"));
    let all = std::iter::once(root).chain(agents).flat_map(|dir| folders(&dir));
    let suffix = format!(".{HALF_MADE}");
    let half = all.filter(|dir| dir.file_name().is_some_and(|name| name.to_string_lossy().ends_with(&suffix)));
    for (n, dir) in half.enumerate() {
        // Some may be there from a start before.
        let to = aside.join(format!("{}-{n}", std::process::id()));
        if let Err(error) = std::fs::create_dir_all(&aside).and_then(|()| std::fs::rename(&dir, to)) {
            tracing::warn!(%error, dir = %dir.display(), "a half-made git directory stays");
        }
    }
    aside.is_dir().then_some(aside)
}

/// Takes away the locks a git that was killed left in the git directory `git`, which no other call
/// uses now. Those of single branches stay: git says their name, and only that branch waits.
pub(super) fn clear_left_locks(git: &Path) -> Result<(), String> {
    for name in ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock", "shallow.lock"] {
        match std::fs::remove_file(git.join(name)) {
            Ok(()) => tracing::info!(git = %git.display(), lock = name, "a lock that a stopped git left is gone"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("the lock `{name}` that a stopped git left cannot be removed: {e}")),
        }
    }
    Ok(())
}

/// The structural contract of a worker-owned git directory, without running git: a real folder
/// containing a readable `HEAD` (a ref or a commit id), a readable `config` file, readable
/// `objects` and `refs` folders, and well-formed reflogs when present. Corruption such as a
/// directory where `logs/HEAD` belongs, a truncated or unreadable `HEAD`, or missing `objects`
/// is refused here before git prints a raw error.
pub(super) fn git_dir_layout(git: &Path) -> Result<(), String> {
    let bad = |what: &str| format!("the git directory has {what}, which the worker cannot use");
    let meta = std::fs::symlink_metadata(git).map_err(|e| bad(&format!("no readable folder ({e})")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(bad("no real folder"));
    }
    for name in ["objects", "refs"] {
        let path = git.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(bad(&format!("a link at `{name}`")));
                }
                if !meta.is_dir() {
                    return Err(bad(&format!("the wrong entry at `{name}` (a file where a folder belongs)")));
                }
                if let Err(e) = std::fs::read_dir(&path) {
                    return Err(bad(&format!("an unreadable `{name}` folder ({e})")));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(bad(&format!("no `{name}` folder")));
            }
            Err(e) => return Err(bad(&format!("an unreadable `{name}` ({e})"))),
        }
    }
    let logs = git.join("logs");
    match std::fs::symlink_metadata(&logs) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(bad("a broken reflog folder (`logs` is not a folder)"));
        }
        Ok(_) => {
            if let Err(e) = std::fs::read_dir(&logs) {
                return Err(bad(&format!("an unreadable `logs` folder ({e})")));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable `logs` folder ({e})"))),
    }
    let logs_head = git.join("logs").join("HEAD");
    match std::fs::symlink_metadata(&logs_head) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(bad("a broken reflog (`logs/HEAD` is not a readable file)"));
            }
            std::fs::metadata(&logs_head).map_err(|e| bad(&format!("an unreadable reflog ({e})")))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable reflog ({e})"))),
    }
    let logs_refs = git.join("logs").join("refs");
    match std::fs::symlink_metadata(&logs_refs) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(bad("a broken reflog folder (`logs/refs` is not a folder)"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable reflog folder ({e})"))),
        _ => {}
    }
    let head = git.join("HEAD");
    match std::fs::symlink_metadata(&head) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => return Err(bad("a broken `HEAD` (not a file)")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(bad("no `HEAD` file")),
        Err(e) => return Err(bad(&format!("an unreadable `HEAD` ({e})"))),
    }
    let text = std::fs::read_to_string(&head).map_err(|e| bad(&format!("an unreadable `HEAD` ({e})")))?;
    let head = text.trim();
    let ref_ok = head.starts_with("ref: ") && head.len() > 5;
    let sha_ok = matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit());
    if !ref_ok && !sha_ok {
        return Err(bad("a corrupt `HEAD`"));
    }
    let config = git.join("config");
    match std::fs::symlink_metadata(&config) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            std::fs::read_to_string(&config).map_err(|e| bad(&format!("an unreadable `config` ({e})")))?;
        }
        Ok(_) => return Err(bad("a broken `config` (not a file)")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(bad("no `config` file")),
        Err(e) => return Err(bad(&format!("an unreadable `config` ({e})"))),
    }
    let index = git.join("index");
    match std::fs::symlink_metadata(&index) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(bad("a broken index (not a file)"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(&format!("an unreadable index ({e})"))),
        _ => {}
    }
    Ok(())
}

/// The git directory a work tree has ([`RepoTool::git_dir_for`]), for the sweep and the doctor on
/// their blocking threads.
pub(super) fn git_dir_for_sync(workspace: &Path, git_dirs: &Path, work: &Path) -> PathBuf {
    let name = git_dir_name(work);
    let agents = workspace.join("agents");
    match work.strip_prefix(&agents).ok().and_then(|rest| rest.components().next()) {
        Some(Component::Normal(agent)) => git_dirs.join("agents").join(agent).join(name),
        _ => git_dirs.join(name),
    }
}

/// Whether a checkout's git directory may hold the setting `key` (as `git config --list` names
/// it) with `value`: only what `git init`, `remote add` and `checkout -b` write there, with the
/// controller's URL for a project. Nothing that can start a program or lead elsewhere.
fn allowed_setting(key: &str, value: &str, base_url: &str) -> bool {
    match key {
        "core.repositoryformatversion"
        | "core.filemode"
        | "core.bare"
        | "core.logallrefupdates"
        | "core.symlinks"
        | "core.ignorecase"
        | "core.precomposeunicode" => true,
        "remote.origin.fetch" => value == "+refs/heads/*:refs/remotes/origin/*",
        "remote.origin.url" => value
            .strip_prefix(base_url)
            .and_then(|rest| rest.strip_prefix('/')?.strip_suffix(".git"))
            .is_some_and(valid_project),
        _ => key
            .strip_prefix("branch.")
            .and_then(|rest| rest.rsplit_once('.'))
            .is_some_and(|(branch, setting)| valid_branch(branch) && matches!(setting, "remote" | "merge")),
    }
}

/// How a `.git` file names the git directory `git_dir`: as the worker sees it.
pub(super) fn host_gitdir(git_dir: &Path) -> String {
    let path = arg(git_dir);
    if cfg!(windows) { path.replace('\\', "/") } else { path }
}

/// The text of a work tree's `.git` file.
fn gitfile(shown: &str) -> String {
    format!("gitdir: {shown}\n")
}

/// Points the work tree's `.git` at the checkout's git directory, in place of whatever `.git`
/// it had (a folder, a file or a link: never read, never followed). The worker's git does not
/// need it; an agent's own read-only git does.
pub(super) async fn link_git_dir(co: &Checkout) -> Result<(), String> {
    use tokio::io::AsyncWriteExt as _;
    let dot_git = co.work.join(".git");
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", dot_git.display());
    remove_entry(&dot_git).await.map_err(failed)?;
    // `create_new` never follows a link: one made in between fails here.
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&dot_git).await.map_err(failed)?;
    file.write_all(gitfile(&co.shown).as_bytes()).await.map_err(failed)?;
    file.flush().await.map_err(failed)
}

/// Whether the work tree holds anything but its `.git`.
pub(super) async fn has_files(work: &Path) -> Result<bool, String> {
    let failed = |e: std::io::Error| format!("cannot list {}: {e}", work.display());
    let mut entries = tokio::fs::read_dir(work).await.map_err(failed)?;
    while let Some(entry) = entries.next_entry().await.map_err(failed)? {
        if entry.file_name() != ".git" {
            return Ok(true);
        }
    }
    Ok(false)
}

impl<'a> Git<'a> {
    /// The git directory `git` must hold only what the worker's git writes there. Git reads
    /// it, so anything else would come from a hole elsewhere, and could make git run a program
    /// (a filter, a diff or merge driver, an include), read another repository (`commondir`,
    /// alternates) or push somewhere else: then the checkout is refused.
    pub(super) async fn check_git_dir(&self, git: &Path) -> Result<(), String> {
        // The layout first: a real folder, readable HEAD/config/index, objects/refs folders and
        // well-formed reflogs. A broken reflog or missing folder must never reach git as a raw
        // error the controller cannot classify.
        git_dir_layout(git)?;
        let refused =
            |what: String| format!("the git directory {} {what}, which the worker never writes", git.display());
        for redirect in ["commondir", "objects/info/alternates", "objects/info/http-alternates", "info/grafts"] {
            if std::fs::symlink_metadata(git.join(redirect)).is_ok() {
                return Err(refused(format!("holds `{redirect}`")));
            }
        }
        let config = git.join("config");
        if !std::fs::symlink_metadata(&config).is_ok_and(|meta| meta.is_file()) {
            return Err(refused("has a `config` that is not a file".into()));
        }
        // The file alone: its includes are listed, never followed.
        let mut cmd = self.command(git, "");
        cmd.arg(format!("--git-dir={}", arg(git))).args(["config", "--null", "--list", "--file"]).arg(arg(&config));
        let listed = self.exec(cmd, MAX_CONFIG).await?.into_result("config")?;
        // Each setting ends in a NUL: anything else is a listing cut short.
        if !listed.is_empty() && !listed.ends_with('\0') {
            return Err(refused(format!("has a configuration over {MAX_CONFIG} bytes")));
        }
        let mut urls = 0;
        for entry in listed.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            if !allowed_setting(key, value, &self.base_url) {
                return Err(refused(format!("sets `{key}`")));
            }
            urls += usize::from(key == "remote.origin.url");
        }
        if urls == 1 { Ok(()) } else { Err(refused(format!("names {urls} remote URLs"))) }
    }
}

#[cfg(test)]
#[path = "planted_tests.rs"]
mod tests;
