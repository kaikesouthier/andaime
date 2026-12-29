//! What one call gets of what its checkout declares.

use super::{Base, Declaration, Environment, INSTALL_LIMIT, Tools, Unready};
use crate::sandbox::{CheckoutTools, SandboxError, Sandboxes, Stopped, lock, user_of};
use andaime_core::ToolOutput;
use andaime_proto::{Network, Sandbox};
use andaime_tools::PathGuard;
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The metadata of a result that says what its command ran with, or why it did not run.
const TOOLS: &str = "tools";
const PACKAGES: &str = "packages";
const DIGEST: &str = "environment_digest";
const FAILURE: &str = "environment";

/// Whether a call can start.
#[derive(Debug)]
pub(crate) enum Start {
    /// It can, with these tools.
    Now(CheckoutTools),
    /// Something it needs is not installed yet: [`Need::meet`], then look again, since the
    /// checkout may have changed meanwhile.
    After(Need),
}

/// What is to be installed before a call can start.
#[derive(Debug)]
pub(crate) struct Need {
    tools: Arc<Tools>,
    declaration: Declaration,
    base: Base,
    user: String,
}

impl Need {
    /// The seconds it may take at most.
    pub(crate) fn up_to_secs() -> u32 {
        u32::try_from(INSTALL_LIMIT.as_secs()).unwrap_or(u32::MAX)
    }

    /// Installs it. Dropping this does not stop the install: the next call finds it done.
    ///
    /// # Errors
    /// Why the declaration cannot be met.
    pub(crate) async fn meet(&self) -> Result<(), Unready> {
        self.tools.prepare(&self.declaration, &self.base, &self.user).await
    }
}

/// The checkout that holds `cwd`, in the folder `root` of a sandbox: the folder itself for the
/// merge gate, whose sandbox has one checkout, and else the task's folder in the agent's. `None`
/// for the agent's own folder, which is no checkout.
fn checkout_of(root: &Path, cwd: &Path, gate: bool) -> Option<PathBuf> {
    if gate {
        return Some(root.to_owned());
    }
    match cwd.strip_prefix(root).ok()?.components().next()? {
        Component::Normal(task) => Some(root.join(task)),
        _ => None,
    }
}

impl Tools {
    /// What the checkout at `root` declares. Whoever runs commands in a `sealed` one can write these files
    /// too, so there it stays at what they said when the first came.
    pub(super) fn declared_in(&self, guard: &PathGuard, root: &Path, sealed: bool) -> Result<Declaration, Unready> {
        if !sealed {
            return Self::read(guard, root);
        }
        if let Some(kept) = lock(&self.sealed).get(root) {
            return Ok(kept.clone());
        }
        let declaration = Self::read(guard, root)?;
        let mut kept = lock(&self.sealed);
        kept.retain(|checkout, _| checkout.is_dir());
        kept.insert(root.to_owned(), declaration.clone());
        Ok(declaration)
    }
}

impl Sandboxes {
    /// Looks up what the checkout that holds `cwd` declares, for a call in `sandbox` whose folder
    /// is `root`; `None` when `cwd` is in no checkout. The caller holds the agent's lock, so the
    /// agent's own commands do not change the files meanwhile.
    ///
    /// # Errors
    /// A declaration is wrong, the image it is met with cannot be looked at, or something is missing in a
    /// sealed sandbox: an install would go through the network it must not have.
    pub(crate) async fn declared(
        &self,
        sandbox: &Sandbox,
        root: &Path,
        guard: &PathGuard,
        cwd: &Path,
    ) -> Result<Option<Start>, Unready> {
        let Some(checkout) = checkout_of(root, cwd, self.is_gate(&sandbox.name)) else { return Ok(None) };
        let sealed = sandbox.network == Network::Sealed;
        let declaration = self.tools().declared_in(guard, &checkout, sealed)?;
        if declaration.is_empty() {
            let digest = Tools::bare_digest(&sandbox.image);
            return Ok(Some(Start::Now(CheckoutTools { environment: None, digest })));
        }
        let down = |e: SandboxError| Unready::Unavailable(format!("the sandbox image cannot be used: {e}"));
        let base = Base { id: self.image(&sandbox.image).await.map_err(down)?.id, name: sandbox.image.clone() };
        let user = user_of(root).map_err(down)?;
        if let Some(environment) = self.tools().ready(&declaration, &base, &user) {
            let there = match &environment.image {
                None => true,
                Some(image) => match self.image(image).await {
                    Ok(_) => true,
                    Err(SandboxError::NoImage(_)) => false,
                    Err(e) => return Err(down(e)),
                },
            };
            if there {
                let digest = environment.digest.clone();
                return Ok(Some(Start::Now(CheckoutTools { environment: Some(Arc::new(environment)), digest })));
            }
            if let Some(image) = &environment.image {
                self.tools().forget_image(image);
            }
        }
        if sealed {
            return Err(Unready::unavailable("nothing is fetched for a checkout that is sealed"));
        }
        Ok(Some(Start::After(Need { tools: Arc::clone(self.tools()), declaration, base, user })))
    }
}

