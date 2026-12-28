//! What a worker is asked to run for a proof, and what its answer says.
//!
//! A product is started, restarted and stopped inside one command, so nothing of it outlives the
//! run and nothing has to be kept alive between calls. What the product prints goes to files and
//! never to the answer's own lines: each part of the answer starts with a mark no program under
//! test is told.

use super::travel::Carry;
use super::{Proof, Recipe, Service};
use andaime_core::ToolOutput;
use andaime_store::ProofResult;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;

/// The end of each program's output the answer brings, in bytes.
const LOG_BYTES: usize = 3000;
/// The most of a long text that one command lays into a checkout, packed, in bytes.
const PART_BYTES: usize = 48 * 1024;
/// The most of the proof's own lines that is read, in bytes.
const STEP_BYTES: usize = 12_000;
/// The most characters of what a step found that are kept.
const DETAIL_CHARS: usize = 1500;
/// So much is told of what a program printed that broke while a step waited for something.
const BROKE_CHARS: usize = 1200;
/// How long a restart in the middle may take beyond the start itself, in seconds.
const STOP_SECS: u32 = 15;

/// Starts and stops the product's programs. `W` is the run's folder.
const LIB: &str = r#"
alive() {
  g=$1
  for f in /proc/[0-9]*/stat; do
    { read -r l < "$f"; } 2>/dev/null || continue
    set -- ${l##*) }
    [ "$1" != Z ] && [ "$3" = "$g" ] && return 0
  done
  return 1
}
gone() {
  n=0
  while alive "$1"; do n=$((n+1)); [ $n -lt "$2" ] || return 1; sleep 0.1; done
}
down() {
  [ -s "$W/pid/$1" ] || return 0
  p=$(cat "$W/pid/$1"); rm -f "$W/pid/$1"
  kill -TERM "-$p" 2>/dev/null
  gone "$p" 80 || { kill -KILL "-$p" 2>/dev/null; gone "$p" 30; }
}
up() {
  rm -f "$W/pid/$1.end"
  setsid sh -c 'sh "$1"; echo $? > "$2"' up "$W/do/$1" "$W/pid/$1.end" >> "$W/log/$1" 2>&1 < /dev/null &
  echo $! > "$W/pid/$1"
  till=$(($(date +%s)+SECS))
  while :; do
    e=$(cat "$W/pid/$1.end" 2>/dev/null)
    case $e in ''|0) ;; *) echo "it ended by itself with exit code $e" > "$W/why"; return 1;; esac
    timeout -k 1 5 sh "$W/do/$1.ready" > "$W/said" 2>&1 && return 0
    r=$?
    [ "$(date +%s)" -lt $till ] || {
      echo "it was not ready after $SECS s: \`ready\` ended with exit code $r $(tail -c 300 "$W/said" | tr '\n' ' ')" > "$W/why"
      return 1
    }
    sleep 0.5
  done
}
"#;

/// What `$RESTART` does: the whole product stops and starts again, or, with `off` or `on` and a name,
/// one program does. A pretend product plays the programs in `PLAYED`: it finds a file for each that
/// is off.
const SWITCH: &str = r#"
one() {
  for s in $PLAYED; do
    [ "$s" = "$2" ] || continue
    if [ "$1" = on ]; then rm -f "$RUN/off/$2"; else mkdir -p "$RUN/off" && : > "$RUN/off/$2"; fi
    return
  done
  for s in $ALL; do
    [ "$s" = "$2" ] || continue
    if [ "$1" = off ]; then down "$2"; return 0; fi
    [ -s "$W/pid/$2" ] && return 0
    up "$2" || { echo "$2: $(cat "$W/why")" >&2; return 1; }
    return 0
  done
  echo "the recipe has no program or stand-in \`$2\`, only:" $PLAYED $ALL >&2
  return 3
}
case $1 in on|off) one "$1" "$2"; exit;; esac
rm -rf "$RUN/off"
for s in $BACK; do down $s; done
for s in $OWN; do up $s || { echo "$s: $(cat "$W/why")" >&2; exit 1; }; done
"#;

