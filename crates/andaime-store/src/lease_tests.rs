#[path = "lease_tests/allows.rs"]
mod allows;
#[path = "lease_tests/overlaps.rs"]
mod overlaps;

use super::pattern::{GLOBS, GLOBS_KEPT};
use super::*;

fn lease(globs: &[&str]) -> Vec<String> {
    globs.iter().map(|g| (*g).to_owned()).collect()
}

fn data(files: &[&str], exclusive: &[&str], mode: LeaseMode) -> TaskData {
    TaskData { files: lease(files), exclusive: lease(exclusive), lease_mode: mode, ..TaskData::default() }
}
