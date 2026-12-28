//! What a repository declares it needs: the language tools and Debian packages named in the files
//! at the root of a checkout.
//!
//! **The files are data written by whoever writes the repository.** They are parsed here and
//! nowhere else: mise never sees one, since its configuration can run hooks, tasks and scripts.
//! Every name and version is checked against a small alphabet before anything else gets it, so
//! none can be read as an option, a path or a shell word further on.
//!
//! The first file that names a tool decides its version, in the order of [`read`]: `mise.toml`,
//! `.mise.toml` and `.tool-versions` name tools outright, the other files (`.nvmrc`, `go.mod` and
//! the like) say it in their own way.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// The most bytes read of a file.
pub(crate) const MAX_FILE: usize = 64 * 1024;
/// The most tools, packages, and Rust components or targets one repository may declare.
const MAX_TOOLS: usize = 32;
const MAX_PACKAGES: usize = 100;
const MAX_PARTS: usize = 16;
/// The longest name or version.
const MAX_NAME: usize = 64;
/// The files that name tools outright, in the order they are read.
const MISE_FILES: [&str; 2] = ["mise.toml", ".mise.toml"];
const TOOL_VERSIONS: &str = ".tool-versions";
const APTFILE: &str = "Aptfile";
/// JavaScript package managers: they run on Node.js, so a project that declares one without it
/// gets the current long-term release.
const NODE_MANAGERS: [&str; 3] = ["npm", "pnpm", "yarn"];

/// A mistake in a declaration, for its author to fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mistake {
    pub(crate) file: String,
    /// From 1.
    pub(crate) line: Option<usize>,
    pub(crate) problem: String,
}

impl fmt::Display for Mistake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}, line {line}: {}", self.file, self.problem),
            None => write!(f, "{}: {}", self.file, self.problem),
        }
    }
}

/// Where a name was declared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) file: &'static str,
    pub(crate) line: usize,
}

impl Place {
    pub(crate) fn mistake(&self, problem: String) -> Mistake {
        Mistake { file: self.file.to_owned(), line: Some(self.line), problem }
    }
}

/// One tool a repository asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolRequest {
    /// The short name in mise's registry, such as `node`.
    pub(crate) tool: String,
    /// As asked for: `22.12.0`, `22`, `lts`, `latest`. For Rust, the channel.
    pub(crate) version: String,
    /// Rust only: components beyond the usual ones, and targets.
    pub(crate) components: BTreeSet<String>,
    pub(crate) targets: BTreeSet<String>,
    pub(crate) place: Place,
}

impl ToolRequest {
    fn new(tool: &str, version: &str, place: Place) -> Self {
        Self {
            tool: tool.to_owned(),
            version: version.to_owned(),
            components: BTreeSet::new(),
            targets: BTreeSet::new(),
            place,
        }
    }

    /// The request as text that is the same for every repository that asks for the same.
    pub(crate) fn key(&self) -> String {
        let list = |set: &BTreeSet<String>| set.iter().map(String::as_str).collect::<Vec<_>>().join(",");
        format!("{}@{} components={} targets={}", self.tool, self.version, list(&self.components), list(&self.targets))
    }
}

/// A Debian package a repository asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackageRequest {
    pub(crate) name: String,
    pub(crate) place: Place,
}

/// What a repository declares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Declared {
    /// In the order they go on the `PATH`.
    pub(crate) tools: Vec<ToolRequest>,
    /// Sorted by name, each once.
    pub(crate) packages: Vec<PackageRequest>,
}

impl Declared {
    pub(crate) fn is_empty(&self) -> bool {
        self.tools.is_empty() && self.packages.is_empty()
    }

    /// Adds what `file` declares, unless an earlier file declared the same tool.
    fn add(&mut self, found: Vec<ToolRequest>) {
        let earlier: BTreeSet<String> = self.tools.iter().map(|t| t.tool.clone()).collect();
        for request in found {
            if !earlier.contains(&request.tool) && !self.tools.iter().any(|t| t.key() == request.key()) {
                self.tools.push(request);
            }
        }
    }
}

