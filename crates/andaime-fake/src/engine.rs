//! The script compiled (regexes built, every value checked) and the decision for one request:
//! the start limit, the rule that matches, the faults that fire, and the answer that goes back.
//!
//! The whole decision runs under one lock with no wait inside it, so a run with the same seed
//! and the same requests in the same order fires the same faults and gives the same answers.

use crate::answer::{Answer, AnswerCall, chars_for};
use crate::request::View;
use crate::script::{Call, Cursor, Fault, FaultKind, Reply, Role, Rule, Script, ScriptError, StartLimit, StreamShape};
use crate::stats::Outcome;
use crate::template::{self, BUILT_INS, Vars};
use regex::Regex;
use serde_json::json;
use std::time::Duration;
use tokio::time::Instant;

/// Finish reasons a reply may name.
const FINISH_REASONS: &[&str] = &["stop", "tool_calls", "length", "content_filter", "function_call"];
/// The longest `Retry-After` a fault may ask for: one day.
const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;
const LAZY_TEXT: &str = "I have read the task. Shall I start now?";
const INVENTED_ROOT: &str = "/home/user/project";
const FALLBACK_TEXT: &str = "This is andaime-fake: no rule of its script matches this request.";

/// A substring and a regex one text must both match.
#[derive(Debug, Default)]
struct TextMatch {
    contains: Option<String>,
    regex: Option<Regex>,
}

impl TextMatch {
    fn new(at: &str, field: &str, contains: Option<&String>, regex: Option<&String>) -> Result<Self, ScriptError> {
        let regex = regex
            .map(|r| Regex::new(r).map_err(|e| ScriptError::invalid(format!("{at}.{field}_regex"), e.to_string())))
            .transpose()?;
        if let Some(re) = &regex
            && let Some(name) = re.capture_names().flatten().find(|n| BUILT_INS.contains(n))
        {
            return Err(ScriptError::invalid(
                format!("{at}.{field}_regex"),
                format!("the group name {name:?} is taken by a built-in value; rename the group"),
            ));
        }
        Ok(Self { contains: contains.cloned(), regex })
    }

    fn group_names(&self) -> impl Iterator<Item = &str> {
        self.regex.iter().flat_map(|re| re.capture_names().flatten())
    }

    /// Whether `text` matches, adding the regex's named groups to `vars`. A text that is not
    /// there (no tool result yet) matches only an empty matcher.
    fn matches(&self, text: Option<&str>, vars: &mut Vars) -> bool {
        if self.contains.is_none() && self.regex.is_none() {
            return true;
        }
        let Some(text) = text else { return false };
        if let Some(s) = &self.contains
            && !text.contains(s.as_str())
        {
            return false;
        }
        if let Some(re) = &self.regex {
            let Some(caps) = re.captures(text) else { return false };
            for name in re.capture_names().flatten() {
                if let Some(m) = caps.name(name) {
                    vars.insert(name.to_owned(), m.as_str().to_owned());
                }
            }
        }
        true
    }
}

#[derive(Debug)]
struct CompiledRule {
    name: String,
    model: Option<String>,
    system: TextMatch,
    first_user: TextMatch,
    user: TextMatch,
    tool_result: TextMatch,
    tools: Vec<String>,
    tool_choice_required: Option<bool>,
    last_message: Option<Role>,
    turn: Option<u32>,
    replies: Vec<Reply>,
    cursor: Cursor,
    cycle: bool,
    faults: Vec<Fault>,
}

impl CompiledRule {
    fn matches(&self, view: &View) -> Option<Vars> {
        if self.model.as_ref().is_some_and(|m| *m != view.model)
            || !self.tools.iter().all(|t| view.tools.contains(t))
            || self.tool_choice_required.is_some_and(|r| r != view.forced)
            || self.last_message.is_some_and(|r| Some(r) != view.last_role)
            || self.turn.is_some_and(|t| t != view.turn)
        {
            return None;
        }
        let mut vars = Vars::new();
        let all = self.system.matches(Some(&view.system), &mut vars)
            && self.first_user.matches(view.first_user.as_deref(), &mut vars)
            && self.user.matches(view.last_user.as_deref(), &mut vars)
            && self.tool_result.matches(view.last_tool.as_deref(), &mut vars);
        all.then_some(vars)
    }
}

/// A validated script.
#[derive(Debug)]
pub(crate) struct Compiled {
    seed: u64,
    pub(crate) models: Vec<String>,
    stream: StreamShape,
    start_limit: Option<StartLimit>,
    pub(crate) concurrency_limit: Option<u32>,
    faults: Vec<Fault>,
    rules: Vec<CompiledRule>,
    fallback: Reply,
}

