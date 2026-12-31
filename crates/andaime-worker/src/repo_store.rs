//! One copy of each project's repository on this worker: what new git directories are made from.
//!
//! Every checkout has a git directory of its own. When each of them fetched the whole repository,
//! dozens of agents on a large project kept the controller packing and sending the same bytes, and
//! filled the worker's disk with identical packs. So the worker keeps one bare repository per
//! project in `<data_dir>/git-stores` ([`STORES`]): beside the git directories, never in them, so
//! no sandbox mounts it, and in the data directory, which no tool may touch. A new git directory
//! gets the store's packs as hard links and its branches as a copy, and then fetches as any other:
//! next to nothing is left to bring. Nothing in it points at the store (no alternates, no
//! `commondir`, which [`Git::check_git_dir`] refuses), so either can go without the other.
//!
//! - One call at a time changes a store or links its packs. Whoever waited while another fetched
//!   does not fetch again if that fetch began after it asked.
//! - Everything in a store is in packs, which git never changes, only adds and removes. When there
//!   are many the small ones are folded into one; the large ones stay, and stay shared.
//! - A store is only a help. One that is half made or broken is thrown away and made anew; where a
//!   link cannot be made the pack is copied; and if nothing helps, the git directory fetches all of
//!   it from the controller.

use super::RepoTool;
use super::git::{Checkout, FETCH, Git, Out, arg};
use super::remove::{collect_dirs_sync, remove_entry};
use super::shape::valid_project;
use super::stream::MAX_OUTPUT;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

/// The folder in the worker's data directory that holds the stores, `<project>.git` each.
const STORES: &str = "git-stores";
/// Where a git directory has its packs.
const PACKS: &str = "objects/pack";
/// With more packs than this the small ones are folded: well below the 50 at which git would
/// write all of them anew in every checkout that has them.
const MANY_PACKS: usize = 24;
/// A pack of this many bytes is never written anew, in a store or in a checkout: the copy would be
/// shared with none of the checkouts that have it.
pub(super) const LARGE_PACK: u64 = 32 << 20;
/// A store no checkout was made from for so long goes.
const UNUSED: Duration = Duration::from_secs(3 * 24 * 3600);
/// The same on a disk that is nearly full. Not less: a project at work would only fetch it again.
const UNUSED_SHORT: Duration = Duration::from_secs(3600);
/// A store this old goes in any case, and with it what no branch has any more (a large file that
/// was taken out of the history). The next checkout makes it anew.
const OLD: Duration = Duration::from_secs(14 * 24 * 3600);

/// The stores of a worker.
#[derive(Debug)]
pub(super) struct Stores {
    dir: PathBuf,
    known: std::sync::Mutex<HashMap<String, Arc<Store>>>,
}

/// One project's store, as this worker's calls know it.
#[derive(Debug)]
struct Store {
    dir: PathBuf,
    /// It must be looked through before it is used: since the worker started nobody did (it may
    /// have stopped in the middle of something), or what was made from it was broken.
    doubtful: AtomicBool,
    /// Held by the call that changes the store or links its packs: when the last fetch that went
    /// well began.
    fetched: tokio::sync::Mutex<Option<Instant>>,
    #[cfg(test)]
    fetches: std::sync::atomic::AtomicUsize,
}

impl Stores {
    /// The stores beside the folder `git_dirs`, so on the same file system.
    pub(super) fn beside(git_dirs: &Path) -> Self {
        Self { dir: git_dirs.with_file_name(STORES), known: std::sync::Mutex::default() }
    }

    fn of(&self, project: &str) -> Arc<Store> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let store = known.entry(project.to_owned()).or_insert_with(|| {
            Arc::new(Store {
                dir: self.dir.join(format!("{project}.git")),
                doubtful: AtomicBool::new(true),
                fetched: tokio::sync::Mutex::default(),
                #[cfg(test)]
                fetches: std::sync::atomic::AtomicUsize::new(0),
            })
        });
        Arc::clone(store)
    }

    /// Removes the store of a project that was deleted, once no call uses it.
    pub(super) async fn forget(&self, project: &str) -> Result<(), String> {
        let store = self.of(project);
        let mut fetched = store.fetched.lock().await;
        *fetched = None;
        store.doubtful.store(true, Ordering::Relaxed);
        remove_entry(&store.dir).await.map_err(|e| format!("cannot remove {}: {e}", store.dir.display()))
    }
}

