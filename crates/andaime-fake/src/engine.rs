//! The script compiled (regexes built, every value checked) and the decision for one request:
//! the start limit, the rule that matches, the faults that fire, and the answer that goes back.
//!
//! The whole decision runs under one lock with no wait inside it, so a run with the same seed
//! and the same requests in the same order fires the same faults and gives the same answers.

mod check;
mod compiled;
mod faults;
mod refusal;

pub(crate) use compiled::Compiled;
pub(crate) use refusal::{Refusal, busy, retry_after_value};

use crate::answer::{Answer, AnswerCall, chars_for};
use crate::request::View;
use crate::script::{Cursor, FaultKind, Reply, StartLimit};
use crate::stats::Outcome;
use crate::template::{self, Vars};
use compiled::CompiledRule;
use faults::Fired;
use refusal::{http_fault, rate_limited};
use std::time::Duration;
use tokio::time::Instant;

/// Where a `drop` fault cuts the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cut {
    /// After this many chunks of the answer.
    After(u32),
    /// Halfway through the answer.
    Half,
}

/// An answer and how to send it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plan {
    pub(crate) rule: Option<String>,
    pub(crate) answer: Answer,
    pub(crate) chunk_chars: usize,
    pub(crate) first_token: Duration,
    /// 0: no pacing.
    pub(crate) tokens_per_sec: f64,
    pub(crate) cut: Option<Cut>,
    pub(crate) outcome: Outcome,
    pub(crate) faults: Vec<FaultKind>,
}

#[derive(Debug)]
pub(crate) enum Decision {
    Refuse(Refusal),
    Answer(Box<Plan>),
}

/// A token bucket of request starts.
#[derive(Debug)]
struct Bucket {
    limit: StartLimit,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(limit: StartLimit, now: Instant) -> Self {
        Self { tokens: f64::from(limit.burst), limit, at: now }
    }

    /// Takes a start, or says how long until one is free.
    fn take(&mut self, now: Instant) -> Result<(), Duration> {
        let refill = now.saturating_duration_since(self.at).as_secs_f64() * self.limit.per_sec;
        self.tokens = (self.tokens + refill).min(f64::from(self.limit.burst));
        self.at = now;
        if self.tokens >= 1.0 - 1e-9 {
            self.tokens -= 1.0;
            return Ok(());
        }
        Err(Duration::try_from_secs_f64((1.0 - self.tokens) / self.limit.per_sec).unwrap_or(Duration::from_secs(1)))
    }
}

/// The compiled script and its counters.
#[derive(Debug)]
pub(crate) struct Engine {
    pub(crate) script: Compiled,
    bucket: Option<Bucket>,
    /// Per rule: its cursor and how many requests it matched.
    cursors: Vec<usize>,
    matched: Vec<u64>,
    /// How many times each global fault, and each rule's fault, was checked.
    global_checks: Vec<u64>,
    rule_checks: Vec<Vec<u64>>,
}

impl Engine {
    pub(crate) fn new(script: Compiled, now: Instant) -> Self {
        Self {
            bucket: script.start_limit.clone().map(|l| Bucket::new(l, now)),
            cursors: vec![0; script.rules.len()],
            matched: vec![0; script.rules.len()],
            global_checks: vec![0; script.faults.len()],
            rule_checks: script.rules.iter().map(|r| vec![0; r.faults.len()]).collect(),
            script,
        }
    }

    /// Decides the answer to request number `n`.
    pub(crate) fn decide(&mut self, view: &View, n: u64, now: Instant) -> Decision {
        if let Some(refusal) = self.start_limited(now) {
            return Decision::Refuse(refusal);
        }
        let script = &self.script;
        let found =
            script.rules.iter().enumerate().find_map(|(i, rule)| rule.matches(view).map(|vars| ((i, rule), vars)));
        let (rule, mut vars) = match found {
            Some((rule, vars)) => (Some(rule), vars),
            None => (None, Vars::new()),
        };
        let matched = match rule.and_then(|(i, _)| self.matched.get_mut(i)) {
            Some(count) => {
                *count += 1;
                *count
            }
            None => 0,
        };
        let rule_name = rule.map(|(_, r)| r.name.clone());
        vars.insert("model".into(), view.model.clone());
        vars.insert("turn".into(), view.turn.to_string());
        vars.insert("request".into(), n.to_string());
        vars.insert("rule".into(), rule_name.clone().unwrap_or_default());
        vars.insert("n".into(), matched.to_string());

        let fired = Fired::of(script, rule, &view.model, &mut self.global_checks, &mut self.rule_checks);
        if let Some(fault) = fired.http() {
            return Decision::Refuse(http_fault(fault, rule_name, vec![fault.kind]));
        }

        let cursor = rule.and_then(|(i, _)| self.cursors.get_mut(i));
        let at = cursor.as_ref().map_or(0, |at| **at);
        let reply = rule.and_then(|(_, r)| reply_of(r, at, view.turn)).unwrap_or(&script.fallback);
        let mut answer = render(reply, &vars, n);
        let invented = fired.spoil(&mut answer);
        if let Some(max) = view.max_tokens {
            keep_within(&mut answer, max);
        }
        let mut plan = plan_of(script, rule_name, answer, &fired);
        fired.hinder(&mut plan);
        plan.outcome = outcome_of(&plan, &fired, invented);
        if plan.outcome.is_good_turn()
            && rule.is_some_and(|(_, r)| r.cursor == Cursor::Rule)
            && let Some(cursor) = cursor
        {
            *cursor = cursor.saturating_add(1);
        }
        Decision::Answer(Box::new(plan))
    }

