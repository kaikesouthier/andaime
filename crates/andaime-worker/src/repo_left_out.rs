//! What stays out of commits: crash dumps, files too large for a repository, and what a build or a
//! test run leaves behind.
//!
//! Once pushed, a file is in every later copy of the repository, also after it was deleted, and
//! the controller has to pack and send it each time. A dump (`core.17422`) is the whole memory of
//! a program that crashed, which nobody meant to commit; it is told by its first bytes, whatever
//! its size. Any other file over [`MAX_FILE_BYTES`] that is new or changed stays out too, from the
//! first commit of a branch on, and is named in every answer while it is there: what is tested and
//! merged does not have it, so its agent has to know. The files stay where they are.
//!
//! One review in ten sent a piece of work back for compiled Python, a build's folder, a program or
//! an editor's copy in it. So [`LITTER`] and the folders that call themselves a cache stay out
//! without a word, and a program that a build made is named like a file that is too large. A project
//! that wants one of these all the same says so in its `.gitignore` (`!name`).
//!
//! [`OWN`] is the machine's: what it lays into a checkout for the agent alone. It is in no commit, whatever a
//! project says, and leaves the branch where one has it. Seen live: once it was on main, every other piece of work
//! met a conflict in notes that were nobody's.

use super::git::{Checkout, Git, MAX_READ};
use super::merge::names;
use andaime_tools::PathGuard;
use std::path::Path;

/// The largest file a commit takes.
pub(super) const MAX_FILE_BYTES: u64 = 20 << 20;

/// A program this large that is new was built and not written. Small ones are samples for a test.
const BUILT_BYTES: u64 = 1 << 20;

/// What nobody means to commit, as lines of [`EXCLUDE`]; [`is_litter`] says the same of a path.
const LITTER: [&str; 8] =
    ["/.andaime/", "__pycache__/", ".pytest_cache/", "node_modules/", "*.py[co]", "*.orig", "*.rej", ".DS_Store"];

/// The folder at the top of a checkout with what the controller lays there for its agent.
pub(super) const OWN: &str = ".andaime";

/// For `git diff`: everything but [`OWN`].
pub(super) const NOT_OWN: &str = ":(top,exclude).andaime";

/// The file by which a folder says that everything in it can be made again (bford.info/cachedir).
const CACHE_TAG: &str = "/CACHEDIR.TAG";

/// The first bytes of an ELF file, up to and with its type.
const ELF_HEAD: usize = 18;
/// The type of an ELF file that is a crash dump.
const ET_CORE: u16 = 4;
/// Where a repository lists what it ignores for itself, in no commit.
const EXCLUDE: &str = "info/exclude";

/// Whether a file that starts with `head` is a crash dump.
fn is_dump(head: &[u8]) -> bool {
    let [0x7f, b'E', b'L', b'F', _, order, .., a, b] = head else { return false };
    if head.len() != ELF_HEAD {
        return false;
    }
    let kind = if *order == 2 { u16::from_be_bytes([*a, *b]) } else { u16::from_le_bytes([*a, *b]) };
    kind == ET_CORE
}

/// Whether a file that starts with `head` is a program or a library of one.
fn is_program(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF") || head.starts_with(b"MZ")
}

/// Whether `path` is in [`OWN`].
pub(super) fn is_own(path: &str) -> bool {
    path.strip_prefix(OWN).is_some_and(|rest| rest.starts_with('/'))
}

/// Whether [`LITTER`] names `path`.
fn is_litter(path: &str) -> bool {
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    is_own(path)
        || folders.split('/').any(|folder| matches!(folder, "__pycache__" | ".pytest_cache" | "node_modules"))
        || [".pyc", ".pyo", ".orig", ".rej"].iter().any(|end| name.ends_with(end))
        || name == ".DS_Store"
}

/// The folders among those of `paths` that say they are a cache.
fn caches_among<'a>(paths: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut found: Vec<String> = paths.filter_map(|path| path.strip_suffix(CACHE_TAG)).map(str::to_owned).collect();
    found.sort();
    found.dedup();
    found
}

/// Whether `path` is in one of `folders`.
fn is_below(folders: &[String], path: &str) -> bool {
    folders.iter().any(|folder| path.strip_prefix(folder.as_str()).is_some_and(|rest| rest.starts_with('/')))
}

/// The line of [`EXCLUDE`] that names `path` in the checkout and nothing else; `None` when a line
/// cannot say it.
fn exclude_line(path: &str) -> Option<String> {
    if path.is_empty() || path.contains(['\n', '\r']) || path.ends_with(char::is_whitespace) {
        return None;
    }
    let mut line = String::with_capacity(path.len() + 1);
    line.push('/');
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            line.push('\\');
        }
        line.push(c);
    }
    Some(line)
}