impl Git<'_> {
    /// Makes the git directory of `new`, with all the project's repository has: from the worker's
    /// store and the little that is missing there, or all of it from the controller. A store that
    /// was brought up to date since the call asked misses nothing, and nothing more is fetched.
    pub(super) async fn make_git_dir(&self, project: &str, new: &Checkout) -> Result<(), String> {
        self.new_git_dir(project, new).await?;
        let given = self.take_from_store(project, &new.git).await;
        self.not_cancelled()?;
        match &given {
            Ok(true) if self.has_its_branches(&new.git).await => return Ok(()),
            Ok(_) => {}
            Err(why) => {
                tracing::warn!(project, %why, "a git directory is made without the worker's store");
                self.new_git_dir(project, new).await?;
            }
        }
        let Err(why) = self.fetch_new(new).await else { return Ok(()) };
        // With all in order here, it was the way to the controller that failed.
        if given.is_err() || self.is_whole(&new.git).await? {
            return Err(why);
        }
        tracing::warn!(project, %why, "a git directory made from the worker's store is broken; fetching all of it");
        self.tool.stores.of(project).doubtful.store(true, Ordering::Relaxed);
        self.new_git_dir(project, new).await?;
        self.fetch_new(new).await
    }

    /// An empty git directory at `new`, in place of what is there.
    async fn new_git_dir(&self, project: &str, new: &Checkout) -> Result<(), String> {
        self.init(project, &new.git).await?;
        self.ok(new, &["config", "core.bare", "false"]).await.map(drop)
    }

    /// An empty bare repository at `dir`, in place of what is there, with the project's as its
    /// `origin`.
    async fn init(&self, project: &str, dir: &Path) -> Result<(), String> {
        remove_entry(dir).await.map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
        let parent = dir.parent().ok_or("the git directory has no parent")?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        let mut init = self.command(parent, "");
        // No template: nothing is copied in, not even sample hooks.
        init.args(["init", "--quiet", "--bare", "--template="]).arg(arg(dir));
        self.exec(init, MAX_OUTPUT).await?.into_result("init")?;
        let url = format!("{}/{project}.git", self.base_url);
        self.in_bare(dir, &["remote", "add", "origin", &url]).await?.into_result("remote").map(drop)
    }

    /// The first fetch of a git directory that is renamed right after: git must not go on tidying
    /// it in the background then.
    async fn fetch_new(&self, new: &Checkout) -> Result<(), String> {
        self.ok(new, &[FETCH.as_slice(), &["--no-auto-maintenance", "origin"]].concat()).await.map(drop)
    }

    /// Runs git on the bare repository `dir`.
    async fn in_bare(&self, dir: &Path, args: &[&str]) -> Result<Out, String> {
        let mut cmd = self.command(dir, "");
        cmd.arg(format!("--git-dir={}", arg(dir))).args(args);
        self.exec(cmd, MAX_OUTPUT).await
    }

    fn not_cancelled(&self) -> Result<(), String> {
        if self.ctx.cancel.is_cancelled() { Err("cancelled".into()) } else { Ok(()) }
    }

    /// Whether the git directory `dir` is one the worker made and every object its branches need
    /// is there.
    ///
    /// # Errors
    /// The call was cancelled: nothing is known then.
    async fn is_whole(&self, dir: &Path) -> Result<bool, String> {
        let looked = async {
            self.check_git_dir(dir).await?;
            // Git goes on past a branch whose commit is missing, and only says so.
            let out = self.in_bare(dir, &["rev-list", "--objects", "--all", "--quiet"]).await?;
            if out.ok && out.stderr.trim().is_empty() { Ok(()) } else { Err(out.stderr) }
        };
        let looked = looked.await;
        self.not_cancelled()?;
        if let Err(why) = &looked {
            tracing::warn!(dir = %dir.display(), why = %why.trim(), "a git directory is not whole");
        }
        Ok(looked.is_ok())
    }

    /// Whether the commits of all branches of the git directory `dir` are there: what a fetch that
    /// brings nothing looks at, too.
    async fn has_its_branches(&self, dir: &Path) -> bool {
        let tips = self.in_bare(dir, &["for-each-ref", "--format=%(objecttype)"]).await;
        tips.is_ok_and(|out| out.ok && out.stderr.trim().is_empty() && !out.stdout.trim().is_empty())
    }

    /// Gives the new, empty git directory `git` what the store of `project` has, brought up to
    /// date first. Returns whether that is all the controller had when this was asked.
    async fn take_from_store(&self, project: &str, git: &Path) -> Result<bool, String> {
        let asked = Instant::now();
        let store = self.tool.stores.of(project);
        let mut fetched = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
            held = store.fetched.lock() => held,
        };
        if store.doubtful.load(Ordering::Relaxed) || fetched.is_none_or(|began| began < asked) {
            let began = Instant::now();
            if self.renew(project, &store).await? {
                *fetched = Some(began);
            }
        }
        let (from, to) = (store.dir.clone(), git.to_owned());
        let packs = tokio::task::spawn_blocking(move || give(&from, &to, |a, b| std::fs::hard_link(a, b)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot take over what {} has: {e}", store.dir.display()))?;
        if packs > MANY_PACKS {
            self.fold_packs(&store.dir, LARGE_PACK).await;
        }
        Ok(fetched.is_some_and(|began| began >= asked))
    }

    /// Brings the store up to date, and makes it where there is none or what is there is broken.
    /// Returns whether it is up to date: if not, what it has is good all the same.
    async fn renew(&self, project: &str, store: &Store) -> Result<bool, String> {
        let dir = &store.dir;
        if tokio::fs::symlink_metadata(dir).await.is_ok() {
            let left = dir.clone();
            let _ = tokio::task::spawn_blocking(move || clear_leftovers(&left)).await;
            if !store.doubtful.load(Ordering::Relaxed) || self.is_whole(dir).await? {
                store.doubtful.store(false, Ordering::Relaxed);
                let fetched = self.fetch_into(store).await;
                // Git fetches anew what a broken pack had, and only complains of the pack.
                if fetched.as_ref().is_ok_and(String::is_empty) {
                    return Ok(true);
                }
                if self.is_whole(dir).await? {
                    if let Err(why) = &fetched {
                        tracing::warn!(project, %why, "the worker's store of a project is not up to date");
                    }
                    return Ok(fetched.is_ok());
                }
            }
            tracing::warn!(project, "the worker's store of a project is broken and is made anew");
        }
        store.doubtful.store(true, Ordering::Relaxed);
        self.init(project, dir).await?;
        self.fetch_into(store).await?;
        store.doubtful.store(false, Ordering::Relaxed);
        Ok(true)
    }

    /// Fetches into the store. Returns what git had to say.
    async fn fetch_into(&self, store: &Store) -> Result<String, String> {
        #[cfg(test)]
        store.fetches.fetch_add(1, Ordering::Relaxed);
        // However little comes, it stays a pack: single objects are not linked.
        let fetch = [&["-c", "fetch.unpackLimit=1"], FETCH.as_slice(), &["--no-auto-maintenance", "origin"]].concat();
        let out = self.in_bare(&store.dir, &fetch).await?;
        let said = out.stderr.trim().to_owned();
        out.into_result("fetch")?;
        self.in_bare(&store.dir, &["pack-refs", "--all"]).await?.into_result("pack-refs")?;
        Ok(said)
    }

    /// Folds the store's packs into fewer, but those of `large` bytes and more.
    async fn fold_packs(&self, dir: &Path, large: u64) {
        let mut cmd = self.low_command(dir);
        cmd.arg(format!("--git-dir={}", arg(dir)));
        cmd.args(["-c", "pack.threads=1", "repack", "--geometric=2", "-d", "--quiet"]);
        // Git goes by the number of objects, and a pack with one enormous file has few.
        for entry in std::fs::read_dir(dir.join(PACKS)).into_iter().flatten().filter_map(Result::ok) {
            let is_pack = entry.path().extension().is_some_and(|kind| kind == "pack");
            if is_pack && entry.metadata().is_ok_and(|meta| meta.len() >= large) {
                cmd.arg(format!("--keep-pack={}", entry.file_name().to_string_lossy()));
            }
        }
        if let Err(why) = self.exec(cmd, MAX_OUTPUT).await.and_then(|out| out.into_result("repack")) {
            tracing::warn!(dir = %dir.display(), %why, "the packs of a store could not be folded");
        }
    }
}

