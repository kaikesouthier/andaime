//! Language tools: which version a declaration comes to, and installing it with mise.
//!
//! Only mise's own tools and those of the aqua registry, whose downloads are checked, are
//! allowed: every other installer of mise runs scripts of other people at install time. mise runs
//! with an empty configuration in a container that sees no repository ([`super::container`]).

use super::Unready;
use super::container::{self, As, Job};
use super::declare::ToolRequest;
use super::store::{STORE_DIR, Store, Unit, Wanted};
use crate::docker::Docker;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

/// Finds out which versions exist.
const RESOLVE: &str = include_str!("resolve.sh");
const INSTALL: &str = include_str!("install.sh");
const INSTALL_YARN1: &str = include_str!("install-yarn1.sh");
/// How long finding out versions may take.
const RESOLVE_LIMIT: Duration = Duration::from_secs(120);
/// mise's installers that are off: they run what a plugin or a package brings, or check nothing.
const DISABLED_BACKENDS: &str = "asdf,vfox,npm,pipx,cargo,gem,go,spm,dotnet,ubi,github,gitlab,forgejo,conda,http,s3";
/// Yarn 1, which mise does not have and many repositories still name: its releases since 1.22,
/// each with the SHA-256 of its archive in the npm registry (compared with the hash published
/// there when this list was made). There will be no more of them.
const YARN1: [(&str, &str); 12] = [
    ("1.22.0", "de8871c4e2822cba80d58c2e72366fb78567ec56e873493c9ca0cca76c60f9a5"),
    ("1.22.4", "bc5316aa110b2f564a71a3d6e235be55b98714660870c5b6b2d2d3f12587fb58"),
    ("1.22.5", "055b4c40aa9d76e5477a62f63e4021f12adeef68f34b768873f779a8cefcca0c"),
    ("1.22.10", "05a22fff30d7d8e8005bed277bf20d55111ba2bed65a6b91a0fcd1307b71fd8d"),
    ("1.22.11", "2c320de14a6014f62d29c34fec78fdbb0bc71c9ccba48ed0668de452c1f5fe6c"),
    ("1.22.15", "5f700fb71b0d1f87d9f7f29de4ab052b35021c6626df25edb8bf60b2c4651d6a"),
    ("1.22.17", "267982c61119a055ba2b23d9cf90b02d3d16c202c03cb0c3a53b9633eae37249"),
    ("1.22.18", "2eb06b1b33398afa85d8cbcbc62bde1cd4c879a0d37d5e246920abf87fc2e2b3"),
    ("1.22.19", "732620bac8b1690d507274f025f3c6cfdc3627a84d9642e38a07452cc00e0f2e"),
    ("1.22.20", "f283c286f2731dc029203ff77bca71ce1a0db13174fe8cf61c9e9a917215ff02"),
    ("1.22.21", "dbed5b7e10c552ba0e1a545c948d5473bc6c5a28ce22a8fd27e493e3e5eb6370"),
    ("1.22.22", "c17d3797fb9a9115bf375e31bfd30058cac6bc9c3b8807a3d8cb2094794b51ca"),
];

/// What an install runs with.
#[derive(Clone, Debug)]
pub(crate) struct Installer {
    pub(crate) docker: Docker,
    pub(crate) worker: String,
    pub(crate) host_cpus: u32,
    /// The sandbox image's id.
    pub(crate) image: String,
    /// `uid:gid` of the worker, whose store this is.
    pub(crate) user: String,
}

/// mise's settings: nothing of its own outside `/tmp`, no other installers, no questions, and
/// nothing told to its version server about who installs what.
fn mise_env() -> Vec<(&'static str, String)> {
    [
        ("HOME", "/tmp"),
        ("MISE_YES", "1"),
        ("MISE_DISABLE_BACKENDS", DISABLED_BACKENDS),
        ("MISE_DATA_DIR", "/tmp/mise/data"),
        ("MISE_CACHE_DIR", "/tmp/mise/cache"),
        ("MISE_STATE_DIR", "/tmp/mise/state"),
        ("MISE_CONFIG_DIR", "/tmp/mise/config"),
        ("MISE_USE_VERSIONS_HOST_TRACK", "false"),
        ("MISE_GO_SET_GOBIN", "false"),
    ]
    .map(|(name, value)| (name, value.to_owned()))
    .to_vec()
}

