//! Rules checked before a tool call leaves the controller: no path outside the agent's
//! workspace, and no write outside the task's file lease. A refused call is answered with an
//! error the model can act on, and nothing runs.

use andaime_core::glob::{escape_names, first_wildcard};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::Value;

/// The tools whose calls name one path. The worker takes it under each of [`PATH`]'s names. The
/// paths of an `apply_patch` are checked where the patch is read, in the controller's host.
const FILE_TOOLS: &[&str] = &["read", "write", "edit", "list", "glob", "grep"];
const PATH: &[&str] = &["path", "file_path", "filePath"];

/// The tools that change files, which the lease applies to.
const WRITERS: &[&str] = &["write", "edit"];

/// The path a call of `tool` names in its arguments, if any.
#[must_use]
pub fn path_of<'a>(tool: &str, args: &'a Value) -> Option<&'a str> {
    let keys = if tool == "shell" { &["cwd"][..] } else { PATH };
    if tool != "shell" && !FILE_TOOLS.contains(&tool) {
        return None;
    }
    keys.iter().find_map(|key| args.get(*key)?.as_str())
}

/// Where an agent may work.
#[derive(Clone, Debug, Default)]
pub struct PathRules {
    /// The agent's workspace on its worker, absolute (`/var/lib/andaime-worker/work/p/a-01`).
    workspace: Option<String>,
    lease: Option<(GlobSet, Vec<String>)>,
}

/// A lease glob that does not parse.
#[derive(Debug, thiserror::Error)]
#[error("the file lease {glob:?} is not a valid glob: {source}")]
pub struct LeaseError {
    glob: String,
    source: globset::Error,
}

impl PathRules {
    /// Rules for an agent working in `workspace` (absolute, on the worker), allowed to change
    /// only files matching `lease` (relative globs; empty means any file). Patterns are
    /// normalized like the store's lease scopes: trimmed, `\` -> `/`, leading `./` stripped,
    /// and a non-wildcard trailing-slash directory scope becomes `<prefix>**`. An empty or
    /// whitespace entry means any file, keeping the lease unrestricted.
    ///
    /// # Errors
    /// A lease glob does not parse.
    pub fn new(workspace: Option<String>, lease: &[String]) -> Result<Self, LeaseError> {
        let workspace = workspace.map(|w| normalize(&w).unwrap_or(w));
        let globs: Vec<String> = lease.iter().map(|glob| normalize_glob(glob)).collect();
        let lease = if globs.is_empty() || globs.iter().any(String::is_empty) {
            None
        } else {
            let mut set = GlobSetBuilder::new();
            for glob in &globs {
                let g = Glob::new(&escape_names(glob)).map_err(|source| LeaseError { glob: glob.clone(), source })?;
                set.add(g);
            }
            let set = set.build().map_err(|source| LeaseError { glob: globs.join(", "), source })?;
            Some((set, globs))
        };
        Ok(Self { workspace, lease })
    }

    /// The workspace, for the task packet.
    #[must_use]
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// Checks one call. `Err` is the tool result to give the model instead of running it.
    ///
    /// Without a known workspace, paths are not checked against it, but the lease still is: a
    /// write whose path cannot be read as one relative to the workspace is refused.
    ///
    /// # Errors
    /// The call would leave the workspace, or write outside the lease.
    pub fn check(&self, tool: &str, args: &Value) -> Result<(), String> {
        let Some(path) = path_of(tool, args) else { return Ok(()) };
        let leased = WRITERS.contains(&tool) && self.lease.is_some();
        let relative = match &self.workspace {
            Some(ws) => relative(ws, path).ok_or_else(|| {
                format!(
                    "Error: {path} is outside your workspace, so the call was not run. Your workspace is {ws}: \
                     use paths relative to it (for example `src/main.rs`), or absolute paths that start with it. \
                     Never guess absolute paths such as /home/user/project."
                )
            })?,
            None if !leased => return Ok(()),
            // The lease is checked on the path as given, so it fails closed: only a plain
            // relative path inside the workspace can match it.
            None => relative_only(path).ok_or_else(|| {
                format!(
                    "Error: {path} is not a path inside your workspace, so the change was not made. Use paths \
                     relative to your workspace, such as `src/main.rs`."
                )
            })?,
        };
        if WRITERS.contains(&tool)
            && let Some((set, globs)) = &self.lease
            && !set.is_match(&relative)
        {
            return Err(format!(
                "Error: {relative} is outside this task's file lease ({}), so the change was not made. Change only \
                 files in the lease. If the task really needs this file, say so in your `finish` report.",
                globs.join(", ")
            ));
        }
        Ok(())
    }
}