impl RepoTool {
    /// Takes away the stores nobody needs now ([`UNUSED`], [`OLD`]). One in use stays.
    pub(super) async fn sweep_stores(&self) {
        let stores = &self.stores;
        let short = crate::caps::load(0, andaime_proto::EgressTotals::default(), &stores.dir).short_of_disk();
        let unused = if short { UNUSED_SHORT } else { UNUSED };
        let Ok(mut entries) = tokio::fs::read_dir(&stores.dir).await else { return };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let project = name.to_str().and_then(|name| name.strip_suffix(".git")).filter(|p| valid_project(p));
            let Some(project) = project else { continue };
            let store = stores.of(project);
            let Ok(mut fetched) = store.fetched.try_lock() else { continue };
            if !outlived(&store.dir, unused) {
                continue;
            }
            *fetched = None;
            store.doubtful.store(true, Ordering::Relaxed);
            match remove_entry(&store.dir).await {
                Ok(()) => tracing::info!(project, "the worker's store of a project was removed: unused, or old"),
                Err(error) => tracing::warn!(project, %error, "the worker's store of a project could not be removed"),
            }
        }
    }
}

/// Whether the store `dir` was not used for the time `unused`, or is [`OLD`]. Git writes its
/// `FETCH_HEAD` at each fetch, and its `HEAD` only when it is made.
fn outlived(dir: &Path, unused: Duration) -> bool {
    let age = |name: &str| {
        let changed = std::fs::metadata(dir.join(name)).and_then(|meta| meta.modified()).ok()?;
        Some(changed.elapsed().unwrap_or_default())
    };
    let made = age("HEAD");
    age("FETCH_HEAD").or(made).is_none_or(|age| age >= unused) || made.is_none_or(|age| age >= OLD)
}

