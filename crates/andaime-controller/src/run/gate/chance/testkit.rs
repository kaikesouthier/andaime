//! Names of tests, for the tests of this folder.

use super::failed::tests_named;

pub(super) fn names(output: &str) -> Vec<String> {
    tests_named(output).into_iter().collect()
}
