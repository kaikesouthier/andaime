//! The shell of an agent: every command it runs goes into its container.

use super::container::CallImage;
use super::exec_args::{exec_args, next_web_pidfile, web_exec_args};
use super::folder::container_path;
use super::stop::DockerStop;
use super::{Running, Sandboxes, WEB_USER, lock};
use crate::tools::Environment;
use andaime_proto::{Network, Sandbox};
use andaime_tools::{Prepared, ShellHost};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `shell` for one sandboxed call: runs the command in the agent's container.
#[derive(Debug)]
pub(crate) struct SandboxShell {
    pub(crate) sandboxes: Arc<Sandboxes>,
    pub(crate) sandbox: Sandbox,
    /// The agent's folder on the worker.
    pub(crate) root: PathBuf,
    /// What the call's checkout declares, `None` for a call that runs nothing of a checkout.
    pub(crate) checkout: Option<CheckoutTools>,
    /// The variables with the addresses of the call's services. Each has the call's token in it.
    pub(crate) services: Vec<(String, String)>,
}

/// What the commands of a call get of what their checkout declares.
#[derive(Clone, Debug)]
pub(crate) struct CheckoutTools {
    /// `None` when it declares nothing.
    pub(crate) environment: Option<Arc<Environment>>,
    /// Which image and tools that makes, as one value.
    pub(crate) digest: String,
}

impl SandboxShell {
    fn environment(&self) -> Option<&Environment> {
        self.checkout.as_ref()?.environment.as_deref()
    }

    fn image(&self) -> CallImage {
        match &self.checkout {
            Some(_) => CallImage::Declared(self.environment().and_then(|e| e.image.clone())),
            None => CallImage::Current,
        }
    }
}

#[async_trait]
impl ShellHost for SandboxShell {
    async fn prepare(&self, script: &str, cwd: &Path) -> Result<Prepared, String> {
        let workdir = container_path(&self.root, cwd)
            .ok_or_else(|| format!("the working directory {} is outside the agent's folder", cwd.display()))?;
        let running = self
            .sandboxes
            .ensure(&self.sandbox, &self.root, &self.image())
            .await
            .map_err(|e| format!("the agent's sandbox could not start: {e}"))?;
        // From here the container may hold the call's processes, until `settle` says it does not.
        self.sandboxes.mark_dirty(&self.sandbox.name, &running);
        let mut command = self.sandboxes.docker.command();
        let env = self.environment().map_or(&[][..], |e| e.env.as_slice());
        let secret: Vec<&str> = self.services.iter().map(|(name, _)| name.as_str()).collect();
        command.args(exec_args(&running, &workdir, env, &secret, script));
        command.envs(self.services.iter().map(|(name, value)| (name, value)));
        // What an earlier call may have left unasked is not this one's.
        lock(&self.sandboxes.stopped).remove(&self.sandbox.name);
        let stop = DockerStop::new(Arc::clone(&self.sandboxes), &self.sandbox.name, running);
        Ok(Prepared { command, remote: Some(Box::new(stop)) })
    }

    async fn prepare_web(&self, argv: &[String], proxy: Option<&str>) -> Result<Prepared, String> {
        if !matches!(self.sandbox.network, Network::Default | Network::Proxy) {
            return Err("this agent's sandbox has no network (its cluster's network profile is offline), so the \
                        web tools cannot reach the web"
                .to_owned());
        }
        self.web_program(argv, proxy).await
    }

    async fn prepare_viewer(&self, argv: &[String]) -> Result<Prepared, String> {
        self.web_program(argv, None).await
    }

    fn declared(&self) -> Option<Vec<String>> {
        let environment = self.checkout.as_ref()?.environment.as_deref();
        Some(environment.map(Environment::listed).unwrap_or_default())
    }
}

impl SandboxShell {
    /// Runs `argv` in the agent's container as the user of the web tools' programs.
    async fn web_program(&self, argv: &[String], proxy: Option<&str>) -> Result<Prepared, String> {
        let running = self
            .sandboxes
            .ensure(&self.sandbox, &self.root, &self.image())
            .await
            .map_err(|e| format!("the agent's sandbox could not start: {e}"))?;
        if running.user.split(':').next() == WEB_USER.split(':').next() {
            return Err(format!(
                "the agent's folder belongs to the user the web tools run as ({WEB_USER}), so they cannot run \
                 apart from the agent"
            ));
        }
        // The call holds the agent's lock alone; what it starts is checked gone after it.
        self.sandboxes.mark_dirty(&self.sandbox.name, &running);
        let web = Running { container: running.container, user: WEB_USER.to_owned() };
        let pidfile = next_web_pidfile();
        let mut command = self.sandboxes.docker.command();
        command.args(web_exec_args(&web, argv, &pidfile, proxy));
        let mut stop = DockerStop::new_web(Arc::clone(&self.sandboxes), &self.sandbox.name, web, pidfile);
        stop.settle = false;
        Ok(Prepared { command, remote: Some(Box::new(stop)) })
    }
}
