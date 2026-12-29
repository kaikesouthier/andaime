//! New git directories come from the worker's store of the project: shared packs, one fetch for
//! all who wait, and never a checkout that fails for the store's sake.

use super::super::git_dir_tests::{World, checkout, git, world};
use super::*;
use crate::repo::remove::remove_entry_sync;
use crate::repo::shape::plain;
use andaime_tools::ToolCtx;
use serde_json::json;

/// How many names the file `path` has.
fn links(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::nlink(&std::fs::metadata(path).unwrap())
    }
    #[cfg(not(unix))]
    {
        let out = std::process::Command::new("fsutil").args(["hardlink", "list"]).arg(path).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter(|line| !line.trim().is_empty()).count() as u64
    }
}

/// The files with objects in the git directory `git`, but for lists of them.
fn objects(git: &Path) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    collect_dirs_sync(&git.join("objects"), &mut folders);
    let files = folders.iter().flat_map(|folder| std::fs::read_dir(folder).unwrap()).map(|entry| entry.unwrap().path());
    files.filter(|path| path.is_file() && !path.starts_with(git.join("objects/info"))).collect()
}

/// The size of the objects in `git` that it shares with no other.
fn own_bytes(git: &Path) -> u64 {
    objects(git).iter().filter(|path| links(path) == 1).map(|path| std::fs::metadata(path).unwrap().len()).sum()
}

fn packs(git: &Path) -> Vec<PathBuf> {
    let mut packs = objects(git);
    packs.retain(|path| path.extension().is_some_and(|kind| kind == "pack"));
    packs.sort();
    packs
}

/// Git's answer in the bare repository or git directory `dir`.
fn ask(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg(format!("--git-dir={}", arg(dir)))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Bytes that do not get smaller, others for each `seed`.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    };
    (0..len.div_ceil(8)).flat_map(next).take(len).collect()
}

impl World {
    fn all(&self) -> ToolCtx {
        self.ctx(&self.ws)
    }

    fn store(&self) -> PathBuf {
        self.data.join(STORES).join("demo.git")
    }

    fn git_dir(&self, dir: &str) -> PathBuf {
        self.tool.git_dir_for(&self.ws.join(dir))
    }

    fn fetches(&self) -> usize {
        self.tool.stores.of("demo").fetches.load(Ordering::Relaxed)
    }

    /// Commits the file `name` on top of main and pushes it as `branch`.
    fn push(&self, branch: &str, name: &str, content: &[u8]) {
        let src = self.ws.with_file_name("src");
        std::fs::write(src.join(name), content).unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "--quiet", "-m", name]);
        git(&src, &["push", "--quiet", "--force", &arg(&self.remote()), &format!("HEAD:refs/heads/{branch}")]);
    }

    fn remote(&self) -> PathBuf {
        self.ws.with_file_name("remote").join("demo.git")
    }

    /// The same worker after a restart.
    fn restarted(mut self) -> Self {
        let remote = self.tool.remote_base.take();
        self.tool = super::super::RepoTool::new(&self.data, &self.ws, "unused").unwrap();
        self.tool.remote_base = remote;
        self
    }

    /// The checkout `dir` is of main as the remote has it, and whole.
    async fn is_good(&self, dir: &str) {
        let made = self.call(&self.all(), checkout(dir, "task/T-1")).await;
        assert_eq!(made["head"], ask(&self.remote(), &["rev-parse", "main"]), "{made}");
        assert_eq!(made["clean"], true, "{made}");
        ask(&self.git_dir(dir), &["fsck", "--strict"]);
    }
}

