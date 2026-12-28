//! Tells a release build which commit it is made from, when nobody says it with `ANDAIME_COMMIT`:
//! a bug report names what `andaime --version` prints. Debug builds stay as they are, or every
//! commit would build them anew.

use std::process::Command;

fn main() {
    println!("cargo::rerun-if-env-changed=ANDAIME_COMMIT");
    let told = std::env::var("ANDAIME_COMMIT").is_ok_and(|c| !c.is_empty());
    if told || std::env::var("PROFILE").as_deref() != Ok("release") {
        println!("cargo::rerun-if-changed=build.rs");
        return;
    }
    // Without git, or in an archive of the source, it stays `unknown`. The folder tells this
    // repository from one that the source was only unpacked in.
    let Some(said) = git(&["rev-parse", "--show-prefix", "--git-path", "logs/HEAD", "--short=12", "HEAD"]) else {
        println!("cargo::rerun-if-changed=build.rs");
        return;
    };
    if let [folder, log, commit] = said.lines().collect::<Vec<_>>()[..]
        && folder == "crates/andaime-release/"
    {
        println!("cargo::rerun-if-changed={log}");
        println!("cargo::rustc-env=ANDAIME_COMMIT={commit}");
    }
    println!("cargo::rerun-if-changed=build.rs");
}

fn git(args: &[&str]) -> Option<String> {
    let said = Command::new("git").args(args).output().ok()?;
    said.status.success().then(|| String::from_utf8_lossy(&said.stdout).into_owned())
}
