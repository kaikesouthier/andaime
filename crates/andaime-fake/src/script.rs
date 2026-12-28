//! The script: what the fake answers, and how it misbehaves. Written in TOML (or JSON for
//! `POST /fake/script`), or built in code.
//!
//! ```toml
//! seed = 7
//! models = ["fake-large"]
//!
//! [[rule]]
//! name = "builder"
//! user_regex = 'Task (?P<task>T-\d+)'
//! [[rule.reply]]
//! text = "Writing the file for {{task}}."
//! [[rule.reply.call]]
//! name = "write"
//! arguments = { path = "app.py", content = "print('{{task}}')\n" }
//!
//! [[fault]]
//! kind = "rate_limit"
//! every = 5
//! ```
//!
//! Parsing is strict: an unknown key is an error that names it. [`Script::validate`] then
//! checks the whole script (regexes, templates, fault parameters) and names the rule or fault
//! a problem is in.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Why a script was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScriptError {
    /// The text is not TOML (or JSON) of this schema. The message has the line and the key.
    #[error("the script does not parse: {0}")]
    Parse(String),
    /// A value is wrong. `at` names it: `rule[2] "builder".user_regex`, `fault[0].every`.
    #[error("{at}: {problem}")]
    Invalid { at: String, problem: String },
}

impl ScriptError {
    pub(crate) fn invalid(at: impl Into<String>, problem: impl Into<String>) -> Self {
        Self::Invalid { at: at.into(), problem: problem.into() }
    }
}

/// A whole script.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Script {
    /// Seed for the faults that fire by probability. The same seed and the same requests, in
    /// the same order, fire the same faults.
    pub seed: u64,
    /// The models `GET /v1/models` lists. When not empty, a request for another model gets a
    /// 404 `model_not_found`, as from a real provider.
    pub models: Vec<String>,
    /// How answers stream.
    pub stream: StreamShape,
    /// A limit on request starts per second, like a provider account's; past it, 429.
    pub start_limit: Option<StartLimit>,
    /// Requests in flight at once; past it, 429 `concurrency_limit_exceeded`. The server's own
    /// bound (`FakeOptions::max_streams`) applies too.
    pub concurrency_limit: Option<u32>,
    /// Faults for every request, checked before the matching rule's own faults.
    #[serde(rename = "fault")]
    pub faults: Vec<Fault>,
    /// Rules, matched in order; the first that matches answers.
    #[serde(rename = "rule")]
    pub rules: Vec<Rule>,
    /// The answer when no rule matches. Default: a short text that says so.
    pub fallback: Option<Reply>,
}

impl Script {
    /// Parses a TOML script and validates it.
    ///
    /// # Errors
    /// The text does not parse, or the script is not valid.
    pub fn from_toml(text: &str) -> Result<Self, ScriptError> {
        let script: Self = toml::from_str(text).map_err(|e| ScriptError::Parse(e.to_string()))?;
        script.validate()?;
        Ok(script)
    }

    /// Parses a JSON script (the same schema) and validates it.
    ///
    /// # Errors
    /// The text does not parse, or the script is not valid.
    pub fn from_json(text: &str) -> Result<Self, ScriptError> {
        let script: Self = serde_json::from_str(text).map_err(|e| ScriptError::Parse(e.to_string()))?;
        script.validate()?;
        Ok(script)
    }

    /// Checks every rule, reply, template and fault.
    ///
    /// # Errors
    /// The first problem, naming where it is.
    pub fn validate(&self) -> Result<(), ScriptError> {
        crate::engine::Compiled::new(self).map(drop)
    }
}

/// How answers stream: chunk size and pacing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StreamShape {
    /// Characters of text or of tool-call arguments per chunk. Default 16.
    pub chunk_chars: u32,
    /// Wait before the first chunk, in milliseconds. Default 0.
    pub first_token_ms: u64,
    /// Output tokens per second (a token is 4 characters); 0 sends as fast as possible.
    /// Default 0.
    pub tokens_per_sec: f64,
}

