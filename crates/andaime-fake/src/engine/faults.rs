//! The faults of one request: which of them fire, and what they make of its answer.

use super::compiled::{Compiled, CompiledRule};
use super::{Cut, Plan};
use crate::answer::Answer;
use crate::script::{Fault, FaultKind};
use std::time::Duration;

pub(super) const LAZY_TEXT: &str = "I have read the task. Shall I start now?";
const INVENTED_ROOT: &str = "/home/user/project";

/// A uniform number in [0, 1) for the `n`-th check of fault `fault` under `seed`: stateless,
/// so each fault's draws do not depend on the others'.
fn unit(seed: u64, fault: u64, n: u64) -> f64 {
    let mut x = seed ^ fault.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ n.wrapping_mul(0xD1B5_4A32_D192_ED03);
    // SplitMix64's finalizer.
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

/// The faults that fired for a request.
pub(super) struct Fired<'a>(Vec<&'a Fault>);

impl<'a> Fired<'a> {
    /// Global faults first, then those of the rule that matched. Every fault counts the request, so
    /// `every` and `on` count the same requests whatever the other faults do.
    pub(super) fn of(
        script: &'a Compiled,
        rule: Option<(usize, &'a CompiledRule)>,
        model: &str,
        global_checks: &mut [u64],
        rule_checks: &mut [Vec<u64>],
    ) -> Self {
        let mut fired: Vec<&Fault> = Vec::new();
        let global = script.faults.iter().zip(global_checks.iter_mut()).zip(0u64..);
        let own = rule.and_then(|(i, r)| Some((i, r, rule_checks.get_mut(i)?)));
        let own = own.into_iter().flat_map(|(i, r, checks)| {
            let base = (u64::try_from(i).unwrap_or(0) + 1) << 32;
            r.faults.iter().zip(checks).zip(base..)
        });
        for ((fault, checks), uid) in global.chain(own) {
            if fault.model.as_ref().is_some_and(|m| *m != model) {
                continue;
            }
            *checks += 1;
            let count = *checks;
            let fires = match (fault.probability, fault.every) {
                (Some(p), _) => unit(script.seed, uid, count) < p,
                (None, Some(every)) => count % every == 0,
                (None, None) => fault.on.contains(&count),
            };
            if fires {
                fired.push(fault);
            }
        }
        Self(fired)
    }

    /// The first one that answers with an HTTP error.
    pub(super) fn http(&self) -> Option<&'a Fault> {
        self.0.iter().copied().find(|f| f.kind.is_http())
    }

    pub(super) fn has(&self, kind: FaultKind) -> Option<&'a Fault> {
        self.0.iter().copied().find(|f| f.kind == kind)
    }

    pub(super) fn kinds(&self) -> Vec<FaultKind> {
        self.0.iter().map(|f| f.kind).collect()
    }

    /// Spoils what `answer` says. Returns whether it names invented paths now.
    pub(super) fn spoil(&self, answer: &mut Answer) -> bool {
        if let Some(f) = self.has(FaultKind::Lazy) {
            *answer = Answer {
                text: f.text.clone().unwrap_or_else(|| LAZY_TEXT.to_owned()),
                finish: "stop".into(),
                ..Answer::default()
            };
        }
        let invented = self
            .has(FaultKind::AbsolutePath)
            .is_some_and(|f| answer.invent_absolute_paths(f.prefix.as_deref().unwrap_or(INVENTED_ROOT)));
        if self.has(FaultKind::MalformedArgs).is_some() {
            answer.break_arguments();
        }
        if self.has(FaultKind::ContentFilter).is_some() {
            answer.halve();
            answer.calls.clear();
            answer.finish = "content_filter".into();
        }
        if self.has(FaultKind::Length).is_some() {
            answer.halve();
            answer.finish = "length".into();
        }
        if self.has(FaultKind::Empty).is_some() {
            *answer = Answer { finish: "stop".into(), ..Answer::default() };
        }
        invented
    }

    /// Slows down how `plan` sends its answer, or cuts it off.
    pub(super) fn hinder(&self, plan: &mut Plan) {
        if let Some(f) = self.has(FaultKind::SlowFirstToken) {
            plan.first_token = plan.first_token.max(Duration::from_millis(f.delay_ms.unwrap_or(0)));
        }
        if let Some(f) = self.has(FaultKind::TokenRate) {
            plan.tokens_per_sec = f.tokens_per_sec.unwrap_or(0.0);
        }
        if let Some(f) = self.has(FaultKind::Drop) {
            plan.cut = Some(f.after_chunks.map_or(Cut::Half, Cut::After));
        }
    }
}