/// A lease glob normalized like the store's `Scope::of`: trimmed, `\` -> `/`, repeated leading
/// `./` stripped, and a non-wildcard trailing-slash directory scope translated to `<prefix>**`.
fn normalize_glob(raw: &str) -> String {
    let mut glob = raw.trim().replace('\\', "/");
    while glob.starts_with("./") {
        glob.drain(..2);
    }
    if first_wildcard(&glob).is_none() && glob.ends_with('/') && !glob.is_empty() {
        glob.push_str("**");
    }
    glob
}

/// `path` relative to the workspace, or `None` if it leaves it.
fn relative(ws: &str, path: &str) -> Option<String> {
    let joined = if is_absolute(path) { path.to_owned() } else { format!("{ws}/{path}") };
    let full = normalize(&joined)?;
    if full == *ws {
        return Some(String::new());
    }
    full.strip_prefix(ws).and_then(|rest| rest.strip_prefix('/')).map(str::to_owned)
}

/// A relative `path` with `.` and `..` resolved, or `None` if it is absolute or climbs out.
fn relative_only(path: &str) -> Option<String> {
    if is_absolute(path) || path.starts_with('\\') {
        return None;
    }
    let full = normalize(&format!("/{path}"))?;
    Some(full.trim_start_matches('/').to_owned())
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('~') || path.as_bytes().get(1) == Some(&b':')
}

