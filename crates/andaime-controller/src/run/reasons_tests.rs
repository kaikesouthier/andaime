//! How reasons are told together.

use super::together;

#[test]
fn one_reason_is_told_as_it_is() {
    let only = "Error: the task is not finished. Main moved on.".to_owned();
    assert_eq!(together(std::slice::from_ref(&only)), only);
}

#[test]
fn several_are_numbered_and_say_once_that_the_task_is_not_finished() {
    let reasons = [
        "Error: the task is not finished: it changes a file of the owner.".to_owned(),
        "Error: the task is not finished. Main moved on.\nMerge it.".to_owned(),
        "Error: your change shows on a page.".to_owned(),
        "`lint` failed".to_owned(),
    ];
    assert_eq!(
        together(&reasons),
        "Error: the task is not finished, for 4 reasons. See to all of them before you call `finish` again.\n\n\
         1. It changes a file of the owner.\n\n2. Main moved on.\nMerge it.\n\n3. Your change shows on a page.\n\n\
         4. `lint` failed"
    );
}