impl Default for StreamShape {
    fn default() -> Self {
        Self { chunk_chars: 16, first_token_ms: 0, tokens_per_sec: 0.0 }
    }
}

/// A start-rate limit: a token bucket of request starts, refilled at `per_sec`, holding at
/// most `burst`. A request that finds it empty gets a 429 `rate_limit_exceeded`. A
/// provider that allows two starts a second per account: `per_sec = 2`, `burst = 1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartLimit {
    pub per_sec: f64,
    #[serde(default = "one")]
    pub burst: u32,
    /// The `Retry-After` of the 429, in seconds. Default: the time until the next start is
    /// allowed, rounded up to a whole second.
    #[serde(default)]
    pub retry_after_secs: Option<f64>,
}

fn one() -> u32 {
    1
}

/// The role of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Which reply of a rule's list answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cursor {
    /// One cursor for the rule: it moves on each time the rule's reply reaches the client as a
    /// good turn. After a fault that makes the agent redo the turn (an HTTP error, an empty,
    /// lazy, dropped, cut or filtered answer) the same reply comes again.
    #[default]
    Rule,
    /// The reply whose position is the number of assistant messages in the request, so every
    /// conversation walks the list on its own.
    Turn,
}

/// One rule: what it matches and what it answers. Every matcher that is set must match.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Unique; it names the rule in errors, logs and stats.
    pub name: String,
    /// The request's model, exactly.
    #[serde(default)]
    pub model: Option<String>,
    /// A substring of the system prompt (every system message, joined).
    #[serde(default)]
    pub system: Option<String>,
    /// A regex the system prompt must match. Named groups become template values.
    #[serde(default)]
    pub system_regex: Option<String>,
    /// A substring of the first user message (an agent's task packet).
    #[serde(default)]
    pub first_user: Option<String>,
    /// A regex the first user message must match. Named groups become template values.
    #[serde(default)]
    pub first_user_regex: Option<String>,
    /// A substring of the last user message.
    #[serde(default)]
    pub user: Option<String>,
    /// A regex the last user message must match. Named groups become template values.
    #[serde(default)]
    pub user_regex: Option<String>,
    /// A substring of the last tool result.
    #[serde(default)]
    pub tool_result: Option<String>,
    /// A regex the last tool result must match. Named groups become template values.
    #[serde(default)]
    pub tool_result_regex: Option<String>,
    /// Tools that must all be offered.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Whether the request must (or must not) force a tool call (`tool_choice` `required` or
    /// a named function).
    #[serde(default)]
    pub tool_choice_required: Option<bool>,
    /// The role of the request's last message.
    #[serde(default)]
    pub last_message: Option<Role>,
    /// The number of assistant messages in the request (0 on a conversation's first turn).
    #[serde(default)]
    pub turn: Option<u32>,
    /// The answers, in order.
    #[serde(default, rename = "reply")]
    pub replies: Vec<Reply>,
    #[serde(default)]
    pub cursor: Cursor,
    /// After the last reply, start over; otherwise the last reply repeats.
    #[serde(default)]
    pub cycle: bool,
    /// Faults for the requests this rule answers, after the global ones.
    #[serde(default, rename = "fault")]
    pub faults: Vec<Fault>,
}

impl Rule {
    /// A rule that matches every request and has no reply yet.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            model: None,
            system: None,
            system_regex: None,
            first_user: None,
            first_user_regex: None,
            user: None,
            user_regex: None,
            tool_result: None,
            tool_result_regex: None,
            tools: Vec::new(),
            tool_choice_required: None,
            last_message: None,
            turn: None,
            replies: Vec::new(),
            cursor: Cursor::Rule,
            cycle: false,
            faults: Vec::new(),
        }
    }

    /// Adds a reply.
    #[must_use]
    pub fn reply(mut self, reply: Reply) -> Self {
        self.replies.push(reply);
        self
    }

    /// Adds a fault.
    #[must_use]
    pub fn fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }
}

