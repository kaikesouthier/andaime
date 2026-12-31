//! What an outsider hands in, and the bench on which the machine tries it.

use super::super::round::Site;
use super::super::script::{self, Seen};
use super::super::{Fault, MAX_PACKED_BYTES, Pretend, Proof, Recipe, brief, check_files, exam, words};
use super::{
    FILE_CHARS, FOLDER, Found, HAND_INS, Kept, LOG_CHARS, MOST_WRONG, PRODUCTS, REASON_CHARS, STAND_IN, STOP_GRACE,
    TOO_LATE,
};
use crate::run::gate::{GateError, GateExec};
use andaime_agent::{HostCall, HostResult, ToolHost};
use andaime_core::ToolSpec;
use andaime_store::ProofResult;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// The bench on which the products are tried.
pub(super) struct Bench {
    pub(super) exec: Arc<dyn GateExec>,
    pub(super) worker: String,
    pub(super) dir: String,
    pub(super) ids: String,
    pub(super) outcome: String,
    pub(super) steps: u32,
    pub(super) proof: Proof,
    pub(super) recipe: Recipe,
    /// What lies ready beside its files.
    pub(super) ready: BTreeMap<String, String>,
    /// No run goes on after this.
    pub(super) until: Instant,
    pub(super) turn: AtomicU32,
    /// Cancelled when the worker can host nothing more.
    pub(super) gone: CancellationToken,
}

/// What came of trying all products.
pub(super) struct Came {
    pub(super) found: Found,
    pub(super) started: bool,
    pub(super) right: Seen,
}

impl Bench {
    fn is_late(&self) -> bool {
        Instant::now() >= self.until
    }

    /// Runs the test on `made`, with one of its faults or none.
    async fn run(&self, made: &Pretend, fault: Option<&Fault>, cancel: &CancellationToken) -> Result<Seen, GateError> {
        let proof = Proof { pretend: Some(made.clone()), ..self.proof.clone() };
        // A step before its own may notice it as well.
        let recipe = Recipe { go_on_to: 0, ..self.recipe.pretending(made, fault) };
        if self.is_late() {
            return Err(GateError::Worker(TOO_LATE.to_owned()));
        }
        let stop = cancel.child_token();
        let site =
            Site { exec: self.exec.as_ref(), cancel: &stop, worker: &self.worker, dir: &self.dir, ids: &self.ids };
        let what = (self.outcome.as_str(), &proof, self.steps);
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) + 1;
        let mut run = Box::pin(async {
            match turn {
                1 => site.prove_first(&recipe, what).await,
                _ => site.prove(&recipe, what, turn).await,
            }
        });
        let seen = tokio::select! {
            seen = &mut run => seen,
            () = tokio::time::sleep_until(self.until.into()) => {
                stop.cancel();
                let _ = tokio::time::timeout(STOP_GRACE, &mut run).await;
                Err(GateError::Worker(TOO_LATE.to_owned()))
            }
        };
        if matches!(seen, Err(GateError::WorkerGone(_))) {
            self.gone.cancel();
        }
        seen
    }

    /// Runs it on the right product, and where that passes on each wrong one.
    pub(super) async fn all(&self, made: &Pretend, cancel: &CancellationToken) -> Result<Came, GateError> {
        let right = self.run(made, None, cancel).await?;
        let (fails, started) = (right.result != ProofResult::Green, right.result != ProofResult::NotStarted);
        let mut found = Found { fails, ..Found::default() };
        let mark = if fails { "NOT TAKEN" } else { "ok" };
        let _ = writeln!(found.report, "- [{mark}] the right product: {}", exam::how(&right));
        if fails {
            return Ok(Came { found, started, right });
        }
        for fault in &made.faults {
            let (mark, said) = match self.run(made, Some(fault), cancel).await {
                Ok(seen) if seen.result == ProofResult::Green => {
                    found.passed.push(fault.name.clone());
                    ("NOT NOTICED", exam::how(&seen))
                }
                Ok(seen) if matches!(seen.result, ProofResult::Wrong | ProofResult::CouldNotAct) => {
                    ("ok", exam::how(&seen))
                }
                Ok(seen) => ("says nothing", exam::how(&seen)),
                Err(error) => ("says nothing", format!("it could not be tried ({error})")),
            };
            let _ = writeln!(
                found.report,
                "- [{mark}] wrong at step {}: `{}`, {}: {said}",
                fault.step, fault.name, fault.says
            );
        }
        Ok(Came { found, started, right })
    }
}

