//! What a worker is asked to run for a proof, and what its answer says.
//!
//! A product is started, restarted and stopped inside one command, so nothing of it outlives the
//! run and nothing has to be kept alive between calls. What the product prints goes to files and
//! never to the answer's own lines: each part of the answer starts with a mark no program under
//! test is told.

mod answer;
mod ended;

pub(super) use answer::{BROKE, STAND_IN, Seen, Tried, WENT, read_build, read_proof, read_try, too_slow};

use super::clock;
use super::travel::Carry;
use super::{Proof, Recipe, Service};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ended::PRODUCT;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;

/// The end of each program's output the answer brings, in bytes.
const LOG_BYTES: usize = 3000;
/// The most of a long text that one command lays into a checkout, packed, in bytes.
const PART_BYTES: usize = 48 * 1024;
/// The most of the proof's own lines that is read, in bytes.
const STEP_BYTES: usize = 24_000;
/// How long a restart in the middle may take beyond the start itself, in seconds.
const STOP_SECS: u32 = 15;

/// What a stand-in is started with, up to its name: Python reads [`super::HEARS`] before it.
const NOTES: &str = r#"export PYTHONPATH="$PROOF/.heard${PYTHONPATH:+:$PYTHONPATH}" HEARD="${PROOF%/*}/heard"#;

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
product || { echo "$s: $(cat "$W/why")" >&2; exit 1; }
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

/// The same as [`put_service`] for a stand-in: what it is asked, and what it answers, is noted in a file with its name.
fn put_stand_in(s: &mut String, service: &Service, first: &str) {
    put_service(s, service, &format!("{first}{NOTES}/{}\"\n", service.name));
}

/// Lays down how `service` is started, with `first` before it.
fn put_service(s: &mut String, service: &Service, first: &str) {
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/{}\"", word(&format!("{first}{}", service.start)), service.name);
    put_ready(s, service);
}

fn put_ready(s: &mut String, service: &Service) {
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/{}.ready\"", word(&service.ready), service.name);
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
    s.push_str("mkdir -p \"$PROOF\" \"$RUN\" \"$W/log\" \"$W/pid\" \"$W/do\" \"$W/heard\"\n");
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
    let first = if clock::is_moved(proof) { format!("{}\n", clock::READS) } else { String::new() };
    if !first.is_empty() {
        s.push_str(clock::MAKE);
    }
    recipe.stand_ins.iter().for_each(|service| put_stand_in(&mut s, service, &first));
    recipe.start.iter().for_each(|service| put_service(&mut s, service, &first));
    let _ = writeln!(s, "printf '%s\\n' {} > \"$W/do/proof.run\"", word(&format!("{first}{}", proof.run)));
    let (own, back) = (names(recipe.start.iter()), names(recipe.start.iter().rev()));
    let aside = names(recipe.stand_ins.iter());
    let _ = writeln!(
        s,
        "cat > \"$W/lib\" <<'ANDAIME_LIB'\nSECS={} OWN='{own}' ASIDE='{aside}'{LIB}{PRODUCT}ANDAIME_LIB",
        recipe.ready_secs()
    );
    let all = names(recipe.start.iter().rev().chain(recipe.stand_ins.iter().rev()));
    let _ = writeln!(
        s,
        "cat > \"$RESTART\" <<'ANDAIME_RESTART'\nW=${{0%/*}}; . \"$W/lib\"\nBACK='{back}' ALL='{all}' \
         PLAYED='{}'{SWITCH}ANDAIME_RESTART",
        recipe.played.join(" ")
    );
    s.push_str(". \"$W/lib\"\n");
    let _ = writeln!(s, "trap 'for s in {all}; do down $s; done; rm -rf \"$W\"' EXIT");
    // Without a word about the steps after this one, the test ended its own shell.
    let _ = writeln!(s, "ok=1; echo \"@@{mark} begin\"");
    let failed = |kind: &str| format!("{{ ok=0; echo \"@@{mark} {kind} $s\"; cat \"$W/why\"; }}");
    if !aside.is_empty() {
        let _ = writeln!(s, "for s in {aside}; do up $s || {{ {}; break; }}; done", failed("stand_in"));
    }
    let _ = writeln!(s, "[ $ok = 0 ] || product || {}", failed("start"));
    let _ = writeln!(
        s,
        "if [ $ok = 1 ]; then\ntimeout -k 5 {} sh \"$W/do/proof.run\" > \"$W/steps\" 2> \"$W/err\" < /dev/null\nc=$?\necho \
         \"@@{mark} steps $c\"\nhead -c {STEP_BYTES} \"$W/steps\"; echo\necho \"@@{mark} err\"\ntail -c 2000 \"$W/err\"; \
         echo\nfi",
        proof.secs
    );
    if let Some(off) = &recipe.off {
        put_ready(&mut s, off);
        let ready = format!("timeout -k 1 5 sh \"$W/do/{}.ready\" > /dev/null 2>&1 < /dev/null", off.name);
        let _ = writeln!(s, "[ $ok = 0 ] || ! {ready} || echo \"@@{mark} instead {}\"", off.name);
    }
    let _ = writeln!(s, "[ ! -e \"$W/ended\" ] || sort -u \"$W/ended\" | sed \"s/^/@@{mark} ended /\"");
    let _ = writeln!(s, "for s in {own}; do echo \"@@{mark} log $s\"; tail -c {LOG_BYTES} \"$W/log/$s\"; echo; done");
    if !aside.is_empty() {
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

/// Keeps in the checkout what a build left in the home of its sandbox, such as a package or a browser: a sandbox
/// that gets another network is a new one, and only the checkout is the same.
pub(super) const KEEP_HOME: &str = "[ \"$HOME\" = /tmp ] || exit 0\nmkdir -p .andaime\ntar -cf .andaime/home.tar -C /tmp . \
                                    2> /dev/null\nexit 0\n";
/// Puts it where it was, in a sandbox that does not have it: one that nothing ran in for minutes is thrown away.
pub(super) const BRING_HOME: &str = "if [ -f .andaime/home.tar ] && [ ! -e /tmp/.andaime-home ]; then\ntar -xf \
                                     .andaime/home.tar -C /tmp 2> /dev/null\n: > /tmp/.andaime-home\nfi\n";

#[cfg(test)]
#[path = "script_tests.rs"]
mod tests;
