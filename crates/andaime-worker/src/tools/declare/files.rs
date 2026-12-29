//! The files that declare something, each read in its own form.

use super::check::{entry, is_package, line_of, lines, parse_toml, quoted, tool_name, version_name};
use super::{
    APTFILE, MAX_NAME, MAX_PACKAGES, MAX_PARTS, Mistake, NODE_MANAGERS, PackageRequest, Place, TOOL_VERSIONS,
    ToolRequest,
};
use serde_json::Value;
use std::collections::BTreeSet;
use toml::de::{DeTable, DeValue};

/// Reads the version in a file as mise says it.
type ReadVersion = fn(&str) -> String;

/// Files that hold one version, the tool it is of, and how to read it.
pub(super) const VERSION_FILES: [(&str, &str, ReadVersion); 6] = [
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
pub(super) fn mise_toml(file: &'static str, text: &str) -> Result<Vec<ToolRequest>, Mistake> {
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
pub(super) fn tool_versions(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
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
pub(super) fn version_file(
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
pub(super) fn go_mod(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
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
pub(super) fn rust_toolchain(file: &'static str, text: &str) -> Result<ToolRequest, Mistake> {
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
pub(super) fn package_json(text: &str) -> Result<Vec<ToolRequest>, Mistake> {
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
pub(super) fn aptfile(text: &str) -> Result<Vec<PackageRequest>, Mistake> {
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
