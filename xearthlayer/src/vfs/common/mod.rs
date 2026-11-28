//! The backend-neutral filesystem core.
//!
//! Everything here speaks about the union view — nodes, attributes, entries,
//! directory listings, reads — and about nothing else: it never names an
//! inode table, a kernel handle, an error number, or a platform. A backend
//! (today: `vfs/fuse3`) translates its kernel's requests into these calls and
//! these answers back, and the filesystem logic is written once, against this
//! contract, so a second backend can mount the same view.
//!
//! The pieces:
//! - [`node`]: [`FsNode`] — node identity without a kernel.
//! - [`error`]: [`FsError`] — the outcomes an operation can fail with.
//! - [`attrs`]: [`FileAttributes`], [`Entry`], [`DirEntry`], [`StatFsInfo`].
//! - [`union`]: the [`UnionFilesystem`] contract itself.

pub mod attrs;
pub mod error;
pub mod node;
pub mod union;

pub use attrs::{DirEntry, Entry, FileAttributes, NodeKind, StatFsInfo};
pub use error::FsError;
pub use node::FsNode;
pub use union::{BoxFuture, UnionFilesystem};
