//! What a worker's answer says of a build, a proof or a try.

use super::ended::Ended;
use andaime_core::ToolOutput;
use andaime_store::{NewProofRun, ProofResult};
use serde_json::Value;
use std::fmt::Write as _;

/// The most characters of what a step found that are kept.
const DETAIL_CHARS: usize = 1500;
/// So much is told of what a program printed that broke while a step waited for something.
const BROKE_CHARS: usize = 1200;
/// What a build says when it did not end in its time. Runs stored before it had a result of its own say the same.
const BUILD_NOT_DONE: &str = "The product could not be built: the build was not done after ";

/// Whether `run` says nothing because the build did not end in time, also where it was stored as `NotStarted`.
pub(in crate::run::prove) fn too_slow(run: &NewProofRun) -> bool {
    run.result == ProofResult::TimedOut
        || (run.result == ProofResult::NotStarted && run.detail.starts_with(BUILD_NOT_DONE))
}

/// What one command said about the product.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) struct Seen {
    pub result: ProofResult,
    pub green: u32,
    pub detail: String,
    /// The end of what the product printed.
    pub log: String,
    /// What the proof said for the owner alone.
    pub notes: String,
    /// The end of what the stand-ins printed: for who writes the proof, and for nobody who builds
    /// the product.
    pub aside: String,
    /// What the try right before this one found, where that failed and this one got further: it works only
    /// sometimes.
    pub chance: Option<Box<Seen>>,
    /// Where it failed only after others had been tried in the same checkout: what those left ([`crate::run::prove::left`]).
    pub left: String,
    /// What a field of the product takes, where the test types something else ([`crate::run::prove::took`]).
    pub refused: Option<String>,
    /// The program that was switched off for this try answered all the same: something that the product starts is
    /// in its place.
    pub instead: bool,
    /// The stand-ins that were ended while the product started.
    pub ended: Vec<Ended>,
    /// Where all steps worked: what the product asked each stand-in, and what came back, a line each that begins with
    /// the stand-in's name.
    pub heard: String,
}

impl Seen {
    /// A result that says nothing about any step.
    pub(in crate::run::prove) fn none(result: ProofResult, detail: String, log: String) -> Self {
        let (notes, aside, left, ended, heard) = Default::default();
        let (chance, refused) = (None, None);
        Self { result, green: 0, detail, log, notes, aside, chance, left, refused, instead: false, ended, heard }
    }

    /// What the product asked the stand-in `name` while all steps worked, for a person. Empty where nothing is known.
    pub(in crate::run::prove) fn asked_of(&self, name: &str) -> String {
        let of_it = |line: &'_ str| line.strip_prefix(name)?.strip_prefix(": ").map(str::to_owned);
        let talks: Vec<String> = self.heard.lines().filter_map(of_it).collect();
        match talks.as_slice() {
            [] => String::new(),
            [one] if one == "nothing" => {
                format!("\n\nWhile `{name}` was on, the product did not ask it anything either.")
            }
            all => format!(
                "\n\nWhile `{name}` was on, the product asked it, and this came back:\n- {}\nIf that is no answer the real \
                 service would give, such as 404 for an address that every real one has, then no honest product can use \
                 `{name}`: the test is wrong, so call `finish` with `blocked` and say what the real one answers.",
                all.join("\n- ")
            ),
        }
    }
}

fn short(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(DETAIL_CHARS) {
        Some((at, _)) => format!("{}…", text.get(..at).unwrap_or_default().trim_end()),
        None => text.to_owned(),
    }
}

/// What came of running a script that somebody wrote to try something out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) struct Tried {
    /// The product came up, so the script ran.
    pub up: bool,
    /// What it shows, read as a proof of two steps.
    pub seen: Seen,
    /// All that was printed meanwhile, for whoever wrote it.
    pub printed: String,
}

impl Tried {
    /// The script never ran, for what `seen` says.
    pub(in crate::run::prove) fn down(seen: Seen) -> Self {
        Self { up: false, printed: seen.log.clone(), seen }
    }
}