/// `text` as one word of a shell command.
pub(super) fn word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A setting's value as one word, with the run's own folders, the checkout and what the settings `all` hide
/// filled in.
fn setting(value: &str, all: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut parts = value.split('$');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        let name = part.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or_default();
        let hidden = name.strip_prefix(REAL).is_some_and(|name| all.contains_key(name));
        let known =
            if hidden { Some(name) } else { ["RUN", "PROOF", "SEED", "PWD"].into_iter().find(|k| part.starts_with(k)) };
        match known.and_then(|name| Some((name, part.strip_prefix(name)?))) {
            // A mark that no value holds: the quotes around it come after those of the value.
            Some((name, rest)) => out.extend(["\0", name, "\0", rest]),
            None => out.extend(["$", part]),
        }
    }
    let mut quoted = String::new();
    for (n, part) in word(&out).split('\0').enumerate() {
        if n % 2 == 0 { quoted.push_str(part) } else { quoted.extend(["'\"$", part, "\"'"]) }
    }
    quoted
}

/// What stands before the name of a setting in the name of what it hides: the address of a real service,
/// where the recipe puts its stand-in.
const REAL: &str = "REAL_";

/// The settings of one run: the recipe's, what is different for `proof`, and what is for its pretend product.
fn settings(recipe: &Recipe, proof: &Proof) -> BTreeMap<String, String> {
    let mut all = recipe.env.clone();
    let pretend = proof.pretend.as_ref().filter(|_| recipe.pretends);
    let own = |name: &String| pretend.is_some_and(|p| p.env.contains_key(name));
    all.extend(proof.env.iter().filter(|(name, _)| !own(name)).map(|(name, value)| (name.clone(), value.clone())));
    all
}

/// The files below `$PROOF` that `command` names.
pub(super) fn proof_files(command: &str) -> impl Iterator<Item = &str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    command.split('$').skip(1).filter_map(move |rest| {
        let rest = rest.strip_prefix("{PROOF}").or_else(|| rest.strip_prefix("PROOF"))?;
        let path = rest.strip_prefix('"').unwrap_or(rest).strip_prefix('/')?;
        let name = path.split(|c: char| !plain(c)).next()?.trim_end_matches('/');
        (!name.is_empty()).then_some(name)
    })
}

/// `text` as it travels inside a command: `base64 -d | gzip -dc` makes it again.
pub(super) fn pack(text: &str) -> String {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    // Writing to memory cannot fail.
    let packed = gz.write_all(text.as_bytes()).and_then(|()| gz.finish()).unwrap_or_default();
    STANDARD.encode(packed)
}

/// Defines `put <name> <packed text>`, which makes the file `<name>` below `$PROOF`.
pub(super) const PUT: &str = "put() { mkdir -p \"$(dirname \"$PROOF/$1\")\" && printf %s \"$2\" | base64 -d | \
                              gzip -dc > \"$PROOF/$1\"; }\n";

fn put_files<'a>(s: &mut String, files: impl IntoIterator<Item = (&'a String, &'a String)>) {
    for (name, text) in files {
        let _ = writeln!(s, "put {} {}", word(name), pack(text));
    }
}

/// The command that makes `files` below the folder `dir` of the checkout, unless the folder is
/// there.
pub(super) fn lay(dir: &str, files: &BTreeMap<String, String>) -> String {
    let mut s = format!("D={}\n[ -e \"$D\" ] && exit 0\nset -e\nPROOF=\"$D.new\"\nrm -rf \"$PROOF\"\n{PUT}", word(dir));
    put_files(&mut s, files);
    s.push_str("mv \"$PROOF\" \"$D\"\n");
    s
}

