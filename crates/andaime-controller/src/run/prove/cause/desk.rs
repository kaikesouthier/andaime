//! What a search for a cause runs, and what it hands over.

use super::super::round::Site;
use super::super::script::{self, Seen};
use super::super::travel::Carry;
use super::super::words::block;
use super::super::{Proof, Recipe, brief, check_size};
use super::{
    ASKED_AGAIN, Cause, FOUND, HIDES, KEPT_CHARS, KEPT_SCRIPT_CHARS, LEAST_CHARS, LINE_CHARS, Mend, PART_CHARS, RUN,
    RUN_AT_MOST, RUN_SECS, SCRIPT, SCRIPT_CHARS, SHOWN_CHARS,
};
use crate::run::gate::audit::{AUDIT_TOOLS, TOOL_TIMEOUT};
use crate::run::gate::{GateError, GateExec};
use crate::run::repo;
use andaime_agent::{HostCall, HostResult, ToolHost};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_util::sync::CancellationToken;

/// One command that was run, and what came of it.
pub(super) struct Ran {
    pub(super) script: String,
    pub(super) said: String,
}

/// What a search has seen and found.
#[derive(Default)]
pub(super) struct Notes {
    pub(super) runs: Vec<Ran>,
    /// How often what it found was handed back.
    pub(super) asked: u32,
    pub(super) found: Option<Cause>,
}

/// Where the calls of a search end up.
pub(super) struct Desk {
    pub(super) exec: Arc<dyn GateExec>,
    pub(super) worker: String,
    pub(super) dir: String,
    pub(super) ids: String,
    pub(super) commit: String,
    pub(super) proof: Proof,
    pub(super) recipe: Recipe,
    /// What a builder must not read: the names of the test's files.
    pub(super) secret: Vec<String>,
    /// Why the product could not be built.
    pub(super) unbuilt: Option<Seen>,
    pub(super) seen: Mutex<Notes>,
    /// Cancelled when the worker can host nothing more.
    pub(super) gone: CancellationToken,
}

pub(super) fn tools() -> Vec<ToolSpec> {
    let mut tools: Vec<ToolSpec> = andaime_tools::Registry::standard()
        .specs()
        .into_iter()
        .filter(|spec| AUDIT_TOOLS.contains(&spec.name.as_str()))
        .collect();
    tools.push(ToolSpec {
        name: RUN.into(),
        description: "Runs a shell script in your workspace, or with `product` beside the stand-ins and the finished \
                      product, which are started for it with new, empty data and stopped after it. Shows what was printed, \
                      each part after a line that begins with `==`."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "script": {"type": "string"},
                "product": {"type": "boolean"},
                "secs": {"type": "integer", "minimum": 1, "maximum": RUN_AT_MOST, "description": "At most so long; 60 without it."}
            },
            "required": ["script"],
            "additionalProperties": false
        }),
    });
    tools.push(ToolSpec {
        name: FOUND.into(),
        description: "The cause, what shows it and what the next task is. This ends your work.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "mend": {"type": "string", "enum": ["product", "test", "recipe", "machine"]},
                "cause": {"type": "string"},
                "where": {"type": "string"},
                "next": {"type": "string"},
                "run": {"type": "integer", "minimum": 1, "description": "The number of the run that shows it."}
            },
            "required": ["mend", "cause", "where", "next", "run"],
            "additionalProperties": false
        }),
    });
    tools
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    pub(super) script: String,
    #[serde(default)]
    pub(super) product: bool,
    #[serde(default)]
    pub(super) secs: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FoundArgs {
    pub(super) mend: Mend,
    pub(super) cause: String,
    #[serde(default, rename = "where")]
    pub(super) place: String,
    #[serde(default)]
    pub(super) next: String,
    #[serde(default)]
    pub(super) run: usize,
}

/// The beginning and the end of a long text.
pub(super) fn both_ends(text: &str, max: usize) -> String {
    let all = text.chars().count();
    if all <= max {
        return text.to_owned();
    }
    let first = max / 3;
    let start: String = text.chars().take(first).collect();
    let end: String = text.chars().skip(all - (max - first)).collect();
    format!("{start}\n[… {} characters are left out …]\n{end}", all - max)
}

