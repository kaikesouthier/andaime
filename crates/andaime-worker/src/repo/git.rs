//! Running git for one call: the command and its surroundings, and the answers it gives in a line.

use super::checkout::status_paths;
use super::shape::plain;
use super::stream::{Head, MAX_OUTPUT, Read, read_streams};
use super::{RepoTool, hold, store};
use andaime_tools::ToolCtx;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The most bytes of output (both streams) git may write in one command before it is stopped:
/// what is kept is far less, and reading on would only cost time.
pub(super) const MAX_READ: u64 = 64 << 20;

/// One git run's result.
pub(super) struct Out {
    pub(super) ok: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl Out {
    pub(super) fn into_result(self, what: &str) -> Result<String, String> {
        if self.ok { Ok(self.stdout) } else { Err(format!("git {what} failed: {}", self.stderr.trim())) }
    }
}

/// A checkout's head commit, its tree and whether the work tree is clean.
pub(super) struct HeadInfo {
    pub(super) head: String,
    pub(super) tree: String,
    pub(super) clean: bool,
}

/// A checkout: the agent's files and the worker's git directory.
#[derive(Debug)]
pub(super) struct Checkout {
    /// The work tree as git is given it: a real folder in the workspace, without the `\\?\`
    /// prefix on Windows, or where it is held meanwhile.
    pub(super) work: PathBuf,
    /// Its git directory, in [`GIT_DIRS`].
    pub(super) git: PathBuf,
    /// Where its `.git` file says the git directory is: in the container, for a sandboxed call.
    pub(super) shown: String,
    /// The hold on a checkout an agent's processes could rename: it goes back when dropped.
    pub(super) held: Option<hold::Held>,
}

impl Checkout {
    /// Whether the work tree is still the folder that was checked: before and after each git
    /// command.
    fn verify(&self) -> Result<(), String> {
        match &self.held {
            Some(held) => held.check().map_err(|e| format!("{}: {e}", held.path().display())),
            None => Ok(()),
        }
    }
}

/// `p` as git takes it on its command line.
pub(super) fn arg(p: &Path) -> String {
    plain(p).to_string_lossy().into_owned()
}

/// Settings for every git command, whatever the repository's configuration says: no hooks, no
/// file system monitor, no attributes file, no submodules, no credential helper, no signing,
/// and no protocol but the ones [`Git::new`] allows. Git passes `-c` settings on to the git
/// commands it starts itself, so they hold there too.
fn hardening() -> Vec<String> {
    vec![
        "core.hooksPath=/dev/null".into(),
        "core.attributesFile=/dev/null".into(),
        "core.fsmonitor=false".into(),
        "core.autocrlf=false".into(),
        "submodule.recurse=false".into(),
        "fetch.recurseSubmodules=false".into(),
        "push.recurseSubmodules=no".into(),
        "diff.ignoreSubmodules=all".into(),
        "status.submoduleSummary=false".into(),
        "credential.helper=".into(),
        "commit.gpgSign=false".into(),
        "tag.gpgSign=false".into(),
        "protocol.allow=never".into(),
        "advice.detachedHead=false".into(),
        "init.defaultBranch=main".into(),
        "merge.conflictStyle=merge".into(),
        // When git tidies a checkout's packs it leaves the large ones, which the checkouts of a
        // project share, and does not write a copy of its own.
        format!("gc.bigPackThreshold={}", store::LARGE_PACK),
    ]
}

/// How a remote is fetched: its branches as they are now, without those that are gone.
pub(super) const FETCH: [&str; 5] = ["fetch", "--quiet", "--prune", "--no-tags", "--no-recurse-submodules"];

/// Git for one call: the connection settings and the call's cancellation.
pub(super) struct Git<'a> {
    pub(super) tool: &'a RepoTool,
    pub(super) ctx: &'a ToolCtx,
    /// `-c` settings for every command.
    settings: Vec<String>,
    /// The URL of a project is this plus `/<project>.git`.
    pub(super) base_url: String,
}

