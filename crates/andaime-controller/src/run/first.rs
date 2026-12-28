//! What goes before all other work wherever work waits in line: for an agent, for a place in the merge
//! gate, for a worker that has room for its checks, and to land.
//!
//! A priority says how much a task matters. This says that others lose something with every hour it waits.
//! Without it, the repair of what broke stood in line behind everything that was finished before it, and so
//! did what takes a file apart in which that everything was in conflict, and the repair of a test that main failed:
//! five groups were checked before it, failed that test as well, and each had to be tried again without it.

use super::gate::crowded::FOR_FILES;
use super::gate::repair::FOR_TESTS;
use andaime_store::TaskRow;

/// How far `task` goes before other work, 0 for nearly all of it: the more outcomes that worked are broken
/// until it lands, the further, and after them what takes a crowded file apart or repairs a test that fails whoever
/// is checked.
#[must_use]
pub(crate) fn urgency(task: &TaskRow) -> u32 {
    match task.data.mends {
        0 => u32::from([FOR_FILES, FOR_TESTS].contains(&task.data.created_by.as_str())),
        mends => mends.saturating_add(1),
    }
}

/// Whether `task` goes before what is not urgent.
#[must_use]
pub(crate) fn urgent(task: &TaskRow) -> bool {
    urgency(task) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{TaskData, TaskState};

    #[test]
    fn what_repairs_the_most_goes_first_and_then_what_takes_a_crowded_file_apart() {
        let of = |mends: u32, created_by: &str| {
            urgency(&TaskRow {
                id: "T-001".into(),
                run_id: 1,
                seq: 1,
                cluster: "build".into(),
                title: "A task".into(),
                kind: "build".into(),
                priority: "normal".into(),
                state: TaskState::Gate,
                owner: None,
                updated_at: 0,
                deps: Vec::new(),
                data: TaskData { mends, created_by: created_by.into(), ..TaskData::default() },
            })
        };
        assert!(of(3, "outcomes") > of(1, "outcomes") && of(1, "outcomes") > of(0, FOR_FILES));
        assert!(of(0, FOR_FILES) > of(0, "outcomes") && of(0, "outcomes") == 0);
        assert_eq!(of(0, FOR_TESTS), of(0, FOR_FILES), "everybody waits for a test that main fails");
    }
}
