//! What a build is: its version, commit, build number and target.
//!
//! They are compiled in from `ANDAIME_BUILD` (unix seconds of the build) and `ANDAIME_COMMIT` (a
//! release build asks git when it is not set), and they also stand in the binary as one line of
//! text, the mark. The signer reads the mark from a Linux binary on Windows, where it could not run
//! it, and root reads it from the installed binary. So what a manifest says and what the binary
//! says of itself cannot drift apart.

use crate::ReleaseError;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::LazyLock;

/// This build's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The git commit it was built from, or `unknown`.
pub const COMMIT: &str = match option_env!("ANDAIME_COMMIT") {
    Some(commit) if !commit.is_empty() => commit,
    _ => "unknown",
};
const BUILD_TEXT: &str = match option_env!("ANDAIME_BUILD") {
    Some(build) if !build.is_empty() => build,
    _ => "0",
};
/// The build number: unix seconds of the build, 0 when it was built without `ANDAIME_BUILD`.
pub const BUILD: u64 = number(BUILD_TEXT);
/// The target this binary was built for, `unknown` for one that releases are not made for.
pub const TARGET: &str = if cfg!(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu")) {
    "x86_64-unknown-linux-gnu"
} else if cfg!(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu")) {
    "aarch64-unknown-linux-gnu"
} else if cfg!(all(target_arch = "x86_64", target_os = "linux", target_env = "musl")) {
    "x86_64-unknown-linux-musl"
} else if cfg!(all(target_arch = "aarch64", target_os = "linux", target_env = "musl")) {
    "aarch64-unknown-linux-musl"
} else if cfg!(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc")) {
    "x86_64-pc-windows-msvc"
} else {
    "unknown"
};
/// Every target a release may name.
const TARGETS: [&str; 5] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
];

/// How the mark starts. The version of its layout is part of it.
const MARK_START: &str = "andaime-build-mark-1|";
/// The mark's fixed length, padded with spaces, so a reader knows how far to look.
const MARK_LEN: usize = 192;
/// `andaime-build-mark-1|<version>|<commit>|<build>|<target>|`
static MARK: [u8; MARK_LEN] = mark();

/// How much of a file is searched for marks at a time.
const CHUNK: u64 = 1 << 20;

const fn mark() -> [u8; MARK_LEN] {
    assert!(
        MARK_START.len() + VERSION.len() + COMMIT.len() + BUILD_TEXT.len() + TARGET.len() + 4 <= MARK_LEN,
        "ANDAIME_COMMIT or the version is too long for the build mark"
    );
    assert!(commit_is_valid(COMMIT), "ANDAIME_COMMIT may hold lowercase letters, digits and '-', 64 at most");
    let mut out = [b' '; MARK_LEN];
    let rest = put(&mut out, MARK_START);
    let rest = put(put(rest, VERSION), "|");
    let rest = put(put(rest, COMMIT), "|");
    let rest = put(put(rest, BUILD_TEXT), "|");
    put(put(rest, TARGET), "|");
    out
}

/// Copies `text` to the front of `out` and returns what is left of it.
const fn put<'a>(mut out: &'a mut [u8], text: &str) -> &'a mut [u8] {
    let mut text = text.as_bytes();
    while let [byte, more @ ..] = text {
        // Never short: `mark` checked the length.
        let Some((slot, left)) = out.split_first_mut() else { return &mut [] };
        *slot = *byte;
        out = left;
        text = more;
    }
    out
}

const fn number(text: &str) -> u64 {
    let mut digits = text.as_bytes();
    let mut n = 0;
    while let [digit, more @ ..] = digits {
        assert!(digit.is_ascii_digit(), "ANDAIME_BUILD must be a number: the unix seconds of the build");
        // A number too large for 64 bits does not compile.
        n = n * 10 + (*digit - b'0') as u64;
        digits = more;
    }
    n
}

pub(crate) const fn commit_is_valid(commit: &str) -> bool {
    let mut rest = commit.as_bytes();
    if rest.is_empty() || rest.len() > 64 {
        return false;
    }
    while let [c, more @ ..] = rest {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-') {
            return false;
        }
        rest = more;
    }
    true
}

/// `0.1.0 (build 1766390000, commit 7ca4855)`: what `andaime --version` prints after the name.
/// The version stays the second word of that line, which scripts read.
#[must_use]
pub fn version_line() -> &'static str {
    static LINE: LazyLock<String> = LazyLock::new(|| {
        // The mark is read by other programs, from the file: this keeps the linker from dropping it.
        std::hint::black_box(&MARK);
        format!("{VERSION} (build {BUILD}, commit {COMMIT})")
    });
    &LINE
}

/// What a binary says it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub version: String,
    pub commit: String,
    pub build: u64,
    pub target: String,
}

impl Identity {
    /// This program's own.
    #[must_use]
    pub fn own() -> Self {
        Self { version: VERSION.into(), commit: COMMIT.into(), build: BUILD, target: TARGET.into() }
    }