/// The files among `paths` in the work tree `work` whose first bytes are what `kind` looks for.
fn files_that(kind: fn(&[u8]) -> bool, guard: &PathGuard, work: &Path, paths: Vec<String>) -> Vec<String> {
    // No link in the checkout is followed, and nothing outside it is read.
    let guard = guard.confined(work, None);
    let Some(root) = guard.allowed_root().map(Path::to_path_buf) else { return Vec::new() };
    let found = |path: &String| {
        // A file that cannot be read is left to git, which says so.
        andaime_tools::read_start(&guard, &root.join(path), ELF_HEAD)
            .is_ok_and(|read| read.is_some_and(|(head, _)| kind(&head)))
    };
    paths.into_iter().filter(found).collect()
}

/// The files among `paths` in the work tree `work` of more than `most` bytes, with their sizes.
/// Of a link git keeps where it leads, so it is never large.
fn larger_than(most: u64, work: &Path, paths: Vec<String>) -> Vec<(String, u64)> {
    let large = |path: String| {
        let meta = std::fs::symlink_metadata(work.join(&path)).ok()?;
        (meta.is_file() && meta.len() > most).then_some((path, meta.len()))
    };
    paths.into_iter().filter_map(large).collect()
}

/// What the next commit leaves out.
pub(super) struct LeftOut {
    /// The crash dumps that were not left out before.
    pub(super) dumps: Vec<String>,
    /// All files that are too large, with their sizes, the largest first.
    pub(super) large: Vec<(String, u64)>,
    /// The programs that a build made, with their sizes.
    pub(super) built: Vec<(String, u64)>,
    /// What being ignored does not keep out: git has an earlier version, or the project's own
    /// `.gitignore` says that it wants the file.
    by_name: Vec<String>,
}

impl LeftOut {
    /// The `git add` of everything else.
    pub(super) fn add(&self) -> Vec<String> {
        let mut args = vec!["add".to_owned(), "--all".to_owned()];
        if !self.by_name.is_empty() {
            args.extend(["--".to_owned(), ":/".to_owned()]);
            args.extend(self.by_name.iter().map(|path| format!(":(exclude,top,literal){path}")));
        }
        args
    }
}

