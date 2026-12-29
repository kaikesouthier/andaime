//! What somebody has who uses the product: `try`, `show`, `done`, and, by its type, `look` and the tools that read.

use super::super::round::Site;
use super::super::script::Tried;
use super::super::walk::LOOK_TIMEOUT;
use super::super::{ROBOT_TEXT, Recipe};
use super::{Hands, MAX_SCRIPT, Probe, proof, shows};
use crate::run::gate::audit::AUDIT_TOOLS;
use crate::run::gate::{ExecCall, GateError, GateExec, Sealed};
use andaime_agent::{HostCall, HostResult, ToolHost};
use andaime_core::ToolSpec;
use andaime_store::ProofResult;
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Who gives up before so many tries is asked once whether that was all.
const FEW: u32 = 5;
/// How often a finding may be handed over in one hunt, those that show nothing included.
const HANDS_OVER: u32 = 10;
/// The most kept of what was tried.
const MAX_TRIED: usize = 2_000;
/// A tool that only reads gets this long.
const READS: Duration = Duration::from_secs(120);
const LOOK: &str = "look";
/// What it says of a look at pages. How the product is started for that, the machine knows.
const LOOKS: [&str; 6] = ["pages", "widths", "actions", "sign_in", "cookies", "wait_for"];

/// What the agent did so far.
#[derive(Debug, Default)]
pub(super) struct Kept {
    /// How often the product was started, the first time included.
    runs: u32,
    tries: u32,
    handed_over: u32,
    pub probes: Vec<Probe>,
    pub claims: u32,
    pub tried: Option<String>,
    /// It was asked whether that was all.
    asked: bool,
    /// The pages were built for `look`.
    looked: bool,
}

/// The agent's tools. All it has of the machine is the sealed way into its own checkout.
pub(super) struct Host {
    pub exec: Sealed,
    pub worker: String,
    pub dir: String,
    pub ids: String,
    pub recipe: Recipe,
    pub hands: Hands,
    /// How the product's pages are shown.
    pub how: Option<Map<String, Value>>,
    pub most: usize,
    pub kept: Mutex<Kept>,
    /// Cancelled when the worker can host it no longer.
    pub gone: CancellationToken,
}

impl Host {
    pub(super) fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the product new and runs `script`.
    pub(super) async fn run(&self, script: &str, cancel: &CancellationToken) -> Result<Tried, GateError> {
        let turn = {
            let mut kept = self.kept();
            kept.runs += 1;
            kept.runs
        };
        let site = Site { exec: &self.exec, cancel, worker: &self.worker, dir: &self.dir, ids: &self.ids };
        let tried = site.attempt(&self.recipe, ("try", &proof(script, self.hands.secs)), turn).await;
        if matches!(tried, Err(GateError::WorkerGone(_))) {
            self.gone.cancel();
        }
        tried
    }

    async fn tries(&self, call: HostCall<'_>) -> HostResult {
        let script = call.args.get("script").and_then(Value::as_str).unwrap_or_default();
        if script.trim().is_empty() || script.len() > MAX_SCRIPT * 2 {
            return refused(format!("`script` must hold 1 to {} bytes of Python", MAX_SCRIPT * 2));
        }
        let left = {
            let mut kept = self.kept();
            if kept.tries >= self.hands.tries {
                return refused("you have used all your tries: hand over what you have with `show`, then call `done`");
            }
            kept.tries += 1;
            self.hands.tries - kept.tries
        };
        match self.run(script, call.cancel).await {
            Ok(tried) if tried.up => HostResult::ok(format!("{}\n{left} tries left.", tried.printed)),
            Ok(tried) => HostResult::error(format!("{}\n{}\n{left} tries left.", tried.seen.detail, tried.printed)),
            Err(e) => refused(format!("it could not be run: {e}")),
        }
    }

    async fn hands_over(&self, call: HostCall<'_>) -> HostResult {
        let probe = match Probe::of(call.args) {
            Ok(probe) => probe,
            Err(why) => return refused(why),
        };
        {
            let mut kept = self.kept();
            if kept.probes.len() >= self.most || kept.handed_over >= HANDS_OVER {
                return refused("that is as much as one task can carry: call `done`");
            }
            if kept.probes.iter().any(|p| p.script == probe.script) {
                return refused("you have handed this over already");
            }
            kept.handed_over += 1;
        }
        let tried = match self.run(&probe.script, call.cancel).await {
            Ok(tried) => tried,
            Err(e) => return refused(format!("it could not be run: {e}")),
        };
        match shows(&tried.seen) {
            Ok(()) => {
                let mut kept = self.kept();
                kept.claims += 1;
                kept.probes.push(probe);
                let n = kept.probes.len();
                HostResult::ok(format!("It happens: {}\nThat makes {n} of at most {}.", tried.seen.detail, self.most))
            }
            Err(why) => {
                if tried.seen.result == ProofResult::Green {
                    self.kept().claims += 1;
                }
                refused(format!("this shows no fault. {why}\n\n{}", tried.printed))
            }
        }
    }

    fn done(&self, args: &Value) -> HostResult {
        let tried = args.get("tried").and_then(Value::as_str).map(str::trim).unwrap_or_default();
        if tried.is_empty() {
            return refused("`tried` is missing: say what you tried and what held");
        }
        let mut kept = self.kept();
        if kept.tries < FEW.min(self.hands.tries) && !kept.asked {
            kept.asked = true;
            return refused(format!(
                "you have tried {} things so far, of {}. Try what you left out, or call `done` again if that was all",
                kept.tries, self.hands.tries
            ));
        }
        kept.tried = Some(tried.chars().take(MAX_TRIED).collect());
        HostResult::ending("Thank you.")
    }

