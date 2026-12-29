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

mod check;
mod files;

use files::{VERSION_FILES, aptfile, go_mod, mise_toml, package_json, rust_toolchain, tool_versions, version_file};
use std::collections::BTreeSet;
use std::fmt;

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

#[cfg(test)]
#[path = "declare_tests.rs"]
mod tests;