/// The result of a call whose command did not run for want of its tools.
pub(crate) fn not_run(why: &Unready) -> ToolOutput {
    with_metadata(ToolOutput::error(format!("Error: {why}")), [(FAILURE, why.kind().into())])
}

/// The result `out` of a call whose container stopped under it, for the reason `why`. A command
/// that used up the memory failed by itself, and is told so. One whose container was stopped from
/// outside has no exit code: that it ended says nothing about it. A command that had passed, timed
/// out or was cancelled by then stays what it is.
pub(crate) fn cut_short(mut out: ToolOutput, why: Stopped) -> ToolOutput {
    let is = |key: &str| out.metadata.get(key).and_then(Value::as_bool) == Some(true);
    if out.metadata.get("exit_code").and_then(Value::as_i64) == Some(0) || is("timed_out") || is("cancelled") {
        return out;
    }
    match why {
        Stopped::OutOfMemory => {
            out.content.push_str("\n[the sandbox ran out of memory and was stopped: the command used all it may]");
            out
        }
        Stopped::Outside => {
            let said = format!("The sandbox was stopped from outside while this ran; run it again.\n{}", out.content);
            with_metadata(
                ToolOutput { content: said, is_error: true, ..out },
                [("exit_code", Value::Null), ("signal", Value::Null)],
            )
        }
    }
}

/// The result `out` of a call, with what its commands ran with in the metadata.
pub(crate) fn with_tools(out: ToolOutput, given: &CheckoutTools) -> ToolOutput {
    let mut said = vec![(DIGEST, Value::from(given.digest.clone()))];
    if let Some(Environment { tools, packages, .. }) = given.environment.as_deref() {
        let tools: Map<String, Value> = tools.iter().map(|(tool, v)| (tool.clone(), v.clone().into())).collect();
        said.push((TOOLS, tools.into()));
        if !packages.is_empty() {
            said.push((PACKAGES, packages.clone().into()));
        }
    }
    with_metadata(out, said)
}