/// What it hands in.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HandIn {
    pub(super) files: BTreeMap<String, String>,
    pub(super) start: String,
    pub(super) ready: String,
    pub(super) env: BTreeMap<String, String>,
    pub(super) wrong: Vec<Fault>,
    pub(super) stands: String,
}

/// What was handed in so far.
#[derive(Default)]
pub(super) struct Handed {
    pub(super) times: u32,
    /// What was tried last, and is disputed.
    pub(super) last: Option<Kept>,
    /// What counts.
    pub(super) taken: Option<Kept>,
}

/// Where an outsider's calls end up.
pub(super) struct Desk {
    pub(super) bench: Bench,
    pub(super) handed: Mutex<Handed>,
}

impl Desk {
    pub(super) fn tools(&self) -> Vec<ToolSpec> {
        let texts = json!({"type": "object", "additionalProperties": {"type": "string"}});
        let mut tools = vec![ToolSpec {
            name: PRODUCTS.into(),
            description:
                "Hands in the right product and the wrong ones, and has them tried. With `stands` alone: what \
                          was tried last stays as it is, for the reason you give."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "files": texts,
                    "start": {"type": "string"},
                    "ready": {"type": "string", "description": "A command that ends well once the product is there."},
                    "env": texts,
                    "wrong": {
                        "type": "array",
                        "maxItems": MOST_WRONG,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "description": "What FAULT holds: small letters, digits, `-`."},
                                "step": {"type": "integer", "minimum": 1},
                                "says": {"type": "string", "description": "What is wrong, in plain words."}
                            },
                            "required": ["name", "step", "says"],
                            "additionalProperties": false
                        }
                    },
                    "stands": {"type": "string", "description": "Why what you made is as you say, by the goal's words."}
                },
                "additionalProperties": false
            }),
        }];
        if !self.bench.recipe.files.is_empty() {
            tools.push(ToolSpec {
                name: STAND_IN.into(),
                description: "Shows a file of the programs that play outside services.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"file": {"type": "string"}},
                    "required": ["file"],
                    "additionalProperties": false
                }),
            });
        }
        tools
    }

    fn handed(&self) -> std::sync::MutexGuard<'_, Handed> {
        self.handed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What counts in the end. A right product that its maker did not stand by says nothing.
    pub(super) fn taken(&self) -> Option<Kept> {
        let mut handed = self.handed();
        let last = handed.last.take().filter(|kept| !kept.found.fails);
        handed.taken.take().or(last)
    }

    fn stand_in(&self, args: &Value) -> HostResult {
        let name = args.get("file").and_then(Value::as_str).unwrap_or_default();
        let name = name.trim_start_matches("$PROOF/");
        if let Some(text) = self.bench.recipe.files.get(name) {
            return HostResult::ok(brief::head(text, FILE_CHARS));
        }
        let names: Vec<&str> = self.bench.recipe.files.keys().map(String::as_str).collect();
        HostResult::error(format!("Error: there is no `{name}`; there are {}.", names.join(", ")))
    }

    /// What was handed in, if the machine can try it.
    fn checked(&self, given: HandIn) -> Result<Pretend, String> {
        let HandIn { mut files, start, ready, env, wrong, .. } = given;
        if start.trim().is_empty() || ready.trim().is_empty() {
            return Err("`start` and `ready` are both needed".to_owned());
        }
        if let Some(name) = files.keys().find(|name| !name.starts_with(FOLDER)) {
            return Err(format!("`{name}` must begin with `{FOLDER}`"));
        }
        for (name, text) in &self.bench.ready {
            files.entry(name.clone()).or_insert_with(|| text.clone());
        }
        check_files(&files)?;
        let there = |name: &str| files.contains_key(name) || self.bench.recipe.files.contains_key(name);
        if let Some(lost) = script::proof_files(&start).find(|name| !there(name)) {
            return Err(format!("`start` runs `$PROOF/{lost}`, which is not among `files`"));
        }
        if wrong.len() > MOST_WRONG {
            return Err(format!("at most {MOST_WRONG} wrong products are tried"));
        }
        let mut names = BTreeSet::new();
        for fault in &wrong {
            let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            if fault.name.is_empty() || fault.name.len() > 60 || !fault.name.chars().all(plain) {
                return Err(format!(
                    "`{}` is no name: use small letters, digits and `-`",
                    brief::head(&fault.name, 60)
                ));
            }
            if !names.insert(&fault.name) {
                return Err(format!("`{}` is there twice", fault.name));
            }
            if !(1..=self.bench.steps).contains(&fault.step) {
                return Err(format!("`{}`: there are the steps 1 to {}", fault.name, self.bench.steps));
            }
        }
        let made = Pretend { files, env, start, ready, faults: wrong };
        let proof = Proof { pretend: Some(made.clone()), ..self.bench.proof.clone() };
        proof.check(Some(&self.bench.recipe)).map_err(|why| {
            format!(
                "it cannot be tried beside the robot: {why}. Make it shorter ({MAX_PACKED_BYTES} bytes are the most)"
            )
        })?;
        Ok(made)
    }

    pub(super) async fn products(&self, args: &Value, cancel: &CancellationToken) -> HostResult {
        let given: HandIn = match serde_json::from_value(args.clone()) {
            Ok(given) => given,
            Err(e) => return HostResult::error(format!("Error: that is not what `{PRODUCTS}` takes: {e}.")),
        };
        let stands = brief::head(given.stands.trim(), REASON_CHARS);
        if given.files.is_empty() && given.start.is_empty() && !stands.is_empty() {
            let mut handed = self.handed();
            let Some(last) = handed.last.take() else {
                return HostResult::error("Error: nothing was tried yet that you could stand by.");
            };
            handed.taken = Some(Kept { stands, ..last });
            return HostResult::ending("Taken as it is, with your reason.");
        }
        let made = match self.checked(given) {
            Ok(made) => made,
            Err(why) => return HostResult::error(format!("Error: {why}.")),
        };
        let came = match self.bench.all(&made, cancel).await {
            Ok(came) => came,
            Err(_) if self.bench.is_late() => return HostResult::ending("There is no time left to try it."),
            Err(error) => {
                return HostResult::error(format!(
                    "Error: the machine could not try it: {error}. Hand it in once more."
                ));
            }
        };
        let kept = Kept { made, stands, found: came.found.clone(), ..Kept::default() };
        let mut handed = self.handed();
        handed.times += 1;
        let over = handed.times >= HAND_INS;
        if !came.started {
            // It is nobody's product yet.
            if over {
                return HostResult::ending("It does not start, and there is no time for another one.");
            }
            return HostResult::ok(format!(
                "Your right product did not start, so nothing was tried: {}\n\n{}\nMend it and hand all of it in again.",
                came.right.detail,
                printed(&came.right)
            ));
        }
        let agreed = !came.found.fails && came.found.passed.is_empty();
        if agreed || !kept.stands.is_empty() {
            handed.taken = Some(kept);
            return HostResult::ending("Taken. That was all.");
        }
        handed.last = Some(kept);
        if over {
            return HostResult::ending("Taken as far as it goes. That was all.");
        }
        HostResult::ok(what_came(&came))
    }
}