/// One answer. Text values and the string values of arguments are templates: `{{name}}` is
/// replaced by a named group of the rule's regexes, or by `model`, `turn` (assistant messages
/// so far), `request` (the server's request number), `rule` (its name) or `n` (how many times
/// the rule has matched).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Reply {
    /// Streamed as `reasoning_content`, before the text.
    pub reasoning: Option<String>,
    pub text: Option<String>,
    /// Tool calls, in order.
    #[serde(rename = "call")]
    pub calls: Vec<Call>,
    /// Default: `tool_calls` with calls, else `stop`.
    pub finish_reason: Option<String>,
}

impl Reply {
    /// A text answer.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: Some(text.into()), ..Self::default() }
    }

    /// An answer that is one tool call.
    #[must_use]
    pub fn call(name: impl Into<String>, arguments: Value) -> Self {
        Self { calls: vec![Call::new(name, arguments)], ..Self::default() }
    }

    /// Adds a tool call.
    #[must_use]
    pub fn and_call(mut self, name: impl Into<String>, arguments: Value) -> Self {
        self.calls.push(Call::new(name, arguments));
        self
    }
}

/// One tool call of a reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub name: String,
    /// The arguments, as a table (sent as JSON). Its string values are templates.
    #[serde(default)]
    pub arguments: Option<Value>,
    /// Or the arguments as raw text, sent as written (a template too). It need not be JSON.
    #[serde(default)]
    pub arguments_json: Option<String>,
}

impl Call {
    #[must_use]
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self { name: name.into(), arguments: Some(arguments), arguments_json: None }
    }
}

/// What a fault does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    /// HTTP 429 `rate_limit_exceeded` with `Retry-After` (`retry_after_secs`, default 1;
    /// `retry_after_date` sends it as an HTTP date).
    RateLimit,
    /// HTTP 429 with the body providers send when one model's shared capacity is used up
    /// (`provider_usage_limit_exceeded`).
    ModelLimit,
    /// An HTTP error: `status` (500, 502, 503…), as JSON or, with `html`, as a proxy's error
    /// page. `message` replaces the default message.
    HttpError,
    /// The stream finishes `stop` with no text and no tool call.
    Empty,
    /// The connection is cut after `after_chunks` chunks of the answer (default: half).
    Drop,
    /// Text only, no tool call: `text`, default "I have read the task. Shall I start now?".
    Lazy,
    /// Relative paths in the tool calls' arguments (`path`, `file_path`, `file`, `filename`,
    /// `dir`, `directory`, `cwd`) become absolute under `prefix`, default `/home/user/project`.
    AbsolutePath,
    /// Every tool call's arguments are cut in half, so they are not valid JSON.
    MalformedArgs,
    /// The answer is cut in half and finishes `length`.
    Length,
    /// The answer is cut in half, its tool calls are dropped, and it finishes
    /// `content_filter`.
    ContentFilter,
    /// The first chunk waits `delay_ms`.
    SlowFirstToken,
    /// The answer streams at `tokens_per_sec`.
    TokenRate,
}

impl FaultKind {
    /// The name used in scripts and stats.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::ModelLimit => "model_limit",
            Self::HttpError => "http_error",
            Self::Empty => "empty",
            Self::Drop => "drop",
            Self::Lazy => "lazy",
            Self::AbsolutePath => "absolute_path",
            Self::MalformedArgs => "malformed_args",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::SlowFirstToken => "slow_first_token",
            Self::TokenRate => "token_rate",
        }
    }

    /// The fault answers with an HTTP error instead of a stream.
    #[must_use]
    pub fn is_http(self) -> bool {
        matches!(self, Self::RateLimit | Self::ModelLimit | Self::HttpError)
    }
}

