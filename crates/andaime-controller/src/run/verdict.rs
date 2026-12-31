//! `verdict`: how the audit lens of the merge gate answers. It approves the change, or sends
//! it back with reasons; either way the audit session ends. The gate reads the answer from the
//! tool once the session is over.

use super::pages::named;
use super::{Caller, ControllerTool, RunCtx};
use andaime_agent::{HostResult, Role};
use andaime_core::ToolSpec;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// The most reasons kept, or remarks, and the most characters of each.
const MAX_REASONS: usize = 20;
const MAX_REASON_CHARS: usize = 1000;
/// Failed looks after which a change may be approved unseen, with the reason why.
const LOOKS_TRIED: u32 = 2;
/// The shortest such reason, in characters.
const MIN_UNSEEN_CHARS: usize = 30;

/// What the audit lens decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    SendBack { reasons: Vec<String> },
}

/// The `verdict` tool of one audit session.
#[derive(Debug, Default)]
pub struct VerdictTool {
    given: Mutex<Option<Verdict>>,
    /// The changed files that show on a page: the change is approved only once it was seen.
    pages: Vec<String>,
    /// It judges how the pages look, so no answer counts before one of them was seen.
    must_see: bool,
    /// It takes remarks beside the decision.
    remarks_too: bool,
    about: Option<About>,
    /// The role that gives the verdict; `None` is the merge gate's auditor.
    role: Option<Role>,
    looks: Mutex<Looks>,
    unseen: Mutex<Option<String>>,
    remarks: Mutex<Vec<String>>,
}

/// What a `send_back` has to be about.
#[derive(Debug)]
struct About {
    /// One of the reasons has one of these words.
    words: Vec<String>,
    /// What is answered, once, when none has.
    otherwise: String,
    told: AtomicBool,
}

/// What came of the session's `look` calls.
#[derive(Clone, Copy, Debug, Default)]
struct Looks {
    seen: u32,
    failed: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    decision: Decision,
    #[serde(default)]
    reasons: Vec<String>,
    #[serde(default)]
    unseen: String,
    #[serde(default)]
    remarks: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Approve,
    SendBack,
}

impl VerdictTool {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A verdict on a change to `pages`, files that show on a page: it is approved only by an
    /// auditor who looked at it.
    #[must_use]
    pub fn of_pages(pages: Vec<String>) -> Self {
        Self { pages, ..Self::default() }
    }

    /// The same for a builder's change: what the builder should know and what is no reason to send
    /// it back goes beside the decision.
    #[must_use]
    pub fn of_change(pages: Vec<String>) -> Self {
        Self { remarks_too: true, ..Self::of_pages(pages) }
    }

    /// A verdict on how `pages` look: whoever gives it has seen them.
    #[must_use]
    pub fn of_looks(pages: Vec<String>) -> Self {
        Self { pages, must_see: true, ..Self::default() }
    }

    /// Whoever sends it back names one of `words`, or hears `otherwise` once: a judge who finds a fault, but in
    /// something else than what was judged, answers the wrong way round.
    #[must_use]
    pub fn about(self, words: Vec<String>, otherwise: String) -> Self {
        Self { about: Some(About { words, otherwise, told: AtomicBool::new(false) }), ..self }
    }

    /// Whose verdict this is: the gate's auditor when unset, else the critic, test reviewer or doubt
    /// judge, whose tool description and answer say so.
    #[must_use]
    pub fn with_role(self, role: Role) -> Self {
        Self { role: Some(role), ..self }
    }

    /// Whether the verdict is one on what was seen, or needs no pictures.
    #[must_use]
    pub fn stands(&self) -> bool {
        !self.must_see || self.looks.lock().unwrap_or_else(PoisonError::into_inner).seen > 0
    }

    /// Remembers how a `look` of this session ended.
    pub fn looked(&self, seen: bool) {
        let mut looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
        let count = if seen { &mut looks.seen } else { &mut looks.failed };
        *count = count.saturating_add(1);
    }

