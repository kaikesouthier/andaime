//! The script compiled: its regexes built, and every value of it checked.

use super::check::{check_fault, check_reply, check_retry_after};
use crate::request::View;
use crate::script::{Cursor, Fault, Reply, Role, Rule, Script, ScriptError, StartLimit, StreamShape};
use crate::template::{BUILT_INS, Vars};
use regex::Regex;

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
pub(super) struct CompiledRule {
    pub(super) name: String,
    model: Option<String>,
    system: TextMatch,
    first_user: TextMatch,
    user: TextMatch,
    tool_result: TextMatch,
    tools: Vec<String>,
    tool_choice_required: Option<bool>,
    last_message: Option<Role>,
    turn: Option<u32>,
    pub(super) replies: Vec<Reply>,
    pub(super) cursor: Cursor,
    pub(super) cycle: bool,
    pub(super) faults: Vec<Fault>,
}

impl CompiledRule {
    pub(super) fn matches(&self, view: &View) -> Option<Vars> {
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
    pub(super) seed: u64,
    pub(crate) models: Vec<String>,
    pub(super) stream: StreamShape,
    pub(super) start_limit: Option<StartLimit>,
    pub(crate) concurrency_limit: Option<u32>,
    pub(super) faults: Vec<Fault>,
    pub(super) rules: Vec<CompiledRule>,
    pub(super) fallback: Reply,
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
