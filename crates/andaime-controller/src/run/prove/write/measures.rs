//! Tests that measure the memory of a program by hand.
//!
//! Seen live: four writers in a row did it in one test, and none of them right. `RUSAGE_CHILDREN` gave the most that any
//! program before had taken, so builders looked for memory that the product never held. The next one read `/proc` after
//! the program had ended, saw 0, and was content with every product.

use crate::run::prove::draft::TEST;
use std::collections::BTreeMap;

/// What such a test reads.
const READS: [&str; 5] = ["RUSAGE_CHILDREN", "ru_maxrss", "VmHWM", "VmRSS", "smaps"];

/// What the writer of `files` is told where a test does so.
pub(super) fn told(files: &BTreeMap<String, String>) -> String {
    let by_hand = |text: &str| READS.iter().any(|read| text.contains(read));
    let tests = files.iter().filter(|(name, text)| name.starts_with(TEST) && name.ends_with(".py") && by_hand(text));
    let found: Vec<String> = tests.map(|(name, _)| format!("`{name}`")).collect();
    if found.is_empty() {
        return String::new();
    }
    format!(
        "\n\nNote: {} reads by itself how much memory a program takes. That goes wrong easily: of a program that has ended \
         `/proc` says nothing, which looks like 0, and `RUSAGE_CHILDREN` holds the most that any program before it took. \
         `robot.measure(command, secs)` runs a program to its end and gives `secs` and `peak_mb`, with all that it starts, \
         and `robot.holds_mb(pid)` is for one that goes on running. What could not be seen is `Stuck`, \
         never little. Let one fault take too much memory and nothing else.",
        found.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_that_reads_memory_by_itself_is_told_of_the_robots_way() {
        let told = |name: &str, text: &str| told(&BTreeMap::from([(name.to_owned(), text.to_owned())]));
        let reads = "if line.startswith('VmHWM:'): return int(line.split()[1])";
        assert!(told("test/when.py", reads).starts_with("\n\nNote: `test/when.py` reads by itself"));
        assert_eq!(told("test/when.py", "ran = measure([TOOL, site], 60)\nran.peak_mb"), "");
        assert_eq!(told("pretend/tool.py", reads), "", "that is no test");
    }
}
