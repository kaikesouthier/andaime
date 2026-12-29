//! What an older controller kept is still read.

use super::*;
use crate::hub::update::testkit::{rolling, step};

#[test]
fn a_roll_out_of_the_version_before_is_read() {
    let before = |step: &str| {
        format!(
            r#"{{"id":"000007","state":"running","version":"0.1.0","commit":"abc","build":2,"sha256":"ab",
                "started_at":1,"ended_at":null,"workers":[{{"id":"w-01","state":"updating","text":"Downloading"}}],
                "step":{step}}}"#
        )
    };
    let one = r#"{"worker":"w-01","request":"wup_1","phase":"download","drained_before":true,
            "known":{"problems":["a: broken"],"count":1},"sandboxes":true}"#;
    let it: Stored = parse(&before(one)).unwrap();
    assert_eq!((it.steps.len(), it.steps[0].phase, it.proven), (1, Phase::Download, false));
    assert!(it.steps[0].drained_before && it.steps[0].sandboxes && it.steps[0].known != Findings::default());
    assert!(parse::<Stored>(&before("null")).unwrap().steps.is_empty());
    assert!(parse::<Stored>(&before(r#"{"worker":"w-01"}"#)).is_err(), "what cannot be read is no empty list");

    let mut now = rolling(&["w-01".into(), "w-02".into()]);
    now.steps = vec![step("w-01", Phase::Install), step("w-02", Phase::Checks)];
    now.proven = true;
    let again: Stored = parse(&encode(&now).unwrap()).unwrap();
    assert_eq!((again.steps.len(), again.steps[1].phase, again.proven), (2, Phase::Checks, true));
}
