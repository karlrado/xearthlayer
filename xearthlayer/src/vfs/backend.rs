//! The mount seam: the backend-neutral mount API.
//!
//! Everything that mounts — today the mount manager, later WinFSP — speaks
//! [`MountBackend`] and [`MountSession`] and never names a filesystem
//! client or an OS. The split design (docs/dev/filesystem-backend-split.md,
//! "MountBackend") puts the one OS decision (`select_backend`, added with
//! the fuse3 backends) and all mount-table code behind this seam. Nothing
//! outside `vfs/` reaches backend code except through what this module
//! re-exports: the seam types, and the mount-table and macFUSE readout that
//! `xearthlayer diagnostics`, the mount log and the ownership preflight
//! read, so those answer host questions without ever naming a backend.

use crate::vfs::common::UnionFilesystem;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

/// The door the rest of the process reads mount facts through: the mount
/// table and macFUSE readout, and the mount-folder helpers the
/// `mount-volume-ownership` preflight needs (#369). A consumer that needs
/// something not listed here wants the seam, not a wider door.
pub use crate::vfs::fuse3::{
    external_volume_root,
    // Read from the OS mount table and the installed bundle, never asked of
    // the mount API, so every process gets the same answer (#362).
    installed_macfuse_version,
    // Transitional: the mount manager still calls these directly until M7
    // converts it to [`MountBackend::prepare_mountpoint`] and
    // [`MountBackend::recover_stale`]. `is_path_mounted` stays: it is a
    // readout, and the macFUSE smoke tests probe the mount table with it.
    is_path_mounted,
    macfuse_mount_in,
    macfuse_mounts_in,
    macos_mount_table,
    prepare_mount_folder,
    recover_stale_fuse_mount,
    volume_ignores_ownership,
    wait_for_macfuse_mount,
    MacfuseMount,
    MountFolder,
    MACFUSE_BUNDLE,
    MACFUSE_MFMOUNT,
};

/// A live mount of the union filesystem.
///
/// Callers do not need to know which backend produced the session; they only
/// need the mount point, an unmount operation, and a liveness check.
/// When a `MountSession` is dropped, the backend attempts the unmount
/// best-effort; Drop cannot report, so the outcome goes to the logs.
/// A successful unmount guarantees the mount is gone from the mount table.
/// A backend whose mount API detaches asynchronously owns the confirmation
/// and escalation — it may not report success when the kernel may still hold
/// the mount. If the escalation fails, [`MountSession::unmount`] returns
/// [`MountError::Unmount`] and the mount may remain; callers log that and do
/// not retry.
pub trait MountSession: Send {
    /// The directory the filesystem is mounted at.
    fn mountpoint(&self) -> &Path;

    /// Unmount the filesystem, consuming the session. Resolves only once the
    /// mount table is clean or the forced attempt failed.
    fn unmount(self: Box<Self>) -> Pin<Box<dyn Future<Output = Result<(), MountError>> + Send>>;

    /// Whether the mount point currently reports a live mount.
    fn is_mounted(&self) -> bool;
}

/// The future returned by [`MountBackend::mount`]: resolves to a live mount
/// session or a [`MountError`].
pub type MountFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn MountSession>, MountError>> + Send + 'a>>;

/// Failure to establish or tear down a live mount.
///
/// Both arms carry the backend's own `io::Error` and display as exactly its
/// message: callers own the sentence ("Failed to mount: …", "Failed to
/// create mountpoint directory: …"), and the payload never repeats it.
#[derive(Debug, thiserror::Error)]
pub enum MountError {
    /// The backend could not mount (e.g. `mount_with_unprivileged` failed).
    #[error(transparent)]
    Mount(#[from] io::Error),
    /// The backend could not unmount.
    #[error(transparent)]
    Unmount(io::Error),
}

/// A platform backend that can mount the union filesystem.
///
/// A panic hook never unmounts since it cannot know if the panic is caught
/// and recovered from gracefully, which would allow the mount to remain
/// (#418). When a panic unwinds, `MountSession` `Drop` handles the unmounting
/// and must not panic.
pub trait MountBackend: Send + Sync {
    /// Ensure that a folder exists, creating it as necessary.
    fn prepare_mountpoint(&self, mountpoint: &Path) -> Result<(), MountError>;