    /// Why the change was approved although nobody saw it, if it was.
    #[must_use]
    pub fn unseen(&self) -> Option<String> {
        self.unseen.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// What was remarked beside the verdict.
    #[must_use]
    pub fn remarks(&self) -> Vec<String> {
        self.remarks.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// What to answer to an approval of pages nobody looked at.
    fn must_look(&self, unseen: &str) -> Option<HostResult> {
        let looks = *self.looks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.pages.is_empty() || looks.seen > 0 {
            return None;
        }
        let files = named(&self.pages);
        if self.must_see {
            // Without a picture the verdict does not stand, whatever it says: it only ends the session.
            let first = looks.failed < LOOKS_TRIED;
            return first.then(|| {
                HostResult::error(format!("Error: you have not seen {files} yet. Call `look` first, then judge."))
            });
        }
        if looks.failed < LOOKS_TRIED {
            return Some(HostResult::error(format!(
                "Error: this change shows on a page ({files}) and you have not seen it. Call `look` on the pages it \
                 changes, on a phone and on a desktop, judge what you see, then give your verdict."
            )));
        }
        if unseen.chars().count() < MIN_UNSEEN_CHARS {
            return Some(HostResult::error(format!(
                "Error: this change shows on a page ({files}) and every `look` failed. If the change broke the page \
                 or its build, send it back and quote the error. Approve only if the project truly has no page yet \
                 that shows these files, and say so in `unseen`."
            )));
        }
        *self.unseen.lock().unwrap_or_else(PoisonError::into_inner) = Some(unseen.to_owned());
        None
    }

    /// The verdict given, if any. The last one counts.
    #[must_use]
    pub fn verdict(&self) -> Option<Verdict> {
        self.given.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Checks one call and keeps its verdict. An unusable call is an error the model can fix,
    /// and the session goes on.
    pub fn give(&self, args: &Value) -> HostResult {
        let input: Input = match serde_json::from_value(args.clone()) {
            Ok(i) => i,
            Err(e) => {
                return HostResult::error(format!(
                    "Error: bad verdict: {e}. Call verdict with decision \"approve\", or \"send_back\" and reasons."
                ));
            }
        };
        let verdict = match input.decision {
            Decision::Approve => match self.must_look(input.unseen.trim()) {
                Some(refused) => return refused,
                None => Verdict::Approve,
            },
            Decision::SendBack => {
                if self.must_see
                    && let Some(refused) = self.must_look("")
                {
                    return refused;
                }
                let reasons = kept(&input.reasons);
                if reasons.is_empty() {
                    return HostResult::error(
                        "Error: a send_back needs reasons: say what is wrong and what the builder should change.",
                    );
                }
                if let Some(about) = &self.about
                    && !about.words.iter().any(|word| reasons.iter().any(|reason| reason.contains(word.as_str())))
                    && !about.told.swap(true, Ordering::Relaxed)
                {
                    return HostResult::error(format!("Error: {}", about.otherwise));
                }
                Verdict::SendBack { reasons }
            }
        };
        let content = match (&verdict, self.role) {
            (Verdict::Approve, Some(Role::Critic | Role::TestReviewer | Role::Doubt)) => "Approved.".to_owned(),
            (Verdict::Approve, _) => "Approved. The change goes on to merge.".to_owned(),
            (Verdict::SendBack { reasons }, _) => format!("Sent back with {} reason(s).", reasons.len()),
        };
        *self.remarks.lock().unwrap_or_else(PoisonError::into_inner) = kept(&input.remarks);
        *self.given.lock().unwrap_or_else(PoisonError::into_inner) = Some(verdict);
        HostResult::ending(content)
    }
}

/// The points of a list that say something, as many and as long as are kept.
fn kept(points: &[String]) -> Vec<String> {
    let said = points.iter().map(|p| p.trim()).filter(|p| !p.is_empty());
    said.take(MAX_REASONS).map(|p| p.chars().take(MAX_REASON_CHARS).collect()).collect()
}

#[async_trait]
impl ControllerTool for VerdictTool {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "decision": {"type": "string", "enum": ["approve", "send_back"]},
            "reasons": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Required for send_back: each a problem and what to change."
            },
            "unseen": {
                "type": "string",
                "description": "Only to approve a change to page files after `look` failed twice: why the \
                                project has no page that shows them yet."
            }
        });
        if self.remarks_too
            && let Some(properties) = properties.as_object_mut()
        {
            let remarks = json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "With either decision: what the builder should know and what is no reason to send \
                                the change back."
            });
            properties.insert("remarks".into(), remarks);
        }
        let description = match self.role {
            Some(Role::Critic) => {
                "Your decision on this question, once: approve it, or send it back with clear, actionable reasons. \
                 This ends your review."
                    .to_owned()
            }
            Some(Role::TestReviewer) => {
                "Your decision on this test, once: approve it, or send it back with clear, actionable reasons. This \
                 ends your review."
                    .to_owned()
            }
            Some(Role::Doubt) => {
                "Your decision on who is wrong, once: `approve` if the test stands, or `send_back` if the test is \
                 wrong, with clear reasons. This ends your review."
                    .to_owned()
            }
            _ => "Your decision on the change, once: approve it, or send it back to its builder with clear, \
                  actionable reasons. This ends your review."
                .to_owned(),
        };
        ToolSpec {
            name: "verdict".into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": ["decision"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, _ctx: &RunCtx, _caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        // Giving the same verdict again changes nothing, so a repeat after a restart is safe.
        self.give(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_to_pages_is_approved_only_by_someone_who_saw_it() {
        let approve = json!({"decision": "approve"});
        let t = VerdictTool::of_pages(vec!["site/chrome.css".into()]);
        let refused = t.give(&approve);
        assert!(refused.is_error && !refused.end && refused.content.contains("site/chrome.css"), "{refused:?}");
        assert_eq!(t.verdict(), None);
        t.looked(true);
        assert!(t.give(&approve).end);
        assert_eq!((t.verdict(), t.unseen()), (Some(Verdict::Approve), None));

        // It can be sent back unseen: the diff may say enough.
        let t = VerdictTool::of_pages(vec!["a.css".into()]);
        assert!(t.give(&json!({"decision": "send_back", "reasons": ["the build fails"]})).end);
    }

    #[test]
    fn pages_that_cannot_be_shown_yet_are_approved_with_the_reason_after_two_tries() {
        let t = VerdictTool::of_pages(vec!["ui/button.tsx".into()]);
        let why = "The project has components only; no page or server exists yet.";
        let unseen = json!({"decision": "approve", "unseen": why});
        t.looked(false);
        assert!(t.give(&unseen).is_error, "one try is not enough");
        t.looked(false);
        assert!(t.give(&json!({"decision": "approve", "unseen": "no page"})).is_error, "a reason, not a word");
        assert!(t.give(&unseen).end);
        assert_eq!(t.unseen().as_deref(), Some(why));
    }

    #[test]
    fn approve_ends_the_session() {
        let t = VerdictTool::new();
        assert_eq!(t.verdict(), None);
        let r = t.give(&json!({"decision": "approve"}));
        assert!(r.end && !r.is_error);
        assert_eq!(t.verdict(), Some(Verdict::Approve));
    }

    #[test]
    fn a_send_back_needs_reasons() {
        let t = VerdictTool::new();
        let r = t.give(&json!({"decision": "send_back", "reasons": ["  ", ""]}));
        assert!(r.is_error && !r.end);
        assert_eq!(t.verdict(), None);
        let r = t.give(&json!({"decision": "send_back", "reasons": [" The test is skipped. ", "x".repeat(5000)]}));
        assert!(r.end);
        let Some(Verdict::SendBack { reasons }) = t.verdict() else { panic!("no send-back") };
        assert_eq!(reasons[0], "The test is skipped.");
        assert_eq!(reasons[1].len(), MAX_REASON_CHARS);
    }

    /// What is worth saying and no reason to send the work back has a place of its own, and only
    /// where somebody reads it.
    #[test]
    fn who_sends_back_something_else_than_what_was_judged_is_asked_once() {
        let judge = || VerdictTool::new().about(vec!["the-test/".into()], "is it the test?".into());
        let back = |reason: &str| json!({"decision": "send_back", "reasons": ["It is slow.", reason]});
        let t = judge();
        let asked = t.give(&back("src/web.py runs no game."));
        assert!(asked.is_error && !asked.end && asked.content == "Error: is it the test?", "{asked:?}");
        assert_eq!(t.verdict(), None);
        assert!(t.give(&back("src/web.py runs no game.")).end, "it is asked once");
        assert!(judge().give(&back("the-test/a.py asks for a word nobody promised.")).end);
        assert!(judge().give(&json!({"decision": "approve"})).end);
    }

    #[test]
    fn a_remark_goes_with_either_decision_and_sends_nothing_back() {
        let offers = |t: &VerdictTool| t.spec().parameters["properties"].get("remarks").is_some();
        let t = VerdictTool::of_change(Vec::new());
        assert!(offers(&t) && !offers(&VerdictTool::of_pages(Vec::new())));
        assert!(t.give(&json!({"decision": "approve", "remarks": [" The name is odd. ", ""]})).end);
        assert_eq!((t.verdict(), t.remarks()), (Some(Verdict::Approve), vec!["The name is odd.".to_owned()]));
        let only = json!({"decision": "send_back", "remarks": ["The name is odd."]});
        assert!(t.give(&only).is_error, "a remark is no reason");
    }

    #[test]
    fn bad_input_is_an_error_the_model_can_fix() {
        let t = VerdictTool::new();
        for bad in [json!({}), json!({"decision": "maybe"}), json!({"decision": "approve", "extra": 1})] {
            let r = t.give(&bad);
            assert!(r.is_error && !r.end, "{bad}");
        }
        assert_eq!(t.verdict(), None);
        assert_eq!(t.spec().name, "verdict");
    }

    #[test]
    fn a_judge_that_is_not_the_gate_hears_whose_verdict_this_is() {
        let gate = VerdictTool::of_change(Vec::new());
        assert!(gate.spec().description.contains("on the change"), "{}", gate.spec().description);
        for role in [Role::Critic, Role::TestReviewer, Role::Doubt] {
            let tool = VerdictTool::of_pages(Vec::new()).with_role(role);
            let spec = tool.spec();
            assert!(!spec.description.contains("on the change"), "{role:?}: {}", spec.description);
            let approved = tool.give(&json!({"decision": "approve"}));
            assert_eq!(approved.content, "Approved.", "{role:?}");
        }
        let gate = VerdictTool::of_pages(Vec::new());
        assert_eq!(gate.give(&json!({"decision": "approve"})).content, "Approved. The change goes on to merge.");
    }
}
