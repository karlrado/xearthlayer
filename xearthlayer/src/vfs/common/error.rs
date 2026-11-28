//! Neutral filesystem errors.
//!
//! [`FsError`] is what the [`UnionFilesystem`](super::union::UnionFilesystem)
//! contract answers with. It carries the three outcomes every backend must
//! express; the mapping onto a kernel's error numbers (ENOENT, ENOTDIR, the
//! raw code of an I/O failure) belongs to each backend's adapter, never here.

use std::io;

use thiserror::Error;

/// Why a filesystem operation could not be answered.
#[derive(Debug, Error)]
pub enum FsError {
    /// The requested node does not exist in the union view.
    #[error("not found")]
    NotFound,

    /// The requested node is not a directory (e.g. a directory listing was
    /// asked for a file). A neutral invariant, held by the conformance
    /// suite's direct calls. Whether a kernel path ever reaches it is a
    /// backend fact: one that reconstructs path identities as directories
    /// and lets resolution answer ENOENT may never trigger it from its
    /// kernel; kinds-carrying backends will.
    #[error("not a directory")]
    NotADirectory,

    /// An I/O failure while reading a real file from its source.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_the_message_a_log_line_needs() {
        assert_eq!(FsError::NotFound.to_string(), "not found");
        assert_eq!(FsError::NotADirectory.to_string(), "not a directory");
        let io_err = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(FsError::Io(io_err).to_string(), "I/O error: denied");
    }

    #[test]
    fn an_io_error_converts_in_keeping_its_kind() {
        let io_err = io::Error::from(io::ErrorKind::UnexpectedEof);
        let fs_err: FsError = io_err.into();
        match fs_err {
            FsError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!("expected Io, got {other:?}"),
        }
    }
}