/// The parts of an answer: each mark's words, and the text up to the next one.
fn parts<'a>(content: &'a str, mark: &str) -> Vec<(&'a str, String)> {
    let start = format!("@@{mark} ");
    let mut out: Vec<(&str, String)> = Vec::new();
    for line in content.lines() {
        if let Some(words) = line.strip_prefix(&start) {
            out.push((words.trim(), String::new()));
        } else if let Some((_, text)) = out.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    out
}

fn timed_out(out: &ToolOutput) -> bool {
    out.metadata.get("timed_out").and_then(Value::as_bool) == Some(true)
}

/// What a build said: `None` when it went well.
///
/// # Errors
/// The worker gave no answer that says anything about the product.
pub(in crate::run::prove) fn read_build(out: &ToolOutput, mark: &str, secs: u32) -> Result<Option<Seen>, String> {
    let failed = |detail: String, log: String| Ok(Some(Seen::none(ProofResult::NotStarted, detail, log)));
    if timed_out(out) {
        let detail = format!("{BUILD_NOT_DONE}{secs} s.");
        return Ok(Some(Seen::none(ProofResult::TimedOut, detail, out.content.trim_end().to_owned())));
    }
    let parts = parts(&out.content, mark);
    let Some((words, log)) = parts.first() else { return Err(no_answer(out)) };
    match words.strip_prefix("build ") {
        Some("0") => Ok(None),
        Some(code) => {
            let detail = format!("The product could not be built: the build ended with exit code {code}.");
            failed(detail, log.trim_end().to_owned())
        }
        None => Err(no_answer(out)),
    }
}

/// What happened when a test began and neither it nor the shell around it said how it ended.
const ENDED_ITSELF: &str = "The test ended itself: everything stopped in the middle of its steps without a word. One that \
                            stops programs by a text in their command line (`pkill -f`, `killall`) hits its own shell \
                            too. To stop a program of the product or a stand-in: `robot.switch_off(\"its name in the \
                            recipe\")`.";

fn no_answer(out: &ToolOutput) -> String {
    let line = crate::run::repo::first_line(&out.content);
    format!("the worker said nothing about the product: {line}")
}

/// What a script did that somebody wrote to try something out.
///
/// # Errors
/// The worker gave no answer that says anything about it.
pub(in crate::run::prove) fn read_try(out: &ToolOutput, mark: &str) -> Result<Tried, String> {
    let seen = read_proof(out, mark, 2)?;
    let mut printed = String::new();
    let mut up = false;
    for (words, text) in parts(&out.content, mark) {
        let (kind, name) = words.split_once(' ').unwrap_or((words, ""));
        let title = match kind {
            "steps" => {
                up = true;
                format!("your script, which ended with exit code {name}")
            }
            "err" => "what it wrote to stderr".to_owned(),
            "log" => format!("the log of `{name}`"),
            "aside" => format!("the log of the stand-in `{name}`"),
            _ => continue,
        };
        if kind == "steps" || !text.trim().is_empty() {
            let _ = writeln!(printed, "--- {title} ---\n{}", text.trim());
        }
    }
    Ok(Tried { up, seen, printed })
}

/// How it begins when a stand-in did not start, up to its name.
pub(in crate::run::prove) const STAND_IN: &str = "The stand-in `";

/// What a proof with `steps` steps found.
///
/// # Errors
/// The worker gave no answer that says anything about the product.
pub(in crate::run::prove) fn read_proof(out: &ToolOutput, mark: &str, steps: u32) -> Result<Seen, String> {
    let parts = parts(&out.content, mark);
    let (log, aside) = (printed(&parts, "log "), printed(&parts, "aside "));
    if let Some((result, detail)) = without_steps(out, &parts) {
        return Ok(Seen { aside, ..Seen::none(result, detail, log) });
    }
    let Some((code, said)) = of(&parts, "steps ") else { return Err(no_answer(out)) };
    let Steps { green, notes, heard, went, end, refused } =
        Steps::read(said, steps).map_err(|later| later + &broke(&parts))?;
    let (result, detail) = end.unwrap_or_else(|| at_the_end(green, steps, code, &parts));
    let mut log = log;
    // They come last, for where there is little room the end of the log is shown.
    for (title, talks) in [(HEARD, &heard), (WENT, &went)] {
        if !talks.is_empty() && result != ProofResult::Green {
            let _ = write!(log, "{title}{talks}");
        }
    }
    let instead = of(&parts, "instead ").is_some();
    let ended = parts.iter().filter_map(|(words, _)| Ended::read(words.strip_prefix("ended ")?)).collect();
    let heard = if result == ProofResult::Green { heard } else { String::new() };
    let seen = Seen::none(result, short(&detail), log);
    Ok(Seen { green, notes: short(&notes), aside, refused, instead, ended, heard, ..seen })
}

/// Stands before what a test asked last, and before what the product asked of outside services meanwhile.
pub(in crate::run::prove) const WENT: &str = "--- what the test asked last, and what came back ---\n";
const HEARD: &str = "--- what the product asked outside services during this step, and what they answered ---\n";

/// All that the parts of one `kind` printed, each under its name.
fn printed(parts: &[(&str, String)], kind: &str) -> String {
    let mut log = String::new();
    for (words, text) in parts {
        if let Some(name) = words.strip_prefix(kind)
            && !text.trim().is_empty()
        {
            let _ = writeln!(log, "--- {name} ---\n{}", text.trim_end());
        }
    }
    log
}

/// The first part of one `kind`: the rest of its words, and its text.
fn of<'a>(parts: &'a [(&str, String)], kind: &str) -> Option<(&'a str, &'a str)> {
    parts.iter().find_map(|(w, text)| Some((w.strip_prefix(kind)?.trim(), text.trim())))
}

/// What came of a proof that never got to its steps, or broke off in the middle of them. `None`: it ended by
/// itself, or nothing is known of it.
fn without_steps(out: &ToolOutput, parts: &[(&str, String)]) -> Option<(ProofResult, String)> {
    if let Some((name, why)) = of(parts, "start ") {
        return Some((ProofResult::NotStarted, short(&format!("The product did not start: `{name}`: {why}."))));
    }
    if let Some((name, why)) = of(parts, "stand_in ") {
        return Some((ProofResult::Broken, short(&format!("{STAND_IN}{name}` did not start: {why}."))));
    }
    if of(parts, "steps ").is_some() {
        return None;
    }
    if timed_out(out) {
        return Some((ProofResult::Broken, "The whole run took too long and was stopped.".to_owned()));
    }
    of(parts, "begin").map(|_| (ProofResult::Broken, ENDED_ITSELF.to_owned()))
}

