use super::*;
use crate::run::prove::script::read_proof;
use andaime_core::ToolOutput;

fn found(step: &str, ended: &str, through: &[&str]) -> Seen {
    let out = ToolOutput::ok(format!("@@m steps 1\n{step}\n@@m ended {ended}\n@@m log app\nup\n@@m end\n"));
    let through: Vec<String> = through.iter().map(|&name| name.to_owned()).collect();
    read_proof(&out, "m", 1).unwrap().with_ended(&through)
}

#[test]
fn a_step_that_is_not_true_says_which_stand_in_the_start_ended() {
    let wrong = "STEP 1 wrong no Install button";
    let seen = found(wrong, "shop gone 143", &["app", "shop"]);
    let (why, what) = seen.detail.split_once('\n').unwrap();
    assert!(why.starts_with("`shop`, which the machine had started, was ended") && why.contains("nothing answers"));
    assert_eq!(what, "So this is what the test found: no Install button");

    let seen = found(wrong, "shop there", &["shop"]);
    assert!(seen.detail.starts_with("no Install button\n`shop`, which"), "{}", seen.detail);
    assert!(seen.detail.contains("answers at its address in its place"), "{}", seen.detail);

    let seen = found(wrong, "shop gone 1", &["shop"]);
    assert!(seen.detail.starts_with("The stand-in `shop` broke while the product started: it ended with exit code 1"));
}

#[test]
fn a_stand_in_the_goal_does_not_name_is_told_in_the_log_and_a_goal_that_works_says_nothing() {
    let seen = found("STEP 1 wrong no Install button", "billing gone 137", &["shop"]);
    assert_eq!(seen.detail, "no Install button");
    assert!(seen.log.starts_with("--- stand-ins ---\n`billing`, which") && seen.log.ends_with("--- app ---\nup\n"));

    let seen = found("STEP 1 ok", "shop gone 143", &["shop"]);
    assert_eq!((seen.result, seen.detail.as_str(), seen.log.as_str()), (ProofResult::Green, "", "--- app ---\nup\n"));
    assert_eq!(seen.ended.len(), 1);
}

/// The real thing, with a start that ends what it did not start: all at once, only the program, or not at all.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stand_in_that_the_start_ends_is_noticed_at_each_start() {
    use crate::run::prove::script::{prove, tests::ran};
    use crate::run::prove::{Proof, Recipe, Service, travel::Carry};
    let shop = |start: &str| Service {
        name: "shop".into(),
        start: format!("echo $$ > \"$RUN/shop.pid\"; {start}; touch \"$RUN/shop\"; exec sleep 60"),
        ready: "test -e \"$RUN/shop\"".into(),
    };
    let app = |start: &str| Service {
        name: "app".into(),
        start: format!("{start}; touch \"$RUN/app\"; trap 'rm \"$RUN/app\"; exit 0' TERM; sleep 60 & wait"),
        ready: "test -e \"$RUN/app\"".into(),
    };
    let ends = "kill -TERM $(cat \"$RUN/shop.pid\")";
    let once_more = "[ ! -e \"$RUN/before\" ] || kill -TERM $(cat \"$RUN/shop.pid\"); touch \"$RUN/before\"";
    for (start, restart, told) in [
        (format!("{ends}; rm \"$RUN/shop\""), "", Some(false)),
        (ends.to_owned(), "", Some(true)),
        (
            "kill -KILL -$(cut -d' ' -f5 /proc/$(cat \"$RUN/shop.pid\")/stat); rm \"$RUN/shop\"".to_owned(),
            "",
            Some(false),
        ),
        ("true".to_owned(), "sh \"$RESTART\"; ", None),
        (once_more.to_owned(), "", None),
        (once_more.to_owned(), "sh \"$RESTART\"; ", Some(true)),
        // The test switches it off, and the product starts again meanwhile.
        ("true".to_owned(), "sh \"$RESTART\" off shop; sh \"$RESTART\"; ", None),
    ] {
        let recipe =
            Recipe { stand_ins: vec![shop("true")], start: vec![app(&start)], start_secs: 10, ..Recipe::default() };
        let proof = Proof { run: format!("{restart}echo STEP 1 wrong nothing"), secs: 30, ..Proof::default() };
        let out = ran(&prove(&recipe, &proof, &Carry::default(), "m", "s")).await;
        let seen = read_proof(&out, "m", 1).unwrap();
        let ended: Vec<_> = seen.ended.iter().map(|e| (e.name.as_str(), e.instead, e.broke)).collect();
        let want: Vec<_> = told.iter().map(|&instead| ("shop", instead, None)).collect();
        assert_eq!(ended, want, "{start} | {restart}: {}", out.content);
    }
}
