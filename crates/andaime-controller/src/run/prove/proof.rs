//! The proof of one outcome, with the pretend product it was tried on, and what is asked of it before it is kept.

use super::recipe::{Recipe, check_files, check_secs};
use super::{ROBOT, script};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The most a recipe's files and a proof's files may hold together, in bytes: as they are, and
/// packed, for they travel inside one command.
const MAX_FILES_BYTES: usize = 400 * 1024;
pub(super) const MAX_PACKED_BYTES: usize = 84 * 1024;

/// The longest proof, in seconds.
pub(super) const MAX_PROOF_SECS: u32 = 900;

/// How one outcome is proven.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Proof {
    /// The command that carries the steps out.
    pub run: String,
    /// Its files, by their path below `$PROOF`.
    pub files: BTreeMap<String, String>,
    pub secs: u32,
    /// Settings of the recipe that are different for this proof, such as a real service in place of
    /// its stand-in: `$REAL_<name>` is what the setting `<name>` hides.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The programs and stand-ins without which the outcome cannot work: with one of them
    /// switched off the proof must fail, or something only pretends.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub through: Vec<String>,
    /// What the proof itself was tried on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pretend: Option<Pretend>,
}

impl Proof {
    /// Whether it makes machines of its own with one of `services`, the variables of those that give
    /// places. That takes minutes, so it is tried beside the rounds, and no change waits for it.
    ///
    /// The name alone does not say so: most tests ask the stand-in that the recipe puts there.
    pub(crate) fn makes_machines(&self, services: &[String]) -> bool {
        let texts = || std::iter::once(&self.run).chain(self.files.values());
        let named = |text: &String| services.iter().any(|name| text.contains(name));
        let asks = |text: &String| text.contains("/.place") || calls(text, "place(");
        self.gives_real(services) || (texts().any(named) && texts().any(asks))
    }

    /// Whether the product itself gets one of `services`, in place of its stand-in.
    fn gives_real(&self, services: &[String]) -> bool {
        let real = |value: &String| services.iter().any(|name| value.contains(&format!("$REAL_{name}")));
        self.env.values().any(real)
    }

    /// Whether it makes a machine and the product does not: then the product is on that machine.
    pub(crate) fn installs(&self, services: &[String]) -> bool {
        self.makes_machines(services) && !self.gives_real(services)
    }

    /// Takes the product's own programs in the checkout off what it goes through. They have no part in a product
    /// that is installed on a machine: seen live, an installer that did all its steps was called a pretender
    /// three times, for they were done as well with the panel in the checkout switched off.
    pub(super) fn goes_past(&mut self, recipe: &Recipe) {
        self.through.retain(|name| !recipe.start.iter().any(|own| own.name == *name));
    }
}

/// Whether `text` has `call` where no longer name ends with it, as `replace(` does with `place(`.
fn calls(text: &str, call: &str) -> bool {
    text.match_indices(call).any(|(at, _)| {
        let before = text.get(..at).and_then(|before| before.chars().next_back());
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// A small product that can do one outcome and nothing else, and the ways it can be wrong: the
/// proof must pass on it and notice each of those.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pretend {
    /// Its files, by their path below `$PROOF`.
    pub files: BTreeMap<String, String>,
    /// Settings that are different with it, such as where the proof finds the program it runs.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The command that runs it, in place of all the product's own programs, or that puts it
    /// where the settings say. `FAULT` holds the name of the fault it has, or nothing.
    pub start: String,
    pub ready: String,
    pub faults: Vec<Fault>,
}

/// One way a product can be wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fault {
    pub name: String,
    /// The step that must notice it, from 1.
    pub step: u32,
    /// What is wrong, in plain words.
    pub says: String,
}

/// Whether so many files fit into one command.
pub(super) fn check_size(files: &[&BTreeMap<String, String>]) -> Result<(), String> {
    let texts = || files.iter().flat_map(|f| f.values());
    let all: usize = texts().map(String::len).sum();
    if all > MAX_FILES_BYTES {
        return Err(format!("its files and the recipe's hold {all} bytes; at most {MAX_FILES_BYTES} fit"));
    }
    let packed: usize = texts().map(|t| script::pack(t).len()).sum();
    if packed > MAX_PACKED_BYTES {
        return Err(format!(
            "its files and the recipe's hold {packed} bytes once they are packed; at most {MAX_PACKED_BYTES} fit"
        ));
    }
    Ok(())
}

impl Proof {
    /// Whether it can be used with `recipe`.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn check(&self, recipe: Option<&Recipe>) -> Result<(), String> {
        check_files(&self.files)?;
        if self.run.trim().is_empty() {
            return Err("`run` is empty: name the command that carries the steps out".into());
        }
        check_secs("secs", self.secs, MAX_PROOF_SECS)?;
        if let Some(name) = self.env.keys().find(|name| recipe.is_some_and(|r| !r.env.contains_key(*name))) {
            return Err(format!("`env` changes the setting `{name}`, which the recipe does not have"));
        }
        if self.files.contains_key(ROBOT) {
            return Err(format!("`{ROBOT}` is the machine's own file: name yours differently"));
        }
        if let Some(recipe) = recipe {
            let known = |name: &String| recipe.stand_ins.iter().chain(&recipe.start).any(|s| s.name == *name);
            if let Some(unknown) = self.through.iter().find(|name| !known(name)) {
                return Err(format!("`through` names `{unknown}`, which is no program or stand-in of the recipe"));
            }
        }
        let mut files = vec![&self.files];
        files.extend(recipe.map(|r| &r.files));
        files.extend(self.pretend.as_ref().map(|p| &p.files));
        check_size(&files)
    }
}
