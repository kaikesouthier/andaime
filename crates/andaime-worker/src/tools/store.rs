//! The language tools installed on this worker, and what is known about each.
//!
//! Below `tools/` in the worker's data folder:
//! - `units/<tool>@<version>/`: one installed tool, a mise data folder of its own. This folder is
//!   all a sandbox sees of the store, read-only at [`STORE_DIR`]; an install writes to one unit
//!   and sees no other, so no tool can be changed by what installs another.
//! - `made/<unit>.json`: the unit is whole, and how a command finds it. When the file was last
//!   written is when the unit was last used.
//! - `sets/<hash>.json`: which units a set of declarations came to, so `node = "22"` stays the
//!   version it was first installed as.
//! - `staging/`: installs under way, and what is being deleted.

use super::declare::ToolRequest;
use crate::sandbox::lock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// Where sandboxes mount the store, and where every unit is when it is installed: tools keep
/// their own path in scripts and settings.
pub(crate) const STORE_DIR: &str = "/opt/andaime/tools";
/// What the files say; a change makes everything anew.
const FORMAT: u32 = 1;

/// One installed tool: how a command finds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Unit {
    pub(crate) format: u32,
    /// Its folder below [`STORE_DIR`].
    pub(crate) name: String,
    pub(crate) tool: String,
    pub(crate) version: String,
    /// What goes on the `PATH`, as the sandbox sees it.
    pub(crate) path: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) bytes: u64,
}

impl Unit {
    pub(crate) fn new(wanted: &Wanted, path: Vec<String>, env: BTreeMap<String, String>) -> Self {
        Self {
            format: FORMAT,
            name: wanted.unit_name(),
            tool: wanted.tool.clone(),
            version: wanted.version.clone(),
            path,
            env,
            bytes: 0,
        }
    }
}

/// A tool to install: a request whose version is settled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Wanted {
    pub(crate) tool: String,
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) components: Vec<String>,
    #[serde(default)]
    pub(crate) targets: Vec<String>,
}

impl Wanted {
    pub(crate) fn new(request: &ToolRequest, version: &str) -> Self {
        Self {
            tool: request.tool.clone(),
            version: version.to_owned(),
            components: request.components.iter().cloned().collect(),
            targets: request.targets.iter().cloned().collect(),
        }
    }

    /// The unit's folder: the tool and version, and a hash of the rest when there is any. A Python comes with
    /// pytest since it has this name, so one from before is installed anew.
    pub(crate) fn unit_name(&self) -> String {
        let with = if self.tool == "python" { "-pytest" } else { "" };
        let plain = format!("{}@{}{with}", self.tool, self.version);
        if self.components.is_empty() && self.targets.is_empty() {
            return plain;
        }
        let rest = format!("{}\n{}", self.components.join(","), self.targets.join(","));
        format!("{plain}-with-{}", super::hash(&rest, 4))
    }
}

/// What a set of declarations came to.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Set {
    format: u32,
    tools: Vec<Wanted>,
}

/// The store, and which of its units running commands use.
#[derive(Debug)]
pub(crate) struct Store {
    root: PathBuf,
    /// How many commands use each unit now. Held while units are looked up or removed, so none
    /// goes away between being found and being used.
    in_use: Arc<Mutex<HashMap<String, usize>>>,
}

/// Units in use: none of them is removed while this lives.
#[derive(Debug)]
pub(crate) struct Lease {
    in_use: Arc<Mutex<HashMap<String, usize>>>,
    units: Vec<String>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut in_use = lock(&self.in_use);
        for unit in &self.units {
            if let Some(count) = in_use.get_mut(unit) {
                *count -= 1;
                if *count == 0 {
                    in_use.remove(unit);
                }
            }
        }
    }
}