/// Resolves `.` and `..` without touching the disk; `None` for a path that climbs above `/`
/// or starts at `~` (a home folder, never the workspace).
fn normalize(path: &str) -> Option<String> {
    if path.starts_with('~') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WS: &str = "/var/lib/andaime-worker/work/linkshort/builder-01";

    fn rules(lease: &[&str]) -> PathRules {
        PathRules::new(Some(WS.into()), &lease.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn relative_and_workspace_paths_pass() {
        let r = rules(&[]);
        assert!(r.check("read", &json!({"path": "src/a.py"})).is_ok());
        assert!(r.check("write", &json!({"path": format!("{WS}/src/a.py")})).is_ok());
        assert!(r.check("list", &json!({"path": "."})).is_ok());
        assert!(r.check("shell", &json!({"command": "ls /etc"})).is_ok(), "commands are not parsed");
        assert!(r.check("grep", &json!({"pattern": "x"})).is_ok(), "no path, no check");
    }

    #[test]
    fn invented_absolute_paths_are_refused_with_the_workspace_named() {
        let r = rules(&[]);
        let e = r.check("write", &json!({"path": "/home/user/linkshort/src/a.py"})).unwrap_err();
        assert!(e.contains(WS) && e.contains("relative"), "{e}");
        assert!(r.check("read", &json!({"path": "~/notes.txt"})).is_err());
        assert!(r.check("read", &json!({"path": "../builder-02/secret"})).is_err());
        assert!(r.check("shell", &json!({"command": "ls", "cwd": "/tmp"})).is_err());
        assert!(r.check("read", &json!({"path": format!("{WS}-evil/a")})).is_err(), "a prefix is not a parent");
    }

    #[test]
    fn writes_outside_the_lease_are_refused_and_reads_are_not() {
        let r = rules(&["src/links/**", "tests/test_links.py"]);
        assert!(r.check("write", &json!({"path": "src/links/store.py"})).is_ok());
        assert!(r.check("edit", &json!({"path": "./tests/test_links.py"})).is_ok());
        let e = r.check("write", &json!({"path": "src/other.py"})).unwrap_err();
        assert!(e.contains("lease") && e.contains("src/links/**"), "{e}");
        assert!(r.check("read", &json!({"path": "src/other.py"})).is_ok());
    }

    #[test]
    fn every_name_the_worker_takes_for_a_path_is_checked() {
        let r = rules(&["src/links/**"]);
        for key in ["path", "file_path", "filePath"] {
            assert!(r.check("edit", &json!({key: "src/links/a.py"})).is_ok(), "{key}");
            assert!(r.check("edit", &json!({key: "src/other.py"})).unwrap_err().contains("lease"), "{key}");
            assert!(r.check("read", &json!({key: "../builder-02/secret"})).is_err(), "{key}");
        }
    }

    #[test]
    fn a_declared_path_with_a_folder_named_in_brackets_may_be_written() {
        let start = "app/servers/[vmid]/start/route.ts";
        for lease in [start, "app/servers/[vmid]/", "app/servers/[vmid]/**"] {
            let r = rules(&[lease]);
            assert!(r.check("write", &json!({"path": start})).is_ok(), "{lease}");
            let e = r.check("write", &json!({"path": "app/servers/v/start/route.ts"})).unwrap_err();
            assert!(e.contains(lease.trim_end_matches('*')), "it names the lease as declared: {e}");
        }
    }

    #[test]
    fn a_declared_path_with_a_hyphenated_folder_name_may_be_written() {
        for (name, literal) in [
            ("[id-1]", "id-1"),
            ("[x-id]", "x-id"),
            ("[slug-2]", "slug-2"),
            ("[user-id-2]", "user-id-2"),
            ("[x-1]", "x-1"),
            ("[a-b-1]", "a-b-1"),
        ] {
            let start = format!("app/{name}/route.ts");
            for lease in [start.clone(), format!("app/{name}/"), format!("app/{name}/**")] {
                let r = rules(&[&lease]);
                assert!(r.check("write", &json!({"path": start})).is_ok(), "{lease}");
                assert!(r.check("write", &json!({"path": format!("app/{literal}/route.ts")})).is_err(), "{lease}");
            }
        }
    }

    #[test]
    fn without_a_workspace_nothing_is_checked() {
        let r = PathRules::new(None, &[]).unwrap();
        assert!(r.check("write", &json!({"path": "/anywhere"})).is_ok());
    }

    #[test]
    fn without_a_workspace_the_lease_still_holds_and_fails_closed() {
        let r = PathRules::new(None, &["src/links/**".to_owned()]).unwrap();
        assert!(r.check("write", &json!({"path": "src/links/store.py"})).is_ok());
        assert!(r.check("edit", &json!({"path": "./src/links/../links/a.py"})).is_ok());
        let e = r.check("write", &json!({"path": "README.md"})).unwrap_err();
        assert!(e.contains("lease"), "{e}");
        for path in ["/work/agents/builder-01/T-001/src/links/a.py", "../T-002/src/links/a.py", "~/a", "C:/src/links/a"]
        {
            assert!(r.check("write", &json!({"path": path})).is_err(), "{path}");
        }
        assert!(r.check("read", &json!({"path": "/etc/hosts"})).is_ok(), "reads are not leased");
    }

    #[test]
    fn a_bad_lease_glob_is_an_error() {
        assert!(PathRules::new(Some(WS.into()), &["src/[".into()]).is_err());
    }

    #[test]
    fn directory_empty_whitespace_and_windows_globs_match_the_lease_scopes() {
        // A trailing-slash directory scope allows every file under it, not no file at all.
        let dir = rules(&["src/a/"]);
        assert!(dir.check("write", &json!({"path": "src/a/b.rs"})).is_ok());
        assert!(dir.check("edit", &json!({"path": "src/a/b/c.rs"})).is_ok());
        assert!(dir.check("write", &json!({"path": "src/ab/b.rs"})).is_err());

        // An empty or whitespace entry means "any path", alone or mixed with other globs.
        for lease in [vec![""], vec!["   "], vec!["", "src/**"]] {
            let any =
                PathRules::new(Some(WS.into()), &lease.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap();
            assert!(any.check("write", &json!({"path": "docs/a.md"})).is_ok(), "{lease:?}");
        }

        // Backslashes, padding and leading `./` are normalized the same way as store scopes.
        let windows = rules(&["  .\\src\\a\\  "]);
        assert!(windows.check("write", &json!({"path": "src/a/b.rs"})).is_ok());
        let glob = rules(&[" ./src\\*.rs "]);
        assert!(glob.check("write", &json!({"path": "src/a.rs"})).is_ok());
        assert!(glob.check("write", &json!({"path": "src/a.py"})).is_err());
    }
}