#[tokio::test]
async fn checkouts_share_the_stores_packs_and_bring_nothing_of_their_own() {
    let w = world();
    w.push("main", "large.bin", &noise(3 << 20, 1));
    for dir in ["a/T-1", "b/T-1", "gate-test/demo/1"] {
        w.is_good(dir).await;
        let git = w.git_dir(dir);
        assert!(packs(&git).iter().all(|pack| links(pack) >= 2) && !packs(&git).is_empty(), "{dir}");
        assert_eq!(own_bytes(&git), 0, "{dir} brought objects of its own");
        assert!(!git.join("FETCH_HEAD").exists(), "{dir} asked the controller again for what the store just got");
        // Nothing in it points at the store.
        assert!(!git.join("objects/info/alternates").exists() && !git.join("commondir").exists());
    }
    let pack = packs(&w.store()).remove(0);
    assert_eq!(links(&pack), 4, "the store's and three checkouts'");
    assert!(std::fs::metadata(&pack).unwrap().permissions().readonly());
    // No sandbox mounts it: those get folders in `git-dirs`.
    assert!(!plain(&w.tool.stores.dir).starts_with(plain(&w.tool.git_dirs)));

    // What comes later is shared too.
    w.push("main", "small.txt", b"small\n");
    w.is_good("c/T-1").await;
    assert_eq!((packs(&w.git_dir("c/T-1")).len(), own_bytes(&w.git_dir("c/T-1"))), (2, 0));

    // One goes, and the store too: the others are whole.
    let gone = w.call(&w.all(), json!({"action": "clean_gate", "dir": "gate-test/demo/1", "min_age_secs": 0})).await;
    assert_eq!((&gone["cleaned"], w.git_dir("gate-test/demo/1").exists()), (&json!(true), false));
    assert_eq!(links(&pack), 4, "the store's, and a, b and c");
    remove_entry_sync(&w.store()).unwrap();
    for dir in ["a/T-1", "b/T-1", "c/T-1"] {
        ask(&w.git_dir(dir), &["fsck", "--strict"]);
    }
    w.is_good("d/T-1").await;
}

#[tokio::test]
async fn those_who_wait_for_a_fetch_do_not_fetch_again() {
    let w = world();
    let ctx = w.all();
    let store = w.tool.stores.of("demo");
    let held = store.fetched.lock().await;
    let known = Arc::strong_count(&store);
    let all_wait = async {
        while Arc::strong_count(&store) < known + 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(held);
    };
    tokio::join!(
        w.call(&ctx, checkout("a/T-1", "task/T-1")),
        w.call(&ctx, checkout("b/T-2", "task/T-2")),
        w.call(&ctx, checkout("c/T-3", "task/T-3")),
        all_wait
    );
    assert_eq!(w.fetches(), 1);
    // Whoever asks later may want what was pushed since.
    w.push("main", "later.txt", b"later\n");
    w.is_good("d/T-4").await;
    assert_eq!(w.fetches(), 2);
}

#[tokio::test]
async fn a_broken_store_is_made_anew() {
    let w = world();
    w.push("main", "one.bin", &noise(200_000, 1));
    w.is_good("a/T-1").await;
    w.push("main", "two.bin", &noise(200_000, 2));
    w.is_good("b/T-1").await;
    // As a power cut may leave it.
    let pack = packs(&w.store()).remove(0);
    let cut = std::fs::read(&pack).unwrap();
    std::fs::remove_file(&pack).unwrap();
    std::fs::write(&pack, &cut[..cut.len() / 2]).unwrap();
    let w = w.restarted();
    w.is_good("c/T-1").await;
    let store = w.store();
    assert_eq!((packs(&store).len(), own_bytes(&w.git_dir("c/T-1"))), (1, 0), "made anew, in one pack");

    // Half of it gone while the worker runs.
    w.push("main", "three.bin", &noise(200_000, 3));
    w.is_good("d/T-1").await;
    let lost = packs(&store).into_iter().max_by_key(|pack| std::fs::metadata(pack).unwrap().len()).unwrap();
    std::fs::remove_file(lost.with_extension("idx")).unwrap();
    std::fs::remove_file(&lost).unwrap();
    w.push("main", "four.txt", b"four\n");
    w.is_good("e/T-1").await;
    ask(&store, &["fsck", "--strict"]);

    // Only begun, or not what the worker makes: a redirect to another repository.
    for left in ["HEAD", "objects/info/alternates"] {
        let w = world();
        std::fs::create_dir_all(w.store().join("objects/info")).unwrap();
        if left != "HEAD" {
            w.is_good("a/T-1").await;
        }
        std::fs::write(w.store().join(left), "x\n").unwrap();
        let w = w.restarted();
        w.is_good("b/T-1").await;
        ask(&w.store(), &["fsck", "--strict"]);
        assert!(!w.store().join("objects/info/alternates").exists());
        assert_eq!(own_bytes(&w.git_dir("b/T-1")), 0);
    }
}

#[tokio::test]
async fn what_a_stopped_git_left_in_the_store_is_cleared() {
    let w = world();
    w.is_good("a/T-1").await;
    let store = w.store();
    let left = ["packed-refs.lock", "refs/remotes/origin/main.lock", "objects/pack/tmp_pack_x", "objects/pack/a.keep"];
    std::fs::create_dir_all(store.join("refs/remotes/origin")).unwrap();
    for name in left {
        std::fs::write(store.join(name), "").unwrap();
    }
    w.push("main", "new.txt", b"new\n");
    w.is_good("b/T-1").await;
    assert_eq!(own_bytes(&w.git_dir("b/T-1")), 0, "the store was brought up to date");
    assert!(left.iter().all(|name| !store.join(name).exists()));
}