impl Store {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self { root: data_dir.join("tools"), in_use: Arc::default() }
    }

    /// The folder sandboxes mount at [`STORE_DIR`].
    pub(crate) fn units(&self) -> PathBuf {
        self.root.join("units")
    }

    /// The folder of the records of derived images ([`super::packages`]).
    pub(crate) fn images(&self) -> PathBuf {
        self.root.join("images")
    }

    fn made(&self, unit: &str) -> PathBuf {
        self.root.join("made").join(format!("{unit}.json"))
    }

    fn set(&self, key: &str) -> PathBuf {
        self.root.join("sets").join(format!("{key}.json"))
    }

    fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    /// Makes the store's folders, and removes what installs cut short left behind.
    ///
    /// # Errors
    /// A folder cannot be made or cleared.
    pub(crate) fn open(&self) -> io::Result<()> {
        remove_tree(&self.staging())?;
        self.make_folders()
    }

    /// Makes the store's folders where they are missing.
    ///
    /// # Errors
    /// A folder cannot be made.
    pub(crate) fn make_folders(&self) -> io::Result<()> {
        for folder in [self.units(), self.root.join("made"), self.root.join("sets"), self.staging(), self.images()] {
            std::fs::create_dir_all(folder)?;
        }
        Ok(())
    }

    /// What the set `key` came to when it was first asked for.
    pub(crate) fn settled(&self, key: &str) -> Option<Vec<Wanted>> {
        let set: Set = read_json(&self.set(key))?;
        (set.format == FORMAT).then_some(set.tools)
    }

    /// Remembers what the set `key` came to.
    ///
    /// # Errors
    /// The file cannot be written.
    pub(crate) fn settle(&self, key: &str, tools: Vec<Wanted>) -> io::Result<()> {
        write_json(&self.set(key), &Set { format: FORMAT, tools })
    }

    /// The units of `tools`, kept from removal while the lease lives.
    ///
    /// # Errors
    /// The first of `tools` that is not installed.
    pub(crate) fn lease(&self, tools: &[Wanted]) -> Result<(Vec<Unit>, Lease), Wanted> {
        let mut in_use = lock(&self.in_use);
        let mut units = Vec::with_capacity(tools.len());
        for wanted in tools {
            units.push(self.unit(&wanted.unit_name()).ok_or_else(|| wanted.clone())?);
        }
        for unit in &units {
            *in_use.entry(unit.name.clone()).or_default() += 1;
            touch(&self.made(&unit.name));
        }
        let names = units.iter().map(|u| u.name.clone()).collect();
        Ok((units, Lease { in_use: Arc::clone(&self.in_use), units: names }))
    }

    fn unit(&self, name: &str) -> Option<Unit> {
        let unit: Unit = read_json(&self.made(name))?;
        (unit.format == FORMAT && unit.name == name && self.units().join(name).is_dir()).then_some(unit)
    }

    /// An empty folder to install the unit `name` into; [`Store::keep`] makes it part of the
    /// store.
    ///
    /// # Errors
    /// It cannot be made, or what an earlier try left there not removed.
    pub(crate) fn stage(&self, name: &str) -> io::Result<PathBuf> {
        let folder = self.staging().join(name);
        remove_tree(&folder)?;
        std::fs::create_dir_all(&folder)?;
        Ok(folder)
    }

    /// Removes what a failed install left.
    pub(crate) fn discard(&self, name: &str) {
        if let Err(e) = remove_tree(&self.staging().join(name)) {
            tracing::warn!(unit = %name, error = %e, "could not remove what a failed install left");
        }
    }

    /// Makes what was installed at [`Store::stage`] a unit of the store.
    ///
    /// # Errors
    /// The folder cannot be measured or moved, or the unit not recorded.
    pub(crate) fn keep(&self, mut unit: Unit) -> io::Result<()> {
        let staged = self.staging().join(&unit.name);
        unit.bytes = size_of(&staged)?;
        let _in_use = lock(&self.in_use);
        let place = self.units().join(&unit.name);
        remove_tree(&place)?;
        std::fs::rename(&staged, &place)?;
        write_json(&self.made(&unit.name), &unit)
    }

    /// Removes the units used longest ago until the store holds at most `limit` bytes, never one
    /// in use. Returns the names of those removed.
    ///
    /// # Errors
    /// The store cannot be listed, or a unit not removed.
    pub(crate) fn trim(&self, limit: u64) -> io::Result<Vec<String>> {
        let mut removed = Vec::new();
        let in_use = lock(&self.in_use);
        let mut units: Vec<(SystemTime, Unit)> = records(&self.root.join("made"))?;
        units.sort_by_key(|(used, _)| *used);
        let mut total: u64 = units.iter().map(|(_, unit)| unit.bytes).sum();
        for (_, unit) in units {
            if total <= limit {
                break;
            }
            if in_use.contains_key(&unit.name) {
                continue;
            }
            // The record first: a unit half removed is then not one.
            std::fs::remove_file(self.made(&unit.name))?;
            let trash = self.staging().join(format!("old-{}", unit.name));
            remove_tree(&trash)?;
            std::fs::rename(self.units().join(&unit.name), &trash)?;
            total = total.saturating_sub(unit.bytes);
            removed.push(unit.name);
        }
        drop(in_use);
        for name in &removed {
            remove_tree(&self.staging().join(format!("old-{name}")))?;
        }
        Ok(removed)
    }
}

/// The records in `folder` that can be read, each with when it was last used ([`touch`]).
///
/// # Errors
/// The folder cannot be listed.
pub(super) fn records<T: serde::de::DeserializeOwned>(folder: &Path) -> io::Result<Vec<(SystemTime, T)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if let Some(record) = read_json(&entry.path()) {
            found.push((entry.metadata()?.modified().unwrap_or(SystemTime::UNIX_EPOCH), record));
        }
    }
    Ok(found)
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes `value` so that a reader sees the old file or the new, never part of one.
pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    // Not `with_extension`: names hold dots.
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    std::fs::write(&part, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&part, path)
}

/// Marks the record as used now.
pub(super) fn touch(path: &Path) {
    let marked = File::options().write(true).open(path).and_then(|file| file.set_modified(SystemTime::now()));
    if let Err(e) = marked {
        tracing::debug!(path = %path.display(), error = %e, "could not mark a tool as used");
    }
}