impl Installer {
    /// The tools `requests` come to, in their order.
    ///
    /// # Errors
    /// One names a tool or version that does not exist, or that could not be found out.
    pub(crate) async fn resolve(&self, requests: &[ToolRequest]) -> Result<Vec<Wanted>, Unready> {
        let mut settled: Vec<Option<Wanted>> = Vec::new();
        let mut asked = Vec::new();
        for request in requests {
            let known = settled_already(request)?;
            if known.is_none() {
                asked.push(request);
            }
            settled.push(known);
        }
        if !asked.is_empty() {
            let mut answers = self.ask(&asked).await?.into_iter();
            for (slot, request) in settled.iter_mut().zip(requests) {
                if slot.is_none() {
                    *slot = answers.next().map(|version| Wanted::new(request, &version));
                }
            }
        }
        settled
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Unready::unavailable("mise did not answer for every tool"))
    }

    /// The versions mise has for `requests`, in their order.
    async fn ask(&self, requests: &[&ToolRequest]) -> Result<Vec<String>, Unready> {
        let job = Job {
            worker: &self.worker,
            image: &self.image,
            user: As::Worker(self.user.clone()),
            env: mise_env(),
            folder: None,
            script: RESOLVE,
            args: requests.iter().flat_map(|r| [r.tool.clone(), asked_version(r).to_owned()]).collect(),
            keep: false,
        };
        let done = container::run(&self.docker, &job, self.host_cpus, RESOLVE_LIMIT).await.map_err(|e| {
            Unready::unavailable(format!("the versions of the declared tools could not be found out: {e}"))
        })?;
        if !done.ran.ok() {
            return Err(Unready::unavailable(format!(
                "the versions of the declared tools could not be found out: {}",
                done.ran.last_words()
            )));
        }
        answers(&done.ran.stdout, requests)
    }

    /// Installs `wanted` into the store.
    ///
    /// # Errors
    /// It could not be downloaded, or not installed.
    pub(crate) async fn install(&self, store: &Store, wanted: &Wanted, limit: Duration) -> Result<(), Unready> {
        let name = wanted.unit_name();
        let failed = |why: String| {
            Unready::unavailable(format!("{} {} could not be installed: {why}", wanted.tool, wanted.version))
        };
        let folder = store.stage(&name).map_err(|e| failed(format!("its folder cannot be made: {e}")))?;
        let home = format!("{STORE_DIR}/{name}");
        let mut env = mise_env();
        env.retain(|(name, _)| *name != "MISE_DATA_DIR");
        env.extend([
            ("MISE_DATA_DIR", home.clone()),
            ("MISE_RUSTUP_HOME", format!("{home}/rustup")),
            ("MISE_CARGO_HOME", format!("{home}/cargo")),
        ]);
        let (script, args) = match yarn1(wanted) {
            Some((version, sum)) => (INSTALL_YARN1, vec![version.to_owned(), sum.to_owned()]),
            None => (
                INSTALL,
                vec![
                    wanted.tool.clone(),
                    wanted.version.clone(),
                    wanted.components.join(" "),
                    wanted.targets.join(" "),
                ],
            ),
        };
        let job = Job {
            worker: &self.worker,
            image: &self.image,
            user: As::Worker(self.user.clone()),
            env,
            folder: Some((folder, home.clone())),
            script,
            args,
            keep: false,
        };
        tracing::info!(tool = %wanted.tool, version = %wanted.version, "installing a tool a repository declares");
        let kept = match container::run(&self.docker, &job, self.host_cpus, limit).await {
            Err(e) => Err(failed(e.to_string())),
            Ok(done) if !done.ran.ok() => {
                let why = done.ran.last_words();
                Err(if never_works(&why) {
                    Unready::invalid(format!("{} {} cannot be installed here: {why}", wanted.tool, wanted.version))
                } else {
                    failed(why)
                })
            }
            Ok(done) => {
                let left_out = done.ran.stderr.trim();
                if !left_out.is_empty() {
                    tracing::warn!(unit = %name, left_out, "a tool was installed without a part of it");
                }
                let (path, env) = found(&done.ran.stdout, &home);
                store.keep(Unit::new(wanted, path, env)).map_err(|e| failed(format!("it cannot be stored: {e}")))
            }
        };
        if kept.is_err() {
            store.discard(&name);
        }
        kept
    }
}

