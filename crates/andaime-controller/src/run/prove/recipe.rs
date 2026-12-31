//! The recipe: how the whole product is built and started, and what is asked of it before it is kept.

use super::proof::{Fault, Pretend};
use super::{ROBOT, script};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The longest build and start, in seconds.
pub(super) const MAX_BUILD_SECS: u32 = 1200;
pub(super) const MAX_START_SECS: u32 = 300;
/// How long a program may take until it is ready where a recipe does not say it.
pub(super) const START_SECS: u32 = 60;

/// The most programs a product and its stand-ins are started from.
const MAX_SERVICES: usize = 12;
/// The most Debian packages the tests may need besides the product's.
const MAX_PACKAGES: usize = 20;

/// What the product is called where a pretend one stands in its place.
pub(super) const PRETEND: &str = "product";

/// One program of the product, or one that plays an outside service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    /// The command that runs it. It goes on until it is stopped.
    pub start: String,
    /// A command that ends well once it is ready.
    pub ready: String,
}

/// How the whole product is built and started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Recipe {
    /// Files the commands use, by their path below `$PROOF`, such as a stand-in's program.
    pub files: BTreeMap<String, String>,
    /// The command that builds it, in the checkout.
    pub build: String,
    pub build_secs: u32,
    /// Settings of every program. `$RUN`, `$PROOF`, `$SEED` and `$PWD` (the checkout) are filled in.
    pub env: BTreeMap<String, String>,
    /// Programs that play outside services. They are not restarted with the product.
    pub stand_ins: Vec<Service>,
    /// The product's own programs, in the order they are started.
    pub start: Vec<Service>,
    /// How long one program may take until it is ready. 0: as long as usual ([`Recipe::ready_secs`]).
    pub start_secs: u32,
    /// Debian packages that only the tests need. The product declares its own in its `Aptfile`, where no
    /// test may write.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// The programs that a pretend product stands in place of. A test switches one of them off as it
    /// does with the real product, and does not learn which it runs on.
    #[serde(skip)]
    pub(crate) played: Vec<String>,
    /// Whether a pretend product is what this starts.
    #[serde(skip)]
    pub(crate) pretends: bool,
    /// The step that has to notice what is wrong with the pretend product: the test goes on up to it
    /// where an earlier one notices it too. 0: it ends at the first that does not work, as always.
    #[serde(skip)]
    pub(crate) go_on_to: u32,
    /// The program or stand-in that is switched off, to see who answers in its place.
    #[serde(skip)]
    pub(crate) off: Option<Service>,
}

pub(super) fn check_files(files: &BTreeMap<String, String>) -> Result<(), String> {
    for name in files.keys() {
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if name.split('/').any(|part| part.is_empty() || part.starts_with('.') || !part.chars().all(plain)) {
            return Err(format!("`{name}` is not a plain relative path"));
        }
    }
    Ok(())
}

