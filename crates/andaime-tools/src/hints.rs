//! What a failed command does not say itself: that the packages a lock file declares were never
//! installed in this checkout, that git cannot write in a sandbox, or that it ended itself. Agents
//! took these for a broken worker and asked their owner to repair it, or tried again.

use std::fs::DirEntry;
use std::path::{Path, PathBuf};

/// Lock files, the folder their packages go to, and the command that installs them.
const LOCKS: [(&str, &str, &str); 7] = [
    ("package-lock.json", "node_modules", "npm ci"),
    ("npm-shrinkwrap.json", "node_modules", "npm ci"),
    ("pnpm-lock.yaml", "node_modules", "pnpm install --frozen-lockfile"),
    ("yarn.lock", "node_modules", "yarn install"),
    ("bun.lock", "node_modules", "bun install"),
    ("bun.lockb", "node_modules", "bun install"),
    ("composer.lock", "vendor", "composer install"),
];
/// How many levels below the working directory lock files are looked for.
const LEVELS: usize = 2;
/// The most folders looked through.
const FOLDERS: usize = 300;
/// The lines at the end of an output that may say what was not found.
const LAST_LINES: usize = 20;

/// Whether git says in `line` that it could not write one of its own files.
fn writes_to_git(line: &str) -> bool {
    line.ends_with(": Read-only file system")
        && line.contains(".git/")
        && ["fatal: ", "error: "].iter().any(|says| line.contains(says))
}

/// What to know about a command that printed `output` and ended with `exit_code` in `cwd`.
pub(crate) async fn after(output: &str, exit_code: Option<i32>, cwd: &Path) -> Option<String> {
    if output.lines().any(writes_to_git) {
        return Some(
            "Git's data is read-only here, so nothing can be fetched, merged, staged or committed by hand. You need \
             none of it: when you call `finish`, the machine brings in what is new on main, and commits and pushes \
             your files. `git show <branch>:<file> > <file>` takes a file from another branch, and `git diff \
             origin/main...<branch> | git apply --reject` all that a branch did."
                .to_owned(),
        );
    }
    let missing = |line: &str| line.ends_with(": not found") || line.ends_with(": command not found");
    if exit_code != Some(127) && !output.lines().rev().take(LAST_LINES).any(|line| missing(line.trim_end())) {
        return None;
    }
    let cwd = cwd.to_path_buf();
    let bare = tokio::task::spawn_blocking(move || not_installed(&cwd)).await.unwrap_or_default();
    (!bare.is_empty()).then(|| {
        let each: Vec<String> =
            bare.iter().map(|b| format!("`{}` ({} is there, {} is not)", b.run(), b.lock, b.into)).collect();
        format!("The packages of this checkout are not installed yet. Run first: {}.", each.join(", then "))
    })
}

/// What to know about a `command` that was killed: `pkill -f` finds the text it is given in the
/// command line of the shell that runs it too.
pub(crate) fn of_its_own_doing(command: &str, exit_code: Option<i32>, signal: Option<i32>) -> Option<String> {
    let killed = matches!(exit_code, Some(137 | 143)) || matches!(signal, Some(9 | 15));
    let mut words = command.split(|c: char| c.is_whitespace() || ";|&()".contains(c));
    let by_command_line = |flag: &str| flag == "--full" || (!flag.starts_with("--") && flag.contains('f'));
    let own = killed
        && words.any(|word| word == "pkill")
        && words.take_while(|word| word.starts_with('-')).any(by_command_line);
    own.then(|| {
        "The command ended itself: `pkill -f` ends every process whose command line holds that text, and this \
         command's own does. Nothing after it ran. Leave it out: what a call leaves running is stopped when the call \
         ends, so nothing of your earlier calls is left to kill."
            .to_owned()
    })
}

/// A folder with a lock file and without its packages.
#[derive(Debug, PartialEq, Eq)]
struct Bare {
    /// Below the working directory; empty for itself.
    folder: PathBuf,
    lock: &'static str,
    into: &'static str,
    install: &'static str,
}