impl Compiled {
    pub(crate) fn new(script: &Script) -> Result<Self, ScriptError> {
        let s = &script.stream;
        if s.chunk_chars == 0 {
            return Err(ScriptError::invalid("stream.chunk_chars", "must be at least 1"));
        }
        if !(s.tokens_per_sec.is_finite() && s.tokens_per_sec >= 0.0) {
            return Err(ScriptError::invalid("stream.tokens_per_sec", "must be a finite number, 0 or more"));
        }
        if let Some(limit) = &script.start_limit {
            if !(limit.per_sec.is_finite() && limit.per_sec > 0.0) {
                return Err(ScriptError::invalid("start_limit.per_sec", "must be greater than 0"));
            }
            if limit.burst == 0 {
                return Err(ScriptError::invalid("start_limit.burst", "must be at least 1"));
            }
            if let Some(secs) = limit.retry_after_secs {
                check_retry_after("start_limit.retry_after_secs", secs)?;
            }
        }
        if script.concurrency_limit == Some(0) {
            return Err(ScriptError::invalid("concurrency_limit", "must be at least 1"));
        }
        if let Some(i) = script.models.iter().position(|m| m.trim().is_empty()) {
            return Err(ScriptError::invalid(format!("models[{i}]"), "must not be empty"));
        }
        for (i, fault) in script.faults.iter().enumerate() {
            check_fault(&format!("fault[{i}]"), fault)?;
        }
        let mut rules = Vec::with_capacity(script.rules.len());
        for (i, rule) in script.rules.iter().enumerate() {
            if rule.name.trim().is_empty() {
                return Err(ScriptError::invalid(format!("rule[{i}].name"), "must not be empty"));
            }
            if let Some(first) = script.rules.iter().take(i).position(|r| r.name == rule.name) {
                return Err(ScriptError::invalid(
                    format!("rule[{i}].name"),
                    format!("{:?} is already the name of rule[{first}]", rule.name),
                ));
            }
            rules.push(compile_rule(&format!("rule[{i}] {:?}", rule.name), rule)?);
        }
        let fallback = script.fallback.clone().unwrap_or_else(|| Reply::text(FALLBACK_TEXT));
        let built_ins: Vec<String> = BUILT_INS.iter().map(|s| (*s).to_owned()).collect();
        check_reply("fallback", &fallback, &built_ins)?;
        Ok(Self {
            seed: script.seed,
            models: script.models.clone(),
            stream: script.stream.clone(),
            start_limit: script.start_limit.clone(),
            concurrency_limit: script.concurrency_limit,
            faults: script.faults.clone(),
            rules,
            fallback,
        })
    }

    /// The models `GET /v1/models` lists: the script's `models`, else those its rules name.
    pub(crate) fn listed_models(&self) -> Vec<String> {
        if !self.models.is_empty() {
            return self.models.clone();
        }
        let mut names: Vec<String> = Vec::new();
        for model in self.rules.iter().filter_map(|r| r.model.as_ref()) {
            if !names.contains(model) {
                names.push(model.clone());
            }
        }
        names
    }

    pub(crate) fn rules(&self) -> usize {
        self.rules.len()
    }

    pub(crate) fn faults(&self) -> usize {
        self.faults.len() + self.rules.iter().map(|r| r.faults.len()).sum::<usize>()
    }
}

fn compile_rule(at: &str, rule: &Rule) -> Result<CompiledRule, ScriptError> {
    let system = TextMatch::new(at, "system", rule.system.as_ref(), rule.system_regex.as_ref())?;
    let first_user = TextMatch::new(at, "first_user", rule.first_user.as_ref(), rule.first_user_regex.as_ref())?;
    let user = TextMatch::new(at, "user", rule.user.as_ref(), rule.user_regex.as_ref())?;
    let tool_result = TextMatch::new(at, "tool_result", rule.tool_result.as_ref(), rule.tool_result_regex.as_ref())?;
    if rule.replies.is_empty() {
        return Err(ScriptError::invalid(at, "has no reply: add a [[rule.reply]]"));
    }
    let mut known: Vec<String> = BUILT_INS.iter().map(|s| (*s).to_owned()).collect();
    let groups = [&system, &first_user, &user, &tool_result].into_iter().flat_map(TextMatch::group_names);
    for name in groups {
        if !known.iter().any(|k| k == name) {
            known.push(name.to_owned());
        }
    }
    for (i, reply) in rule.replies.iter().enumerate() {
        check_reply(&format!("{at}.reply[{i}]"), reply, &known)?;
    }
    for (i, fault) in rule.faults.iter().enumerate() {
        check_fault(&format!("{at}.fault[{i}]"), fault)?;
    }
    Ok(CompiledRule {
        name: rule.name.clone(),
        model: rule.model.clone(),
        system,
        first_user,
        user,
        tool_result,
        tools: rule.tools.clone(),
        tool_choice_required: rule.tool_choice_required,
        last_message: rule.last_message,
        turn: rule.turn,
        replies: rule.replies.clone(),
        cursor: rule.cursor,
        cycle: rule.cycle,
        faults: rule.faults.clone(),
    })
}

