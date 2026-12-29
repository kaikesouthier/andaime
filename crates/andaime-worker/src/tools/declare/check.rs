//! What a name, a version and a line of a declaration may be, each checked before anything else gets it.

use super::{MAX_NAME, Mistake, Place};
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// Debian's rule for package names, and no `-` at the end: `apt-get install x-` removes `x`.
pub(super) fn is_package(name: &str) -> bool {
    (2..=MAX_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
}

/// `name` as mise's registry has it.
pub(super) fn tool_name(name: &str, place: &Place) -> Result<String, Mistake> {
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
pub(super) fn version_name(tool: &str, version: &str, place: &Place) -> Result<Option<String>, Mistake> {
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
pub(super) fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().filter_map(|(index, line)| {
        let content = line.split_once('#').map_or(line, |(before, _)| before).trim();
        (!content.is_empty()).then_some((index + 1, content))
    })
}

pub(super) fn parse_toml<'t>(file: &'static str, text: &'t str) -> Result<Spanned<DeTable<'t>>, Mistake> {
    DeTable::parse(text).map_err(|e| Mistake {
        file: file.to_owned(),
        line: e.span().map(|span| line_of(text, span.start)),
        problem: format!("it is not TOML: {}", e.message()),
    })
}

/// The entry `key` of `table`, with where the key is.
pub(super) fn entry<'a, 't>(
    table: &'a DeTable<'t>,
    key: &str,
) -> Option<(&'a Spanned<toml::de::DeString<'t>>, &'a Spanned<DeValue<'t>>)> {
    table.iter().find(|(name, _)| name.get_ref() == key)
}

/// The line, from 1, of the byte `offset` of `text`.
pub(super) fn line_of(text: &str, offset: usize) -> usize {
    text.bytes().take(offset).filter(|b| *b == b'\n').count() + 1
}

/// `text` for a message: cut short, and without what could garble it.
pub(super) fn quoted(text: &str) -> String {
    let shown: String = text.chars().take(MAX_NAME).map(|c| if c.is_control() || c == '`' { '?' } else { c }).collect();
    let more = if text.chars().count() > MAX_NAME { "…" } else { "" };
    format!("`{shown}{more}`")
}