/// A fault and when it fires: set exactly one of `probability`, `every` and `on`. They count
/// the requests the fault is checked for: every request (for its `model`, if set) for a global
/// fault, the requests its rule matches for a rule's fault. When several HTTP faults fire, the
/// first (global ones first) answers; the other faults change the answer together.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fault {
    pub kind: FaultKind,
    /// Fires with this probability, from the script's seeded random numbers.
    #[serde(default)]
    pub probability: Option<f64>,
    /// Fires on every n-th request: `every = 5` fires on the 5th, 10th, 15th...
    #[serde(default)]
    pub every: Option<u64>,
    /// Fires on these requests (1 is the first).
    #[serde(default)]
    pub on: Vec<u64>,
    /// Only for requests for this model.
    #[serde(default)]
    pub model: Option<String>,

    /// `rate_limit`, `model_limit`: the `Retry-After`, in seconds. Default 1.
    #[serde(default)]
    pub retry_after_secs: Option<f64>,
    /// `rate_limit`, `model_limit`: send `Retry-After` as an HTTP date, not seconds.
    #[serde(default)]
    pub retry_after_date: bool,
    /// `http_error`: the status, 400 to 599.
    #[serde(default)]
    pub status: Option<u16>,
    /// `http_error`: answer with an HTML error page, as a proxy (Cloudflare) does.
    #[serde(default)]
    pub html: bool,
    /// `http_error`: the error message.
    #[serde(default)]
    pub message: Option<String>,
    /// `lazy`: the text.
    #[serde(default)]
    pub text: Option<String>,
    /// `drop`: chunks of the answer sent before the cut; 0 cuts before any.
    #[serde(default)]
    pub after_chunks: Option<u32>,
    /// `slow_first_token`: the wait, in milliseconds.
    #[serde(default)]
    pub delay_ms: Option<u64>,
    /// `token_rate`: output tokens per second.
    #[serde(default)]
    pub tokens_per_sec: Option<f64>,
    /// `absolute_path`: the invented project root.
    #[serde(default)]
    pub prefix: Option<String>,
}

impl Fault {
    /// A fault that never fires until a trigger is set.
    #[must_use]
    pub fn new(kind: FaultKind) -> Self {
        Self {
            kind,
            probability: None,
            every: None,
            on: Vec::new(),
            model: None,
            retry_after_secs: None,
            retry_after_date: false,
            status: None,
            html: false,
            message: None,
            text: None,
            after_chunks: None,
            delay_ms: None,
            tokens_per_sec: None,
            prefix: None,
        }
    }

    /// Fires on every n-th request.
    #[must_use]
    pub fn every(mut self, n: u64) -> Self {
        self.every = Some(n);
        self
    }

    /// Fires on these requests (1 is the first).
    #[must_use]
    pub fn on(mut self, requests: impl IntoIterator<Item = u64>) -> Self {
        self.on = requests.into_iter().collect();
        self
    }

    /// Fires with probability `p`.
    #[must_use]
    pub fn probability(mut self, p: f64) -> Self {
        self.probability = Some(p);
        self
    }

