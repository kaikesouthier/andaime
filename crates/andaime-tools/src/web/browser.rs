//! One browser for one call: started where the agent's commands run, driven over its standard
//! input and output, and gone when the call ends, whatever happened.

use super::browse::HELPER;
use super::{Stop, proc};
use crate::ToolCtx;
use andaime_web::browse::BrowseError;
use andaime_web::cdp::{Cdp, Pipe};
use std::time::Duration;
use tokio::process::{ChildStdin, ChildStdout};

/// The helper's exit code when no Chromium is installed.
const NO_BROWSER: i32 = 3;

/// What a browser is needed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reach {
    /// Pages of the web, through the worker's proxy when it has one.
    Web,
    /// Pages served where it runs: a sandbox without a network will do.
    Own,
}

/// Why a call got nothing from its browser.
#[derive(Debug)]
pub(super) enum Failure {
    /// It could not run here, or the call was cancelled.
    Stop(Stop),
    /// It took longer than it was given.
    Time,
    /// There is no Chromium here.
    Missing,
    /// It failed: how, and what it said and how it ended.
    Browser { error: BrowseError, ended: String },
}

/// Starts a browser and lets `drive` use it, at most for `budget`. A browser that never answered
/// its first command (it died while starting: a passing failure of its display or its software
/// rendering) is started once more.
pub(super) async fn run<T, F>(
    reach: Reach,
    budget: Duration,
    ctx: &ToolCtx,
    mut drive: impl FnMut(Cdp<Pipe<ChildStdout, ChildStdin>>) -> F,
) -> Result<T, Failure>
where
    F: Future<Output = Result<T, BrowseError>>,
{
    let host = |e: String| Failure::Stop(Stop::Host(e));
    let argv: Vec<String> = ["/bin/sh", "-c", HELPER, "andaime-browse"].map(str::to_owned).to_vec();
    let mut again = true;
    loop {
        let prepared = proc::prepare(&argv, reach, ctx).await.map_err(host)?;
        let (mut p, stdin, stdout) = proc::Proc::spawn(prepared, true).map_err(host)?;
        let Some(stdin) = stdin else {
            p.kill();
            drop(p.end().await);
            return Err(host("the browser has no input pipe".to_owned()));
        };
        let driven = tokio::select! {
            r = tokio::time::timeout(budget, drive(Cdp::new(Pipe::new(stdout, stdin)))) => r,
            () = ctx.cancel.cancelled() => {
                p.kill();
                drop(p.end().await);
                return Err(Failure::Stop(Stop::Cancelled));
            }
        };
        if driven.is_err() {
            p.kill();
        }
        let ended = p.end().await;
        if let Some(problem) = ended.cleanup {
            return Err(host(problem));
        }
        match driven {
            Err(_) => return Err(Failure::Time),
            Ok(Ok(done)) => return Ok(done),
            Ok(Err(BrowseError::Startup { method, detail })) if again => {
                again = false;
                tracing::info!(%method, %detail, "the browser failed to start; starting it once more");
            }
            Ok(Err(_)) if ended.status.and_then(|s| s.code()) == Some(NO_BROWSER) => return Err(Failure::Missing),
            Ok(Err(error)) => {
                let code = ended.status.and_then(|s| s.code());
                let status = code.map_or_else(|| "killed by a signal".to_owned(), |c| format!("exit code {c}"));
                let said = last_lines(&ended.stderr, 4);
                let ended = if said.is_empty() {
                    format!("The browser exited ({status}).")
                } else {
                    format!("The browser said: {said} ({status}).")
                };
                return Err(Failure::Browser { error, ended });
            }
        }
    }
}

/// The last `n` non-empty lines of `text` (dbus noise left out), joined, at most 800 characters.
fn last_lines(text: &str, n: usize) -> String {
    // dbus complaints are noise in a container (there is no session bus) and would crowd out
    // the line that says why the browser died.
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains("dbus/") && !l.contains("org.freedesktop"))
        .collect();
    let start = lines.len().saturating_sub(n);
    let joined = lines.get(start..).unwrap_or_default().join(" | ");
    joined.chars().take(800).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_lines_of_a_log() {
        assert_eq!(last_lines("a\n\nb\nc\n d \n", 2), "c | d");
        assert_eq!(last_lines("", 3), "");
        assert_eq!(
            last_lines("ERROR:dbus/bus.cc:405] noise\nfatal: no display\nERROR:dbus/object_proxy.cc] more\n", 4),
            "fatal: no display"
        );
    }
}
