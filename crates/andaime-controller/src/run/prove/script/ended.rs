//! Stand-ins that were ended while the product started.
//!
//! The machine starts what plays the services outside, and the product after it. A start script that first ends
//! whatever listens at an address ends those as well, and then a step only finds that something is missing.
//!
//! Seen live: a game panel's start ended the shop that its mods come from. The test said that the search shows
//! nothing to install, and 25 pieces of work in two days looked for that in the search. The same script had been
//! mended for four other stand-ins before, each found out anew.

use super::Seen;
use andaime_store::ProofResult;
use std::fmt::Write as _;

/// Starts the product's programs, and writes down which stand-ins ran before it and are gone since. In `s` is the
/// program that did not start.
pub(super) const PRODUCT: &str = r#"
runs() { [ -s "$W/pid/$1" ] && alive "$(cat "$W/pid/$1")"; }
product() {
  ran=
  for a in $ASIDE; do ! runs "$a" || ran="$ran $a"; done
  for s in $OWN; do up "$s" || return 1; done
  for a in $ran; do
    ! runs "$a" || continue
    now=gone
    ! timeout -k 1 5 sh "$W/do/$a.ready" > /dev/null 2>&1 < /dev/null || now=there
    echo "$a $now $(cat "$W/pid/$a.end" 2>/dev/null)" >> "$W/ended"
  done
}
"#;

/// A program that a signal ended has an exit code above this one.
const BY_SIGNAL: u32 = 128;

/// A stand-in that ran before the product started, and not after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) struct Ended {
    pub name: String,
    /// Something answers at its address all the same.
    pub instead: bool,
    /// Its exit code, where it broke and nobody ended it.
    broke: Option<u32>,
}

impl Ended {
    /// Reads `<name> <gone|there> <exit code>`; the exit code is missing where all of it was ended at once.
    pub(super) fn read(words: &str) -> Option<Self> {
        let mut words = words.split_whitespace();
        let (name, now) = (words.next()?.to_owned(), words.next()?);
        let code = words.next().and_then(|code| code.parse().ok());
        Some(Self { name, instead: now == "there", broke: code.filter(|code| (1..=BY_SIGNAL).contains(code)) })
    }

    fn told(&self) -> String {
        let name = &self.name;
        if let Some(code) = self.broke {
            return format!("The stand-in `{name}` broke while the product started: it ended with exit code {code}.");
        }
        let now = if self.instead {
            "something that the product starts answers at its address in its place"
        } else {
            "nothing answers at its address since then"
        };
        format!(
            "`{name}`, which the machine had started, was ended while the product started, and {now}. Look in what \
             `start` runs for what ends every program at an address. It plays a service of somebody else: the product \
             ends only what it started itself."
        )
    }
}

impl Seen {
    /// The same, with what became of the stand-ins where a step was not true. One that the goal goes `through` and
    /// that nobody answers for is the likeliest reason, so it is told first; one it does not name stands in the log.
    pub(in crate::run::prove) fn with_ended(mut self, through: &[String]) -> Self {
        if self.result == ProofResult::Green {
            return self;
        }
        let mut before = String::new();
        let mut aside = String::new();
        for ended in &self.ended {
            let told = ended.told();
            if !through.contains(&ended.name) {
                let _ = writeln!(aside, "{told}");
            } else if ended.instead {
                let _ = write!(self.detail, "\n{told}");
            } else {
                let _ = writeln!(before, "{told}");
            }
        }
        if !before.is_empty() {
            self.detail = format!("{before}So this is what the test found: {}", self.detail);
        }
        if !aside.is_empty() {
            self.log = format!("--- stand-ins ---\n{aside}{}", self.log);
        }
        self
    }
}

#[cfg(test)]
#[path = "ended_tests.rs"]
mod tests;