/// Whether `text` has `word` for itself, and not as the end of a longer name: `a.py`, but not `data.py`.
pub(super) fn has_word(text: &str, word: &str) -> bool {
    let inside = |c: char| c.is_alphanumeric() || c == '_' || c == '-' || c == '.';
    text.match_indices(word).any(|(at, _)| !text.get(..at).and_then(|t| t.chars().next_back()).is_some_and(inside))
}

impl Desk {
    pub(super) fn seen(&self) -> std::sync::MutexGuard<'_, Notes> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn site<'a>(&'a self, cancel: &'a CancellationToken) -> Site<'a> {
        Site { exec: self.exec.as_ref(), cancel, worker: &self.worker, dir: &self.dir, ids: &self.ids }
    }

    /// Notes when the worker left: no call gets an answer from then on.
    fn heard(&self, out: Result<ToolOutput, GateError>) -> Result<ToolOutput, HostResult> {
        out.map_err(|error| {
            if matches!(error, GateError::WorkerGone(_)) {
                self.gone.cancel();
            }
            HostResult::error(format!("Error: the worker could not run it: {error}"))
        })
    }

    pub(super) async fn run(&self, args: &Value, (exec_id, cancel): (&str, &CancellationToken)) -> HostResult {
        let given: RunArgs = match serde_json::from_value(args.clone()) {
            Ok(given) => given,
            Err(e) => return HostResult::error(format!("Error: that is not what `{RUN}` takes: {e}.")),
        };
        if given.script.trim().is_empty() || given.script.chars().count() > SCRIPT_CHARS {
            return HostResult::error(format!("Error: `script` has 1 to {SCRIPT_CHARS} characters."));
        }
        let secs = given.secs.unwrap_or(RUN_SECS).clamp(1, RUN_AT_MOST);
        let mark = repo::fingerprint(&self.dir);
        let command = if given.product {
            match self.beside_product(&given.script, secs, &mark) {
                Ok(command) => command,
                Err(why) => return HostResult::error(format!("Error: {why}.")),
            }
        } else {
            (given.script.clone(), secs)
        };
        let (input, timeout) = repo::shell_input(&command.0, command.1);
        let out = self.site(cancel).ask(exec_id, "shell", input, timeout).await;
        let out = match self.heard(out) {
            Ok(out) => out,
            Err(refused) => return refused,
        };
        let said = both_ends(out.content.replace(&format!("@@{mark} "), "== ").trim_end(), SHOWN_CHARS);
        let mut seen = self.seen();
        seen.runs.push(Ran { script: given.script, said: said.clone() });
        HostResult::ok(format!("Run {}:\n{said}", seen.runs.len()))
    }

    /// The command that runs `script` beside the product, and how long it may take.
    fn beside_product(&self, script: &str, secs: u32, mark: &str) -> Result<(String, u32), String> {
        if let Some(unbuilt) = &self.unbuilt
            && self.seen().runs.is_empty()
        {
            // Once something was run, it may have mended that.
            return Err(format!(
                "the product does not build ({}): see to that first, without `product`",
                unbuilt.detail
            ));
        }
        let mut files = self.proof.files.clone();
        files.insert(SCRIPT.to_owned(), script.to_owned());
        check_size(&[&files, &self.recipe.files])?;
        let proof = Proof {
            run: format!("sh \"$PROOF/{SCRIPT}\""),
            files,
            secs,
            env: self.proof.env.clone(),
            ..Proof::default()
        };
        let seed = repo::fingerprint(&repo::new_ulid());
        let command = script::prove(&self.recipe, &proof, &Carry::default(), mark, &seed);
        Ok((command, script::prove_secs(&self.recipe, &proof)))
    }

    /// What in `text` belongs to the test, which whoever builds must not know.
    fn reveals(&self, text: &str) -> Option<String> {
        let names = self.secret.iter().map(String::as_str).chain(["$PROOF", "outcome-test/"]);
        if let Some(name) = names.into_iter().find(|name| has_word(text, name)) {
            return Some(name.to_owned());
        }
        let long = |line: &&str| line.chars().count() >= LINE_CHARS;
        let own: HashSet<&str> =
            self.proof.files.values().flat_map(|t| t.lines()).map(str::trim).filter(long).collect();
        let mut lines = text.lines().map(|line| line.trim_start_matches([' ', '|', '+', '-', '>']).trim());
        lines.find(|line| own.contains(line)).map(str::to_owned)
    }

    /// `text` without that.
    fn hidden(&self, mut text: String) -> String {
        for _ in 0..HIDES {
            let Some(what) = self.reveals(&text) else { break };
            text = text.replace(&what, "(the test)");
        }
        text
    }

    fn found(&self, args: &Value) -> HostResult {
        let given: FoundArgs = match serde_json::from_value(args.clone()) {
            Ok(given) => given,
            Err(e) => return HostResult::error(format!("Error: that is not what `{FOUND}` takes: {e}.")),
        };
        let part = |text: &str| brief::head(text.trim(), PART_CHARS);
        let mut cause = Cause {
            mend: given.mend,
            cause: part(&given.cause),
            place: part(&given.place),
            next: part(&given.next),
            shown: String::new(),
            commit: self.commit.clone(),
        };
        if cause.cause.chars().count() < LEAST_CHARS {
            return HostResult::error(
                "Error: say in `cause` what happens and why, so that somebody else understands it.",
            );
        }
        let hides = cause.is_for_builders();
        let mut seen = self.seen();
        if hides && let Some(what) = self.reveals(&format!("{}\n{}\n{}", cause.cause, cause.place, cause.next)) {
            if seen.asked < ASKED_AGAIN {
                seen.asked += 1;
                return HostResult::error(format!(
                    "Error: a builder reads this and must not know the test, and it names `{}`. Say it of the product alone.",
                    brief::head(&what, 80)
                ));
            }
            for part in [&mut cause.cause, &mut cause.place, &mut cause.next] {
                *part = self.hidden(std::mem::take(part));
            }
        }
        let run = given.run.checked_sub(1).and_then(|n| seen.runs.get(n));
        let shown = run.map(|ran| {
            let script = brief::head(ran.script.trim(), KEPT_SCRIPT_CHARS);
            let command = format!("$ {}", script.replace('\n', "\n  "));
            block(&format!("{command}\n{}", both_ends(&ran.said, KEPT_CHARS)), KEPT_SCRIPT_CHARS + 2 * KEPT_CHARS)
        });
        let hidden = shown.as_ref().filter(|_| hides).and_then(|shown| self.reveals(shown));
        let lacks = match (&shown, hidden) {
            (None, _) => Some(format!("there is no run {}: name one of yours that shows the cause", given.run)),
            (Some(_), Some(what)) => Some(format!(
                "run {} shows `{}`, and a builder must not know the test: make one that asks the product itself",
                given.run,
                brief::head(&what, 80)
            )),
            (Some(_), None) => None,
        };
        match lacks {
            Some(why) if seen.asked < ASKED_AGAIN => {
                seen.asked += 1;
                return HostResult::error(format!("Error: {why}."));
            }
            Some(_) => {}
            None => cause.shown = shown.unwrap_or_default(),
        }
        seen.found = Some(cause);
        HostResult::ending("Taken. The machine makes that task.")
    }

    async fn read(&self, call: &HostCall<'_>) -> HostResult {
        let out = self.site(call.cancel).ask(&call.exec_id, call.name, call.args.clone(), TOOL_TIMEOUT).await;
        self.heard(out).map_or_else(|refused| refused, Into::into)
    }
}

#[async_trait]
impl ToolHost for Desk {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        match call.name {
            RUN => Box::pin(self.run(call.args, (&call.exec_id, call.cancel))).await,
            FOUND => self.found(call.args),
            name if AUDIT_TOOLS.contains(&name) => Box::pin(self.read(&call)).await,
            other => HostResult::error(format!("Error: `{other}` is not one of your tools.")),
        }
    }
}