/// A long text in as many files as commands are needed to lay it down: `name.md`, `name-2.md` and so
/// on, each but the last with a line that says where it goes on.
pub(super) fn split(name: &str, text: &str) -> Vec<(String, String)> {
    let mut parts = vec![text.to_owned()];
    while let Some(n) = parts.iter().position(|p| pack(p).len() > PART_BYTES) {
        let part = parts.remove(n);
        let half = part.lines().count() / 2;
        let at: usize = match half {
            0 => part.char_indices().nth(part.chars().count() / 2).map_or(0, |(at, _)| at),
            _ => part.split_inclusive('\n').take(half).map(str::len).sum(),
        };
        let (first, second) = part.split_at_checked(at).unwrap_or((&part, ""));
        parts.insert(n, second.to_owned());
        parts.insert(n, first.to_owned());
    }
    let (stem, last) = (name.strip_suffix(".md").unwrap_or(name), parts.len());
    let file = |n: usize| if n == 0 { name.to_owned() } else { format!("{stem}-{}.md", n + 1) };
    let mut files = Vec::with_capacity(last);
    for (n, mut text) in parts.into_iter().enumerate() {
        if n + 1 < last {
            text += &format!("\n(It goes on in `{}`.)\n", file(n + 1));
        }
        files.push((file(n), text));
    }
    files
}

/// The command that puts `files` into the folder `dir` of the checkout, in place of those with their
/// names.
pub(crate) fn lay_over(dir: &str, files: &BTreeMap<String, String>) -> String {
    let mut s = format!("set -e\nPROOF={}\n{PUT}", word(dir));
    put_files(&mut s, files);
    s
}

fn put_service(s: &mut String, service: &Service) {
    let name = &service.name;
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/{name}\"", word(&service.start));
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/{name}.ready\"", word(&service.ready));
}

fn names<'a>(services: impl Iterator<Item = &'a Service>) -> String {
    services.map(|s| s.name.as_str()).collect::<Vec<_>>().join(" ")
}

/// The command that builds the product, once for a round.
pub(super) fn build(recipe: &Recipe, mark: &str) -> String {
    format!(
        "l=$(mktemp) || exit 97\nsh -c {} > \"$l\" 2>&1 < /dev/null\nc=$?\necho \"@@{mark} build $c\"\ntail -c {LOG_BYTES} \
         \"$l\"\nrm -f \"$l\"\n",
        word(&recipe.build)
    )
}

