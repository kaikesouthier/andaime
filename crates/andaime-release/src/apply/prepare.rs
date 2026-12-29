//! Checking a staged release before anything is changed.

use super::journal::Swap;
use super::{Machine, Updater};
use crate::files;
use crate::manifest::{BINARY_FILE, MANIFEST_FILE, MAX_MANIFEST, MAX_SIGNATURE, SIGNATURE_FILE};
use crate::stage::Staged;
use crate::{Identity, Manifest, PublicKey, ReleaseError, TARGET};
use std::fs::File;
use std::io;

impl<M: Machine> Updater<'_, M> {
    /// Copies what is staged to a file only root can write, and checks the copy. What the worker's
    /// user does to the staged files from then on changes nothing.
    pub(super) fn prepare(&mut self, staged: &Staged) -> Result<(Manifest, Swap), ReleaseError> {
        let key = self.public_key()?;
        let read = |name: &str, max| {
            staged.read(name, max).map_err(|e| ReleaseError::Refused(format!("the staged {name}: {e}")))
        };
        let bytes = read(MANIFEST_FILE, MAX_MANIFEST)?;
        let signature = read(SIGNATURE_FILE, MAX_SIGNATURE)?;
        let manifest = key.open(&bytes, &String::from_utf8_lossy(&signature))?;
        if manifest.target != TARGET {
            return Err(ReleaseError::Refused(format!(
                "the release is for {}, and this machine runs {TARGET}",
                manifest.target
            )));
        }
        let binary = &self.paths.binary;
        // A binary from before build marks counts as older than every release.
        let installed = Identity::of_file(binary)?.map_or(0, |i| i.build);
        if manifest.build <= installed {
            return Err(ReleaseError::Refused(format!(
                "the release is build {}, not newer than the installed build {installed}; to go back, sign the old \
                 code as a new build",
                manifest.build
            )));
        }
        let old_sha256 = self
            .installed_sha256()?
            .ok_or_else(|| ReleaseError::Refused(format!("{}: no binary is installed", binary.display())))?;

        let new = self.candidate();
        self.machine
            .before("copy the new binary")
            .and_then(|()| {
                files::remove_if_there(&new)?;
                let mut to = files::create_new(&new, 0o600)?;
                // One byte more than the manifest says is enough to know it for another file.
                let mut from = io::Read::take(staged.file(BINARY_FILE)?, manifest.size + 1);
                io::copy(&mut from, &mut to)?;
                to.sync_all()
            })
            .map_err(|e| ReleaseError::Refused(format!("the staged binary could not be copied: {e}")))?;
        manifest.check_binary(&new)?;
        self.machine
            .before("make the new binary executable")
            .and_then(|()| files::set_mode(&new, 0o755))
            .map_err(ReleaseError::io(&new))?;
        self.machine
            .try_out(&new)
            .map_err(|e| ReleaseError::Refused(format!("the new version does not start on this machine: {e}")))?;
        let swap = Swap {
            version: manifest.version.clone(),
            build: manifest.build,
            new_sha256: manifest.sha256.clone(),
            old_sha256,
        };
        Ok((manifest, swap))
    }

    /// The owner's public key, from a file that nobody but root can have written.
    fn public_key(&self) -> Result<PublicKey, ReleaseError> {
        let path = &self.paths.public_key;
        let file = File::open(path).map_err(ReleaseError::io(path))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().map_err(ReleaseError::io(path))?;
            if meta.uid() != self.key_owner || meta.mode() & 0o022 != 0 {
                let reason = "others than root can change this file, so it proves nothing".into();
                return Err(ReleaseError::Key { path: path.clone(), reason });
            }
        }
        PublicKey::read(path, file)
    }
}