impl<'a> Git<'a> {
    pub(super) async fn new(tool: &'a RepoTool, ctx: &'a ToolCtx) -> Result<Self, String> {
        let mut settings = hardening();
        if let Some(base) = &tool.remote_base {
            settings.push("protocol.file.allow=always".into());
            return Ok(Self { tool, ctx, settings, base_url: base.clone() });
        }
        let addr = crate::Address::parse(&tool.controller).map_err(|e| e.to_string())?;
        // Pin the certificate's name to the controller's address.
        let ip = match addr.host.parse::<std::net::IpAddr>() {
            Ok(ip) => ip,
            Err(_) => tokio::net::lookup_host((addr.host.as_str(), addr.port))
                .await
                .map_err(|e| format!("cannot resolve {}: {e}", addr.host))?
                .next()
                .ok_or_else(|| format!("{} has no address", addr.host))?
                .ip(),
        };
        let ip = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
        let name = andaime_pki::CONTROLLER_NAME;
        let port = addr.port;
        settings.extend([
            "protocol.https.allow=always".into(),
            format!("http.sslCert={}", arg(&tool.files.cert)),
            format!("http.sslKey={}", arg(&tool.files.key)),
            format!("http.sslCAInfo={}", arg(&tool.files.ca)),
            "http.sslVerify=true".into(),
            format!("http.curloptResolve={name}:{port}:{ip}"),
        ]);
        Ok(Self { tool, ctx, settings, base_url: format!("https://{name}:{port}{}", andaime_proto::GIT_PATH) })
    }

    /// The workspace, as a path git understands: on Windows without the `\\?\` prefix that
    /// canonical paths carry.
    pub(super) fn root(&self) -> PathBuf {
        plain(&self.ctx.cwd)
    }

    /// A git command in `dir` with no input, no user or system configuration or attributes, and
    /// the settings.
    pub(super) fn command(&self, dir: &Path, author: &str) -> tokio::process::Command {
        self.set_up(tokio::process::Command::new(andaime_tools::program("git")), dir, author)
    }

    /// The same for work that can wait, behind everything else the machine does.
    pub(super) fn low_command(&self, dir: &Path) -> tokio::process::Command {
        #[cfg(unix)]
        let git = {
            let mut nice = tokio::process::Command::new(andaime_tools::program("nice"));
            nice.args(["-n", "19", "git"]);
            nice
        };
        #[cfg(not(unix))]
        let git = tokio::process::Command::new("git");
        self.set_up(git, dir, "")
    }

    fn set_up(&self, mut cmd: tokio::process::Command, dir: &Path, author: &str) -> tokio::process::Command {
        cmd.env_clear();
        for key in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "LANG"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        // Nothing below HOME is a folder, so no file there is read (a `.netrc` included). On
        // Windows HOME stays unset: Git for Windows refuses such a path.
        #[cfg(unix)]
        cmd.env("HOME", "/dev/null");
        let author = if author.is_empty() { "andaime" } else { author };
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", author)
            .env("GIT_AUTHOR_EMAIL", format!("{author}@andaime.invalid"))
            .env("GIT_COMMITTER_NAME", "andaime")
            .env("GIT_COMMITTER_EMAIL", "andaime@andaime.invalid")
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for s in &self.settings {
            cmd.arg("-c").arg(s);
        }
        cmd
    }

    /// Runs `cmd`, killed if the call is cancelled, keeping up to `keep` bytes of its output.
    pub(super) async fn exec(&self, cmd: tokio::process::Command, keep: usize) -> Result<Out, String> {
        self.exec_reading(cmd, keep, Read::All { limit: MAX_READ }).await
    }

