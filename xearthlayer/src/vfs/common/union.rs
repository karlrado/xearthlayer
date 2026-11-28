//! The [`UnionFilesystem`] contract.
//!
//! One trait states everything the union view can answer; the core
//! implements it and every backend calls it. The async operations return
//! hand-boxed futures instead of `async fn` so the trait stays object-safe:
//! a mount holds the filesystem as `Arc<dyn UnionFilesystem>` and calls
//! through the `dyn` pointer, which `async fn` in a trait (AFIT) and the
//! `async-trait` macro both handle poorly here — AFIT is not object-safe,
//! and `async-trait` would box with `'static`, losing the borrow of the
//! [`FsNode`] argument that the implementations need.

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;

use super::attrs::{DirEntry, Entry, FileAttributes, StatFsInfo};
use super::error::FsError;
use super::node::FsNode;

/// A boxed `Send` future producing `T`, living no longer than `'a`.
///
/// The return type every [`UnionFilesystem`] asynchronous operation spells
/// out by hand. Written inline in the trait rather than through this alias
/// so each signature reads as the contract: the shared lifetime is visible
/// at every method, not hidden behind a name.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The filesystem, seen neutrally.
///
/// # Lifetimes
///
/// The shared `'a` on `&'a self, node: &'a FsNode, name: &'a str` is
/// load-bearing, not ceremony: the returned future borrows `self` **and**
/// the node (and the name) it was given, because implementations resolve a
/// node by borrowing its path or filename rather than copying it. Eliding
/// every argument to `'_` would bind the future to only one of them, and no
/// implementation that touches both compiles. Keep the explicit shared
/// lifetimes (rehearsal finding F2).
pub trait UnionFilesystem: Send + Sync {
    /// Resolve `name` inside directory `node` to its entry.
    ///
    /// `NotFound` for a name the union view does not have; `NotADirectory`
    /// when `node` is not a directory.
    fn lookup<'a>(
        &'a self,
        node: &'a FsNode,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Entry, FsError>> + Send + 'a>>;