/// The version of a request that needs no asking: a Yarn 1, and Rust's dated and moving channels,
/// which no list has.
fn settled_already(request: &ToolRequest) -> Result<Option<Wanted>, Unready> {
    let version = request.version.as_str();
    if request.tool == "yarn" && (version == "1" || version.starts_with("1.")) {
        let under = |known: &str| known == version || known.starts_with(&format!("{version}."));
        let newest = YARN1.iter().rev().map(|(known, _)| *known).find(|known| under(known));
        return if let Some(known) = newest {
            Ok(Some(Wanted::new(request, known)))
        } else {
            let known: Vec<&str> = YARN1.iter().map(|(known, _)| *known).collect();
            Err(no_such_version(request, &known.join(" ")))
        };
    }
    let channel = |name: &str| version == name || version.strip_prefix(name).is_some_and(is_date);
    if request.tool == "rust" && (channel("nightly") || channel("beta")) {
        return Ok(Some(Wanted::new(request, version)));
    }
    Ok(None)
}

/// `-2024-11-01`.
fn is_date(s: &str) -> bool {
    s.len() == 11
        && s.bytes().enumerate().all(|(i, b)| if matches!(i, 0 | 5 | 8) { b == b'-' } else { b.is_ascii_digit() })
}

/// What mise is asked for: it answers `stable` with itself, and a number is wanted.
fn asked_version(request: &ToolRequest) -> &str {
    if request.tool == "rust" && request.version == "stable" { "latest" } else { &request.version }
}

fn yarn1(wanted: &Wanted) -> Option<(&'static str, &'static str)> {
    YARN1.iter().find(|(version, _)| wanted.tool == "yarn" && wanted.version == *version).copied()
}

/// Reads what `resolve.sh` printed for `requests`: a version for each.
fn answers(printed: &str, requests: &[&ToolRequest]) -> Result<Vec<String>, Unready> {
    let mut lines = printed.lines();
    let mut versions = Vec::with_capacity(requests.len());
    for request in requests {
        let mut fields = lines.next().unwrap_or_default().splitn(3, '\t');
        let (kind, tool, rest) =
            (fields.next().unwrap_or_default(), fields.next().unwrap_or_default(), fields.next().unwrap_or_default());
        let mistake = |problem: String| Unready::invalid(request.place.mistake(problem).to_string());
        match kind {
            "ok" if tool == request.tool && is_version(rest) => versions.push(rest.to_owned()),
            "unknown" => return Err(mistake(no_such_tool(&request.tool, rest))),
            "unsupported" => {
                return Err(mistake(format!(
                    "`{}` cannot be installed as a tool here: only installers that run other people's scripts have \
                     it. If Debian has it, name its package in an `Aptfile`",
                    request.tool
                )));
            }
            "missing" => return Err(no_such_version(request, rest)),
            _ => {
                return Err(Unready::unavailable(format!(
                    "the versions of `{}` could not be found out: {}",
                    request.tool,
                    if rest.trim().is_empty() { "mise did not answer" } else { rest.trim() }
                )));
            }
        }
    }
    Ok(versions)
}