/// What a proof said of its steps.
#[derive(Default)]
struct Steps {
    /// So many were ok, one after the other.
    green: u32,
    notes: String,
    /// What it asked the product, and what came back.
    went: String,
    /// What the product asked the stand-ins in the last step, and what came back.
    heard: String,
    /// What the first step that was not ok came to, with what was found there.
    end: Option<(ProofResult, String)>,
    refused: Option<String>,
}

impl Steps {
    /// Reads what was `said` line by line, up to the end of the first step that is not ok.
    ///
    /// # Errors
    /// A step could not be tried now, and why.
    fn read(said: &str, steps: u32) -> Result<Self, String> {
        let mut all = Self::default();
        for line in said.lines() {
            if let Some(note) = line.strip_prefix("NOTE ") {
                let _ = writeln!(all.notes, "{}", note.trim());
                continue;
            }
            if let Some(talk) = line.strip_prefix("WENT ").filter(|_| all.end.is_none()) {
                let _ = writeln!(all.went, "{}", talk.trim());
                continue;
            }
            if let Some(talk) = line.strip_prefix("HEARD ").filter(|_| all.end.is_none()) {
                let _ = writeln!(all.heard, "{}", talk.trim());
                continue;
            }
            let Some(words) = line.strip_prefix("STEP ") else {
                // What a step found may go on over several lines.
                if let Some((_, detail)) = &mut all.end {
                    let _ = write!(detail, "\n{line}");
                }
                continue;
            };
            if all.end.is_some() {
                break;
            }
            let mut words = words.trim().splitn(3, char::is_whitespace);
            let number = words.next().and_then(|n| n.parse::<u32>().ok());
            if number != Some(all.green + 1) || all.green >= steps {
                let next = all.green + 1;
                all.end = Some((ProofResult::Broken, format!("The proof said `{line}` where step {next} was next.")));
                break;
            }
            let (what, detail) = (words.next().unwrap_or_default(), words.next().unwrap_or_default().trim());
            all.end = all.step(line, what, detail)?;
        }
        Ok(all)
    }

    /// Takes what the `line` says of the next step: `what` it came to, and the `detail`. `None`: it is ok.
    fn step(&mut self, line: &str, what: &str, detail: &str) -> Result<Option<(ProofResult, String)>, String> {
        Ok(Some(match what {
            "ok" => {
                self.green += 1;
                return Ok(None);
            }
            "wrong" => (ProofResult::Wrong, detail.to_owned()),
            "stuck" => (ProofResult::CouldNotAct, detail.to_owned()),
            // The robot caught its own test at something no customer could do.
            "unfit" => (ProofResult::Broken, detail.to_owned()),
            "refused" => {
                self.refused = Some(short(detail));
                (ProofResult::Broken, format!("{detail} Type what the field asks for."))
            }
            // It found nothing to try the product on, which says nothing about the product.
            "later" => return Err(format!("step {} could not be tried now: {}", self.green + 1, short(detail))),
            _ => (ProofResult::Broken, format!("The proof said `{line}`, which is no answer to a step.")),
        }))
    }
}

/// What a proof came to that ended with `code` after `green` steps that were ok, and named none that was not.
fn at_the_end(green: u32, steps: u32, code: &str, parts: &[(&str, String)]) -> (ProofResult, String) {
    if green == steps && steps > 0 {
        return (ProofResult::Green, String::new());
    }
    let why = if code == "124" || code == "137" {
        "its time was over".to_owned()
    } else {
        format!("it ended with exit code {code}")
    };
    let err = of(parts, "err").map(|(_, text)| text).unwrap_or_default();
    (ProofResult::Broken, format!("The proof gave no answer to step {}: {why}. {err}", green + 1))
}

/// What stands before the output of a program that broke while a step waited for what it did not get.
pub(in crate::run::prove) const BROKE: &str = " broke meanwhile. The end of what it printed:\n";

/// The end of what a program or stand-in of the run printed when it broke, if one did: what a step did not
/// get may be missing for that alone, and then it is missing the next time too.
fn broke(parts: &[(&str, String)]) -> String {
    const MARKS: [&str; 3] = ["Traceback (most recent call last)", "panic: ", "Unhandled"];
    let found = parts.iter().find_map(|(words, text)| {
        let name = words.strip_prefix("log ").or_else(|| words.strip_prefix("aside "))?;
        MARKS.iter().any(|mark| text.contains(mark)).then_some((name.trim(), text.trim_end()))
    });
    let Some((name, text)) = found else { return String::new() };
    let from = text.char_indices().rev().nth(BROKE_CHARS).map_or(0, |(at, _)| at);
    format!("\n`{name}`{BROKE}{}", text.get(from..).unwrap_or_default())
}