impl Bare {
    fn run(&self) -> String {
        if self.folder.as_os_str().is_empty() {
            return self.install.to_owned();
        }
        format!("cd {} && {}", self.folder.display(), self.install)
    }
}

fn not_installed(cwd: &Path) -> Vec<Bare> {
    let mut bare = Vec::new();
    let mut level = vec![PathBuf::new()];
    let mut looked = 0;
    for _ in 0..=LEVELS {
        let mut below = Vec::new();
        for folder in level {
            looked += 1;
            if looked > FOLDERS {
                return bare;
            }
            let at = cwd.join(&folder);
            let lock = LOCKS.iter().find(|(lock, ..)| at.join(lock).is_file());
            if let Some(&(lock, into, install)) = lock.filter(|(_, into, _)| !at.join(into).exists()) {
                bare.push(Bare { folder: folder.clone(), lock, into, install });
            }
            let entries = std::fs::read_dir(&at).into_iter().flatten().flatten();
            below.extend(entries.filter(of_the_project).map(|e| folder.join(e.file_name())));
        }
        below.sort();
        level = below;
    }
    bare
}

/// Whether an entry is a folder of the project's own, not one of packages or of a tool.
fn of_the_project(entry: &DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    entry.file_type().is_ok_and(|t| t.is_dir()) && !name.starts_with('.') && name != "node_modules" && name != "vendor"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }

    #[tokio::test]
    async fn a_command_that_was_not_found_names_the_packages_to_install() {
        let dir = tempfile::tempdir().unwrap();
        let said = "> next dev\nsh: 1: next: not found\n";
        assert_eq!(after(said, Some(127), dir.path()).await, None, "nothing here declares packages");
        write(dir.path(), "panel/package-lock.json");
        write(dir.path(), "panel/node_modules/x/yarn.lock");
        write(dir.path(), ".cache/package-lock.json");
        assert_eq!(after(said, Some(127), dir.path()).await, None, "they are installed");
        write(dir.path(), "apps/shop/pnpm-lock.yaml");
        let hint = after(said, Some(127), dir.path()).await.unwrap();
        assert!(hint.contains("`cd ") && hint.contains(" && pnpm install --frozen-lockfile`"), "{hint}");
        assert!(!hint.contains("npm ci"), "{hint}");
        write(dir.path(), "package-lock.json");
        let hint = after(said, Some(0), dir.path()).await.expect("the exit code of `… | tail` is that of tail");
        assert!(hint.contains("`npm ci` (package-lock.json is there, node_modules is not), then `cd "), "{hint}");
        assert_eq!(after("all good\n", Some(1), dir.path()).await, None);
    }

    /// Of 26 such commands in a day, 25 ended the shell they ran in, and one agent was paused for it.
    #[test]
    fn a_command_that_ended_itself_is_told_so() {
        let told = |command: &str, code| of_its_own_doing(command, Some(code), None).is_some();
        assert!(told("cd panel && pkill -f 'next start' 2>/dev/null; sleep 1; npx next start", 143));
        assert!(told("pkill -9 -f 'next|serve-panel'", 137) && told("(pkill --full next)", 143));
        assert!(of_its_own_doing("pkill -f next", None, Some(15)).is_some());
        assert!(!told("pkill -f 'next start'", 1), "nothing matched, and it went on");
        assert!(!told("pkill node; ./build.sh", 137) && !told("./build.sh -f x", 137), "killed by something else");
    }

    #[tokio::test]
    async fn a_git_write_is_told_who_commits() {
        let said = "fatal: Unable to create '/run/andaime-git/x.git/index.lock': Read-only file system\n";
        let hint = after(said, Some(128), Path::new(".")).await.unwrap();
        assert!(hint.contains("when you call `finish`"), "{hint}");
        let fetched = "error: cannot open '/run/andaime-git/x.git/FETCH_HEAD': Read-only file system\nMERGE_FAILED\n";
        assert!(after(fetched, Some(0), Path::new(".")).await.is_some(), "nor can it fetch or merge");
        let other = "cp: cannot create regular file '/usr/lib/x.git/y': Read-only file system\n";
        assert_eq!(after(other, Some(1), Path::new(".")).await, None);
    }
}