    /// An `http_error` with `status`.
    #[must_use]
    pub fn http(status: u16) -> Self {
        Self { status: Some(status), ..Self::new(FaultKind::HttpError) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINKSHORT: &str = include_str!("../../../examples/fake/linkshort.toml");

    fn invalid(text: &str) -> (String, String) {
        match Script::from_toml(text) {
            Err(ScriptError::Invalid { at, problem }) => (at, problem),
            other => panic!("expected an invalid script, got {other:?}"),
        }
    }

    fn rule(body: &str) -> String {
        format!("[[rule]]\nname = \"r\"\n{body}\n")
    }

    #[test]
    fn the_linkshort_example_parses() {
        let script = Script::from_toml(LINKSHORT).unwrap();
        let names: Vec<&str> = script.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["plan-done", "plan", "build-finish", "build-failed", "build-test", "build-store", "build-codes"]
        );
        assert_eq!(script.faults.len(), 8);
        let plan = &script.rules[1];
        assert_eq!(plan.replies[0].calls[0].name, "add_tasks");
        let tasks = plan.replies[0].calls[0].arguments.as_ref().unwrap()["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1]["done_test"], "python3 -m unittest -v codes");
        let store = &script.rules[5].replies[0].calls[0];
        let content = store.arguments.as_ref().unwrap()["content"].as_str().unwrap();
        assert!(content.starts_with("\"\"\"An in-memory link store") && content.contains("unittest.main()"));
        assert_eq!(script.start_limit.as_ref().map(|l| l.per_sec), Some(2.0));
    }

    #[test]
    fn a_script_in_code_equals_its_toml() {
        let toml = r#"
            seed = 3
            [[rule]]
            name = "w"
            user = "write"
            [[rule.reply]]
            text = "ok"
            [[rule.reply.call]]
            name = "write"
            arguments = { path = "a.py" }
            [[fault]]
            kind = "lazy"
            every = 2
        "#;
        let mut w = Rule::new("w").reply(Reply::text("ok").and_call("write", serde_json::json!({"path": "a.py"})));
        w.user = Some("write".into());
        let built =
            Script { seed: 3, rules: vec![w], faults: vec![Fault::new(FaultKind::Lazy).every(2)], ..Script::default() };
        assert_eq!(Script::from_toml(toml).unwrap(), built);
        let json = serde_json::to_string(&built).unwrap();
        assert_eq!(Script::from_json(&json).unwrap(), built, "{json}");
    }

    #[test]
    fn unknown_keys_and_bad_types_name_the_key_and_line() {
        let e = Script::from_toml("[[rule]]\nname = \"r\"\nusr = \"typo\"\n").unwrap_err().to_string();
        assert!(e.contains("usr") && e.contains("line 3"), "{e}");
        let e = Script::from_toml("[[fault]]\nkind = \"meteor\"\nevery = 1\n").unwrap_err().to_string();
        assert!(e.contains("meteor") && e.contains("rate_limit"), "{e}");
        let e = Script::from_toml("seed = \"seven\"").unwrap_err().to_string();
        assert!(e.contains("seed"), "{e}");
        let e = Script::from_toml("[[rule]]\n[[rule.reply]]\ntext = \"x\"\n").unwrap_err().to_string();
        assert!(e.contains("missing field `name`"), "{e}");
    }

    #[test]
    fn rules_are_checked_where_they_are() {
        let reply = "[[rule.reply]]\ntext = \"x\"";
        let (at, problem) = invalid(&rule(&format!("user_regex = '(unclosed'\n{reply}")));
        assert_eq!(at, "rule[0] \"r\".user_regex");
        assert!(problem.contains("unclosed"), "{problem}");
        let (at, problem) = invalid(&rule(&format!("first_user_regex = '(?P<model>x)'\n{reply}")));
        assert_eq!(at, "rule[0] \"r\".first_user_regex");
        assert!(problem.contains("built-in"), "{problem}");
        let (at, problem) = invalid(&rule("[[rule.reply]]\ntext = \"for {{task}}\""));
        assert_eq!(at, "rule[0] \"r\".reply[0].text");
        assert!(problem.contains("{{task}}") && problem.contains("model"), "{problem}");
        assert!(
            Script::from_toml(&rule("user_regex = '(?P<task>T-\\d+)'\n[[rule.reply]]\ntext = \"for {{task}}\""))
                .is_ok()
        );
        let (at, _) = invalid(&rule(""));
        assert_eq!(at, "rule[0] \"r\"");
        let (at, problem) = invalid(&format!("{}{}", rule(reply), rule(reply)));
        assert_eq!((at.as_str(), problem.as_str()), ("rule[1].name", "\"r\" is already the name of rule[0]"));
        let (at, _) = invalid("[[rule]]\nname = \" \"\n[[rule.reply]]\ntext = \"x\"");
        assert_eq!(at, "rule[0].name");
        let (at, _) = invalid(&rule("[[rule.reply]]\nfinish_reason = \"done\""));
        assert_eq!(at, "rule[0] \"r\".reply[0].finish_reason");
    }

    #[test]
    fn calls_are_checked() {
        let call = |body: &str| rule(&format!("[[rule.reply]]\n[[rule.reply.call]]\n{body}"));
        let (at, problem) = invalid(&call("name = \"w\"\narguments = { a = 1 }\narguments_json = '{}'"));
        assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments");
        assert!(problem.contains("not both"), "{problem}");
        let (at, _) = invalid(&call("name = \"\""));
        assert_eq!(at, "rule[0] \"r\".reply[0].call[0].name");
        let (at, problem) = invalid(&call("name = \"w\"\narguments = { path = \"{{nope}}\" }"));
        assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments");
        assert!(problem.contains("{{nope}}"), "{problem}");
        let (at, _) = invalid(&call("name = \"w\"\narguments_json = '{\"a\": \"{{nope}}\"}'"));
        assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments_json");
        assert!(
            Script::from_toml(&call("name = \"w\"\narguments_json = '{\"broken\": '")).is_ok(),
            "raw text need not be JSON"
        );
        let e =
            Script::from_json(r#"{"rule": [{"name": "r", "reply": [{"call": [{"name": "w", "arguments": [1]}]}]}]}"#)
                .unwrap_err();
        assert!(e.to_string().contains("must be a table"), "{e}");
    }

    #[test]
    fn faults_need_one_trigger_and_their_own_parameters() {
        let fault = |body: &str| invalid(&format!("[[fault]]\n{body}"));
        assert_eq!(
            fault("kind = \"lazy\""),
            ("fault[0]".into(), "set exactly one of probability, every and on".into())
        );
        assert_eq!(fault("kind = \"lazy\"\nevery = 2\non = [1]").0, "fault[0]");
        assert_eq!(fault("kind = \"lazy\"\nprobability = 1.5").0, "fault[0].probability");
        assert_eq!(fault("kind = \"lazy\"\nevery = 0").0, "fault[0].every");
        assert_eq!(fault("kind = \"lazy\"\non = [0, 2]").0, "fault[0].on");
        assert_eq!(
            fault("kind = \"rate_limit\"\nevery = 1\nstatus = 500"),
            ("fault[0].status".into(), "is not a parameter of kind = \"rate_limit\"".into())
        );
        assert_eq!(fault("kind = \"http_error\"\nevery = 1").0, "fault[0].status");
        assert_eq!(fault("kind = \"http_error\"\nevery = 1\nstatus = 200").0, "fault[0].status");
        assert_eq!(fault("kind = \"token_rate\"\nevery = 1").0, "fault[0].tokens_per_sec");
        assert_eq!(fault("kind = \"token_rate\"\nevery = 1\ntokens_per_sec = 0").0, "fault[0].tokens_per_sec");
        assert_eq!(fault("kind = \"slow_first_token\"\nevery = 1").0, "fault[0].delay_ms");
        assert_eq!(fault("kind = \"absolute_path\"\nevery = 1\nprefix = \"home\"").0, "fault[0].prefix");
        assert_eq!(fault("kind = \"rate_limit\"\nevery = 1\nretry_after_secs = -1").0, "fault[0].retry_after_secs");
        let (at, _) = invalid(&rule("[[rule.reply]]\ntext = \"x\"\n[[rule.fault]]\nkind = \"drop\""));
        assert_eq!(at, "rule[0] \"r\".fault[0]");
    }

    #[test]
    fn settings_are_checked() {
        assert_eq!(invalid("[stream]\nchunk_chars = 0").0, "stream.chunk_chars");
        assert_eq!(invalid("[stream]\ntokens_per_sec = -1.0").0, "stream.tokens_per_sec");
        assert_eq!(invalid("[start_limit]\nper_sec = 0").0, "start_limit.per_sec");
        assert_eq!(invalid("[start_limit]\nper_sec = 2\nburst = 0").0, "start_limit.burst");
        assert_eq!(invalid("concurrency_limit = 0").0, "concurrency_limit");
        assert_eq!(invalid("models = [\"\"]").0, "models[0]");
        let (at, problem) = invalid("[fallback]\ntext = \"{{task}}\"");
        assert_eq!(at, "fallback.text");
        assert!(problem.contains("{{task}}"), "{problem}");
        assert!(Script::from_toml("[fallback]\ntext = \"{{model}} {{turn}}\"").is_ok());
        assert!(Script::from_toml("").is_ok(), "an empty script answers everything with the fallback");
    }
}
