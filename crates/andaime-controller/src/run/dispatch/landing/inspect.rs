//! What `finish` looks through before documents may land without the gate.

use serde_json::Value;

/// The largest patch of one research task that lands without the gate: what one `repo diff`
/// answers, so all of it was looked through.
pub(in crate::run) const MAX_PATCH_BYTES: usize = 40 * 1024;
/// The documents and data files that may land without the gate.
const EXTENSIONS: [&str; 9] = ["md", "txt", "json", "jsonl", "csv", "tsv", "yaml", "yml", "toml"];

/// What a look through a research task's files found.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::run) enum Finding {
    /// They may land without the gate.
    Plain,
    /// The file and line that look like they hold a secret; never the secret.
    Secret(String),
    /// They need the gate; with why.
    Unfit(String),
}

/// Whether `files` are all documents under `docs/`.
pub(in crate::run) fn documents_only(files: &[String]) -> bool {
    !files.is_empty()
        && files.iter().all(|f| {
            f.starts_with("docs/")
                && !f.split('/').any(|part| part.is_empty() || part.starts_with('.'))
                && f.rsplit_once('.').is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
        })
}

/// Reads a `repo diff` answer about a research task's files.
pub(in crate::run) fn inspect(diff: &Value) -> Finding {
    let Some(patch) = diff.get("patch").and_then(Value::as_str) else {
        return Finding::Unfit("the worker's diff has no patch".into());
    };
    if diff.get("truncated").and_then(Value::as_bool) != Some(false) {
        return Finding::Unfit(format!("they change more than {MAX_PATCH_BYTES} bytes"));
    }
    let (mut file, mut line, mut in_hunk) = ("", 0_u64, false);
    for text in patch.lines() {
        if text.starts_with("diff --git ") {
            (file, in_hunk) = ("", false);
        } else if let Some(hunk) = text.strip_prefix("@@ ") {
            in_hunk = true;
            let start = hunk.split_once('+').and_then(|(_, new)| new.split([',', ' ']).next());
            line = start.and_then(|n| n.parse().ok()).unwrap_or(0);
        } else if in_hunk {
            if let Some(added) = text.strip_prefix('+') {
                if has_secret(added) {
                    return Finding::Secret(format!("{file} line {line}"));
                }
                line += 1;
            } else if text.starts_with(' ') {
                line += 1;
            }
        } else if let Some(path) = text.strip_prefix("+++ b/") {
            file = path;
        } else if text.starts_with("Binary files ") || text.starts_with("GIT binary patch") {
            return Finding::Unfit("one of them is not text".into());
        } else if let Some(mode) = text.strip_prefix("new file mode ").or_else(|| text.strip_prefix("new mode "))
            && mode.trim() != "100644"
        {
            // A symlink, a submodule or a program.
            return Finding::Unfit(format!("one of them is not a plain file (mode {})", mode.trim()));
        }
    }
    Finding::Plain
}

/// How well-known keys and tokens start, and how many more characters of a key must follow.
const KEYS: [(&str, usize); 14] = [
    ("AKIA", 16),
    ("ASIA", 16),
    ("AIza", 30),
    ("ghp_", 30),
    ("gho_", 30),
    ("ghs_", 30),
    ("github_pat_", 30),
    ("glpat-", 20),
    ("sk-", 20),
    ("sk_live_", 20),
    ("rk_live_", 20),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("eyJhbGciOi", 40),
];

/// Whether a line looks like it holds a private key or a token.
fn has_secret(line: &str) -> bool {
    if line.contains("PRIVATE KEY-----") {
        return true;
    }
    let of_key = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    line.split(|c: char| !of_key(c)).any(|word| {
        KEYS.iter().any(|(start, more)| {
            word.strip_prefix(start).is_some_and(|rest| {
                // `sk-your-key-goes-here` is an example; a key has digits.
                rest.len() >= *more && rest.bytes().any(|b| b.is_ascii_digit())
            })
        })
    })
}