#[tokio::test]
async fn deleted_branches_and_a_rewritten_main_are_followed() {
    let w = world();
    w.push("task/T-9", "nine.txt", b"nine\n");
    w.is_good("a/T-1").await;
    assert!(ask(&w.git_dir("a/T-1"), &["for-each-ref"]).contains("origin/task/T-9"));
    ask(&w.remote(), &["branch", "-D", "task/T-9"]);
    let src = w.ws.with_file_name("src");
    git(&src, &["checkout", "--quiet", "--orphan", "again"]);
    w.push("main", "again.txt", b"another history\n");
    w.is_good("b/T-1").await;
    for git in [w.store(), w.git_dir("b/T-1")] {
        let refs = ask(&git, &["for-each-ref"]);
        assert!(refs.contains("origin/main") && !refs.contains("T-9"), "{refs}");
    }
}

#[tokio::test]
async fn where_no_link_can_be_made_the_packs_are_copied_and_without_a_store_all_is_fetched() {
    let w = world();
    w.push("main", "large.bin", &noise(200_000, 1));
    w.is_good("a/T-1").await;
    let copy = w.data.join("copy.git");
    git(&w.data, &["init", "--quiet", "--bare", &arg(&copy)]);
    let given = give(&w.store(), &copy, |_, _| Err(std::io::ErrorKind::CrossesDevices.into())).unwrap();
    assert_eq!((given, packs(&copy).iter().map(|pack| links(pack)).max()), (1, Some(1)));
    ask(&copy, &["fsck", "--strict"]);
    assert_eq!(ask(&copy, &["for-each-ref"]), ask(&w.store(), &["for-each-ref", "refs/remotes/origin/main"]));

    // A file where the stores' folder should be.
    let w = world();
    std::fs::write(w.data.join(STORES), "").unwrap();
    w.is_good("a/T-1").await;
    assert!(own_bytes(&w.git_dir("a/T-1")) > 0);
}

#[tokio::test]
async fn many_small_packs_are_folded_and_the_large_one_stays() {
    let w = world();
    w.push("main", "large.bin", &noise(1 << 20, 1));
    let ctx = w.all();
    let git = Git::new(&w.tool, &ctx).await.unwrap();
    let store = w.tool.stores.of("demo");
    assert!(git.renew("demo", &store).await.unwrap());
    let large = packs(&store.dir);
    for n in 0..5 {
        w.push("main", &format!("{n}.txt"), &noise(100, n));
        assert!(git.renew("demo", &store).await.unwrap());
    }
    assert_eq!(packs(&store.dir).len(), 6);
    git.fold_packs(&store.dir, 1 << 20).await;
    let now = packs(&store.dir);
    assert!(now.len() < 4 && now.contains(&large[0]), "{now:?}");
    w.is_good("a/T-1").await;
    assert_eq!(own_bytes(&w.git_dir("a/T-1")), 0);
}

#[tokio::test]
async fn a_store_nobody_uses_goes_and_so_does_an_old_one() {
    let w = world();
    let ctx = w.all();
    let ask_tasks = || w.call(&ctx, json!({"action": "task_checkouts"}));
    let make_older = |name: &str, by: Duration| {
        let file = std::fs::OpenOptions::new().append(true).open(w.store().join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - by).unwrap();
    };
    for (name, by) in [("FETCH_HEAD", UNUSED), ("HEAD", OLD)] {
        w.is_good("a/T-1").await;
        w.is_good(&format!("b/{name}")).await;
        ask_tasks().await;
        assert!(w.store().is_dir(), "it was used just now");
        make_older(name, by);
        let store = w.tool.stores.of("demo");
        let held = store.fetched.lock().await;
        ask_tasks().await;
        assert!(w.store().is_dir(), "a call uses it");
        drop(held);
        ask_tasks().await;
        assert!(!w.store().exists(), "{name}");
        // Its checkouts do without it, and the next one makes it anew.
        ask(&w.git_dir("a/T-1"), &["fsck", "--strict"]);
        w.is_good(&format!("c/{name}")).await;
        assert!(w.store().is_dir());
    }
}