fn check_reply(at: &str, reply: &Reply, known: &[String]) -> Result<(), ScriptError> {
    let bad = |field: &str, problem: String| ScriptError::invalid(format!("{at}.{field}"), problem);
    for (field, value) in [("reasoning", &reply.reasoning), ("text", &reply.text)] {
        if let Some(v) = value {
            template::check(v, known).map_err(|e| bad(field, e))?;
        }
    }
    if let Some(reason) = &reply.finish_reason
        && !FINISH_REASONS.contains(&reason.as_str())
    {
        return Err(bad("finish_reason", format!("must be one of {}", FINISH_REASONS.join(", "))));
    }
    for (i, call) in reply.calls.iter().enumerate() {
        check_call(&format!("{at}.call[{i}]"), call, known)?;
    }
    Ok(())
}

fn check_call(at: &str, call: &Call, known: &[String]) -> Result<(), ScriptError> {
    let bad = |field: &str, problem: String| ScriptError::invalid(format!("{at}.{field}"), problem);
    if call.name.trim().is_empty() {
        return Err(bad("name", "must not be empty".into()));
    }
    match (&call.arguments, &call.arguments_json) {
        (Some(_), Some(_)) => Err(bad("arguments", "set arguments or arguments_json, not both".into())),
        (Some(value), None) => {
            if !value.is_object() {
                return Err(bad("arguments", "must be a table (a JSON object)".into()));
            }
            template::check_value(value, known).map_err(|e| bad("arguments", e))
        }
        (None, Some(raw)) => template::check(raw, known).map_err(|e| bad("arguments_json", e)),
        (None, None) => Ok(()),
    }
}

fn check_retry_after(at: &str, secs: f64) -> Result<(), ScriptError> {
    if secs.is_finite() && (0.0..=MAX_RETRY_AFTER_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScriptError::invalid(at, format!("must be between 0 and {MAX_RETRY_AFTER_SECS} seconds")))
    }
}

fn check_fault(at: &str, f: &Fault) -> Result<(), ScriptError> {
    use FaultKind as K;
    let bad = |field: &str, problem: &str| ScriptError::invalid(format!("{at}.{field}"), problem);
    let triggers =
        usize::from(f.probability.is_some()) + usize::from(f.every.is_some()) + usize::from(!f.on.is_empty());
    if triggers != 1 {
        return Err(ScriptError::invalid(at, "set exactly one of probability, every and on"));
    }
    if let Some(p) = f.probability
        && !(0.0..=1.0).contains(&p)
    {
        return Err(bad("probability", "must be between 0 and 1"));
    }
    if f.every == Some(0) {
        return Err(bad("every", "must be at least 1"));
    }
    if f.on.contains(&0) {
        return Err(bad("on", "counts from 1: the first request is 1"));
    }
    let params: [(&str, bool, &[FaultKind]); 10] = [
        ("retry_after_secs", f.retry_after_secs.is_some(), &[K::RateLimit, K::ModelLimit]),
        ("retry_after_date", f.retry_after_date, &[K::RateLimit, K::ModelLimit]),
        ("status", f.status.is_some(), &[K::HttpError]),
        ("html", f.html, &[K::HttpError]),
        ("message", f.message.is_some(), &[K::HttpError]),
        ("text", f.text.is_some(), &[K::Lazy]),
        ("after_chunks", f.after_chunks.is_some(), &[K::Drop]),
        ("delay_ms", f.delay_ms.is_some(), &[K::SlowFirstToken]),
        ("tokens_per_sec", f.tokens_per_sec.is_some(), &[K::TokenRate]),
        ("prefix", f.prefix.is_some(), &[K::AbsolutePath]),
    ];
    for (field, set, kinds) in params {
        if set && !kinds.contains(&f.kind) {
            return Err(ScriptError::invalid(
                format!("{at}.{field}"),
                format!("is not a parameter of kind = {:?}", f.kind.name()),
            ));
        }
    }
    if let Some(secs) = f.retry_after_secs {
        check_retry_after(&format!("{at}.retry_after_secs"), secs)?;
    }
    match f.kind {
        K::HttpError if !f.status.is_some_and(|s| (400..600).contains(&s)) => {
            Err(bad("status", "kind = \"http_error\" needs a status from 400 to 599"))
        }
        K::SlowFirstToken if f.delay_ms.is_none() => Err(bad("delay_ms", "kind = \"slow_first_token\" needs delay_ms")),
        K::TokenRate if !f.tokens_per_sec.is_some_and(|r| r.is_finite() && r > 0.0) => {
            Err(bad("tokens_per_sec", "kind = \"token_rate\" needs tokens_per_sec greater than 0"))
        }
        K::AbsolutePath if f.prefix.as_ref().is_some_and(|p| !p.starts_with('/')) => {
            Err(bad("prefix", "must be an absolute path, starting with /"))
        }
        _ => Ok(()),
    }
}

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