impl Git<'_> {
    /// Takes what is in [`OWN`] out of what is staged, also out of a conflict. The files stay where they are.
    async fn drop_own(&self, co: &Checkout) -> Result<(), String> {
        let own = format!(":(top,literal){OWN}");
        let args = ["rm", "-r", "--cached", "--force", "--quiet", "--ignore-unmatch", "--", &own];
        self.ok(co, &args).await.map(drop)
    }

    /// Keeps crash dumps and files that are too large out of the commit to come. New ones are
    /// ignored in this checkout while they are what they are: a small sample in the place of a
    /// large file goes in. A dump that the branch brought in an earlier commit is taken out of it,
    /// but one that is on main stays: the project wants it. A large file that git has already is
    /// no matter while nobody changes it.
    pub(super) async fn leave_out(&self, co: &Checkout) -> Result<LeftOut, String> {
        self.drop_own(co).await?;
        // All of the names or an error: one that is missing here would go in.
        let keep = usize::try_from(MAX_READ).unwrap_or(usize::MAX);
        // What the project ignores, but not what this checkout does.
        let untracked = ["ls-files", "-z", "--others", "--exclude-per-directory=.gitignore"];
        let mut untracked = names(&self.run_keeping(co, &untracked, "", keep).await?.into_result("ls-files")?);
        let changed = ["ls-files", "-z", "--modified"];
        let changed = names(&self.run_keeping(co, &changed, "", keep).await?.into_result("ls-files")?);
        // Without a main yet, nothing of the branch was committed by mistake either.
        let brought = ["diff", "--name-only", "-z", "--no-renames", "--diff-filter=A", "origin/main"];
        let brought = self.run_keeping(co, &brought, "", keep).await?;
        let brought = if brought.ok { names(&brought.stdout) } else { Vec::new() };

        let caches = caches_among(untracked.iter().chain(&brought));
        untracked.retain(|path| !is_litter(path) && !is_below(&caches, path));
        let (guard, work, new) = (self.ctx.guard.clone(), co.work.clone(), untracked.clone());
        let maybe = untracked.into_iter().chain(brought.iter().cloned()).collect();
        let (mut dumps, mut large, mut changed, mut built) = tokio::task::spawn_blocking(move || {
            let (large, sizable): (Vec<_>, Vec<_>) =
                larger_than(BUILT_BYTES, &work, new).into_iter().partition(|(_, bytes)| *bytes > MAX_FILE_BYTES);
            let programs =
                files_that(is_program, &guard, &work, sizable.iter().map(|(path, _)| path.clone()).collect());
            let built: Vec<_> = sizable.into_iter().filter(|(path, _)| programs.contains(path)).collect();
            (files_that(is_dump, &guard, &work, maybe), large, larger_than(MAX_FILE_BYTES, &work, changed), built)
        })
        .await
        .map_err(|e| format!("cannot look for crash dumps and large files: {e}"))?;
        dumps.retain(|path| exclude_line(path).is_some());
        large.retain(|(path, _)| !dumps.contains(path));
        changed.retain(|(path, _)| !dumps.contains(path));
        built.retain(|(path, _)| !dumps.contains(path) && exclude_line(path).is_some());
        if !changed.is_empty() {
            // A merge in progress needs them all.
            let merging = self.conflicts(co).await?;
            changed.retain(|(path, _)| !merging.contains(path));
        }

        let ignored = dumps.iter().chain(large.iter().chain(&built).map(|(path, _)| path));
        let folders = caches.iter().filter_map(|folder| Some(format!("{}/", exclude_line(folder)?)));
        let ignored =
            LITTER.iter().map(|&line| line.to_owned()).chain(folders).chain(ignored.filter_map(|p| exclude_line(p)));
        let ignored: Vec<String> = ignored.collect();
        let before = ignore_only(&co.git, &ignored)
            .map_err(|e| format!("cannot write {}: {e}", co.git.join(EXCLUDE).display()))?;
        for path in dumps.iter().filter(|path| brought.contains(path)) {
            let literal = format!(":(top,literal){path}");
            self.ok(co, &["rm", "--cached", "--quiet", "--ignore-unmatch", "--", &literal]).await?;
        }
        self.take_out(co, &brought, &caches, keep).await?;
        let mut by_name = Vec::new();
        if !dumps.is_empty() || !large.is_empty() || !built.is_empty() {
            let still = ["ls-files", "-z", "--others", "--exclude-standard"];
            by_name = names(&self.run_keeping(co, &still, "", keep).await?.into_result("ls-files")?);
            // The project wants this program.
            built.retain(|(path, _)| !by_name.contains(path));
            by_name.retain(|path| dumps.contains(path) || large.iter().any(|(large, _)| large == path));
        }
        by_name.extend(changed.iter().map(|(path, _)| path.clone()));
        dumps.retain(|path| brought.contains(path) || !exclude_line(path).is_some_and(|line| before.contains(&line)));
        large.extend(changed);
        large.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        if !dumps.is_empty() {
            tracing::warn!(dir = %co.work.display(), dumps = %dumps.join(", "), "crash dumps were left out of a commit");
        }
        if let Some((largest, bytes)) = large.first() {
            tracing::warn!(dir = %co.work.display(), files = large.len(), largest, bytes, "large files were left out of a commit");
        }
        if !built.is_empty() {
            tracing::info!(dir = %co.work.display(), files = built.len(), "built programs were left out of a commit");
        }
        Ok(LeftOut { dumps, large, built, by_name })
    }

    /// Removes untracked ELF crash dumps from `co`, so a finished checkout holding one is not
    /// kept for ever as "uncommitted work". Links are never followed and nothing else is removed.
    pub(super) async fn remove_crash_dumps(&self, co: &Checkout) -> Result<(), String> {
        let keep = usize::try_from(MAX_READ).unwrap_or(usize::MAX);
        let untracked = ["ls-files", "-z", "--others", "--exclude-standard"];
        let untracked = names(&self.run_keeping(co, &untracked, "", keep).await?.into_result("ls-files")?);
        if untracked.is_empty() {
            return Ok(());
        }
        let (guard, work) = (self.ctx.guard.clone(), co.work.clone());
        let dumps = tokio::task::spawn_blocking(move || files_that(is_dump, &guard, &work, untracked))
            .await
            .map_err(|e| format!("cannot look for crash dumps: {e}"))?;
        for dump in dumps {
            // `ls-files` gives a relative path with plain parts; a link is left alone.
            let relative = Path::new(&dump);
            let plain = !dump.starts_with('/')
                && relative.components().all(|part| matches!(part, std::path::Component::Normal(_)));
            if !plain {
                continue;
            }
            let path = co.work.join(relative);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => match std::fs::remove_file(&path) {
                    Ok(()) => {
                        tracing::info!(dir = %co.work.display(), dump, "removed a crash dump from a finished checkout");
                    }
                    Err(e) => {
                        tracing::debug!(path = %path.display(), error = %e, "a crash dump could not be removed");
                    }
                },
                _ => {}
            }
        }
        Ok(())
    }

    /// Takes out of the branch what an earlier commit of it `brought` and is ignored now: litter and the
    /// folders `caches`.
    async fn take_out(&self, co: &Checkout, brought: &[String], caches: &[String], keep: usize) -> Result<(), String> {
        let whole: Vec<&String> =
            caches.iter().filter(|folder| brought.contains(&format!("{folder}{CACHE_TAG}"))).collect();
        let mut out: Vec<String> = Vec::new();
        if brought.iter().any(|path| is_litter(path)) || !whole.is_empty() {
            let ignored = ["ls-files", "-z", "--cached", "--ignored", "--exclude-standard"];
            let ignored = names(&self.run_keeping(co, &ignored, "", keep).await?.into_result("ls-files")?);
            let ignored: std::collections::HashSet<&String> = ignored.iter().collect();
            out.extend(brought.iter().filter(|path| is_litter(path) && ignored.contains(path)).cloned());
            out.extend(whole.into_iter().filter(|f| ignored.contains(&format!("{f}{CACHE_TAG}"))).cloned());
        }
        for some in out.chunks(100) {
            let literal: Vec<String> = some.iter().map(|path| format!(":(top,literal){path}")).collect();
            let mut args = vec!["rm", "-r", "--cached", "--quiet", "--ignore-unmatch", "--"];
            args.extend(literal.iter().map(String::as_str));
            self.ok(co, &args).await?;
        }
        Ok(())
    }
}