    /// Runs `cmd`, reading its output as it comes, as `read` says: never more than is kept is
    /// held. Git is killed if the call is cancelled, or once it is no longer read.
    pub(super) async fn exec_reading(
        &self,
        mut cmd: tokio::process::Command,
        keep: usize,
        read: Read,
    ) -> Result<Out, String> {
        let mut child = cmd.spawn().map_err(|e| format!("git could not be run (is it installed?): {e}"))?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err("git's output could not be read".into());
        };
        let (mut out, mut err) = (Head::default(), Head::default());
        // On an early return the child is dropped, which kills it.
        let stopped = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
            stopped = read_streams(&mut stdout, &mut stderr, keep, read, (&mut out, &mut err)) => stopped?,
        };
        let ok = if stopped {
            // Enough was read of a command that only reads: the rest is not wanted.
            let _ = child.start_kill();
            let _ = child.wait().await;
            true
        } else {
            tokio::select! {
                biased;
                () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
                status = child.wait() => status.map_err(|e| format!("git failed to run: {e}"))?.success(),
            }
        };
        Ok(Out { ok, stdout: out.text(keep), stderr: err.text(MAX_OUTPUT) })
    }

    /// Runs git on the checkout: its git directory and its work tree, named on the command line.
    pub(super) async fn run(&self, co: &Checkout, args: &[&str], author: &str) -> Result<Out, String> {
        self.run_keeping(co, args, author, MAX_OUTPUT).await
    }

    /// [`Git::run`], reading its output as `read` says and keeping up to `keep` bytes of it.
    pub(super) async fn run_reading(
        &self,
        co: &Checkout,
        args: &[&str],
        author: &str,
        keep: usize,
        read: Read,
    ) -> Result<Out, String> {
        let mut cmd = self.command(&co.work, author);
        cmd.arg(format!("--git-dir={}", arg(&co.git))).arg(format!("--work-tree={}", arg(&co.work))).args(args);
        co.verify()?;
        let out = self.exec_reading(cmd, keep, read).await;
        co.verify()?;
        out
    }

    pub(super) async fn run_keeping(
        &self,
        co: &Checkout,
        args: &[&str],
        author: &str,
        keep: usize,
    ) -> Result<Out, String> {
        self.run_reading(co, args, author, keep, Read::All { limit: MAX_READ }).await
    }

    pub(super) async fn ok(&self, co: &Checkout, args: &[&str]) -> Result<String, String> {
        self.run(co, args, "").await?.into_result(args.first().copied().unwrap_or("git"))
    }

    pub(super) async fn head(&self, co: &Checkout) -> Result<String, String> {
        Ok(self.ok(co, &["rev-parse", "HEAD"]).await?.trim().to_owned())
    }

    /// What the checkout is now: its head commit, its tree and whether it has any tracked change,
    /// untracked file or ignored file.
    pub(super) async fn head_info(&self, co: &Checkout) -> Result<HeadInfo, String> {
        let head = self.head(co).await?;
        let tree = self.ok(co, &["rev-parse", "HEAD^{tree}"]).await?.trim().to_owned();
        let status = self
            .run(co, &["status", "--porcelain", "--untracked-files=all", "--ignored"], "")
            .await?
            .into_result("status")?;
        Ok(HeadInfo { head, tree, clean: status.trim().is_empty() })
    }

    /// What an agent's checkout has that no commit holds yet, and its head: tracked changes and
    /// untracked files. A file the project ignores is none of it: no commit would take it, and a
    /// project's own scripts leave such files behind (a fetched tool, a cache).
    pub(super) async fn work_info(&self, co: &Checkout) -> Result<(HeadInfo, Vec<String>), String> {
        let head = self.head(co).await?;
        let tree = self.ok(co, &["rev-parse", "HEAD^{tree}"]).await?.trim().to_owned();
        let status = self.ok(co, &["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all"]).await?;
        let changed = status_paths(&status);
        Ok((HeadInfo { head, tree, clean: changed.is_empty() }, changed))
    }

    pub(super) async fn has_ref(&self, co: &Checkout, r: &str) -> Result<bool, String> {
        Ok(self.run(co, &["rev-parse", "--quiet", "--verify", &format!("{r}^{{commit}}")], "").await?.ok)
    }

    pub(super) async fn fetch(&self, co: &Checkout) -> Result<String, String> {
        self.ok(co, &[FETCH.as_slice(), &["origin"]].concat()).await
    }

    pub(super) async fn is_ancestor(&self, co: &Checkout, older: &str, newer: &str) -> Result<bool, String> {
        Ok(self.run(co, &["merge-base", "--is-ancestor", older, newer], "").await?.ok)
    }
}