/// Removes a folder and all in it; nothing there is fine. Some tools make their folders
/// read-only: those are opened up when that stops the removal.
fn remove_tree(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_up(path)?;
            std::fs::remove_dir_all(path)
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Lets the worker write to every folder below `path`.
fn open_up(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            open_up(&entry.path())?;
        }
    }
    Ok(())
}

/// The bytes of the files below `path`, links not followed.
fn size_of(path: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() { size_of(&entry.path())? } else { meta.len() };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn wanted(tool: &str, version: &str) -> Wanted {
        Wanted { tool: tool.into(), version: version.into(), components: Vec::new(), targets: Vec::new() }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.open().unwrap();
        (dir, store)
    }

    /// Installs a unit of `bytes` bytes, last used `ago` seconds ago.
    fn install(store: &Store, wanted: &Wanted, bytes: usize, ago: u64) {
        let name = wanted.unit_name();
        let folder = store.stage(&name).unwrap();
        std::fs::create_dir(folder.join("bin")).unwrap();
        std::fs::write(folder.join("bin/tool"), vec![0; bytes]).unwrap();
        store.keep(Unit::new(wanted, vec![format!("{STORE_DIR}/{name}/bin")], BTreeMap::new())).unwrap();
        let used = SystemTime::now() - Duration::from_secs(ago);
        File::options().write(true).open(store.made(&name)).unwrap().set_modified(used).unwrap();
    }

    #[test]
    fn a_unit_is_found_once_it_is_whole() {
        let (_dir, store) = store();
        let node = wanted("node", "22.12.0");
        assert_eq!(store.lease(std::slice::from_ref(&node)).unwrap_err(), node);
        store.stage("node@22.12.0").unwrap();
        assert!(store.lease(std::slice::from_ref(&node)).is_err(), "an install under way is not a unit");
        install(&store, &node, 100, 0);
        let (units, _lease) = store.lease(std::slice::from_ref(&node)).unwrap();
        assert_eq!((units[0].name.as_str(), units[0].bytes), ("node@22.12.0", 100));
        // Its folder went away: it is installed again.
        std::fs::remove_dir_all(store.units().join("node@22.12.0")).unwrap();
        assert!(store.lease(&[node]).is_err());
    }

    #[test]
    fn components_and_targets_make_another_unit() {
        let plain = wanted("rust", "1.83.0");
        let wasm = Wanted { targets: vec!["wasm32-unknown-unknown".into()], ..plain.clone() };
        let miri = Wanted { components: vec!["miri".into()], ..plain.clone() };
        assert_eq!(plain.unit_name(), "rust@1.83.0");
        assert!(wasm.unit_name().starts_with("rust@1.83.0-with-"));
        assert_ne!(wasm.unit_name(), miri.unit_name());
    }

    #[test]
    fn a_set_stays_what_it_first_came_to() {
        let (_dir, store) = store();
        assert_eq!(store.settled("k"), None);
        store.settle("k", vec![wanted("node", "22.12.0")]).unwrap();
        assert_eq!(store.settled("k"), Some(vec![wanted("node", "22.12.0")]));
        std::fs::write(store.set("k"), "{ torn").unwrap();
        assert_eq!(store.settled("k"), None);
    }

    #[test]
    fn the_units_used_longest_ago_go_first_and_never_one_in_use() {
        let (_dir, store) = store();
        let [old, older, new] = [wanted("a", "1"), wanted("b", "1"), wanted("c", "1")];
        install(&store, &old, 100, 200);
        install(&store, &older, 100, 300);
        install(&store, &new, 100, 0);
        assert!(store.trim(300).unwrap().is_empty());
        let (_, lease) = store.lease(std::slice::from_ref(&older)).unwrap();
        // Leased: used now, and not to be removed even when nothing else is left.
        assert_eq!(store.trim(250).unwrap(), ["a@1"]);
        assert_eq!(store.trim(0).unwrap(), ["c@1"]);
        assert!(!store.units().join("a@1").exists() && store.units().join("b@1").is_dir());
        drop(lease);
        assert_eq!(store.trim(0).unwrap(), ["b@1"]);
        assert_eq!(std::fs::read_dir(store.staging()).unwrap().count(), 0);
    }

    #[test]
    fn a_start_clears_what_was_cut_short() {
        let (_dir, store) = store();
        std::fs::write(store.stage("x@1").unwrap().join("half"), "x").unwrap();
        store.open().unwrap();
        assert_eq!(std::fs::read_dir(store.staging()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_folders_do_not_stop_a_removal() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, store) = store();
        let folder = store.stage("go@1").unwrap();
        std::fs::create_dir(folder.join("mod")).unwrap();
        std::fs::write(folder.join("mod/file"), "x").unwrap();
        std::fs::set_permissions(folder.join("mod"), std::fs::Permissions::from_mode(0o500)).unwrap();
        store.discard("go@1");
        assert!(!folder.exists());
    }
}