/// Debian's rule for package names, and no `-` at the end: `apt-get install x-` removes `x`. The worker
/// has the same one for an `Aptfile`.
fn is_package(name: &str) -> bool {
    (2..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
}

pub(super) fn check_secs(what: &str, secs: u32, max: u32) -> Result<(), String> {
    if (1..=max).contains(&secs) { Ok(()) } else { Err(format!("`{what}` must be 1 to {max} seconds, not {secs}")) }
}

impl Recipe {
    /// Whether it can be used.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn check(&self) -> Result<(), String> {
        check_files(&self.files)?;
        if self.build.trim().is_empty() {
            return Err("`build` is empty: a product without a build says `true`".into());
        }
        self.check_build()?;
        self.check_named()?;
        check_secs("build_secs", self.build_secs, MAX_BUILD_SECS)?;
        check_secs("start_secs", self.ready_secs(), MAX_START_SECS)?;
        if let Some(odd) = self.packages.iter().find(|name| !is_package(name)) {
            return Err(format!(
                "`packages` names `{odd}`, which is no Debian package: one plain name each, no version"
            ));
        }
        if self.packages.len() > MAX_PACKAGES {
            return Err(format!("{} packages; at most {MAX_PACKAGES} can be added for the tests", self.packages.len()));
        }
        let mut names: Vec<&str> = Vec::new();
        for s in self.stand_ins.iter().chain(&self.start) {
            let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
            if s.name.is_empty() || s.name.len() > 32 || !s.name.chars().all(plain) || s.name.starts_with('-') {
                return Err(format!("`{}` is no program's name: use small letters, digits, `-` and `_`", s.name));
            }
            if names.contains(&s.name.as_str()) || s.name == "proof" {
                return Err(format!("the name `{}` is used twice", s.name));
            }
            if s.start.trim().is_empty() || s.ready.trim().is_empty() {
                return Err(format!("`{}` needs `start` and `ready`", s.name));
            }
            names.push(&s.name);
        }
        if names.len() > MAX_SERVICES {
            return Err(format!("{} programs; at most {MAX_SERVICES} can be started", names.len()));
        }
        let own = ["PROOF", "RUN", "SEED", "RESTART", "FAULT", "GO_ON_TO", "W", "SECS", "PATH", "HOME"];
        for name in self.env.keys() {
            let plain = name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !plain
                || name.starts_with(|c: char| c.is_ascii_digit())
                || name.is_empty()
                || own.contains(&name.as_str())
            {
                return Err(format!("`{name}` cannot be the name of a setting"));
            }
        }
        Ok(())
    }

    /// How long one program may take until it is ready.
    pub(super) fn ready_secs(&self) -> u32 {
        if self.start_secs == 0 { START_SECS } else { self.start_secs }
    }

    /// Whether `build` uses only what there is when it runs: once, in the checkout, before any test
    /// has a folder of its own.
    pub(super) fn check_build(&self) -> Result<(), String> {
        let used = |name: &str| {
            self.build.split('$').skip(1).any(|rest| {
                let rest = rest.strip_prefix('{').unwrap_or(rest);
                let end = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
                rest.split(end).next() == Some(name)
            })
        };
        match ["RUN", "PROOF", "SEED", "RESTART"].into_iter().find(|name| used(name)) {
            Some(name) => Err(format!(
                "`build` uses `${name}`, which is only there while a test runs: the build runs once before that, in the \
                 checkout. Build into a folder below `$PWD` and let the settings and `start` take the program from there"
            )),
            None => Ok(()),
        }
    }

    /// Whether every file of the tests that a program is started from comes with the recipe. What lies in
    /// the folder of one test is not there for the others, so all of them would stop.
    fn check_named(&self) -> Result<(), String> {
        let there = |name: &str| name == ROBOT || self.files.keys().any(|file| Path::new(file).starts_with(name));
        for (own, s) in self.stand_ins.iter().map(|s| (false, s)).chain(self.start.iter().map(|s| (true, s))) {
            let named = script::proof_files(&s.start).chain(script::proof_files(&s.ready));
            let Some(lost) = named.into_iter().find(|name| !there(name)) else { continue };
            let how = if own {
                "It is one of the product's own programs: name the command that starts it from the checkout, a script \
                 of the repository if there is none yet, and never a pretend product"
            } else {
                "Lay that file into `stand-ins/`"
            };
            return Err(format!(
                "`{}` runs `$PROOF/{lost}`, which is no file of the recipe, so it does not start for the other tests: \
                 `test/` and `pretend/` are there for one test only. {how}",
                s.name
            ));
        }
        Ok(())
    }

    /// This recipe with what `more` says added or changed: its settings, files and programs by
    /// name, and what else it does not leave empty.
    pub(super) fn with(&self, more: &Self) -> Self {
        let mut new = self.clone();
        new.files.extend(more.files.clone());
        new.env.extend(more.env.clone());
        for (have, given) in [(&mut new.stand_ins, &more.stand_ins), (&mut new.start, &more.start)] {
            for service in given {
                match have.iter_mut().find(|s| s.name == service.name) {
                    Some(old) => old.clone_from(service),
                    None => have.push(service.clone()),
                }
            }
        }
        if !more.build.is_empty() {
            new.build.clone_from(&more.build);
        }
        for (have, given) in [(&mut new.build_secs, more.build_secs), (&mut new.start_secs, more.start_secs)] {
            if given > 0 {
                *have = given;
            }
        }
        new.packages.extend(more.packages.iter().cloned());
        new.packages.sort();
        new.packages.dedup();
        new
    }

    /// Those of `files`, a test's or a pretend product's, that count beside this recipe. All tests share the
    /// recipe's, and it says how each is started. So a test that brings its own copy of one gets the shared one
    /// all the same: when a stand-in changed, every test with an older copy stood before a program that did not
    /// answer as the recipe says.
    pub(super) fn beside<'a>(
        &self,
        files: &'a BTreeMap<String, String>,
    ) -> impl Iterator<Item = (&'a String, &'a String)> + use<'a, '_> {
        files.iter().filter(|(name, _)| !self.files.contains_key(*name))
    }

    /// This recipe with the program or stand-in `name` switched off.
    pub(super) fn without(&self, name: &str) -> Self {
        let mut new = self.clone();
        new.off = self.stand_ins.iter().chain(&self.start).find(|s| s.name == name).cloned();
        new.stand_ins.retain(|s| s.name != name);
        new.start.retain(|s| s.name != name);
        new
    }

    /// This recipe with `pretend` in place of the whole product, with the fault `fault` or none.
    pub(super) fn pretending(&self, pretend: &Pretend, fault: Option<&Fault>) -> Self {
        let mut new = self.clone();
        new.files.extend(self.beside(&pretend.files).map(|(name, text)| (name.clone(), text.clone())));
        new.env.extend(pretend.env.clone());
        // Only that product is told: a proof that could read it would notice every fault.
        let name = fault.map_or("", |f| f.name.as_str());
        let start = format!("export FAULT={}\n{}", script::word(name), pretend.start);
        new.played = self.start.iter().map(|s| s.name.clone()).collect();
        new.pretends = true;
        new.go_on_to = fault.map_or(0, |f| f.step);
        new.start = vec![Service { name: PRETEND.into(), start, ready: pretend.ready.clone() }];
        new
    }
}