/// Removes what a git that was killed left in the store `dir`, which no other call uses now: locks,
/// and packs it did not finish, which can be as large as the repository.
fn clear_leftovers(dir: &Path) {
    let mut folders = Vec::new();
    collect_dirs_sync(dir, &mut folders);
    for entry in folders.iter().filter_map(|folder| std::fs::read_dir(folder).ok()).flatten().filter_map(Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let left = name.starts_with("tmp_")
            || name.starts_with(".tmp-")
            || Path::new(&*name).extension().is_some_and(|kind| kind == "lock" || kind == "keep");
        // One that cannot be removed is in nobody's way, or git says its name.
        if left && std::fs::remove_file(entry.path()).is_ok() {
            tracing::info!(file = %entry.path().display(), "what a stopped git left in a store is gone");
        }
    }
}

/// Gives the empty git directory `to` the packs and the branches of the store `from`, the packs
/// with `link` or, where that fails (another file system, too many links), as copies. Returns how
/// many packs there are.
fn give(from: &Path, to: &Path, link: impl Fn(&Path, &Path) -> std::io::Result<()>) -> std::io::Result<usize> {
    let (packs, into) = (from.join(PACKS), to.join(PACKS));
    std::fs::create_dir_all(&into)?;
    let mut count = 0;
    for entry in std::fs::read_dir(&packs)? {
        let entry = entry?;
        let (path, name) = (entry.path(), entry.file_name());
        let kind = path.extension().and_then(|kind| kind.to_str()).unwrap_or_default();
        // Git writes a pack's index last: without one it is not whole.
        if !matches!(kind, "pack" | "idx" | "rev") || !path.with_extension("idx").is_file() {
            continue;
        }
        count += usize::from(kind == "pack");
        let new = into.join(name);
        if let Err(why) = link(&path, &new) {
            tracing::debug!(pack = %path.display(), %why, "a pack cannot be linked and is copied");
            std::fs::copy(&path, &new)?;
        }
    }
    // The branches last, all of them in this one file: they need the packs. Git writes it anew to
    // change it, so it is not shared.
    match std::fs::copy(from.join("packed-refs"), to.join("packed-refs")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(count),
    }
}

#[cfg(test)]
#[path = "repo_store_tests.rs"]
mod tests;