    /// The current attributes of `node`.
    fn attrs<'a>(
        &'a self,
        node: &'a FsNode,
    ) -> Pin<Box<dyn Future<Output = Result<FileAttributes, FsError>> + Send + 'a>>;

    /// Read up to `size` bytes at `offset` of `node`.
    ///
    /// `fh` is the handle from [`open`](UnionFilesystem::open). A handle of
    /// `0` means none was pinned — real files and directories, range-served
    /// lit textures, and virtual textures refused by the pinned-tile budget
    /// all answer reads under handle `0` — and a read that names a handle
    /// this process never issued is still served (see the fh=0 contract
    /// cases in the conformance suite).
    fn read<'a>(
        &'a self,
        node: &'a FsNode,
        fh: u64,
        offset: u64,
        size: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Bytes, FsError>> + Send + 'a>>;

    /// List the contents of directory `node`.
    ///
    /// `NotADirectory` when `node` is not a directory — a neutral invariant
    /// of the contract, held by direct calls whatever a kernel would route.
    fn list_directory<'a>(
        &'a self,
        node: &'a FsNode,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DirEntry>, FsError>> + Send + 'a>>;

    /// Open `node`, returning the file handle later reads name.
    ///
    /// `0` is a valid answer and means no handle was pinned; an
    /// implementation that pins resources (a virtual DDS tile held against
    /// the pinned budget) returns a nonzero handle and holds the resource
    /// until [`release`](UnionFilesystem::release).
    fn open(&self, node: &FsNode) -> Result<u64, FsError>;

    /// Drop the resources behind `fh`. `release(0)` is a no-op.
    fn release(&self, fh: u64) -> Result<(), FsError>;

    /// Whole-filesystem statistics.
    fn statfs(&self) -> StatFsInfo;
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::SystemTime;

    use super::*;

    /// A filesystem of exactly one directory (the root) holding one real
    /// file, driving the contract's shape without any ortho machinery.
    struct MockUnion {
        content: Bytes,
        releases: AtomicU64,
    }

    impl MockUnion {
        fn new() -> Self {
            MockUnion {
                content: Bytes::from_static(b"0123456789"),
                releases: AtomicU64::new(0),
            }
        }

        fn child_entry() -> Entry {
            Entry {
                node: FsNode::real_file("hello.txt".into()),
                attrs: FileAttributes::virtual_directory(SystemTime::UNIX_EPOCH),
            }
        }
    }

    impl UnionFilesystem for MockUnion {
        fn lookup<'a>(
            &'a self,
            node: &'a FsNode,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Entry, FsError>> + Send + 'a>> {
            Box::pin(async move {
                if !node.is_root() {
                    return Err(FsError::NotADirectory);
                }
                if name == "hello.txt" {
                    Ok(Self::child_entry())
                } else {
                    Err(FsError::NotFound)
                }
            })
        }

        fn attrs<'a>(
            &'a self,
            node: &'a FsNode,
        ) -> Pin<Box<dyn Future<Output = Result<FileAttributes, FsError>> + Send + 'a>> {
            Box::pin(async move {
                let mut attrs = FileAttributes::virtual_directory(SystemTime::UNIX_EPOCH);
                match node {
                    FsNode::Directory(_) => {}
                    FsNode::RealFile(_) => attrs.size = self.content.len() as u64,
                    FsNode::VirtualDds(_) => return Err(FsError::NotFound),
                }
                Ok(attrs)
            })
        }

        fn read<'a>(
            &'a self,
            node: &'a FsNode,
            _fh: u64,
            offset: u64,
            size: usize,
        ) -> Pin<Box<dyn Future<Output = Result<Bytes, FsError>> + Send + 'a>> {
            Box::pin(async move {
                match node {
                    FsNode::RealFile(_) => {
                        let start = (offset as usize).min(self.content.len());
                        let end = start.saturating_add(size).min(self.content.len());
                        Ok(self.content.slice(start..end))
                    }
                    _ => Err(FsError::NotFound),
                }
            })
        }

        fn list_directory<'a>(
            &'a self,
            node: &'a FsNode,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<DirEntry>, FsError>> + Send + 'a>> {
            Box::pin(async move {
                if !node.is_root() {
                    return Err(FsError::NotADirectory);
                }
                Ok(vec![DirEntry {
                    name: OsString::from("hello.txt"),
                    entry: Self::child_entry(),
                }])
            })
        }

        fn open(&self, node: &FsNode) -> Result<u64, FsError> {
            // The mock pins nothing: every open answers the no-handle fh.
            match node {
                FsNode::RealFile(_) => Ok(0),
                _ => Err(FsError::NotFound),
            }
        }

        fn release(&self, fh: u64) -> Result<(), FsError> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let _ = fh;
            Ok(())
        }

        fn statfs(&self) -> StatFsInfo {
            StatFsInfo {
                blocks: 1,
                bfree: 1,
                bavail: 1,
                files: 2,
                ffree: 1,
                bsize: 4096,
                namelen: 255,
                frsize: 4096,
            }
        }
    }

    /// The trait must stay usable behind `Arc<dyn …>`: a mount holds the
    /// filesystem exactly this way. If any signature stops being
    /// object-safe, this line stops compiling.
    #[test]
    fn trait_is_object_safe() {
        let unmounted: Option<Arc<dyn UnionFilesystem>> = None;
        assert!(unmounted.is_none());
    }

    #[tokio::test]
    async fn contract_operations_run_through_a_dyn_pointer() {
        let fs: Arc<dyn UnionFilesystem> = Arc::new(MockUnion::new());

        let root = FsNode::root();
        let entry = fs.lookup(&root, "hello.txt").await.unwrap();
        assert_eq!(entry.node, FsNode::real_file("hello.txt".into()));

        assert!(matches!(
            fs.lookup(&root, "nope.txt").await,
            Err(FsError::NotFound)
        ));

        let attrs = fs.attrs(&entry.node).await.unwrap();
        assert_eq!(attrs.size, 10);

        // fh=0: the mock pins nothing and still serves the read.
        let fh = fs.open(&entry.node).unwrap();
        assert_eq!(fh, 0);
        let bytes = fs.read(&entry.node, fh, 4, 3).await.unwrap();
        assert_eq!(&bytes[..], b"456");
        fs.release(fh).unwrap();

        let listing = fs.list_directory(&root).await.unwrap();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].name, OsString::from("hello.txt"));

        // Listing a file is the neutral NotADirectory, whatever a kernel maps.
        assert!(matches!(
            fs.list_directory(&entry.node).await,
            Err(FsError::NotADirectory)
        ));

        assert_eq!(fs.statfs().bsize, 4096);
    }

    #[test]
    fn a_future_outlives_the_borrowed_node_only_within_the_call() {
        // The shared 'a lets a caller build the future and await it while
        // node and name are alive together; this is the shape every backend
        // call site has.
        let fs = MockUnion::new();
        let name = String::from("hello.txt");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let entry = rt.block_on(async {
            let node = FsNode::root();
            fs.lookup(&node, &name).await.unwrap()
        });
        assert_eq!(entry.node, FsNode::real_file("hello.txt".into()));
    }
}