/// Reads the declarations of a checkout. `file` gives the text of the file with that name at its
/// root, `None` when there is none.
///
/// # Errors
/// The first mistake: a file that cannot be read as what it is, or a name or version that is not
/// one.
pub(crate) fn read(mut file: impl FnMut(&'static str) -> Result<Option<String>, Mistake>) -> Result<Declared, Mistake> {
    let mut declared = Declared::default();
    for name in MISE_FILES {
        if let Some(text) = file(name)? {
            declared.add(mise_toml(name, &text)?);
        }
    }
    if let Some(text) = file(TOOL_VERSIONS)? {
        declared.add(tool_versions(&text)?);
    }
    for (name, tool, version) in VERSION_FILES {
        if let Some(text) = file(name)? {
            declared.add(version_file(name, tool, version, &text)?);
        }
    }
    if let Some(text) = file("go.mod")? {
        declared.add(go_mod(&text)?);
    }
    for name in ["rust-toolchain.toml", "rust-toolchain"] {
        if let Some(text) = file(name)? {
            let rust = rust_toolchain(name, &text)?;
            // The version may come from mise.toml, but only this file can name these.
            if let Some(explicit) = declared.tools.iter_mut().find(|t| t.tool == "rust")
                && explicit.components.is_empty()
                && explicit.targets.is_empty()
            {
                explicit.components.clone_from(&rust.components);
                explicit.targets.clone_from(&rust.targets);
            }
            declared.add(vec![rust]);
        }
    }
    if let Some(text) = file("package.json")? {
        declared.add(package_json(&text)?);
    }
    let manager = declared.tools.iter().find(|t| NODE_MANAGERS.contains(&t.tool.as_str()));
    if let Some(place) = manager.map(|t| t.place.clone()) {
        declared.add(vec![ToolRequest::new("node", "lts", place)]);
    }
    if let Some(extra) = declared.tools.get(MAX_TOOLS) {
        return Err(extra.place.mistake(format!("more than {MAX_TOOLS} tools are declared")));
    }
    if let Some(text) = file(APTFILE)? {
        declared.packages = aptfile(&text)?;
    }
    Ok(declared)
}

/// Reads the version in a file as mise says it.
type ReadVersion = fn(&str) -> String;

/// Files that hold one version, the tool it is of, and how to read it.
const VERSION_FILES: [(&str, &str, ReadVersion); 6] = [
    (".nvmrc", "node", node_version),
    (".node-version", "node", node_version),
    (".python-version", "python", python_version),
    (".ruby-version", "ruby", ruby_version),
    (".java-version", "java", java_version),
    (".go-version", "go", go_version),
];

/// What nvm writes, as mise says it.
fn node_version(text: &str) -> String {
    match text {
        "lts/*" => "lts".to_owned(),
        "node" | "stable" | "current" => "latest".to_owned(),
        _ => match text.strip_prefix("lts/") {
            Some(name) => format!("lts-{}", name.to_ascii_lowercase()),
            None => text.to_owned(),
        },
    }
}

fn python_version(text: &str) -> String {
    text.to_owned()
}

fn ruby_version(text: &str) -> String {
    let version = text.strip_prefix("ruby-").unwrap_or(text);
    // RVM's gem sets: `3.3.0@site`.
    version.split_once('@').map_or(version, |(version, _)| version).to_owned()
}

fn java_version(text: &str) -> String {
    let version = text.strip_prefix("openjdk64-").unwrap_or(text);
    // Java 8 and older call themselves 1.8.
    version.strip_prefix("1.").unwrap_or(version).to_owned()
}

fn go_version(text: &str) -> String {
    text.strip_prefix("go").unwrap_or(text).to_owned()
}

/// `[tools]` of a mise configuration; everything else in it is ignored.
fn mise_toml(file: &'static str, text: &str) -> Result<Vec<ToolRequest>, Mistake> {
    let table = parse_toml(file, text)?;
    let Some((key, tools)) = entry(table.get_ref(), "tools") else { return Ok(Vec::new()) };
    let place = Place { file, line: line_of(text, key.span().start) };
    let DeValue::Table(tools) = tools.get_ref() else {
        return Err(place.mistake("`tools` must be a table, such as `[tools]` with `node = \"22\"` in it".to_owned()));
    };
    let mut entries: Vec<_> = tools.iter().collect();
    entries.sort_by_key(|(name, _)| name.span().start);
    let mut found = Vec::new();
    for (name, value) in entries {
        let place = Place { file, line: line_of(text, name.span().start) };
        let tool = tool_name(name.get_ref(), &place)?;
        for version in versions(value.get_ref(), &tool, &place)? {
            found.push(version);
        }
    }
    Ok(found)
}

/// The versions one entry of `[tools]` asks for: a string, a table with `version`, or a list of
/// those.
fn versions(value: &DeValue<'_>, tool: &str, place: &Place) -> Result<Vec<ToolRequest>, Mistake> {
    let request = |version: &str| -> Result<Option<ToolRequest>, Mistake> {
        let version = version_name(tool, version.trim(), place)?;
        Ok(version.map(|v| ToolRequest::new(tool, &v, place.clone())))
    };
    let unquoted = || place.mistake(format!("write the version of `{tool}` in quotes, such as `{tool} = \"1.2\"`"));
    Ok(match value {
        DeValue::String(version) => request(version)?.into_iter().collect(),
        // `22` is plain; `3.10` without quotes is the number 3.1.
        DeValue::Integer(number) if number.radix() == 10 => request(number.as_str())?.into_iter().collect(),
        DeValue::Table(table) => {
            let version = match entry(table, "version").map(|(_, v)| v.get_ref()) {
                Some(DeValue::String(version)) => version.to_string(),
                Some(DeValue::Integer(number)) if number.radix() == 10 => number.as_str().to_owned(),
                Some(_) => return Err(unquoted()),
                None => return Err(place.mistake(format!("`{tool}` names no `version`"))),
            };
            let mut found = request(&version)?;
            if let Some(rust) = found.as_mut().filter(|r| r.tool == "rust") {
                rust.components = parts(table, "components", place)?;
                rust.targets = parts(table, "targets", place)?;
            }
            found.into_iter().collect()
        }
        DeValue::Array(list) => {
            let mut found = Vec::new();
            for item in list {
                if matches!(item.get_ref(), DeValue::Array(_)) {
                    return Err(unquoted());
                }
                found.extend(versions(item.get_ref(), tool, place)?);
            }
            found
        }
        _ => return Err(unquoted()),
    })
}

/// Rust components or targets: a list of names, or one string with commas between them.
fn parts(table: &DeTable<'_>, key: &str, place: &Place) -> Result<BTreeSet<String>, Mistake> {
    let names: Vec<String> = match entry(table, key).map(|(_, v)| v.get_ref()) {
        None => Vec::new(),
        Some(DeValue::String(names)) => names.split(',').map(|n| n.trim().to_owned()).collect(),
        Some(DeValue::Array(list)) => list
            .iter()
            .map(|item| match item.get_ref() {
                DeValue::String(name) => Ok(name.trim().to_owned()),
                _ => Err(place.mistake(format!("`{key}` must be a list of names in quotes"))),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(place.mistake(format!("`{key}` must be a list of names in quotes"))),
    };
    if names.len() > MAX_PARTS {
        return Err(place.mistake(format!("more than {MAX_PARTS} Rust {key} are declared")));
    }
    for name in &names {
        let plain = name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.len() <= MAX_NAME
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !plain {
            return Err(place.mistake(format!("{} is not the name of one of Rust's {key}", quoted(name))));
        }
    }
    Ok(names.into_iter().collect())
}

/// asdf's file: one tool per line with its versions, the first the one that is used.
fn tool_versions(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
    let mut found = Vec::new();
    for (line, content) in lines(text) {
        let place = Place { file: TOOL_VERSIONS, line };
        let mut words = content.split_whitespace();
        let Some(name) = words.next() else { continue };
        let tool = tool_name(name, &place)?;
        let mut any = false;
        for version in words {
            any = true;
            if let Some(version) = version_name(&tool, version, &place)? {
                found.push(ToolRequest::new(&tool, &version, place.clone()));
            }
        }
        if !any {
            return Err(place.mistake(format!("`{tool}` has no version after it")));
        }
    }
    Ok(found)
}

/// A file that holds one version, or one per line with the first used first (pyenv).
fn version_file(
    file: &'static str,
    tool: &str,
    version: fn(&str) -> String,
    text: &str,
) -> Result<Vec<ToolRequest>, Mistake> {
    let mut found = Vec::new();
    for (line, content) in lines(text) {
        let place = Place { file, line };
        if let Some(version) = version_name(tool, &version(content), &place)? {
            found.push(ToolRequest::new(tool, &version, place));
        }
    }
    Ok(found)
}

/// The `toolchain` line of a `go.mod`, else its `go` line.
fn go_mod(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
    let mut go = None;
    for (index, content) in text.lines().enumerate() {
        let content = content.split_once("//").map_or(content, |(before, _)| before);
        let mut words = content.split_whitespace();
        let (Some(key), Some(value), None) = (words.next(), words.next(), words.next()) else { continue };
        let place = Place { file: "go.mod", line: index + 1 };
        match key {
            "toolchain" if value != "default" && value != "local" => {
                let version = version_name("go", &go_version(value), &place)?;
                return Ok(version.map(|v| ToolRequest::new("go", &v, place)).into_iter().collect());
            }
            "go" => {
                let version = version_name("go", value, &place)?;
                go = version.map(|v| ToolRequest::new("go", &v, place));
            }
            _ => {}
        }
    }
    Ok(go.into_iter().collect())
}

/// `rust-toolchain.toml`, or `rust-toolchain`, which may also be just the channel.
fn rust_toolchain(file: &'static str, text: &str) -> Result<ToolRequest, Mistake> {
    let mut plain = lines(text);
    if file == "rust-toolchain"
        && let (Some((line, channel)), None) = (plain.next(), plain.next())
        && !channel.starts_with('[')
    {
        return rust_channel(channel, Place { file, line });
    }
    let table = parse_toml(file, text)?;
    let first = Place { file, line: 1 };
    let Some((key, DeValue::Table(toolchain))) =
        entry(table.get_ref(), "toolchain").map(|(key, value)| (key, value.get_ref()))
    else {
        return Err(first.mistake("there is no `[toolchain]` table in it".to_owned()));
    };
    let place = Place { file, line: line_of(text, key.span().start) };
    let Some((key, DeValue::String(channel))) = entry(toolchain, "channel").map(|(key, value)| (key, value.get_ref()))
    else {
        return Err(place.mistake("`[toolchain]` names no `channel`, such as `channel = \"1.90\"`".to_owned()));
    };
    let place = Place { file, line: line_of(text, key.span().start) };
    let mut request = rust_channel(channel, place.clone())?;
    request.components = parts(toolchain, "components", &place)?;
    request.targets = parts(toolchain, "targets", &place)?;
    Ok(request)
}

fn rust_channel(channel: &str, place: Place) -> Result<ToolRequest, Mistake> {
    let wanted = version_name("rust", channel.trim(), &place)?;
    let wanted = wanted.ok_or_else(|| place.mistake("`system` is not a Rust channel".to_owned()))?;
    Ok(ToolRequest::new("rust", &wanted, place))
}

/// `packageManager` of a `package.json`, as Corepack reads it. A `package.json` that is not JSON
/// declares nothing here: its own tools say what is wrong with it.
fn package_json(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
    let Ok(package) = serde_json::from_str::<Value>(text) else { return Ok(Vec::new()) };
    let Some(manager) = package.get("packageManager").and_then(Value::as_str) else { return Ok(Vec::new()) };
    let line = text.lines().position(|l| l.contains("\"packageManager\"")).map_or(1, |i| i + 1);
    let place = Place { file: "package.json", line };
    let known = |name: &str| NODE_MANAGERS.contains(&name) || name == "bun";
    let Some((name, version)) = manager.split_once('@').filter(|(name, _)| known(name)) else {
        return Err(place.mistake(format!(
            "{} is not a package manager with its version, such as `pnpm@9.15.0` (npm, pnpm, yarn and bun are known)",
            quoted(manager)
        )));
    };
    // `+sha512.…`: Corepack's hash of its own download.
    let version = version.split_once('+').map_or(version, |(version, _)| version);
    let version = version_name(name, version, &place)?;
    Ok(version.map(|v| ToolRequest::new(name, &v, place)).into_iter().collect())
}

/// One Debian package per line, and nothing else.
fn aptfile(text: &str) -> Result<Vec<PackageRequest>, Mistake> {
    let mut found: Vec<PackageRequest> = Vec::new();
    for (line, content) in lines(text) {
        let place = Place { file: APTFILE, line };
        if !is_package(content) {
            return Err(place.mistake(format!(
                "{} is not the name of a Debian package; write one name per line, without a version, an option, an \
                 address or a repository",
                quoted(content)
            )));
        }
        if !found.iter().any(|p| p.name == content) {
            found.push(PackageRequest { name: content.to_owned(), place });
        }
    }
    if let Some(extra) = found.get(MAX_PACKAGES) {
        return Err(extra.place.mistake(format!("more than {MAX_PACKAGES} packages are declared")));
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// Debian's rule for package names, and no `-` at the end: `apt-get install x-` removes `x`.
fn is_package(name: &str) -> bool {
    (2..=MAX_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
}

/// `name` as mise's registry has it.
fn tool_name(name: &str, place: &Place) -> Result<String, Mistake> {
    let name = name.trim();
    let short = name.strip_prefix("core:").unwrap_or(name);
    if let Some((installer, _)) = short.split_once(':') {
        return Err(place.mistake(format!(
            "{} names an installer (`{installer}:`); only tools in mise's registry can be declared, by their short \
             name, such as `node`. Install the rest with the project's own package manager",
            quoted(name)
        )));
    }
    let plain = (1..=MAX_NAME).contains(&short.len())
        && short.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && short.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !plain {
        return Err(place.mistake(format!("{} is not the name of a tool, such as `node`", quoted(name))));
    }
    Ok(match short {
        "nodejs" => "node",
        "golang" => "go",
        "python3" => "python",
        other => other,
    }
    .to_owned())
}

/// `version` checked, `None` for `system`: what the sandbox has anyway.
fn version_name(tool: &str, version: &str, place: &Place) -> Result<Option<String>, Mistake> {
    if version == "system" {
        return Ok(None);
    }
    let digits = version.strip_prefix('v').filter(|v| v.starts_with(|c: char| c.is_ascii_digit()));
    let version = digits.unwrap_or(version);
    let plain = (1..=MAX_NAME).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if !plain {
        return Err(place.mistake(format!(
            "{} is not a version of `{tool}`; write one, such as `1.2.3`, or the start of one, such as `1.2`",
            quoted(version)
        )));
    }
    Ok(Some(version.to_owned()))
}

/// The lines that say something, numbered from 1: without comments and the space around them.
fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().filter_map(|(index, line)| {
        let content = line.split_once('#').map_or(line, |(before, _)| before).trim();
        (!content.is_empty()).then_some((index + 1, content))
    })
}

fn parse_toml<'t>(file: &'static str, text: &'t str) -> Result<Spanned<DeTable<'t>>, Mistake> {
    DeTable::parse(text).map_err(|e| Mistake {
        file: file.to_owned(),
        line: e.span().map(|span| line_of(text, span.start)),
        problem: format!("it is not TOML: {}", e.message()),
    })
}

/// The entry `key` of `table`, with where the key is.
fn entry<'a, 't>(
    table: &'a DeTable<'t>,
    key: &str,
) -> Option<(&'a Spanned<toml::de::DeString<'t>>, &'a Spanned<DeValue<'t>>)> {
    table.iter().find(|(name, _)| name.get_ref() == key)
}

/// The line, from 1, of the byte `offset` of `text`.
fn line_of(text: &str, offset: usize) -> usize {
    text.bytes().take(offset).filter(|b| *b == b'\n').count() + 1
}

/// `text` for a message: cut short, and without what could garble it.
fn quoted(text: &str) -> String {
    let shown: String = text.chars().take(MAX_NAME).map(|c| if c.is_control() || c == '`' { '?' } else { c }).collect();
    let more = if text.chars().count() > MAX_NAME { "…" } else { "" };
    format!("`{shown}{more}`")
}

#[cfg(test)]
#[path = "declare_tests.rs"]
mod tests;