    /// Mount `fs` according to `req`, returning a handle to the live mount.
    /// `fs` must arrive fully wired: past `Arc<dyn UnionFilesystem>` nothing
    /// can add to it — the builders consume and rebuild a concrete type the
    /// backend cannot name — so there is no post-wrap configuration path,
    /// by design.
    fn mount(&self, fs: Arc<dyn UnionFilesystem>, req: MountRequest) -> MountFuture<'_>;

    /// Whether a stale mount at `mountpoint` was recovered. Synchronous,
    /// needs no runtime, and must not panic.
    fn recover_stale(&self, mountpoint: &Path) -> bool;

    /// Backend-specific information about the mount at `mountpoint`, as
    /// human-readable lines for the mount log. The facts are read from the
    /// OS mount table, never asked of the mount API, so any process gets the
    /// same answer (#362); the macOS backend reports the macFUSE version and
    /// how the volume is served (the `fskit` flag). Where the mount API can
    /// return before the volume reaches the table (fskitd), the backend
    /// waits for it inside this call — an empty answer therefore means "not
    /// visible by the backend's deadline", which a caller that has just
    /// mounted warns on. A backend with nothing to report returns empty.
    fn describe(&self, mountpoint: &Path) -> Vec<String>;
}

/// What a backend is asked to mount, and where.
#[derive(Debug, Clone)]
pub struct MountRequest {
    /// The directory the union filesystem is mounted at.
    pub mountpoint: PathBuf,
    /// Kernel background-request limits (fuse3 `max_background` /
    /// `congestion_threshold`); backends that have no equivalent ignore them.
    pub fuse_limits: FuseLimits,
}

/// FUSE kernel limits, from the `[fuse]` config section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuseLimits {
    pub max_background: u16,
    pub congestion_threshold: u16,
}

