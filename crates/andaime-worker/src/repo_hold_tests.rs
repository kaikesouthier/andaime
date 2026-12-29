use super::*;

#[test]
fn claims_are_shared_per_workspace() {
    let a = Path::new("/nonexistent/workspace-a");
    let b = Path::new("/nonexistent/workspace-b");
    assert!(Arc::ptr_eq(&claims_for(a), &claims_for(a)));
    assert!(!Arc::ptr_eq(&claims_for(a), &claims_for(b)));
}

#[test]
fn restoring_with_no_held_folder_is_no_error() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(restore_stranded(dir.path()).unwrap(), 0);
}
