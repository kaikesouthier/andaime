//! The sample run has the shape the panel reads.

use super::*;
use serde_json::json;

#[test]
fn the_demo_keeps_the_panels_json_shape() {
    let v = serde_json::to_value(demo()).unwrap();
    assert_eq!(v["demo"], true);
    assert_eq!(v["selected"], "store");
    assert_eq!(v["phases"][1], json!({"id": "build", "label": "Build", "state": "current"}));
    assert_eq!(v["phases"][3]["label"], "Run and improve");
    assert_eq!(v["clusters"].as_array().unwrap().len(), 9);
    assert_eq!(v["clusters"][1]["master_label"], "Build");
    assert_eq!(v["clusters"][1]["n"], 26);
    assert_eq!(v["attention"][0]["level"], "bad");
    assert!(v["attention"][0].get("at").is_none());
    assert!(v["attention"][0].get("count").is_none(), "one of a kind: no count");
    let desk = &v["desk"];
    assert_eq!(desk["decisions"][0]["kind"], "decision");
    assert_eq!(desk["decisions"][0]["options"][0]["recommended"], true);
    assert_eq!(desk["decisions"][0]["options"].as_array().unwrap().len(), 3);
    assert_eq!(desk["statuses"][0]["matter"], "spend");
    assert!(desk["statuses"][0].get("options").is_none(), "a status asks nothing");
    assert_eq!(desk["machine"], 3);
    assert_eq!(desk["machine_items"][0]["count"], 2);
    assert_eq!(v["reviews"][0]["at"], "14:15");
    assert_eq!(v["chart"]["points"][14], json!([14.0, 412]));
    assert_eq!(v["throughput"]["cache_hit_pct"], 81);
}