/// The one OS decision at the seam: which backend mounts here.
///
/// A single `cfg!` on the target OS, never a `#[cfg]`, so every backend is
/// compiled and tested on every host and the choice is one glanceable line
/// (F13). Callers hold a [`Box<dyn MountBackend>`] and never name a backend
/// or an OS themselves.
pub fn select_backend() -> Box<dyn MountBackend> {
    if cfg!(target_os = "macos") {
        Box::new(crate::vfs::fuse3::MacFuse)
    } else {
        Box::new(crate::vfs::fuse3::LinuxFuse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::common::{DirEntry, FsError, FsNode, StatFsInfo};
    use bytes::Bytes;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn assert_object_safe<T: ?Sized>() {}

    /// The manager holds the live mount as `Box<dyn MountSession>` and
    /// selects a `Box<dyn MountBackend>`; `select_backend` returns the
    /// latter. A signature that breaks object safety fails there, and fails
    /// here first.
    #[test]
    fn the_seam_traits_are_object_safe() {
        assert_object_safe::<dyn MountBackend>();
        assert_object_safe::<dyn MountSession>();
    }

    /// A filesystem that answers nothing: the seam tests never read through
    /// it, they only carry it across `mount` as the backend would.
    struct EmptyFs;

    impl UnionFilesystem for EmptyFs {
        fn lookup<'a>(
            &'a self,
            _node: &'a FsNode,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<crate::vfs::common::Entry, FsError>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Err(FsError::NotFound)))
        }

        fn attrs<'a>(
            &'a self,
            _node: &'a FsNode,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<crate::vfs::common::FileAttributes, FsError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Err(FsError::NotFound)))
        }

        fn read<'a>(
            &'a self,
            _node: &'a FsNode,
            _fh: u64,
            _offset: u64,
            _size: usize,
        ) -> Pin<Box<dyn Future<Output = Result<Bytes, FsError>> + Send + 'a>> {
            Box::pin(std::future::ready(Err(FsError::NotFound)))
        }

        fn list_directory<'a>(
            &'a self,
            _node: &'a FsNode,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<DirEntry>, FsError>> + Send + 'a>> {
            Box::pin(std::future::ready(Err(FsError::NotADirectory)))
        }

        fn open(&self, _node: &FsNode) -> Result<u64, FsError> {
            Ok(0)
        }

        fn release(&self, _fh: u64) -> Result<(), FsError> {
            Ok(())
        }

        fn statfs(&self) -> StatFsInfo {
            StatFsInfo {
                blocks: 0,
                bfree: 0,
                bavail: 0,
                files: 0,
                ffree: 0,
                bsize: 0,
                namelen: 0,
                frsize: 0,
            }
        }
    }

    /// A mount of a filesystem of flags: `is_mounted` and `unmount` flip the
    /// same one the backend set, so a test can see the session own its liveness.
    struct MockMount {
        mountpoint: PathBuf,
        mounted: Arc<AtomicBool>,
    }

    impl MountSession for MockMount {
        fn mountpoint(&self) -> &Path {
            &self.mountpoint
        }

        fn unmount(
            self: Box<Self>,
        ) -> Pin<Box<dyn Future<Output = Result<(), MountError>> + Send>> {
            let MockMount { mounted, .. } = *self;
            Box::pin(async move {
                mounted.store(false, Ordering::SeqCst);
                Ok(())
            })
        }

        fn is_mounted(&self) -> bool {
            self.mounted.load(Ordering::SeqCst)
        }
    }

    struct MockBackend {
        mounted: Arc<AtomicBool>,
    }

    impl MountBackend for MockBackend {
        fn prepare_mountpoint(&self, _mountpoint: &Path) -> Result<(), MountError> {
            Ok(())
        }

        fn mount(&self, _fs: Arc<dyn UnionFilesystem>, req: MountRequest) -> MountFuture<'_> {
            self.mounted.store(true, Ordering::SeqCst);
            let mounted = Arc::clone(&self.mounted);
            Box::pin(async move {
                let session = MockMount {
                    mountpoint: req.mountpoint,
                    mounted,
                };
                Ok(Box::new(session) as Box<dyn MountSession>)
            })
        }

        fn recover_stale(&self, _mountpoint: &Path) -> bool {
            false
        }

        fn describe(&self, _mountpoint: &Path) -> Vec<String> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn a_mount_answers_a_session_that_reports_its_mountpoint_and_its_liveness() {
        let backend = MockBackend {
            mounted: Arc::new(AtomicBool::new(false)),
        };
        let request = MountRequest {
            mountpoint: PathBuf::from("/custom-scenery/zzXEL_ortho"),
            fuse_limits: FuseLimits {
                max_background: 12,
                congestion_threshold: 9,
            },
        };

        let session: Box<dyn MountSession> =
            backend.mount(Arc::new(EmptyFs), request).await.unwrap();

        assert_eq!(
            session.mountpoint(),
            Path::new("/custom-scenery/zzXEL_ortho")
        );
        assert!(session.is_mounted());
    }

    #[tokio::test]
    async fn unmounting_consumes_the_session_and_ends_the_mount() {
        let backend = MockBackend {
            mounted: Arc::new(AtomicBool::new(false)),
        };
        let mounted = Arc::clone(&backend.mounted);
        let request = MountRequest {
            mountpoint: PathBuf::from("/custom-scenery/zzXEL_ortho"),
            fuse_limits: FuseLimits {
                max_background: 12,
                congestion_threshold: 9,
            },
        };
        let session: Box<dyn MountSession> =
            backend.mount(Arc::new(EmptyFs), request).await.unwrap();

        session.unmount().await.expect("mount table clean");

        assert!(!mounted.load(Ordering::SeqCst));
    }

    /// The one OS decision, exercised on whichever host runs the test:
    /// `select_backend` answers a boxed backend and the backend it names
    /// for this OS prepares a mountpoint — the shape every caller sees,
    /// since none of them may name a backend to check which one it chose.
    #[test]
    fn select_backend_answers_a_backend_that_prepares_a_mountpoint() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mountpoint = dir.path().join("zzXEL_ortho");

        select_backend()
            .prepare_mountpoint(&mountpoint)
            .expect("selected backend prepares the mountpoint");

        assert!(mountpoint.is_dir());
    }
}