/// A version mise names is checked like a declared one: it goes into paths and arguments.
fn is_version(s: &str) -> bool {
    (1..=96).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn no_such_tool(tool: &str, known: &str) -> String {
    let mut near: Vec<(usize, &str)> = known
        .split_whitespace()
        .filter_map(|name| {
            let distance = distance(tool, name);
            let within = name.contains(tool) || (name.len() > 2 && tool.starts_with(name));
            (distance <= tool.len() / 3 || within).then_some((distance, name))
        })
        .collect();
    near.sort_unstable();
    let near: Vec<String> = near.iter().take(5).map(|(_, name)| format!("`{name}`")).collect();
    if near.is_empty() {
        format!("there is no tool `{tool}` in mise's registry; if Debian has it, name its package in an `Aptfile`")
    } else {
        format!("there is no tool `{tool}` in mise's registry; did you mean {}?", near.join(" or "))
    }
}

/// How many letters must change to make `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.bytes().enumerate() {
        let mut corner = i;
        let mut left = i + 1;
        if let Some(first) = row.first_mut() {
            *first = left;
        }
        for (cell, y) in row.iter_mut().skip(1).zip(b.bytes()) {
            let next = if x == y { corner } else { 1 + corner.min(left).min(*cell) };
            corner = *cell;
            *cell = next;
            left = next;
        }
    }
    row.last().copied().unwrap_or_default()
}

fn no_such_version(request: &ToolRequest, known: &str) -> Unready {
    let known: Vec<&str> = known.split_whitespace().filter(|v| is_version(v)).collect();
    // Not the previews of the next one, unless there is nothing else.
    let finished = |v: &&str| v.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let known = if known.iter().any(finished) { known.into_iter().filter(finished).collect() } else { known };
    // Those that share the most with what was asked for, the newest of them.
    let mut stem = request.version.as_str();
    let near = loop {
        let near: Vec<&str> =
            known.iter().copied().filter(|v| *v == stem || v.starts_with(&format!("{stem}."))).collect();
        if !near.is_empty() {
            break near;
        }
        match stem.rsplit_once('.') {
            Some((shorter, _)) => stem = shorter,
            None => break known.iter().copied().filter(|v| v.starts_with(|c: char| c.is_ascii_digit())).collect(),
        }
    };
    let shown: Vec<&str> = near.iter().rev().take(6).copied().collect();
    let exist =
        if shown.is_empty() { String::new() } else { format!("; there are, among others, {}", shown.join(", ")) };
    let problem = format!("there is no version `{}` of `{}`{exist}", request.version, request.tool);
    Unready::invalid(request.place.mistake(problem).to_string())
}

/// Whether what an install said means that it would fail the same everywhere: there is no such
/// download, or none for this machine.
fn never_works(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    [
        "404 not found",
        "status: 404",
        "(404",
        "unsupported os",
        "unsupported arch",
        "not supported on",
        "no precompiled",
        "does not support",
        "is not available for",
        "no asset found",
    ]
    .iter()
    .any(|sign| said.contains(sign))
}

/// What an install script said about its tool: its command folders, inside `home` only, and the
/// variables it needs.
fn found(printed: &str, home: &str) -> (Vec<String>, BTreeMap<String, String>) {
    let inside = |path: &str| {
        path.strip_prefix(home).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            && !path.contains(':')
            && !path.split('/').any(|part| part == "..")
    };
    let mut path = Vec::new();
    let mut env = BTreeMap::new();
    for line in printed.lines() {
        match line.split_once('\t') {
            Some(("bin", folder)) if inside(folder) => path.push(folder.to_owned()),
            Some(("env", json)) => {
                let Ok(Value::Object(said)) = serde_json::from_str(json) else { continue };
                for (name, value) in said {
                    if let Value::String(value) = value
                        && may_set(&name)
                        && !value.contains(['\0', '\n'])
                    {
                        env.insert(name, value);
                    }
                }
            }
            _ => {}
        }
    }
    (path, env)
}

/// Whether a tool may set the variable `name`: not the `PATH`, which is put together from
/// everything declared, nor what changes how programs start.
fn may_set(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !matches!(name, "PATH" | "HOME" | "SHELL" | "ENV" | "BASH_ENV" | "IFS" | "TMPDIR")
        && !name.starts_with("LD_")
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