/// The command that starts the product with new, empty data, runs `proof` against it and stops
/// everything. `seed` is what the proof makes the run's names and secrets from, `carry` which files the
/// command brings along.
pub(super) fn prove(recipe: &Recipe, proof: &Proof, carry: &Carry, mark: &str, seed: &str) -> String {
    let mut s = String::from("W=$(mktemp -d) || exit 97\n");
    s.push_str("export PROOF=\"$W/files\" RUN=\"$W/run\" RESTART=\"$W/restart\"\n");
    let _ = writeln!(s, "export SEED={} GO_ON_TO={}", word(seed), recipe.go_on_to);
    s.push_str("mkdir -p \"$PROOF\" \"$RUN\" \"$W/log\" \"$W/pid\" \"$W/do\"\n");
    carry.write(&mut s, (recipe, proof), mark);
    // What plays a program that the product starts itself is found under that program's name.
    s.push_str("[ ! -d \"$PROOF/bin\" ] || { chmod -R a+x \"$PROOF/bin\"; export PATH=\"$PROOF/bin:$PATH\"; }\n");
    let env = settings(recipe, proof);
    for name in env.keys() {
        let _ = writeln!(s, "[ -z \"${{{name}:-}}\" ] || export {REAL}{name}=\"${name}\"");
    }
    for (name, value) in &env {
        let _ = writeln!(s, "export {name}={}", setting(value, &env));
    }
    for service in recipe.stand_ins.iter().chain(&recipe.start) {
        put_service(&mut s, service);
    }
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/proof.run\"", word(&proof.run));
    let _ = writeln!(s, "cat > \"$W/lib\" <<'ANDAIME_LIB'\nSECS={}{LIB}ANDAIME_LIB", recipe.ready_secs());
    let (own, back) = (names(recipe.start.iter()), names(recipe.start.iter().rev()));
    let all = names(recipe.start.iter().rev().chain(recipe.stand_ins.iter().rev()));
    let _ = writeln!(
        s,
        "cat > \"$RESTART\" <<'ANDAIME_RESTART'\nW=${{0%/*}}; . \"$W/lib\"\nOWN='{own}' BACK='{back}' ALL='{all}' \
         PLAYED='{}'{SWITCH}ANDAIME_RESTART",
        recipe.played.join(" ")
    );
    s.push_str(". \"$W/lib\"\n");
    let _ = writeln!(s, "trap 'for s in {all}; do down $s; done; rm -rf \"$W\"' EXIT");
    // Without a word about the steps after this one, the test ended its own shell.
    let _ = writeln!(s, "ok=1; echo \"@@{mark} begin\"");
    for (kind, list) in [("stand_in", names(recipe.stand_ins.iter())), ("start", own.clone())] {
        if !list.is_empty() {
            let _ = writeln!(
                s,
                "[ $ok = 0 ] || for s in {list}; do up $s || {{ ok=0; echo \"@@{mark} {kind} $s\"; cat \"$W/why\"; \
                 break; }}; done"
            );
        }
    }
    let _ = writeln!(
        s,
        "if [ $ok = 1 ]; then\ntimeout -k 5 {} sh \"$W/do/proof.run\" > \"$W/steps\" 2> \"$W/err\" < /dev/null\nc=$?\necho \
         \"@@{mark} steps $c\"\nhead -c {STEP_BYTES} \"$W/steps\"; echo\necho \"@@{mark} err\"\ntail -c 2000 \"$W/err\"; \
         echo\nfi",
        proof.secs
    );
    let _ = writeln!(s, "for s in {own}; do echo \"@@{mark} log $s\"; tail -c {LOG_BYTES} \"$W/log/$s\"; echo; done");
    if !recipe.stand_ins.is_empty() {
        let aside = names(recipe.stand_ins.iter());
        let _ = writeln!(s, "for s in {aside}; do echo \"@@{mark} aside $s\"; tail -c 1500 \"$W/log/$s\"; echo; done");
    }
    let _ = writeln!(s, "echo \"@@{mark} end\"");
    s
}

/// The command that adds `packages` to those the checkout declares, each once.
pub(super) fn declare(packages: &[String]) -> String {
    let names = packages.join(" ");
    format!("for p in {names}; do grep -qxF -- \"$p\" Aptfile 2>/dev/null || printf '\\n%s\\n' \"$p\" >> Aptfile; done")
}

/// How long [`prove`]'s command may take at most, in seconds.
pub(super) fn prove_secs(recipe: &Recipe, proof: &Proof) -> u32 {
    let services = u32::try_from(recipe.start.len() + recipe.stand_ins.len()).unwrap_or(u32::MAX);
    let starting = services.saturating_mul(recipe.ready_secs().saturating_add(STOP_SECS));
    // The proof's own time holds its restarts, but not the start before it and the stop after it.
    starting.saturating_add(proof.secs).saturating_add(30)
}

/// What one command said about the product.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seen {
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
    /// Where it failed only after others had been tried in the same checkout: what those left ([`super::left`]).
    pub left: String,
    /// What a field of the product takes, where the test types something else ([`super::took`]).
    pub refused: Option<String>,
}

impl Seen {
    /// A result that says nothing about any step.
    pub(super) fn none(result: ProofResult, detail: String, log: String) -> Self {
        let (notes, aside, left) = Default::default();
        Self { result, green: 0, detail, log, notes, aside, chance: None, left, refused: None }
    }
}