    async fn looks(&self, call: HostCall<'_>, how: &Map<String, Value>) -> HostResult {
        let mut input = how.clone();
        // Files that were built once are there.
        if self.kept().looked && input.contains_key("root") {
            input.remove("build");
        }
        let said = LOOKS.iter().filter_map(|key| Some(((*key).to_owned(), call.args.get(*key)?.clone())));
        input.extend(said);
        let out = self.asks(call, Value::Object(input), LOOK_TIMEOUT).await;
        self.kept().looked |= !out.is_error;
        out
    }

    /// Hands a call on to the worker, in its own checkout.
    async fn asks(&self, call: HostCall<'_>, input: Value, timeout: Duration) -> HostResult {
        let ask = ExecCall {
            worker: self.worker.clone(),
            id: format!("{}.{}", self.ids, call.exec_id),
            tool: call.name.to_owned(),
            input,
            cwd: Some(self.dir.clone()),
            timeout,
        };
        match self.exec.exec(ask, call.cancel).await {
            Ok(out) => out.into(),
            Err(e) => {
                if matches!(e, GateError::WorkerGone(_)) {
                    self.gone.cancel();
                }
                refused(format!("it could not be run: {e}"))
            }
        }
    }
}

fn refused(why: impl std::fmt::Display) -> HostResult {
    HostResult::error(format!("Error: {why}."))
}

#[async_trait]
impl ToolHost for Host {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        match (call.name, &self.how) {
            ("try", _) => self.tries(call).await,
            ("show", _) => self.hands_over(call).await,
            ("done", _) => self.done(call.args),
            (LOOK, Some(how)) if self.hands.looks => self.looks(call, how).await,
            (name, _) if self.hands.reads && AUDIT_TOOLS.contains(&name) => {
                let input = call.args.clone();
                self.asks(call, input, READS).await
            }
            (name, _) => refused(format!("`{name}` is none of your tools")),
        }
    }
}

/// What somebody has to know for a script who reads no files: what is in its environment, and what the robot does.
pub(in crate::run::prove) fn kit(recipe: &Recipe) -> String {
    let mut s =
        "You have the product and nothing else: neither its code nor its tests, and you do not open them from a \
         script. A script finds in its environment:\n\n"
            .to_owned();
    for (name, value) in &recipe.env {
        let _ = writeln!(s, "- `{name}`: `{value}`");
    }
    let about = ROBOT_TEXT.split("\"\"\"").nth(1).unwrap_or_default();
    let _ = write!(s, "\nWhat `robot` is for:\n\n````\n{}\n````\n\nThere is no network here.", about.trim());
    s
}

/// The tools of somebody with these `hands`; `pages`: there are some to look at.
pub(super) fn tools(hands: Hands, pages: bool) -> Vec<ToolSpec> {
    let all = andaime_tools::Registry::standard().specs();
    let mut tools: Vec<ToolSpec> =
        all.into_iter().filter(|s| hands.reads && AUDIT_TOOLS.contains(&s.name.as_str())).collect();
    let text = |about: &str| json!({"type": "string", "description": about});
    if hands.looks && pages {
        tools.push(ToolSpec {
            name: LOOK.into(),
            description:
                "See pages of the product as a visitor does: their pictures. It is started new for that, with \
                 empty data."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pages": {"type": "array", "items": {"type": "string"}, "description": "Such as `/`"},
                    "widths": {"type": "array", "items": {"type": "integer"}, "description": "Default [375, 1440]"},
                    "actions": {
                        "type": "array",
                        "items": {"type": "object"},
                        "description": "Before the picture, on a single page: {\"click\": \"#menu\"}, {\"type\": \
                                        \"#email\", \"text\": \"x\"}, {\"key\": \"Tab\"}"
                    },
                    "sign_in": {"type": "object", "description": "Once before all pages: {\"page\": \"/login\", \"actions\": [..]}"},
                    "cookies": {"type": "object", "description": "Name to value"},
                    "wait_for": text("CSS selector")
                },
                "required": ["pages"]
            }),
        });
    }
    let robot = if hands.reads { "`given/robot.py` says what is there." } else { "You were told what is there." };
    tools.push(ToolSpec {
        name: "try".into(),
        description: format!(
            "Start the product new, with empty data, run your script while it is up, and get back all that was printed. \
             The script may take {} s; what takes longer is cut off. You have {} tries.",
            hands.secs, hands.tries
        ),
        parameters: json!({
            "type": "object",
            "properties": {"script": text(&format!("Python 3. `from robot import …` works. {robot}"))},
            "required": ["script"]
        }),
    });
    tools.push(ToolSpec {
        name: "show".into(),
        description: "Hand over one finding, which the machine then tries for itself. `script` ends with \
                      `run(usual, fault)` from `robot`: `usual` shows that the ordinary way works, and `fault` raises \
                      `Wrong(\"what happened\")` where the product does what it must not. Once it is mended the machine \
                      runs it again, and `fault` has to return then: a refusal is no error to it."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "says": text("Who does what, and what comes of it, for somebody who has not seen it."),
                "instead": text("What has to happen."),
                "because": text("The words of the brief, or the rule, that say so."),
                "script": text("The whole script. It touches no file of the product itself.")
            },
            "required": ["says", "instead", "because", "script"]
        }),
    });
    tools.push(ToolSpec {
        name: "done".into(),
        description: "End here.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"tried": text("What you tried and what held, one line each: whoever comes next goes elsewhere.")},
            "required": ["tried"]
        }),
    });
    tools
}
