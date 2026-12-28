//! [`ToolError`]: why a tool call failed. Every variant becomes a `ToolOutput` with `is_error`
//! set at the tool boundary, so each message is written for the model to act on.

use crate::guard::GuardError;
use andaime_core::ToolOutput;
use std::io;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolError {
    #[error("invalid input: {0}")]
    Input(String),
    #[error(transparent)]
    Guard(#[from] GuardError),
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("{path} is a directory; {hint}")]
    IsDir { path: String, hint: &'static str },
    #[error("{path} is not a directory; {hint}")]
    NotDir { path: String, hint: &'static str },
    #[error("{0} is not a regular file (it is a device, socket or pipe)")]
    NotFile(String),
    #[error("{0} looks like a binary file (it contains NUL bytes); inspect it with the shell tool instead")]
    Binary(String),
    #[error("{0} is not valid UTF-8 text; change it with the shell tool instead")]
    NotUtf8(String),
    #[error("{path} is {size} bytes, more than the {max} bytes this tool handles; use the shell tool instead")]
    TooLarge { path: String, size: u64, max: u64 },
    #[error("{0} is read-only")]
    ReadOnly(String),
    #[error("permission denied: cannot {op} {path}")]
    PermissionDenied { op: &'static str, path: String },
    #[error("cannot {op} {path}: {source}")]
    Io {
        op: &'static str,
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("offset {offset} is past the end of the file, which has {total} lines")]
    OffsetPastEnd { offset: usize, total: usize },
    #[error(
        "old_string was not found in {path}. It must match the file exactly, including whitespace and \
         indentation{near}"
    )]
    NoMatch { path: String, near: String },
    #[error(
        "old_string occurs {count} times in {path} (lines {lines}). Include more of the surrounding \
         text to make it unique, or set replace_all to true to replace every occurrence."
    )]
    Ambiguous { path: String, count: usize, lines: String },
    #[error("invalid regular expression: {0}")]
    Regex(String),
    #[error("invalid glob `{glob}`: {message}")]
    Glob { glob: String, message: String },
    #[cfg(not(unix))]
    #[error("the shell tool needs a Unix worker; this worker runs on {0}")]
    ShellUnsupported(&'static str),
    #[cfg(unix)]
    #[error("could not start {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    /// A [`crate::ShellHost`] could not prepare the command.
    #[cfg(unix)]
    #[error("{0}")]
    Host(String),
    #[error("the call was cancelled")]
    Cancelled,
    #[error("{0}")]
    Patch(String),
    #[error("{0}")]
    Command(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl ToolError {
    /// An I/O failure while doing `op` on `path` (as the model named it), with the common kinds
    /// turned into plain messages.
    pub(crate) fn io(op: &'static str, path: &str, source: io::Error) -> Self {
        match source.kind() {
            io::ErrorKind::NotFound => Self::NotFound(path.to_owned()),
            io::ErrorKind::PermissionDenied => Self::PermissionDenied { op, path: path.to_owned() },
            _ => Self::Io { op, path: path.to_owned(), source },
        }
    }
}

impl From<ToolError> for ToolOutput {
    fn from(error: ToolError) -> Self {
        ToolOutput::error(error.to_string())
    }
}

/// Runs blocking file-system work off the async threads. A panic there (which the lints rule
/// out, but a dependency could still cause) is an internal error, not a crash of the worker.
pub(crate) async fn blocking<T, F>(work: F) -> Result<T, ToolError>
where
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work).await.map_err(|e| ToolError::Internal(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_get_plain_messages() {
        let e = ToolError::io("read", "a.txt", io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(e.to_string(), "a.txt does not exist");
        let e = ToolError::io("write", "b.txt", io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(e.to_string(), "permission denied: cannot write b.txt");
        let e = ToolError::io("read", "c.txt", io::Error::other("disk on fire"));
        assert_eq!(e.to_string(), "cannot read c.txt: disk on fire");
    }

    #[test]
    fn errors_become_error_outputs() {
        let out = ToolOutput::from(ToolError::Cancelled);
        assert!(out.is_error);
        assert_eq!(out.content, "the call was cancelled");
    }

    #[tokio::test]
    async fn blocking_work_returns_its_result() {
        assert_eq!(blocking(|| Ok(7)).await.unwrap(), 7);
        let err = blocking::<(), _>(|| Err(ToolError::Cancelled)).await.unwrap_err();
        assert!(matches!(err, ToolError::Cancelled));
    }
}
