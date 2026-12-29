//! Where there are no sandboxes, nothing is ever held.

use super::Claims;
use std::io;
use std::path::Path;

/// Nothing is ever held here.
///
/// # Errors
/// Never.
pub(crate) fn restore_stranded(_: &Path) -> io::Result<usize> {
    Ok(0)
}

/// Never made: without sandboxes the checkout is used where it is.
#[derive(Debug)]
pub(crate) enum Held {}

impl Held {
    /// Always `None`: the checkout stays where it is.
    ///
    /// # Errors
    /// Never.
    pub(crate) fn take(_: &Path, _: &Path, _: bool, _: &str, _: &Claims) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub(crate) fn path(&self) -> &Path {
        match *self {}
    }

    /// # Errors
    /// Never.
    pub(crate) fn check(&self) -> io::Result<()> {
        match *self {}
    }
}