/// Has the checkout with the git directory `git` ignore what `lines` name, and nothing else on its
/// own account. Returns the lines from before.
fn ignore_only(git: &Path, lines: &[String]) -> std::io::Result<Vec<String>> {
    let file = git.join(EXCLUDE);
    let before: Vec<String> = match std::fs::read_to_string(&file) {
        Ok(text) => text.lines().map(str::to_owned).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if before != lines {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::write(&file, lines.iter().map(|line| format!("{line}\n")).collect::<String>())?;
    }
    Ok(before)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The first bytes of an ELF file of this type, and some more.
    pub(in super::super) fn elf(kind: u16, order: u8) -> Vec<u8> {
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, order, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        bytes.extend(if order == 2 { kind.to_be_bytes() } else { kind.to_le_bytes() });
        bytes.extend([0; 64]);
        bytes
    }

    #[test]
    fn a_dump_is_told_by_its_first_bytes() {
        for order in [1, 2] {
            assert!(is_dump(&elf(ET_CORE, order)[..ELF_HEAD]));
            // A program and a library are none.
            assert!(!is_dump(&elf(2, order)[..ELF_HEAD]) && !is_dump(&elf(3, order)[..ELF_HEAD]));
        }
        for other in [&b""[..], b"\x7fELF", b"core: the heart of the matter", &elf(ET_CORE, 1)[..17]] {
            assert!(!is_dump(other), "{other:?}");
        }
    }

    #[test]
    fn litter_is_told_by_its_name_and_a_cache_by_its_tag() {
        for path in [
            "__pycache__/a.cpython-313.pyc",
            "src/x/__pycache__/n",
            "a.pyc",
            "core/server.py.orig",
            ".DS_Store",
            "node_modules/a/b.js",
        ] {
            assert!(is_litter(path), "{path}");
        }
        for path in ["src/a.py", "original", "docs/orig/a.md", "x/__pycache__", "pycache/a", "a.DS_Store"] {
            assert!(!is_litter(path), "{path}");
        }
        let paths = ["target/CACHEDIR.TAG", "target/debug/a", "CACHEDIR.TAG", "targets/a"].map(str::to_owned);
        let caches = caches_among(paths.iter());
        assert_eq!(caches, ["target"], "the project itself is never one");
        assert_eq!(paths.map(|path| is_below(&caches, &path)), [true, true, false, false]);
    }

    #[test]
    fn an_ignored_path_names_one_file() {
        assert_eq!(exclude_line("panel/core.63").as_deref(), Some("/panel/core.63"));
        assert_eq!(exclude_line("a[1]*.x").as_deref(), Some("/a\\[1\\]\\*.x"));
        assert_eq!((exclude_line(""), exclude_line("a\nb"), exclude_line("a ")), (None, None, None));
    }
}
