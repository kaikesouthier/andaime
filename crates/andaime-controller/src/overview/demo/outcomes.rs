//! The outcomes of the mockup's sample run: one works, one stops at step 3 of 6 with a task on it, one gets its test.

use crate::overview::MINUTE_MS;
use crate::run::prove::Standing;
use crate::run::prove::shown::{Line, Shown, Slice, Step};
use andaime_store::{ProofResult, TaskState, now_ms};

const ACCOUNT: [&str; 4] = [
    "The sign-up page opens from the home page",
    "Signing up lands on the dashboard",
    "Signing out and in again works",
    "After a restart the visitor is still signed in",
];
const ORDER: [&str; 6] = [
    "The home page leads to the plans",
    "Every plan shows its monthly price",
    "Picking a plan opens the checkout with that plan in it",
    "Paying with a test card confirms the order",
    "The new website answers at its own address",
    "The order shows on the first bill",
];
const HELP: [&str; 3] =
    ["The help page takes a question", "The question shows in the staff inbox", "The answer reaches the customer"];

pub(super) fn demo_outcomes() -> Shown {
    Shown { works: 1, total: 3, looks: 0, resting: false, running: None, list: vec![account(), order(), help()] }
}

/// The outcome that works.
fn account() -> Line {
    Line {
        result: Some(ProofResult::Green),
        at: Some(now_ms() - 12 * MINUTE_MS),
        commit: "4f2a91c".into(),
        current: true,
        faults: 6,
        ..line(
            "A1",
            "A visitor makes an account and is still signed in after a restart",
            Standing::Works,
            steps(&ACCOUNT, 4, false),
        )
    }
}

/// The one that stops at its third step.
fn order() -> Line {
    Line {
        result: Some(ProofResult::Wrong),
        detail: "The checkout opened, but it was empty: it said \"No plan selected\" after the plan Starter \
                 was picked."
            .into(),
        log: "14:13:58 web      GET /plans 200 in 12 ms\n14:14:01 web      POST /api/cart \
              {\"plan\":\"starter\"} 200 in 9 ms\n14:14:01 billing  cart 8c1e: unknown plan \"starter\", \
              nothing added\n14:14:02 web      GET /checkout 200 in 15 ms\n14:14:02 web      checkout rendered \
              without a plan"
            .into(),
        at: Some(now_ms() - 8 * MINUTE_MS),
        commit: "4f2a91c".into(),
        current: true,
        stand_ins: vec!["Stripe".into()],
        slice: Some(slice("T-171", "Plan picker", "builder-02")),
        tries: 1,
        faults: 9,
        ..line("A2", "A customer orders a plan and gets a website that answers", Standing::ToDo, steps(&ORDER, 2, true))
    }
}

/// The one whose test is being written.
fn help() -> Line {
    Line {
        writing: Some(slice(
            "T-174",
            "Write the test of A3: A customer asks for help and reads the answer",
            "research-01",
        )),
        ..line("A3", "A customer asks for help and reads the answer", Standing::Untested, steps(&HELP, 0, false))
    }
}

/// An outcome of which nothing is known but its steps.
fn line(id: &str, says: &str, state: Standing, steps: Vec<Step>) -> Line {
    Line {
        id: id.into(),
        says: says.into(),
        state,
        why: String::new(),
        asks: false,
        look: false,
        steps,
        result: None,
        detail: String::new(),
        log: String::new(),
        at: None,
        commit: String::new(),
        current: false,
        stand_ins: Vec::new(),
        slice: None,
        tries: 0,
        writing: None,
        faults: 0,
    }
}

/// The steps that `says` tells: the first `green` work, and the one after them does not if it is `red`.
fn steps(says: &[&str], green: usize, red: bool) -> Vec<Step> {
    let ok = |i: usize| if i < green { Some(true) } else { (i == green && red).then_some(false) };
    says.iter().enumerate().map(|(i, s)| Step { says: (*s).into(), ok: ok(i) }).collect()
}

/// A task that `agent` works on now.
fn slice(id: &str, title: &str, agent: &str) -> Slice {
    Slice { id: id.into(), title: title.into(), state: TaskState::Running, agent: Some(agent.into()) }
}