/// `out` with `entries` added to its metadata.
pub(crate) fn with_metadata(
    mut out: ToolOutput,
    entries: impl IntoIterator<Item = (&'static str, Value)>,
) -> ToolOutput {
    if out.metadata.is_null() {
        out.metadata = Value::Object(Map::new());
    }
    let Value::Object(map) = &mut out.metadata else {
        // Never a tool of ours: their metadata is an object.
        tracing::warn!("the tool's metadata is not an object; what the worker adds to it is left out");
        return out;
    };
    map.extend(entries.into_iter().map(|(name, value)| (name.to_owned(), value)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn a_call_belongs_to_the_checkout_that_holds_its_folder() {
        let root = Path::new("/ws/agents/b-1");
        let of = |cwd: &str, gate| checkout_of(root, Path::new(cwd), gate);
        assert_eq!(of("/ws/agents/b-1/T-7/src/deep", false), Some(root.join("T-7")));
        assert_eq!(of("/ws/agents/b-1/T-7", false), Some(root.join("T-7")));
        assert_eq!(of("/ws/agents/b-1", false), None);
        assert_eq!(of("/ws/agents/b-2/T-7", false), None);
        assert_eq!(of("/ws/agents/b-1/web", true), Some(root.to_owned()), "a gate's sandbox is one checkout");
    }

    #[test]
    fn a_result_says_what_its_command_ran_with() {
        let bare = CheckoutTools { environment: None, digest: "d0".into() };
        let out = with_tools(ToolOutput::ok("hi").with_metadata(json!({"exit_code": 0})), &bare);
        assert_eq!(out.metadata, json!({"exit_code": 0, "environment_digest": "d0"}));
        let environment = Environment {
            tools: BTreeMap::from([("node".to_owned(), "22.12.0".to_owned())]),
            packages: vec!["jq".to_owned()],
            env: Vec::new(),
            image: None,
            digest: "d1".into(),
            _lease: None,
        };
        assert_eq!(environment.listed(), ["node 22.12.0", "jq (Debian package)"]);
        let given = CheckoutTools { environment: Some(Arc::new(environment)), digest: "d1".into() };
        assert_eq!(
            with_tools(ToolOutput::ok("hi"), &given).metadata,
            json!({"environment_digest": "d1", "tools": {"node": "22.12.0"}, "packages": ["jq"]})
        );
    }

    #[test]
    fn a_command_whose_container_stopped_is_blamed_only_for_its_own_memory() {
        let killed = ToolOutput::ok("half\n[exit code: 137]").with_metadata(json!({"exit_code": 137, "signal": null}));
        let out = cut_short(killed.clone(), Stopped::Outside);
        assert!(out.is_error && out.content.starts_with("The sandbox was stopped from outside"), "{}", out.content);
        assert!(out.content.contains("half"));
        assert_eq!(out.metadata, json!({"exit_code": null, "signal": null}));
        // A command can use up the memory by itself: it must not pass for the worker's failure.
        let out = cut_short(killed.clone(), Stopped::OutOfMemory);
        assert!(out.content.contains("ran out of memory"), "{}", out.content);
        assert_eq!(out.metadata, killed.metadata);
        // One that had ended by then is what it is.
        for ended in [json!({"exit_code": 0}), json!({"timed_out": true}), json!({"cancelled": true})] {
            let ended = ToolOutput::ok("all").with_metadata(ended);
            assert_eq!(cut_short(ended.clone(), Stopped::Outside), ended);
        }
    }

    #[test]
    fn a_command_that_did_not_run_says_whose_fault_it_is() {
        let out = not_run(&Unready::Invalid("mise.toml, line 2: no".into()));
        assert!(out.is_error && out.content.contains("mise.toml, line 2: no") && out.content.contains("did not run"));
        assert_eq!(out.metadata, json!({"environment": "invalid"}));
        let out = not_run(&Unready::Unavailable("dns".into()));
        assert_eq!(out.metadata, json!({"environment": "unavailable"}));
    }

    /// A `docker` that has the image, where Node has one version, and that installs nothing.
    #[cfg(target_os = "linux")]
    const FAKE_DOCKER: &str = r#"#!/bin/sh
case "$1 $2" in
  "image inspect") echo '[{"Id":"sha256:1","Config":{"Labels":{}}}]' ;;
  "run "*) echo x >>"$(dirname "$0")/runs"; printf 'missing\tnode\t22.12.0\n' ;;
esac
"#;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_command_waits_for_its_tools_and_the_file_tools_do_not() {
        use crate::executor::{Call, Executor, Start};
        use crate::sandbox::SandboxSettings;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        if std::fs::metadata(dir.path()).unwrap().uid() == 0 {
            // No sandbox runs in a folder of root's.
            return;
        }
        let docker = dir.path().join("docker");
        std::fs::write(&docker, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ex = Executor::new(&dir.path().join("data"), &dir.path().join("ws"))
            .unwrap()
            .with_sandboxes(SandboxSettings { docker, ..SandboxSettings::new("w") });
        let checkout = dir.path().join("ws/agents/a/T-1");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("mise.toml"), "[tools]\nnode = \"99\"\n").unwrap();

        let run_on = async |network: Network, id: &str, tool: &str, input: Value| {
            let Ok(Start::New(cancel)) = ex.begin(id) else { panic!("{id} is not new") };
            let sandbox = Sandbox {
                name: "a".into(),
                dir: "agents/a".into(),
                image: crate::sandbox::DEFAULT_IMAGE.into(),
                cpus: 1.0,
                memory_mb: 512,
                pids: 64,
                network,
                egress: None,
            };
            let call = Call {
                exec_id: id.into(),
                tool: tool.into(),
                input,
                cwd: Some("agents/a/T-1".into()),
                timeout: Duration::from_secs(60),
                sandbox: Some(sandbox),
                web_proxy: None,
                services: None,
            };
            let waited = std::sync::Mutex::new(Vec::new());
            let out = ex.run_telling(call, cancel, None, &|secs| waited.lock().unwrap().push(secs)).await.0;
            (out, waited.into_inner().unwrap())
        };
        let run = async |id: &str, tool: &str, input: Value| run_on(Network::Default, id, tool, input).await;
        // Nothing is fetched for a sealed checkout, not even looked up.
        let (out, waited) = run_on(Network::Sealed, "0", "shell", json!({"command": "node --version"})).await;
        assert_eq!((out.metadata, waited), (json!({"environment": "unavailable"}), vec![]), "{}", out.content);
        assert!(out.content.contains("a checkout that is sealed") && !dir.path().join("runs").exists());
        let (out, waited) = run("1", "shell", json!({"command": "node --version"})).await;
        assert_eq!((out.metadata, waited), (json!({"environment": "invalid"}), vec![660]), "{}", out.content);
        assert!(out.content.contains("mise.toml, line 2") && out.content.contains("22.12.0"), "{}", out.content);
        // The same declaration gets the same answer, without another look.
        let (out, _) = run("2", "test", json!({"command": "npm test"})).await;
        assert_eq!(out.metadata["environment"], "invalid", "{}", out.content);
        assert_eq!(std::fs::read_to_string(dir.path().join("runs")).unwrap().lines().count(), 1);
        let (out, waited) = run("3", "read", json!({"path": "mise.toml"})).await;
        assert!(!out.is_error && out.content.contains("node") && waited.is_empty(), "{}", out.content);
    }
}