    /// The refusal of a request that starts too soon after those before it.
    fn start_limited(&mut self, now: Instant) -> Option<Refusal> {
        let bucket = self.bucket.as_mut()?;
        let wait = bucket.take(now).err()?;
        let secs = bucket.limit.retry_after_secs.unwrap_or_else(|| wait.as_secs_f64().ceil().max(1.0));
        Some(rate_limited(secs, false, Outcome::StartLimited, None, Vec::new()))
    }
}

/// The reply of `rule` whose turn it is: by the rule's own cursor, which is `at`, or by the
/// conversation's `turn`.
fn reply_of(rule: &CompiledRule, at: usize, turn: u32) -> Option<&Reply> {
    let at = match rule.cursor {
        Cursor::Rule => at,
        Cursor::Turn => usize::try_from(turn).unwrap_or(usize::MAX),
    };
    let last = rule.replies.len().saturating_sub(1);
    let at = if rule.cycle { at.checked_rem(rule.replies.len()).unwrap_or(0) } else { at.min(last) };
    rule.replies.get(at)
}

/// Cuts `answer` to `max` tokens, as a provider does.
fn keep_within(answer: &mut Answer, max: u32) {
    let keep = chars_for(max);
    if answer.reasoning.chars().count() + answer.text.chars().count() + args_chars(answer) > keep {
        answer.truncate(keep);
        answer.finish = "length".into();
    }
}

/// How `script` sends `answer`, before the faults that fired change that.
fn plan_of(script: &Compiled, rule: Option<String>, answer: Answer, fired: &Fired<'_>) -> Plan {
    Plan {
        rule,
        answer,
        chunk_chars: usize::try_from(script.stream.chunk_chars).unwrap_or(16),
        first_token: Duration::from_millis(script.stream.first_token_ms),
        tokens_per_sec: script.stream.tokens_per_sec,
        cut: None,
        outcome: Outcome::Ok,
        faults: fired.kinds(),
    }
}

/// What the stats call the answer of `plan`, by the worst that is wrong with it.
fn outcome_of(plan: &Plan, fired: &Fired<'_>, invented: bool) -> Outcome {
    let answer = &plan.answer;
    if plan.cut.is_some() {
        Outcome::Dropped
    } else if answer.text.is_empty() && answer.calls.is_empty() && answer.finish == "stop" {
        Outcome::Empty
    } else if answer.finish == "content_filter" {
        Outcome::ContentFilter
    } else if answer.finish == "length" {
        Outcome::Length
    } else if fired.has(FaultKind::Lazy).is_some() {
        Outcome::Lazy
    } else if fired.has(FaultKind::MalformedArgs).is_some() && !answer.calls.is_empty() {
        Outcome::MalformedArgs
    } else if invented {
        Outcome::AbsolutePath
    } else if plan.rule.is_none() {
        Outcome::Fallback
    } else {
        Outcome::Ok
    }
}

fn args_chars(answer: &Answer) -> usize {
    answer.calls.iter().map(|c| c.arguments.chars().count()).sum()
}

/// The answer a reply gives, its templates filled in.
fn render(reply: &Reply, vars: &Vars, n: u64) -> Answer {
    let calls: Vec<AnswerCall> = reply
        .calls
        .iter()
        .enumerate()
        .map(|(i, call)| AnswerCall {
            id: format!("call_{n}_{i}"),
            name: call.name.clone(),
            arguments: match (&call.arguments, &call.arguments_json) {
                (Some(value), _) => template::render_value(value, vars).to_string(),
                (None, Some(raw)) => template::render(raw, vars),
                (None, None) => "{}".to_owned(),
            },
        })
        .collect();
    let finish =
        reply.finish_reason.clone().unwrap_or_else(|| if calls.is_empty() { "stop" } else { "tool_calls" }.into());
    Answer {
        reasoning: reply.reasoning.as_deref().map(|r| template::render(r, vars)).unwrap_or_default(),
        text: reply.text.as_deref().map(|t| template::render(t, vars)).unwrap_or_default(),
        calls,
        finish,
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