fn short(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(DETAIL_CHARS) {
        Some((at, _)) => format!("{}…", text.get(..at).unwrap_or_default().trim_end()),
        None => text.to_owned(),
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
pub(super) fn read_build(out: &ToolOutput, mark: &str, secs: u32) -> Result<Option<Seen>, String> {
    let failed = |detail: String, log: String| Ok(Some(Seen::none(ProofResult::NotStarted, detail, log)));
    if timed_out(out) {
        return failed(
            format!("The product could not be built: the build was not done after {secs} s."),
            String::new(),
        );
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

/// How it begins when a stand-in did not start, up to its name.
pub(super) const STAND_IN: &str = "The stand-in `";

/// What a proof with `steps` steps found.
///
/// # Errors
/// The worker gave no answer that says anything about the product.
pub(super) fn read_proof(out: &ToolOutput, mark: &str, steps: u32) -> Result<Seen, String> {
    let parts = parts(&out.content, mark);
    let printed = |kind: &str| {
        let mut log = String::new();
        for (words, text) in &parts {
            if let Some(name) = words.strip_prefix(kind)
                && !text.trim().is_empty()
            {
                let _ = writeln!(log, "--- {name} ---\n{}", text.trim_end());
            }
        }
        log
    };
    let (log, aside) = (printed("log "), printed("aside "));
    let of = |kind: &str| parts.iter().find_map(|(w, text)| Some((w.strip_prefix(kind)?.trim(), text.trim())));
    if let Some((name, why)) = of("start ") {
        let detail = short(&format!("The product did not start: `{name}`: {why}."));
        return Ok(Seen { aside, ..Seen::none(ProofResult::NotStarted, detail, log) });
    }
    if let Some((name, why)) = of("stand_in ") {
        let detail = short(&format!("{STAND_IN}{name}` did not start: {why}."));
        return Ok(Seen { aside, ..Seen::none(ProofResult::Broken, detail, log) });
    }
    let Some((code, said)) = of("steps ") else {
        if timed_out(out) {
            let detail = "The whole run took too long and was stopped.".to_owned();
            return Ok(Seen { aside, ..Seen::none(ProofResult::Broken, detail, log) });
        }
        if of("begin").is_some() {
            return Ok(Seen { aside, ..Seen::none(ProofResult::Broken, ENDED_ITSELF.to_owned(), log) });
        }
        return Err(no_answer(out));
    };
    let mut green = 0u32;
    let (mut notes, mut went) = (String::new(), String::new());
    let mut end: Option<(ProofResult, String)> = None;
    let mut refused = None;
    for line in said.lines() {
        if let Some(note) = line.strip_prefix("NOTE ") {
            let _ = writeln!(notes, "{}", note.trim());
            continue;
        }
        if let Some(talk) = line.strip_prefix("WENT ").filter(|_| end.is_none()) {
            let _ = writeln!(went, "{}", talk.trim());
            continue;
        }
        let Some(words) = line.strip_prefix("STEP ") else {
            // What a step found may go on over several lines.
            if let Some((_, detail)) = &mut end {
                let _ = write!(detail, "\n{line}");
            }
            continue;
        };
        if end.is_some() {
            break;
        }
        let mut words = words.trim().splitn(3, char::is_whitespace);
        let number = words.next().and_then(|n| n.parse::<u32>().ok());
        let (what, detail) = (words.next().unwrap_or_default(), words.next().unwrap_or_default().trim());
        if number != Some(green + 1) || green >= steps {
            end = Some((ProofResult::Broken, format!("The proof said `{line}` where step {} was next.", green + 1)));
            break;
        }
        end = match what {
            "ok" => {
                green += 1;
                None
            }
            "wrong" => Some((ProofResult::Wrong, detail.to_owned())),
            "stuck" => Some((ProofResult::CouldNotAct, detail.to_owned())),
            // The robot caught its own test at something no customer could do.
            "unfit" => Some((ProofResult::Broken, detail.to_owned())),
            "refused" => {
                refused = Some(short(detail));
                Some((ProofResult::Broken, format!("{detail} Type what the field asks for.")))
            }
            // It found nothing to try the product on, which says nothing about the product.
            "later" => {
                let why = short(detail);
                return Err(format!("step {} could not be tried now: {why}{}", green + 1, broke(&parts)));
            }
            _ => Some((ProofResult::Broken, format!("The proof said `{line}`, which is no answer to a step."))),
        };
    }
    let (result, detail) = match end {
        Some(end) => end,
        None if green == steps && steps > 0 => (ProofResult::Green, String::new()),
        None => {
            let why = if code == "124" || code == "137" {
                "its time was over".to_owned()
            } else {
                format!("it ended with exit code {code}")
            };
            let err = of("err").map(|(_, text)| text).unwrap_or_default();
            (ProofResult::Broken, format!("The proof gave no answer to step {}: {why}. {err}", green + 1))
        }
    };
    // It comes last, for where there is little room the end of the log is shown.
    let log = if went.is_empty() || result == ProofResult::Green {
        log
    } else {
        format!("{log}--- what the test asked last, and what came back ---\n{went}")
    };
    Ok(Seen { green, notes: short(&notes), aside, refused, ..Seen::none(result, short(&detail), log) })
}

/// What stands before the output of a program that broke while a step waited for what it did not get.
pub(super) const BROKE: &str = " broke meanwhile. The end of what it printed:\n";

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

#[cfg(test)]
mod tests {
    use super::*;

    fn said(steps: &str, code: &str) -> ToolOutput {
        ToolOutput::ok(format!("@@m steps {code}\n{steps}\n@@m err\nboom\n@@m log backend\nlistening\n\n[exit code 0]"))
    }

    fn read(steps: &str, code: &str) -> Seen {
        read_proof(&said(steps, code), "m", 3).unwrap()
    }

    #[test]
    fn every_step_true_is_green_and_the_first_other_one_ends_the_run() {
        let all = read("STEP 1 ok\nSTEP 2 ok\nNOTE made ana@example.test\nSTEP 3 ok", "0");
        assert_eq!((all.result, all.green, all.notes.as_str()), (ProofResult::Green, 3, "made ana@example.test"));
        assert!(all.log.contains("--- backend ---\nlistening"), "{}", all.log);
        let two = read("STEP 1 ok\nSTEP 2 wrong the page still says Sign in\nafter the form was sent\nSTEP 3 ok", "1");
        assert_eq!((two.result, two.green), (ProofResult::Wrong, 1));
        assert_eq!(two.detail, "the page still says Sign in\nafter the form was sent");
        let keys = read("STEP 1 ok\nWENT GET /keys -> 200: {\"ssh_keys\": []}\nSTEP 2 wrong no key", "1");
        assert_eq!((keys.green, keys.detail.as_str()), (1, "no key"));
        let end = "--- what the test asked last, and what came back ---\nGET /keys -> 200: {\"ssh_keys\": []}\n";
        assert!(keys.log.contains("listening") && keys.log.ends_with(end), "{}", keys.log);
        let stuck = read("STEP 1 stuck no button Create account", "1");
        assert_eq!((stuck.result, stuck.green), (ProofResult::CouldNotAct, 0));
        let refused = read("STEP 1 ok\nSTEP 2 refused The field takes only digits.", "1");
        assert_eq!((refused.result, refused.green), (ProofResult::Broken, 1));
        assert_eq!(refused.detail, "The field takes only digits. Type what the field asks for.");
        assert_eq!(refused.refused.as_deref(), Some("The field takes only digits."));
    }

    #[test]
    fn a_proof_that_says_nothing_about_a_step_is_broken_itself() {
        for (steps, code, why) in [
            ("STEP 1 ok", "1", "exit code 1. boom"),
            ("", "124", "its time was over"),
            ("STEP 2 ok", "0", "where step 1 was next"),
            ("STEP 1 maybe", "0", "no answer to a step"),
            ("STEP 1 ok\nSTEP 2 ok\nSTEP 3 ok\nSTEP 4 ok", "0", "where step 4 was next"),
        ] {
            let seen = read(steps, code);
            assert_eq!(seen.result, ProofResult::Broken, "{steps}");
            assert!(seen.detail.contains(why), "{steps}: {}", seen.detail);
        }
        let later = read_proof(&said("STEP 1 ok\nSTEP 2 later no place was free", "1"), "m", 3);
        assert_eq!(later.unwrap_err(), "step 2 could not be tried now: no place was free");
        // What was to give the place had broken: waiting again would bring as little.
        let out = "@@m steps 1\nSTEP 1 later no place was free\n@@m aside bank\nlistening\n@@m aside harness\n\
                   listening\nTraceback (most recent call last)\nUnboundLocalError: '_taken'\n@@m end\n";
        let why = read_proof(&ToolOutput::ok(out), "m", 3).unwrap_err();
        assert!(
            why.starts_with("step 1 could not be tried now: no place was free\n`harness` broke meanwhile."),
            "{why}"
        );
        assert!(why.ends_with("UnboundLocalError: '_taken'") && why.contains(BROKE), "{why}");
    }

    #[test]
    fn a_product_that_does_not_build_or_start_is_red_and_a_silent_worker_is_not() {
        let down =
            ToolOutput::ok("@@m start backend\nit ended by itself with exit code 1\n@@m log backend\nno module\n");
        let seen = read_proof(&down, "m", 3).unwrap();
        assert_eq!((seen.result, seen.green), (ProofResult::NotStarted, 0));
        assert!(seen.detail.contains("`backend`: it ended by itself") && seen.log.contains("no module"), "{seen:?}");
        let stand_in = ToolOutput::ok("@@m stand_in proxmox\nit was not ready after 5 s\n");
        assert_eq!(read_proof(&stand_in, "m", 3).unwrap().result, ProofResult::Broken, "not the product's fault");
        assert!(read_proof(&ToolOutput::error("no space left"), "m", 3).is_err());
        let shot = ToolOutput::ok("@@m begin\n[processes the command left running in the background were killed]\n");
        let seen = read_proof(&shot, "m", 3).unwrap();
        assert_eq!(seen.result, ProofResult::Broken, "a test that kills its own shell is no silent worker");
        assert!(seen.detail.contains("pkill -f") && seen.detail.contains("switch_off"), "{}", seen.detail);

        assert_eq!(read_build(&ToolOutput::ok("@@m build 0\nfine"), "m", 9).unwrap(), None);
        let broken = read_build(&ToolOutput::ok("@@m build 2\ntype error"), "m", 9).unwrap().unwrap();
        assert_eq!((broken.result, broken.log.as_str()), (ProofResult::NotStarted, "type error"));
        let slow = ToolOutput::error("").with_metadata(serde_json::json!({"timed_out": true}));
        assert!(read_build(&slow, "m", 9).unwrap().unwrap().detail.contains("not done after 9 s"));
        assert!(read_build(&ToolOutput::error("no space left"), "m", 9).is_err());
    }

    #[test]
    fn a_product_that_prints_marks_or_steps_of_its_own_changes_nothing() {
        let out = ToolOutput::ok(
            "@@m steps 1\nSTEP 1 wrong nothing there\n@@m log backend\nSTEP 1 ok\n@@x steps 0\nSTEP 2 ok\n",
        );
        let seen = read_proof(&out, "m", 1).unwrap();
        assert_eq!((seen.result, seen.green), (ProofResult::Wrong, 0));
    }

    #[test]
    fn quotes_and_the_runs_own_folders_survive_the_shell() {
        assert_eq!(word("it's"), r"'it'\''s'");
        let all = BTreeMap::from([("API".to_owned(), String::new())]);
        let setting = |value: &str| setting(value, &all);
        assert_eq!(setting("$RUN/a b.db"), "''\"$RUN\"'/a b.db'");
        assert_eq!(setting("$PWD/out/tool"), "''\"$PWD\"'/out/tool'");
        assert_eq!(setting("$HOME"), "'$HOME'", "nothing else is filled in");
        assert_eq!(setting("a's $REAL_API/v1"), "'a'\\''s '\"$REAL_API\"'/v1'", "what a setting hides");
        assert_eq!(setting("$REAL_KEY and $REAL_API_2"), "'$REAL_KEY and $REAL_API_2'");
    }

    /// The real thing: a small product that keeps its data in a file, and one that forgets it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_product_is_started_restarted_asked_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let service =
            |start: &str| Service { name: "app".into(), start: start.into(), ready: "test -e \"$RUN/up\"".into() };
        // It counts its starts in the data folder, starts a program that the test brings, and removes its mark when it
        // is stopped.
        let app = "game --world one || exit 9; n=$(cat \"$RUN/n\" 2>/dev/null || echo 0); echo $((n+1)) > \"$RUN/n\"; echo started; \
                   trap 'rm -f \"$RUN/up\"; exit 0' TERM; touch \"$RUN/up\"; sleep 60 & wait";
        let recipe = Recipe {
            build: "echo built > out".into(),
            start: vec![service(app)],
            start_secs: 10,
            env: [("GREETING".to_owned(), "it's $SEED".to_owned())].into(),
            files: [("bin/game".to_owned(), "#!/bin/sh\necho \"$@\" >> \"$RUN/played\"\n".to_owned())].into(),
            ..Recipe::default()
        };
        let proof = Proof {
            run: "sh \"$PROOF/t/a.sh\"".into(),
            files: [(
                "t/a.sh".to_owned(),
                "[ \"$GREETING\" = \"it's s33d\" ] && echo STEP 1 ok\nsh \"$RESTART\" || echo STEP 2 wrong it did not come \
                 back\n[ \"$(cat \"$RUN/n\")\" = 2 ] && [ \"$(grep -cx -e '--world one' \"$RUN/played\")\" = 2 ] && echo \
                 STEP 2 ok\n"
                    .to_owned(),
            )]
            .into(),
            secs: 30,
            ..Proof::default()
        };
        let run = |command: String| {
            let dir = dir.path().to_owned();
            async move {
                let done = tokio::process::Command::new("sh").arg("-c").arg(command).current_dir(dir).output().await;
                let done = done.unwrap();
                ToolOutput::ok(format!(
                    "{}{}",
                    String::from_utf8_lossy(&done.stdout),
                    String::from_utf8_lossy(&done.stderr)
                ))
            }
        };
        // Another test of the same product has a setting of its own, made of what the recipe's hides.
        let mut own = proof.clone();
        own.env = [("GREETING".to_owned(), "$REAL_GREETING's $SEED".to_owned())].into();
        let told = format!("GREETING=it\n{}", prove(&recipe, &own, &Carry::default(), "m", "s33d"));
        let out = run(format!("export {told}")).await;
        assert_eq!(read_proof(&out, "m", 2).unwrap().green, 2, "{}", out.content);

        assert_eq!(read_build(&run(build(&recipe, "m")).await, "m", 9).unwrap(), None);
        assert!(dir.path().join("out").exists(), "it is built in the checkout");
        let out = run(prove(&recipe, &proof, &Carry::default(), "m", "s33d")).await;
        let seen = read_proof(&out, "m", 2).unwrap();
        assert_eq!((seen.result, seen.green), (ProofResult::Green, 2), "{seen:?} {}", out.content);
        assert_eq!(seen.log.matches("started").count(), 2, "both starts are in the log: {}", seen.log);

        let dead = Recipe { start: vec![service("echo no such file; exit 3")], ..recipe.clone() };
        let seen = read_proof(&run(prove(&dead, &proof, &Carry::default(), "m", "s")).await, "m", 2).unwrap();
        assert_eq!(seen.result, ProofResult::NotStarted);
        assert!(seen.detail.contains("exit code 3") && seen.log.contains("no such file"), "{seen:?}");
        let late = Recipe { start: vec![service("sleep 60")], start_secs: 1, ..recipe };
        let seen = read_proof(&run(prove(&late, &proof, &Carry::default(), "m", "s")).await, "m", 2).unwrap();
        assert!(seen.detail.contains("not ready after 1 s: `ready` ended with exit code 1"), "{seen:?}");
    }
}
