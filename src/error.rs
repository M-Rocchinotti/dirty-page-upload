//! Error type shared by all backends.

use std::fmt;

/// Errors returned by trackers, backends and sinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An operating-system call failed. `code` is `GetLastError()` on Windows
    /// and `errno` on Unix.
    Os {
        /// The call that failed, e.g. `"VirtualProtect"`.
        op: &'static str,
        /// The raw OS error code.
        code: i32,
    },
    /// An argument was out of range or not page aligned.
    InvalidArgument(&'static str),
    /// The guard registry is full (too many live guard trackers).
    TooManyRegions,
}

impl Error {
    /// Builds an [`Error::Os`] from the calling thread's last OS error.
    pub(crate) fn last_os(op: &'static str) -> Self {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Error::Os { op, code }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Os { op, code } => write!(f, "{op} failed (OS error {code})"),
            Error::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            Error::TooManyRegions => write!(f, "too many live guard regions"),
        }
    }
}

impl std::error::Error for Error {}

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;
