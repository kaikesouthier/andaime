//! The machine as `apply-update` finds it: systemd runs the worker, and `systemctl` asks systemd.

use crate::apply::{Machine, UnitState};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WORKER_UNIT: &str = "andaime-worker.service";
/// How long a new binary may take to say that it works.
const SELF_TEST_TIME: Duration = Duration::from_secs(30);

/// The real [`Machine`].
#[derive(Debug)]
pub struct Systemd {
    started: Instant,
}

impl Default for Systemd {
    fn default() -> Self {
        Self { started: Instant::now() }
    }
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let what = args.first().copied().unwrap_or_default();
    let output = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("systemctl could not be run: {e}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(format!("systemctl {what} failed: {}", error.trim().chars().take(300).collect::<String>()))
}

/// Reads the `Name=value` lines of `systemctl show`.
fn parse_state(text: &str) -> UnitState {
    let mut state = UnitState::default();
    for (name, value) in text.lines().filter_map(|line| line.split_once('=')) {
        match name {
            "ActiveState" => {
                state.active = value == "active";
                state.failed = value == "failed";
            }
            "NRestarts" => state.crashes = value.parse().unwrap_or(0),
            "InvocationID" => value.clone_into(&mut state.invocation),
            _ => {}
        }
    }
    state
}

impl Machine for Systemd {
    fn restart_worker(&mut self) -> Result<(), String> {
        // A unit that crashed too often is not started again, by anyone, until its count is reset.
        if let Err(e) = systemctl(&["reset-failed", WORKER_UNIT]) {
            tracing::debug!(error = %e, "nothing to reset");
        }
        systemctl(&["restart", WORKER_UNIT]).map(drop)
    }

    fn worker_state(&mut self) -> Result<UnitState, String> {
        systemctl(&["show", WORKER_UNIT, "--property=ActiveState,NRestarts,InvocationID"])
            .map(|text| parse_state(&text))
    }

    fn try_out(&mut self, binary: &Path) -> Result<(), String> {
        let mut child = Command::new(binary)
            .args(["apply-update", "--self-test"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(format!("its self-test failed ({status})")),
                Ok(None) if started.elapsed() < SELF_TEST_TIME => std::thread::sleep(Duration::from_millis(50)),
                result => {
                    // Killed and reaped; an error here means it is gone already.
                    let _ = child.kill().and_then(|()| child.wait());
                    return Err(match result {
                        Err(e) => e.to_string(),
                        Ok(_) => format!("its self-test took more than {} s", SELF_TEST_TIME.as_secs()),
                    });
                }
            }
        }
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_of_a_unit_is_read_from_systemctl_show() {
        let up = parse_state("ActiveState=active\nNRestarts=2\nInvocationID=5f3a\n");
        assert_eq!(up, UnitState { active: true, failed: false, crashes: 2, invocation: "5f3a".into() });
        // Between two tries of a crashing unit.
        let waiting = parse_state("NRestarts=4\nInvocationID=5f3a\nActiveState=activating\n");
        assert!(!waiting.active && !waiting.failed && waiting.crashes == 4);
        assert!(parse_state("ActiveState=failed\nNRestarts=5\nInvocationID=\n").failed);
        assert_eq!(parse_state(""), UnitState::default());
    }
}
