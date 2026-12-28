//! Names the sandbox image after what it is built from: `ANDAIME_SANDBOX_HASH` is the start of
//! the SHA-256 of `deploy/sandbox/Dockerfile` followed by `chromium-policy.json`, which
//! `src/sandbox_image.rs` embeds. `deploy/build-sandbox-image.sh` computes the same.

// Cargo reads a build script's instructions from its stdout.
#![allow(clippy::print_stdout)]

use sha2::Digest as _;
use std::path::PathBuf;

/// The files the image is built from, in the order they are hashed.
const FILES: [&str; 2] = ["Dockerfile", "chromium-policy.json"];

fn main() -> Result<(), String> {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").map_err(|e| e.to_string())?);
    let folder = manifest.join("../../deploy/sandbox");
    let mut hash = sha2::Sha256::new();
    for file in FILES {
        let path = folder.join(file);
        println!("cargo::rerun-if-changed={}", path.display());
        hash.update(std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    let hex: String = hash.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect();
    println!("cargo::rustc-env=ANDAIME_SANDBOX_HASH={hex}");
    Ok(())
}
