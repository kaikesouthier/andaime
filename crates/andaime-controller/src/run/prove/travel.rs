//! How the files of a try get to where it runs.
//!
//! The robot, the recipe's stand-ins and a test are tried many times in one checkout and hardly
//! change in between. So a file travels once: the sandbox keeps it under its SHA-256, outside the
//! checkout, and the commands after that only name it. The product under test runs in the same
//! sandbox and can reach what is kept there. So each command looks at the hash of what it took, and a
//! file that was changed is as good as gone. A command that lacks one says which and ends before
//! anything starts: that says nothing about the product, and nothing about the test.
//!
//! Only a sandbox keeps files. A worker without one would keep the tests where the next builder can
//! read them, and no builder sees a test.

use super::clock::{self, CLOCK, CLOCK_TEXT};
use super::script::{PUT, pack, word};
use super::{HEARS, HEARS_TEXT, Proof, ROBOT, ROBOT_TEXT, Recipe};
use andaime_core::ToolOutput;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// A file with fewer bytes travels each time: to name one takes about a hundred.
const SMALL: usize = 1000;

/// Defines `kept <name> <hash>`, which takes the file `<name>` from those that are kept, and `laid <name>
/// <hash> <packed text>`, which brings it and keeps it. Both add to `lacks` what is not there then.
const KEEP: &str = r#"K="${W%/*}/.andaime-files" lacks=
is() { s=$(sha256sum < "$PROOF/$1") && [ "${s%% *}" = "$2" ]; }
kept() {
  mkdir -p "$(dirname "$PROOF/$1")"
  { [ -f "$K/$2" ] && cat "$K/$2" > "$PROOF/$1" && is "$1" "$2"; } 2>/dev/null || lacks="$lacks $2"
}
laid() {
  put "$1" "$3"
  is "$1" "$2" || { lacks="$lacks $2"; return; }
  { mkdir -p "$K" && t=$(mktemp "$K/new.XXXXXX") && cat "$PROOF/$1" > "$t" && rm -rf "$K/$2" && mv "$t" "$K/$2"; } \
    2>/dev/null
}
"#;

/// Which files a command brings along.
#[derive(Clone, Debug, Default)]
pub(super) struct Carry {
    /// It runs in a sandbox, which keeps them. Without one a command brings all it needs.
    pub keeps: bool,
    /// It brings those that all tests share: the robot and the recipe's.
    pub shared: bool,
    /// It brings those of the test itself.
    pub own: bool,
    /// It brings these, by their hash: the sandbox lacked them.
    pub lacking: BTreeSet<String>,
}

impl Carry {
    /// Writes to `s` what makes the files of a try below `$PROOF`. `$W` is the run's folder.
    pub(super) fn write(&self, s: &mut String, (recipe, proof): (&Recipe, &Proof), mark: &str) {
        s.push_str(PUT);
        if self.keeps {
            s.push_str(KEEP);
        }
        let robot = [(ROBOT, ROBOT_TEXT), (HEARS, HEARS_TEXT)].map(|(name, text)| (name.to_owned(), text.to_owned()));
        let mut robot = BTreeMap::from(robot);
        if clock::is_moved(proof) {
            robot.insert(CLOCK.to_owned(), CLOCK_TEXT.to_owned());
        }
        let shared = robot.iter().chain(&recipe.files).map(|file| (file, self.shared));
        let own = recipe.beside(&proof.files).map(|file| (file, self.own));
        for ((name, text), brings) in shared.chain(own) {
            let (name, hash) = (word(name), hex::encode(Sha256::digest(text)));
            let _ = if !self.keeps || text.len() < SMALL {
                writeln!(s, "put {name} {}", pack(text))
            } else if brings || self.lacking.contains(&hash) {
                writeln!(s, "laid {name} {hash} {}", pack(text))
            } else {
                writeln!(s, "kept {name} {hash}")
            };
        }
        if self.keeps {
            let _ = writeln!(s, "[ -z \"$lacks\" ] || {{ echo \"@@{mark} lacks$lacks\"; rm -rf \"$W\"; exit 0; }}");
        }
    }
}

/// Whether two calls ask for the same but for the robot, which is the machine's own: whoever began with the older one
/// goes on with it.
///
/// Seen live: an exam of ninety minutes began anew at an update that changed three lines of the robot.
pub(super) fn same_but_the_robot(before: &Value, now: &Value) -> bool {
    let without = |call: &Value| {
        let mut call = call.clone();
        let command = call.get_mut("command")?.take();
        let brings = |line: &str, how: &str| {
            [ROBOT, HEARS, CLOCK].iter().any(|f| line.starts_with(&format!("{how} {} ", word(f))))
        };
        let theirs = |line: &&str| !["laid", "kept", "put"].iter().any(|how| brings(line, how));
        let lines: Vec<String> = command.as_str()?.lines().filter(theirs).map(str::to_owned).collect();
        Some((call, lines))
    };
    without(before).is_some_and(|before| without(now) == Some(before))
}

/// The files that a command lacked, by their hash, if it ended for that.
pub(super) fn lacking(out: &ToolOutput, mark: &str) -> Option<BTreeSet<String>> {
    let mark = format!("@@{mark} ");
    let first = out.content.lines().find_map(|line| line.strip_prefix(&mark))?;
    Some(first.strip_prefix("lacks ")?.split_whitespace().map(str::to_owned).collect())
}

#[cfg(test)]
#[path = "travel_tests.rs"]
mod tests;
