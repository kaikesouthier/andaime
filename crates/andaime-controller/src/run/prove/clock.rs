//! The clock of a try, which its test can move.
//!
//! What a product does after 14 days, at night or at the end of the month has to be seen today. So all programs of a
//! try whose test calls `robot.later` read a small library before their own (`clock/clock.c`). The product, its
//! stand-ins and the test then agree on what time it is, and on how old each file is, without any of them being told.
//!
//! Seen live: a customer gets back what was not used within 14 days. The test made a payment older by an address that
//! it had the product answer, which no real product has, and one goal went round in circles for days between a builder
//! who took that address out and a test that asked for it.

use super::Proof;

/// Where it lies below `$PROOF`, for a test that moves the clock.
pub(super) const CLOCK: &str = ".clock/clock.c";
pub(super) const CLOCK_TEXT: &str = include_str!("clock/clock.c");
/// How the test moves it.
const MOVES: &str = "later(";

/// Makes the library, and a clock that was not moved yet: `robot.later` writes there when it was, and how far.
pub(super) const MAKE: &str = "cc -shared -fPIC -O2 -o \"$W/clock.so\" \"$PROOF/.clock/clock.c\" 2> \"$W/why\" || { cat \
                               \"$W/why\" >&2; exit 97; }\nhead -c 1024 /dev/zero > \"$W/clock\"\n";
/// What each program is started with.
pub(super) const READS: &str = "export CLOCK=\"${PROOF%/*}/clock\" LD_PRELOAD=\"${PROOF%/*}/clock.so\"";

/// Whether the test of `proof` moves the clock. The others run without the library.
pub(super) fn is_moved(proof: &Proof) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let calls =
        |text: &str| text.match_indices(MOVES).any(|(at, _)| !text.get(..at).is_some_and(|t| t.ends_with(word)));
    proof.files.values().any(|text| calls(text))
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