/// The `Retry-After` of a 429.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RetryAfter {
    pub(crate) secs: f64,
    /// As an HTTP date rather than seconds.
    pub(crate) date: bool,
}

/// An HTTP error answer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<RetryAfter>,
    pub(crate) html: bool,
    pub(crate) body: String,
    pub(crate) outcome: Outcome,
    pub(crate) rule: Option<String>,
    pub(crate) faults: Vec<FaultKind>,
}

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
        if let Some(bucket) = &mut self.bucket
            && let Err(wait) = bucket.take(now)
        {
            let secs = bucket.limit.retry_after_secs.unwrap_or_else(|| wait.as_secs_f64().ceil().max(1.0));
            return Decision::Refuse(rate_limited(secs, false, Outcome::StartLimited, None, Vec::new()));
        }
        let script = &self.script;
        let found = script.rules.iter().enumerate().find_map(|(i, r)| r.matches(view).map(|vars| (i, vars)));
        let (index, mut vars) = match found {
            Some((i, vars)) => (Some(i), vars),
            None => (None, Vars::new()),
        };
        let rule = index.and_then(|i| script.rules.get(i));
        let matched = match index.and_then(|i| self.matched.get_mut(i)) {
            Some(count) => {
                *count += 1;
                *count
            }
            None => 0,
        };
        let rule_name = rule.map(|r| r.name.clone());
        vars.insert("model".into(), view.model.clone());
        vars.insert("turn".into(), view.turn.to_string());
        vars.insert("request".into(), n.to_string());
        vars.insert("rule".into(), rule_name.clone().unwrap_or_default());
        vars.insert("n".into(), matched.to_string());

        // Global faults first, then the rule's. Every fault counts the request, so `every`
        // and `on` count the same requests whatever the other faults do; the first HTTP fault
        // that fires answers.
        let mut fired: Vec<&Fault> = Vec::new();
        let global = script.faults.iter().zip(self.global_checks.iter_mut()).zip(0u64..);
        let own = index.and_then(|i| script.rules.get(i).zip(self.rule_checks.get_mut(i)));
        let own = own.into_iter().flat_map(|(r, checks)| {
            let base = (u64::try_from(index.unwrap_or(0)).unwrap_or(0) + 1) << 32;
            r.faults.iter().zip(checks).zip(base..)
        });
        for ((fault, checks), uid) in global.chain(own) {
            if fault.model.as_ref().is_some_and(|m| *m != view.model) {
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
        if let Some(fault) = fired.iter().find(|f| f.kind.is_http()) {
            return Decision::Refuse(http_fault(fault, rule_name, vec![fault.kind]));
        }

        let reply = match rule {
            Some(r) => {
                let at = match r.cursor {
                    Cursor::Rule => index.and_then(|i| self.cursors.get(i)).copied().unwrap_or(0),
                    Cursor::Turn => usize::try_from(view.turn).unwrap_or(usize::MAX),
                };
                let last = r.replies.len().saturating_sub(1);
                let at = if r.cycle { at.checked_rem(r.replies.len()).unwrap_or(0) } else { at.min(last) };
                r.replies.get(at).unwrap_or(&script.fallback)
            }
            None => &script.fallback,
        };
        let mut answer = render(reply, &vars, n);
        let mut plan = Plan {
            rule: rule_name,
            answer: Answer::default(),
            chunk_chars: usize::try_from(script.stream.chunk_chars).unwrap_or(16),
            first_token: Duration::from_millis(script.stream.first_token_ms),
            tokens_per_sec: script.stream.tokens_per_sec,
            cut: None,
            outcome: Outcome::Ok,
            faults: fired.iter().map(|f| f.kind).collect(),
        };
        let has = |kind: FaultKind| fired.iter().find(|f| f.kind == kind);
        if let Some(f) = has(FaultKind::Lazy) {
            answer = Answer {
                text: f.text.clone().unwrap_or_else(|| LAZY_TEXT.to_owned()),
                finish: "stop".into(),
                ..Answer::default()
            };
        }
        let invented = has(FaultKind::AbsolutePath)
            .is_some_and(|f| answer.invent_absolute_paths(f.prefix.as_deref().unwrap_or(INVENTED_ROOT)));
        if has(FaultKind::MalformedArgs).is_some() {
            answer.break_arguments();
        }
        if has(FaultKind::ContentFilter).is_some() {
            answer.halve();
            answer.calls.clear();
            answer.finish = "content_filter".into();
        }
        if has(FaultKind::Length).is_some() {
            answer.halve();
            answer.finish = "length".into();
        }
        if has(FaultKind::Empty).is_some() {
            answer = Answer { finish: "stop".into(), ..Answer::default() };
        }
        if let Some(max) = view.max_tokens {
            let keep = chars_for(max);
            if answer.reasoning.chars().count() + answer.text.chars().count() + args_chars(&answer) > keep {
                answer.truncate(keep);
                answer.finish = "length".into();
            }
        }
        if let Some(f) = has(FaultKind::SlowFirstToken) {
            plan.first_token = plan.first_token.max(Duration::from_millis(f.delay_ms.unwrap_or(0)));
        }
        if let Some(f) = has(FaultKind::TokenRate) {
            plan.tokens_per_sec = f.tokens_per_sec.unwrap_or(0.0);
        }
        if let Some(f) = has(FaultKind::Drop) {
            plan.cut = Some(f.after_chunks.map_or(Cut::Half, Cut::After));
        }
        plan.outcome = if plan.cut.is_some() {
            Outcome::Dropped
        } else if answer.text.is_empty() && answer.calls.is_empty() && answer.finish == "stop" {
            Outcome::Empty
        } else if answer.finish == "content_filter" {
            Outcome::ContentFilter
        } else if answer.finish == "length" {
            Outcome::Length
        } else if has(FaultKind::Lazy).is_some() {
            Outcome::Lazy
        } else if has(FaultKind::MalformedArgs).is_some() && !answer.calls.is_empty() {
            Outcome::MalformedArgs
        } else if invented {
            Outcome::AbsolutePath
        } else if rule.is_none() {
            Outcome::Fallback
        } else {
            Outcome::Ok
        };
        if plan.outcome.is_good_turn()
            && rule.is_some_and(|r| r.cursor == Cursor::Rule)
            && let Some(cursor) = index.and_then(|i| self.cursors.get_mut(i))
        {
            *cursor = cursor.saturating_add(1);
        }
        plan.answer = answer;
        Decision::Answer(Box::new(plan))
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

/// The 429 a provider sends past its rate limit.
fn rate_limited(secs: f64, date: bool, outcome: Outcome, rule: Option<String>, faults: Vec<FaultKind>) -> Refusal {
    let body = json!({"error": {
        "message": format!("Rate limit reached for requests. Please try again in {secs}s."),
        "type": "requests",
        "param": null,
        "code": "rate_limit_exceeded",
    }});
    Refusal {
        status: 429,
        retry_after: Some(RetryAfter { secs, date }),
        html: false,
        body: body.to_string(),
        outcome,
        rule,
        faults,
    }
}

/// The 429 for too many requests in flight.
pub(crate) fn busy() -> Refusal {
    let body = json!({"error": {
        "message": "Too many concurrent requests for this account. Please try again later.",
        "type": "requests",
        "param": null,
        "code": "concurrency_limit_exceeded",
    }});
    Refusal {
        status: 429,
        retry_after: Some(RetryAfter { secs: 1.0, date: false }),
        html: false,
        body: body.to_string(),
        outcome: Outcome::Busy,
        rule: None,
        faults: Vec::new(),
    }
}

fn http_fault(fault: &Fault, rule: Option<String>, faults: Vec<FaultKind>) -> Refusal {
    let secs = fault.retry_after_secs.unwrap_or(1.0);
    match fault.kind {
        FaultKind::ModelLimit => {
            let body = json!({"error": {
                "message": "This model's shared usage limit is temporarily reached. This is short-lived: retry shortly or use another model.",
                "type": "rate_limit_error",
                "param": null,
                "code": "provider_usage_limit_exceeded",
            }});
            Refusal {
                status: 429,
                retry_after: Some(RetryAfter { secs, date: fault.retry_after_date }),
                html: false,
                body: body.to_string(),
                outcome: Outcome::ModelLimited,
                rule,
                faults,
            }
        }
        FaultKind::HttpError => {
            let status = fault.status.unwrap_or(500);
            let (default, kind) = match status {
                500 => ("The server had an error while processing your request. Sorry about that!", "server_error"),
                502 => ("Bad gateway.", "server_error"),
                503 => ("The engine is currently overloaded, please try again later.", "server_error"),
                504 => ("Gateway timeout.", "server_error"),
                _ => ("The request failed.", "invalid_request_error"),
            };
            let message = fault.message.clone().unwrap_or_else(|| default.to_owned());
            let body = if fault.html {
                error_page(status, &message)
            } else {
                json!({"error": {"message": message, "type": kind, "param": null, "code": null}}).to_string()
            };
            Refusal { status, retry_after: None, html: fault.html, body, outcome: Outcome::HttpError, rule, faults }
        }
        _ => rate_limited(secs, fault.retry_after_date, Outcome::RateLimited, rule, faults),
    }
}

/// A proxy's error page, like Cloudflare's: the client keeps only its title.
fn error_page(status: u16, message: &str) -> String {
    let reason = match status {
        500 => "Internal server error",
        502 => "Bad gateway",
        503 => "Service unavailable",
        504 => "Gateway time-out",
        _ => "Error",
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>fake.andaime.test | {status}: {reason}</title>\n</head>\n<body>\n\
         <h1>{reason}</h1>\n<p>Error code {status}</p>\n<p>{message}</p>\n\
         <p>andaime-fake imitates a proxy's error page here.</p>\n</body>\n</html>\n"
    )
}

/// `Retry-After` as the header carries it: whole seconds when whole.
pub(crate) fn retry_after_value(retry: RetryAfter, now: std::time::SystemTime) -> String {
    if retry.date {
        let at = now + Duration::try_from_secs_f64(retry.secs.ceil()).unwrap_or(Duration::ZERO);
        return httpdate::fmt_http_date(at);
    }
    if retry.secs.fract() == 0.0 { format!("{:.0}", retry.secs) } else { format!("{}", retry.secs) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::Fault;
    use serde_json::Value;

    fn view(user: &str) -> View {
        View {
            model: "m".into(),
            system: "You are the planner.".into(),
            last_user: Some(user.into()),
            last_role: Some(Role::User),
            stream: true,
            include_usage: true,
            ..View::default()
        }
    }

    fn engine(script: &Script) -> Engine {
        Engine::new(Compiled::new(script).unwrap(), Instant::now())
    }

    fn plan(decision: Decision) -> Plan {
        match decision {
            Decision::Answer(plan) => *plan,
            Decision::Refuse(r) => panic!("refused: {r:?}"),
        }
    }

    fn refusal(decision: Decision) -> Refusal {
        match decision {
            Decision::Refuse(r) => r,
            Decision::Answer(plan) => panic!("answered: {plan:?}"),
        }
    }

    #[test]
    fn the_first_matching_rule_answers_with_templates_filled_in() {
        let mut rule =
            Rule::new("task").reply(Reply::text("Doing {{task}} on {{model}}, turn {{turn}}, request {{request}}."));
        rule.user_regex = Some(r"Task (?P<task>T-\d+)".into());
        let mut script =
            Script { rules: vec![rule, Rule::new("any").reply(Reply::text("other"))], ..Script::default() };
        script.rules[1].system = Some("planner".into());
        let mut e = engine(&script);
        let p = plan(e.decide(&view("Task T-42, please"), 7, Instant::now()));
        assert_eq!(p.rule.as_deref(), Some("task"));
        assert_eq!(p.answer.text, "Doing T-42 on m, turn 0, request 7.");
        assert_eq!(p.answer.finish, "stop");
        let p = plan(e.decide(&view("no task here"), 8, Instant::now()));
        assert_eq!((p.rule.as_deref(), p.answer.text.as_str()), (Some("any"), "other"));
    }

    #[test]
    fn every_matcher_must_hold() {
        let mut rule = Rule::new("r").reply(Reply::text("x"));
        rule.tools = vec!["add_tasks".into()];
        rule.tool_choice_required = Some(true);
        rule.last_message = Some(Role::Tool);
        rule.turn = Some(2);
        rule.tool_result = Some("PASSED".into());
        rule.model = Some("m".into());
        let script = Script { rules: vec![rule], ..Script::default() };
        let mut e = engine(&script);
        let mut v = View {
            tools: vec!["read".into(), "add_tasks".into()],
            forced: true,
            last_role: Some(Role::Tool),
            turn: 2,
            last_tool: Some("3 PASSED".into()),
            ..view("u")
        };
        assert_eq!(plan(e.decide(&v, 1, Instant::now())).outcome, Outcome::Ok);
        let changes: [fn(&mut View); 6] = [
            |v: &mut View| v.tools.clear(),
            |v: &mut View| v.forced = false,
            |v: &mut View| v.last_role = Some(Role::User),
            |v: &mut View| v.turn = 1,
            |v: &mut View| v.last_tool = None,
            |v: &mut View| v.model = "other".into(),
        ];
        for change in changes {
            let mut changed = v.clone();
            change(&mut changed);
            assert_eq!(plan(e.decide(&changed, 1, Instant::now())).outcome, Outcome::Fallback, "{changed:?}");
        }
        v.last_tool = Some("FAILED".into());
        assert_eq!(plan(e.decide(&v, 1, Instant::now())).outcome, Outcome::Fallback);
    }

    #[test]
    fn the_rule_cursor_moves_on_good_turns_only() {
        let rule = Rule::new("seq")
            .reply(Reply::text("one"))
            .reply(Reply::text("two"))
            .fault(Fault::new(FaultKind::Lazy).on([2]));
        let mut e = engine(&Script { rules: vec![rule], ..Script::default() });
        let texts: Vec<String> = (1..=4).map(|n| plan(e.decide(&view("u"), n, Instant::now())).answer.text).collect();
        assert_eq!(texts, ["one", LAZY_TEXT, "two", "two"], "the lazy turn is redone, and the last reply repeats");

        let mut cycling = Rule::new("cycle").reply(Reply::text("a")).reply(Reply::text("b"));
        cycling.cycle = true;
        let mut e = engine(&Script { rules: vec![cycling], ..Script::default() });
        let texts: Vec<String> = (1..=3).map(|n| plan(e.decide(&view("u"), n, Instant::now())).answer.text).collect();
        assert_eq!(texts, ["a", "b", "a"]);
    }

    #[test]
    fn the_turn_cursor_follows_each_conversation() {
        let mut rule = Rule::new("turns").reply(Reply::text("first")).reply(Reply::text("second"));
        rule.cursor = Cursor::Turn;
        let mut e = engine(&Script { rules: vec![rule], ..Script::default() });
        let at = |turn| View { turn, ..view("u") };
        let mut texts = Vec::new();
        for turn in [0, 0, 1, 5] {
            texts.push(plan(e.decide(&at(turn), 1, Instant::now())).answer.text);
        }
        assert_eq!(texts, ["first", "first", "second", "second"]);
    }

    #[test]
    fn faults_fire_on_their_sequence_and_http_faults_refuse() {
        let script = Script {
            faults: vec![Fault::new(FaultKind::RateLimit).every(3), Fault::http(502).on([4])],
            rules: vec![Rule::new("r").reply(Reply::text("x"))],
            ..Script::default()
        };
        let mut e = engine(&script);
        let outcomes: Vec<Outcome> = (1..=6)
            .map(|n| match e.decide(&view("u"), n, Instant::now()) {
                Decision::Answer(p) => p.outcome,
                Decision::Refuse(r) => r.outcome,
            })
            .collect();
        let (ok, limited, error) = (Outcome::Ok, Outcome::RateLimited, Outcome::HttpError);
        assert_eq!(outcomes, [ok, ok, limited, error, ok, limited]);
    }

    #[test]
    fn a_fault_for_one_model_ignores_the_others() {
        let mut fault = Fault::new(FaultKind::ModelLimit).every(1);
        fault.model = Some("big".into());
        let script = Script { faults: vec![fault], ..Script::default() };
        let mut e = engine(&script);
        assert_eq!(plan(e.decide(&view("u"), 1, Instant::now())).outcome, Outcome::Fallback);
        let big = View { model: "big".into(), ..view("u") };
        let r = refusal(e.decide(&big, 2, Instant::now()));
        assert_eq!((r.status, r.outcome), (429, Outcome::ModelLimited));
        assert!(r.body.contains("provider_usage_limit_exceeded"));
    }

    #[test]
    fn the_same_seed_fires_the_same_faults() {
        let run = |seed| {
            let script = Script {
                seed,
                faults: vec![
                    Fault::new(FaultKind::RateLimit).probability(0.3),
                    Fault::new(FaultKind::Lazy).probability(0.3),
                ],
                ..Script::default()
            };
            let mut e = engine(&script);
            (1..=200)
                .map(|n| match e.decide(&view("u"), n, Instant::now()) {
                    Decision::Answer(p) => p.outcome,
                    Decision::Refuse(r) => r.outcome,
                })
                .collect::<Vec<_>>()
        };
        let a = run(1);
        assert_eq!(a, run(1));
        assert_ne!(a, run(2));
        let limited = a.iter().filter(|o| **o == Outcome::RateLimited).count();
        assert!((40..=80).contains(&limited), "about 30% of 200: {limited}");
    }

    #[test]
    fn answer_faults_bend_the_answer() {
        let reply = Reply::text("Writing it now, as asked.")
            .and_call("write", serde_json::json!({"path": "app.py", "content": "x = 1"}));
        let with = |kind: FaultKind| {
            let script = Script {
                rules: vec![Rule::new("w").reply(reply.clone()).fault(Fault::new(kind).every(1))],
                ..Script::default()
            };
            plan(engine(&script).decide(&view("u"), 1, Instant::now()))
        };
        let p = with(FaultKind::Empty);
        assert_eq!((p.outcome, p.answer.text.as_str(), p.answer.calls.len()), (Outcome::Empty, "", 0));
        let p = with(FaultKind::Lazy);
        assert_eq!((p.outcome, p.answer.calls.len(), p.answer.finish.as_str()), (Outcome::Lazy, 0, "stop"));
        let p = with(FaultKind::AbsolutePath);
        assert_eq!(p.outcome, Outcome::AbsolutePath);
        assert!(p.answer.calls[0].arguments.contains("\"/home/user/project/app.py\""), "{:?}", p.answer.calls);
        let p = with(FaultKind::MalformedArgs);
        assert_eq!(p.outcome, Outcome::MalformedArgs);
        assert!(serde_json::from_str::<Value>(&p.answer.calls[0].arguments).is_err());
        let p = with(FaultKind::Length);
        assert_eq!((p.outcome, p.answer.finish.as_str()), (Outcome::Length, "length"));
        let p = with(FaultKind::ContentFilter);
        assert_eq!((p.outcome, p.answer.calls.len()), (Outcome::ContentFilter, 0));
        let p = with(FaultKind::Drop);
        assert_eq!((p.outcome, p.cut), (Outcome::Dropped, Some(Cut::Half)));
    }

    #[test]
    fn max_tokens_cuts_the_answer_with_finish_length() {
        let script = Script { rules: vec![Rule::new("long").reply(Reply::text("x".repeat(100)))], ..Script::default() };
        let v = View { max_tokens: Some(5), ..view("u") };
        let p = plan(engine(&script).decide(&v, 1, Instant::now()));
        assert_eq!((p.answer.text.len(), p.answer.finish.as_str(), p.outcome), (20, "length", Outcome::Length));
    }

    #[test]
    fn the_start_limit_refuses_past_its_bucket() {
        let script = Script {
            start_limit: Some(StartLimit { per_sec: 2.0, burst: 1, retry_after_secs: None }),
            ..Script::default()
        };
        let start = Instant::now();
        let mut e = Engine::new(Compiled::new(&script).unwrap(), start);
        assert!(matches!(e.decide(&view("u"), 1, start), Decision::Answer(_)));
        let r = refusal(e.decide(&view("u"), 2, start + Duration::from_millis(100)));
        assert_eq!((r.status, r.outcome), (429, Outcome::StartLimited));
        assert_eq!(r.retry_after, Some(RetryAfter { secs: 1.0, date: false }));
        assert!(matches!(e.decide(&view("u"), 3, start + Duration::from_millis(500)), Decision::Answer(_)));
    }

    #[test]
    fn retry_after_as_seconds_or_a_date() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(retry_after_value(RetryAfter { secs: 2.0, date: false }, now), "2");
        assert_eq!(retry_after_value(RetryAfter { secs: 0.5, date: false }, now), "0.5");
        assert_eq!(retry_after_value(RetryAfter { secs: 10.0, date: true }, now), "Sun, 06 Nov 1994 08:49:47 GMT");
    }

    #[test]
    fn an_html_error_page_has_a_title() {
        let mut fault = Fault::http(502).every(1);
        fault.html = true;
        let r =
            refusal(engine(&Script { faults: vec![fault], ..Script::default() }).decide(&view("u"), 1, Instant::now()));
        assert!(r.html && r.body.contains("<title>fake.andaime.test | 502: Bad gateway</title>"), "{}", r.body);
    }
}
