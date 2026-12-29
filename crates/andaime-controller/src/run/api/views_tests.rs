use super::tasks::priority;
use super::*;
use crate::panel::day_start;
use andaime_agent::Priority;

#[test]
fn names_read_well_on_the_page() {
    assert_eq!(cluster_name("store-front"), "Store front");
    assert_eq!(cluster_name("center"), "Center");
    assert_eq!(role_label("builder"), "Builder");
    assert_eq!(role_label("planner"), "Plan master");
    assert_eq!(role_label("odd_one"), "Odd one");
    assert_eq!(priority("path"), Priority::Path);
    assert_eq!(priority("nonsense"), Priority::Normal);
    assert_eq!(day_start(crate::panel::DAY_MS * 3 + 5), crate::panel::DAY_MS * 3);
}