    /// What the binary at `path` is, from the mark in it, without running it. `None` when it has no
    /// mark: a binary from before marks, or not Andaime.
    ///
    /// # Errors
    /// The file cannot be read, or holds marks that disagree.
    pub fn of_file(path: &Path) -> Result<Option<Self>, ReleaseError> {
        let file = File::open(path).map_err(ReleaseError::io(path))?;
        Self::find(file).map_err(ReleaseError::io(path))?.map_err(|()| {
            ReleaseError::Refused(format!("{}: it holds the marks of more than one build", path.display()))
        })
    }

    /// The one identity in `file`; the inner error means it holds several.
    pub(crate) fn find(mut file: impl Read) -> io::Result<Result<Option<Self>, ()>> {
        let mut found: Option<Self> = None;
        let mut window = Vec::new();
        while file.by_ref().take(CHUNK).read_to_end(&mut window)? > 0 {
            let starts = window.windows(MARK_START.len()).enumerate().filter(|(_, w)| *w == MARK_START.as_bytes());
            for (at, _) in starts {
                // One that runs past the window is met again with the next chunk behind it.
                let Some(identity) = window.get(at..at + MARK_LEN).and_then(Self::from_mark) else { continue };
                if found.as_ref().is_some_and(|f| *f != identity) {
                    return Ok(Err(()));
                }
                found = Some(identity);
            }
            window.drain(..window.len().saturating_sub(MARK_LEN - 1));
        }
        Ok(Ok(found))
    }

    /// `None` for bytes that only start like a mark, such as the constant this module compares with.
    fn from_mark(mark: &[u8]) -> Option<Self> {
        let mut parts = std::str::from_utf8(mark).ok()?.strip_prefix(MARK_START)?.split('|');
        let (version, commit, build, target) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let padding = parts.next()?;
        if parts.next().is_some() || !padding.bytes().all(|b| b == b' ') {
            return None;
        }
        let identity =
            Self { version: version.into(), commit: commit.into(), build: build.parse().ok()?, target: target.into() };
        identity.is_valid().then_some(identity)
    }

    /// Whether every part is well formed. They end up in file names, image tags and on the panel.
    pub(crate) fn is_valid(&self) -> bool {
        let version_ok = (1..=40).contains(&self.version.len())
            && self.version.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b));
        version_ok && commit_is_valid(&self.commit)
    }

    pub(crate) fn has_known_target(&self) -> bool {
        TARGETS.contains(&self.target.as_str())
    }
}

/// A mark as a build with this identity would carry it, for tests that make up binaries.
#[cfg(test)]
pub(crate) fn mark_of(identity: &Identity) -> Vec<u8> {
    let Identity { version, commit, build, target } = identity;
    let mut mark = format!("{MARK_START}{version}|{commit}|{build}|{target}|").into_bytes();
    mark.resize(MARK_LEN, b' ');
    mark
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(build: u64) -> Identity {
        Identity { version: "0.2.0".into(), commit: "7ca4855".into(), build, target: TARGETS[0].into() }
    }

    fn find(bytes: &[u8]) -> Result<Option<Identity>, ()> {
        Identity::find(bytes).unwrap()
    }

    #[test]
    fn this_very_program_carries_its_own_mark() {
        assert!(version_line().starts_with(VERSION));
        let own = Identity::of_file(&std::env::current_exe().unwrap()).unwrap();
        assert_eq!(own, Some(Identity::own()));
    }

    #[test]
    fn the_second_word_of_the_version_line_is_the_version() {
        assert_eq!(format!("andaime {}", version_line()).split(' ').nth(1), Some(VERSION));
    }

    #[test]
    fn a_mark_is_found_wherever_it_lies_even_across_two_chunks() {
        let chunk = usize::try_from(CHUNK).unwrap();
        for at in [0, 1, chunk - MARK_LEN, chunk - MARK_LEN + 1, chunk - 10, chunk, 2 * chunk - 1] {
            let mut file = vec![0xA7; at];
            file.extend(mark_of(&identity(5)));
            file.extend([0; 300]);
            assert_eq!(find(&file), Ok(Some(identity(5))), "at {at}");
        }
    }

    #[test]
    fn a_file_without_a_whole_valid_mark_has_no_identity() {
        let whole = mark_of(&identity(5));
        assert_eq!(find(b""), Ok(None));
        assert_eq!(find(MARK_START.as_bytes()), Ok(None));
        assert_eq!(find(&whole[..MARK_LEN - 1]), Ok(None), "cut off");
        let bad_version = Identity { version: "1.0; rm".into(), ..identity(5) };
        assert_eq!(find(&mark_of(&bad_version)), Ok(None));
        let bad_commit = Identity { commit: "../x".into(), ..identity(5) };
        assert_eq!(find(&mark_of(&bad_commit)), Ok(None));
    }

    #[test]
    fn marks_of_two_builds_in_one_file_are_an_error_and_equal_ones_are_not() {
        let twice = [mark_of(&identity(5)), mark_of(&identity(5))].concat();
        assert_eq!(find(&twice), Ok(Some(identity(5))));
        let mixed = [mark_of(&identity(5)), mark_of(&identity(6))].concat();
        assert_eq!(find(&mixed), Err(()));
    }

    #[test]
    fn numbers_are_read_as_written() {
        assert_eq!(number("0"), 0);
        assert_eq!(number("1766390000"), 1_766_390_000);
    }
}
