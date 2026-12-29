//! What the activity list says of a change.

use super::*;

#[test]
fn the_activity_list_tells_only_what_a_request_names() {
    let sites = Reach::Sites(vec!["pypi.org".into(), "docs.python.org".into()]);
    let line = told([("name", Some("Tea".into())), ("agents", None), ("network", Some(sites.to_string()))]);
    assert_eq!(line, "name: Tea, network: only pypi.org docs.python.org");
    assert_eq!(
        (told([("agents", None)]), Reach::Profile("offline".into()).to_string()),
        (String::new(), "offline".into())
    );
}