/// The end of what a product printed, and what it was asked last.
pub(super) fn printed(seen: &Seen) -> String {
    words::block(seen.log.trim(), LOG_CHARS)
}

/// What its maker is told of a product that is disputed: what a builder is told of theirs.
pub(super) fn what_came(came: &Came) -> String {
    let mut s = String::new();
    let seen = &came.right;
    if came.found.fails {
        let what = match seen.result {
            ProofResult::CouldNotAct => format!("step {} could not be carried out: {}", seen.green + 1, seen.detail),
            // What it broke at is the robot's own, but for what a field of the product said.
            ProofResult::Broken => format!(
                "the robot itself gave up at step {}{}",
                seen.green + 1,
                seen.refused.as_ref().map_or_else(String::new, |why| format!(": {why}"))
            ),
            _ => format!("step {} was carried out, and its result is wrong: {}", seen.green + 1, seen.detail),
        };
        let _ = write!(
            s,
            "The robot does not take your right product: {what}\n\n{}\nCompare that with the words and names of the step. \
             If your product breaks one of them, hand in a mended one, whole. If it does what they say, call `{PRODUCTS}` \
             with `stands` alone.\n",
            printed(seen)
        );
    } else {
        let _ = writeln!(
            s,
            "The robot takes your right product, and also: `{}`. See that your program really is wrong in that way when \
             `FAULT` says so, and that somebody who does what the step says would meet it. If not, hand in a mended one, \
             whole. If so, call `{PRODUCTS}` with `stands` alone: which words of the goal it breaks, and how a customer \
             sees it.",
            came.found.passed.join("`, `")
        );
    }
    s
}

#[async_trait]
impl ToolHost for Desk {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        match call.name {
            PRODUCTS => Box::pin(self.products(call.args, call.cancel)).await,
            STAND_IN => self.stand_in(call.args),
            other => HostResult::error(format!("Error: `{other}` is not one of your tools.")),
        }
    }
}
