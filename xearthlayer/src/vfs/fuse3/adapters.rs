//! The fuse3 backends at the mount seam.
//!
//! [`LinuxFuse`] and [`MacFuse`] are the first two [`MountBackend`]s
//! (docs/dev/filesystem-backend-split.md, "MountBackend"): unit structs that
//! compile on every host, differing only in mount mechanics — the
//! mount-folder rule, and what `describe` reads out of the OS. The one OS
//! decision is `backend::select_backend`, never a `#[cfg]` here.
//!
//! Both mount the same [`UnionKernelFs`]: the fuse3 `Filesystem` shim over
//! any [`UnionFilesystem`], the same inode-and-errno adapter
//! `Fuse3OrthoUnionFS` carries, so a second core (or a test double) mounts
//! with no new kernel code. Keeping the kernel translation in one shim is
//! the split's rule that backend adapters, not cores, own kernel identity.

use super::fuse_platform::{file_attr, mount_filesystem, VIRTUAL_DDS_OPEN_FLAGS};
use super::inode::InodeManager;
use super::shared::TTL;
use super::types::{errno_from, Fuse3Error};
use crate::vfs::backend::{
    FuseLimits, MountBackend, MountError, MountFuture, MountRequest, MountSession,
};
use crate::vfs::common::{FsNode, UnionFilesystem};
use fuse3::raw::prelude::*;
use fuse3::raw::reply::{
    DirectoryEntry, DirectoryEntryPlus, ReplyAttr, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEntry, ReplyInit, ReplyOpen, ReplyStatFs,
};
use fuse3::raw::Filesystem;
use fuse3::{Errno, Result as Fuse3InternalResult};
use futures::stream::{self, Stream, StreamExt};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

/// How long [`MacFuse::describe`] waits for a just-mounted volume to appear
/// in the mount table. fskitd answers the mount call before the volume is
/// visible there, so the readout waits inside `describe` (#362). A duplicate
/// of the mount manager's private constant of the same value until the
/// manager speaks the seam and its own copy goes away (M7).
const MOUNT_TABLE_DEADLINE: Duration = Duration::from_secs(2);

/// The fuse3 kernel shim over any contract filesystem.
///
/// The mount seam hands a backend an `Arc<dyn UnionFilesystem>`; the kernel
/// speaks [`Filesystem`] over inode numbers. This type is that translation
/// and nothing else: inode identity, `FileAttr` fill, errno mapping, the
/// `.`/`..` and offset bookkeeping of `readdir`. All resolution order and
/// DDS machinery live behind the contract, so both backends mount through
/// this one shim and any backend difference stays in mount mechanics.
struct UnionKernelFs {
    fs: Arc<dyn UnionFilesystem>,
    inodes: InodeManager,
    limits: FuseLimits,
}

impl UnionKernelFs {
    /// Rebuild the neutral node behind a kernel inode.
    ///
    /// `1` is the root; virtual inodes carry their parsed DDS coordinates.
    /// A path inode maps to a `Directory` node unconditionally: kernel
    /// lookup never asks the shim whether the parent is a directory (it
    /// joined onto any registered path and let resolution answer `ENOENT`
    /// for a non-directory), and the contract's path operations are
    /// variant-insensitive — `attrs` and `read` take either variant, and
    /// `list_directory` guards on its own directory set.
    fn node_for_inode(&self, ino: u64) -> Option<FsNode> {
        if ino == 1 {
            return Some(FsNode::root());
        }
        if InodeManager::is_virtual_inode(ino) {
            return self.inodes.get_virtual_dds(ino).map(FsNode::VirtualDds);
        }
        self.inodes.get_path(ino).map(FsNode::Directory)
    }
}

impl Filesystem for UnionKernelFs {
    async fn init(&self, _req: Request) -> Fuse3InternalResult<ReplyInit> {
        // Only the kernel limits: the mounted filesystem's source and file
        // counts are facts about a concrete core this shim cannot name. The
        // wiring site that builds the core logs them beside this line.
        debug!(
            fuse_max_background = self.limits.max_background,
            fuse_congestion_threshold = self.limits.congestion_threshold,
            "fuse3 union mount: init"
        );
        let mut reply = ReplyInit::new(NonZeroU32::new(1024 * 1024).unwrap());
        // The seam's limits are always set, so they are always sent; the
        // retired pre-seam fs held Options that could answer "unset".
        reply.max_background = Some(self.limits.max_background);
        reply.congestion_threshold = Some(self.limits.congestion_threshold);
        Ok(reply)
    }

    async fn destroy(&self, _req: Request) {
        debug!("fuse3 union mount: destroy");
    }

    async fn lookup(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
    ) -> Fuse3InternalResult<ReplyEntry> {
        trace!(parent = parent, name = ?name, "fuse3 union mount: lookup");

        // Rebuild the parent's neutral node from the kernel parentage (see
        // node_for_inode for why a path parent maps to `Directory`).
        let parent_node = if parent == 1 {
            FsNode::root()
        } else {
            let parent_path = self
                .inodes
                .get_path(parent)
                .ok_or(Errno::from(libc::ENOENT))?;
            FsNode::Directory(parent_path)
        };

        // Resolution order lives in the contract and answers child node +
        // attributes in one pass.
        let name_str = name.to_string_lossy();
        let entry = self
            .fs
            .lookup(&parent_node, &name_str)
            .await
            .map_err(errno_from)?;

        // Register the child's kernel identity the way each resolution kind
        // always has: real paths by path, virtual DDS files by coordinates.
        let inode = match entry.node {
            FsNode::VirtualDds(ref coords) => self.inodes.create_virtual_inode(coords.clone()),
            FsNode::Directory(ref path) | FsNode::RealFile(ref path) => {
                self.inodes.get_or_create_inode(path)
            }
        };

        Ok(ReplyEntry {
            ttl: TTL,
            attr: file_attr(&entry.attrs, inode),
            generation: 0,
        })
    }

    async fn getattr(
        &self,
        _req: Request,
        ino: u64,
        _fh: Option<u64>,
        _flags: u32,
    ) -> Fuse3InternalResult<ReplyAttr> {
        trace!(ino = ino, "fuse3 union mount: getattr");

        let node = self.node_for_inode(ino).ok_or(Errno::from(libc::ENOENT))?;
        let attrs = self.fs.attrs(&node).await.map_err(errno_from)?;
        Ok(ReplyAttr {
            ttl: TTL,
            attr: file_attr(&attrs, ino),
        })
    }

    async fn read(
        &self,
        _req: Request,
        ino: u64,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> Fuse3InternalResult<ReplyData> {
        trace!(
            ino = ino,
            offset = offset,
            size = size,
            "fuse3 union mount: read"
        );

        let node = self.node_for_inode(ino).ok_or(Errno::from(libc::ENOENT))?;
        let data = self
            .fs
            .read(&node, fh, offset, size as usize)
            .await
            .map_err(errno_from)?;
        Ok(ReplyData { data })
    }

    async fn readdir(
        &self,
        _req: Request,
        ino: u64,
        _fh: u64,
        offset: i64,
    ) -> Fuse3InternalResult<
        ReplyDirectory<impl Stream<Item = Fuse3InternalResult<DirectoryEntry>> + Send + '_>,
    > {
        debug!(ino = ino, offset = offset, "fuse3 union mount: readdir");

        // Virtual path for this directory; the root is the empty path.
        let virtual_path = if ino == 1 {
            PathBuf::new()
        } else {
            self.inodes.get_path(ino).ok_or(Errno::from(libc::ENOENT))?
        };

        // The contract lists the real children and answers ENOTDIR for a
        // non-directory path.
        let children = self
            .fs
            .list_directory(&FsNode::Directory(virtual_path.clone()))
            .await
            .map_err(errno_from)?;

        let mut entries: Vec<DirectoryEntry> = Vec::new();

        // Add . and ..
        entries.push(DirectoryEntry {
            inode: ino,
            kind: FileType::Directory,
            name: OsString::from("."),
            offset: 1,
        });

        entries.push(DirectoryEntry {
            inode: self.parent_inode(ino, &virtual_path),
            kind: FileType::Directory,
            name: OsString::from(".."),
            offset: 2,
        });

        for (entry_offset, child) in (3i64..).zip(children) {
            let entry_inode = match child.entry.node {
                FsNode::Directory(ref path) | FsNode::RealFile(ref path) => {
                    self.inodes.get_or_create_inode(path)
                }
                // The contract lists only real children; a virtual node here
                // would be a core bug, not kernel input.
                FsNode::VirtualDds(_) => return Err(Errno::from(libc::ENOTDIR)),
            };

            let kind = if child.entry.node.is_directory() {
                FileType::Directory
            } else {
                FileType::RegularFile
            };

            entries.push(DirectoryEntry {
                inode: entry_inode,
                kind,
                name: child.name,
                offset: entry_offset,
            });
        }

        // Skip entries based on offset
        let entries: Vec<_> = entries.into_iter().skip(offset as usize).map(Ok).collect();

        Ok(ReplyDirectory {
            entries: stream::iter(entries).boxed(),
        })
    }

    async fn readdirplus(
        &self,
        _req: Request,
        ino: u64,
        _fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> Fuse3InternalResult<
        ReplyDirectoryPlus<impl Stream<Item = Fuse3InternalResult<DirectoryEntryPlus>> + Send + '_>,
    > {
        debug!(ino = ino, offset = offset, "fuse3 union mount: readdirplus");

        let virtual_path = if ino == 1 {
            PathBuf::new()
        } else {
            self.inodes.get_path(ino).ok_or(Errno::from(libc::ENOENT))?
        };

        let children = self
            .fs
            .list_directory(&FsNode::Directory(virtual_path.clone()))
            .await
            .map_err(errno_from)?;

        let mut entries: Vec<DirectoryEntryPlus> = Vec::new();

        // Add . entry
        let self_attrs = self
            .fs
            .attrs(&FsNode::Directory(virtual_path.clone()))
            .await;
        let self_attr = match self_attrs {
            Ok(attrs) => file_attr(&attrs, ino),
            Err(_) => file_attr(&crate::vfs::common::virtual_dir_attrs(), ino),
        };
        entries.push(DirectoryEntryPlus {
            inode: ino,
            generation: 0,
            kind: FileType::Directory,
            name: OsString::from("."),
            offset: 1,
            attr: self_attr,
            entry_ttl: TTL,
            attr_ttl: TTL,
        });

        entries.push(DirectoryEntryPlus {
            inode: self.parent_inode(ino, &virtual_path),
            generation: 0,
            kind: FileType::Directory,
            name: OsString::from(".."),
            offset: 2,
            attr: file_attr(
                &crate::vfs::common::virtual_dir_attrs(),
                self.parent_inode(ino, &virtual_path),
            ),
            entry_ttl: TTL,
            attr_ttl: TTL,
        });

        for (entry_offset, child) in (3i64..).zip(children) {
            let entry_inode = match child.entry.node {
                FsNode::Directory(ref path) | FsNode::RealFile(ref path) => {
                    self.inodes.get_or_create_inode(path)
                }
                FsNode::VirtualDds(_) => return Err(Errno::from(libc::ENOTDIR)),
            };

            let is_dir = child.entry.node.is_directory();
            let kind = if is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };

            let attr = if is_dir {
                file_attr(&child.entry.attrs, entry_inode)
            } else {
                // For real files the listing's attributes are a guess; ask
                // the contract, which reports the true size a DSF or other
                // passthrough file needs shown to X-Plane. A contract that
                // cannot answer keeps the listing's attributes.
                match self.fs.attrs(&child.entry.node).await {
                    Ok(attrs) => file_attr(&attrs, entry_inode),
                    Err(_) => file_attr(&child.entry.attrs, entry_inode),
                }
            };

            entries.push(DirectoryEntryPlus {
                inode: entry_inode,
                generation: 0,
                kind,
                name: child.name,
                offset: entry_offset,
                attr,
                entry_ttl: TTL,
                attr_ttl: TTL,
            });
        }

        // Skip entries based on offset
        let entries: Vec<_> = entries.into_iter().skip(offset as usize).map(Ok).collect();

        Ok(ReplyDirectoryPlus {
            entries: stream::iter(entries).boxed(),
        })
    }

    async fn open(&self, _req: Request, inode: u64, _flags: u32) -> Fuse3InternalResult<ReplyOpen> {
        if !InodeManager::is_virtual_inode(inode) {
            // Real passthrough files: default kernel caching, no handle
            // state. The path travels to the contract as a node and the
            // road-light hint's path→tile rule lives in the contract's open,
            // which decides whether the hint is wanted at all (the cost is
            // one path clone per real open even when nothing listens).
            // The kernel may open a DSF it cached the entry of without a
            // lookup, so reporting it is part of the open contract.
            let node = self
                .inodes
                .with_path(inode, |p| FsNode::real_file(p.to_path_buf()));
            if let Some(node) = node {
                // Real files answer handle 0; the reply below is fixed.
                let _ = self.fs.open(&node);
            }
            return Ok(ReplyOpen { fh: 0, flags: 0 });
        }

        // Virtual DDS files: bypass the kernel page cache on Linux so every
        // read() reaches the handler (see VIRTUAL_DDS_OPEN_FLAGS).
        //
        // Allocate a handle so the tile is produced once and every later
        // read slices it; whether a handle is worth it (lit passthrough,
        // the pinned-bytes budget, memoisation) is the contract's decision,
        // and every no-handle case answers fh 0.
        // An inode we cannot map to a tile gets no handle rather than an
        // error: open() has always succeeded for any virtual inode, and
        // read() is where a genuinely unknown one becomes ENOENT.
        let Some(coords) = self.inodes.get_virtual_dds(inode) else {
            return Ok(ReplyOpen {
                fh: 0,
                flags: VIRTUAL_DDS_OPEN_FLAGS,
            });
        };

        let fh = self
            .fs
            .open(&FsNode::VirtualDds(coords))
            .map_err(errno_from)?;

        Ok(ReplyOpen {
            fh,
            flags: VIRTUAL_DDS_OPEN_FLAGS,
        })
    }

    async fn release(
        &self,
        _req: Request,
        _inode: u64,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> Fuse3InternalResult<()> {
        // Drop the memoised tile. Without this every open file would pin
        // 11.17 MB for the life of the mount.
        self.fs.release(fh).map_err(errno_from)?;
        Ok(())
    }

    async fn opendir(
        &self,
        _req: Request,
        ino: u64,
        _flags: u32,
    ) -> Fuse3InternalResult<ReplyOpen> {
        debug!(ino = ino, "fuse3 union mount: opendir");
        // Success with fh=0 for stateless directory I/O.
        Ok(ReplyOpen { fh: 0, flags: 0 })
    }

    async fn access(&self, _req: Request, _ino: u64, _mask: u32) -> Fuse3InternalResult<()> {
        Ok(())
    }

    async fn flush(
        &self,
        _req: Request,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
    ) -> Fuse3InternalResult<()> {
        Ok(())
    }

    async fn fsync(
        &self,
        _req: Request,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
    ) -> Fuse3InternalResult<()> {
        Ok(())
    }

    async fn statfs(&self, _req: Request, _ino: u64) -> Fuse3InternalResult<ReplyStatFs> {
        let stat = self.fs.statfs();
        Ok(ReplyStatFs {
            blocks: stat.blocks,
            bfree: stat.bfree,
            bavail: stat.bavail,
            files: stat.files,
            ffree: stat.ffree,
            bsize: stat.bsize,
            namelen: stat.namelen,
            frsize: stat.frsize,
        })
    }
}

impl UnionKernelFs {
    /// The inode `..` names from `virtual_path` inside the mount: the root
    /// for the root and for a top-level directory (whose parent is the
    /// unregistered empty path), else the registered ancestor, falling back
    /// to the root when it was never looked up.
    fn parent_inode(&self, ino: u64, virtual_path: &Path) -> u64 {
        if ino == 1 {
            return 1; // Root's parent is itself
        }
        match virtual_path.parent() {
            None => 1,
            Some(parent) if parent.as_os_str().is_empty() => 1,
            Some(parent) => self.inodes.get_inode(parent).unwrap_or(1),
        }
    }
}

/// Mount `fs` at the request's mount point through the shared fuse3 path,
/// both backends' whole mount: the kernel shim, [`mount_filesystem`]'s
/// platform call, and the spawned session around the raw handle.
async fn mount_fuse3(
    fs: Arc<dyn UnionFilesystem>,
    req: &MountRequest,
) -> Result<Box<dyn MountSession>, MountError> {
    let kernel = UnionKernelFs {
        fs,
        inodes: InodeManager::new(PathBuf::from("/")),
        limits: req.fuse_limits,
    };
    let handle = mount_filesystem(kernel, &req.mountpoint)
        .await
        .map_err(|e| MountError::Mount(mount_io_error(e)))?;
    Ok(Box::new(FuseMountSession::spawn(
        handle,
        req.mountpoint.clone(),
    )))
}

/// `Fuse3Error` → the seam's [`MountError::Mount`] payload.
///
/// The mount call's own OS failure carries an `io::Error` already; the
/// wrapper's string arms become their message, so the manager's mount
/// failure text does not regress at the seam.
fn mount_io_error(err: Fuse3Error) -> io::Error {
    match err {
        Fuse3Error::Io(e) => e,
        Fuse3Error::MountFailed(msg) | Fuse3Error::InvalidPath(msg) => io::Error::other(msg),
    }
}

/// The mount-folder rule at the seam: create the folder when missing, and
/// where `recreate_empty`, recreate an empty one, because fskitd refuses a
/// folder a dead mount left owned by uid 99 (#369). The helper itself still
/// lives in `crate::system` until the backend move routes it here.
fn prepare_mountpoint(mountpoint: &Path, recreate_empty: bool) -> Result<(), MountError> {
    match super::prepare_mount_folder(mountpoint, recreate_empty) {
        Ok(super::MountFolder::Recreated) => {
            info!(mountpoint = %mountpoint.display(), "Recreated the empty mount folder");
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(MountError::Mount(e)),
    }
}

/// The mount table's own line for `mountpoint` (`/proc/mounts`), or nothing.
///
/// Linux has no extra readout to preserve — the table line is the whole
/// report — and "not mounted" is nothing to say. Off Linux there is no
/// `/proc/mounts` to read; this answers empty, and LinuxFuse is never
/// selected there anyway.
fn linux_mount_line(mountpoint: &Path) -> Vec<String> {
    let path = mountpoint.to_string_lossy();
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    mounts
        .lines()
        .find(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|field| field == path)
        })
        .map(|line| format!("mounted: {line}"))
        .into_iter()
        .collect()
}

/// The live fuse3 mount behind the seam — the mount's only owner.
///
/// The session owns the mount task and its unmount signal, the mechanism
/// the retired `SpawnedMountHandle` carried. `unmount` takes both out and
/// reports `Ok` only once the mount table is clean; the `Drop` below then
/// finds them gone and acts on nothing — the take-then-inert invariant,
/// now held by one type instead of a wrapper over another. A session
/// dropped *without* unmounting unmounts best-effort through that `Drop`,
/// whose outcome goes to the logs, as the trait promises.
struct FuseMountSession {
    mountpoint: PathBuf,
    /// The task running the FUSE event loop; `None` once a teardown took it.
    task: Option<JoinHandle<io::Result<()>>>,
    /// Signal to that task to end the loop; `None` once taken.
    unmount_tx: Option<oneshot::Sender<()>>,
}

impl FuseMountSession {
    /// Run `handle`'s FUSE event loop on a task and wrap it in a session.
    ///
    /// Generic over the loop future so the tests below drive the real
    /// teardown mechanism (signal, await, escalation) with a mock handle
    /// instead of a kernel.
    fn spawn<F>(handle: F, mountpoint: PathBuf) -> Self
    where
        F: Future<Output = io::Result<()>> + Send + Unpin + 'static,
    {
        let (unmount_tx, unmount_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(Self::mount_task(handle, unmount_rx));
        Self {
            mountpoint,
            task: Some(task),
            unmount_tx: Some(unmount_tx),
        }
    }

    /// The task that runs the FUSE event loop until unmount is signaled.
    ///
    /// `poll_fn` polls the handle without taking ownership, so the unmount
    /// signal arm drops it deliberately: fuse3's `MountHandle::drop` starts
    /// its clean internal unmount, draining pending kernel operations
    /// (including `release()` calls for open file handles).
    async fn mount_task<F>(handle: F, unmount_rx: oneshot::Receiver<()>) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>> + Unpin,
    {
        let mut handle = handle;
        tokio::select! {
            result = std::future::poll_fn(|cx| Pin::new(&mut handle).poll(cx)) => result,
            _ = unmount_rx => {
                drop(handle);
                Ok(())
            },
        }
    }

    /// Confirm the mount table clean, escalating through the platform's
    /// forceful unmounts if it is not. Returns whether it ended clean.
    ///
    /// The fuse3 task completing does NOT prove the kernel released the
    /// mount — on macFUSE it routinely leaves the mount wedged — so both
    /// teardown paths (`unmount` and `unmount_sync`) check and force-unmount
    /// rather than trust task completion (F19). `super::unmount::is_path_mounted`
    /// is platform-correct, so a false here genuinely means unmounted.
    ///
    /// Synchronous, and the escalation path sleeps: callers run it at
    /// shutdown, where that rare sleep is the point.
    fn escalate_until_clean(&self) -> bool {
        let mountpoint = self.mountpoint.as_path();
        let mountpoint_str = mountpoint.to_string_lossy();

        if !super::unmount::is_path_mounted(mountpoint) {
            debug!(mountpoint = %mountpoint_str, "Unmounted cleanly");
            return true;
        }

        debug!(mountpoint = %mountpoint_str, "Still mounted, forcing unmount");

        if super::unmount::unmount_fuse(mountpoint, false) {
            debug!(mountpoint = %mountpoint_str, "Graceful unmount succeeded");
        } else {
            std::thread::sleep(Duration::from_millis(500));

            if super::unmount::is_path_mounted(mountpoint) {
                warn!(
                    mountpoint = %mountpoint_str,
                    "Graceful unmount failed (likely busy), escalating to lazy unmount"
                );

                if super::unmount::unmount_fuse(mountpoint, true) {
                    debug!(mountpoint = %mountpoint_str, "Lazy unmount succeeded");
                } else {
                    warn!(
                        mountpoint = %mountpoint_str,
                        "Lazy unmount also failed - mount may require manual cleanup"
                    );
                }
            }
        }

        !super::unmount::is_path_mounted(mountpoint)
    }

    /// Signal the task and wait for it without an async context: poll to a
    /// 5 s deadline, abort past it, then run the ladder regardless. The
    /// wait exists to let fuse3's drop-spawned unmount finish before the
    /// ladder reads the table again.
    fn unmount_sync(&mut self) {
        let mountpoint_str = self.mountpoint.to_string_lossy();

        if let Some(tx) = self.unmount_tx.take() {
            debug!(mountpoint = %mountpoint_str, "Sending unmount signal");
            let _ = tx.send(());
        }

        if let Some(task) = self.task.take() {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);

            let mut finished = false;
            while std::time::Instant::now() < deadline {
                if task.is_finished() {
                    debug!(mountpoint = %mountpoint_str, "Mount task completed");
                    finished = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            if !finished {
                warn!(
                    mountpoint = %mountpoint_str,
                    "Mount task did not complete within 5s, aborting"
                );
                task.abort();
            }
        }

        self.escalate_until_clean();
    }
}

impl MountSession for FuseMountSession {
    fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    fn unmount(
        mut self: Box<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), MountError>> + Send>> {
        Box::pin(async move {
            // The seam's confirmation contract: signal the task, let a task
            // that reports an error or a panic go to the logs rather than
            // fail the teardown on its word alone, then run the same ladder
            // the Drop fallback runs. A mount that survives the ladder
            // reports Err naming the mountpoint — never a silent success the
            // kernel may contradict.
            if let Some(tx) = self.unmount_tx.take() {
                let _ = tx.send(());
            }

            if let Some(task) = self.task.take() {
                match task.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warn!(
                        mountpoint = %self.mountpoint.display(),
                        "Mount task reported an error during unmount: {e}"
                    ),
                    Err(e) => warn!(
                        mountpoint = %self.mountpoint.display(),
                        "Mount task panicked during unmount: {e}"
                    ),
                }
            }

            if self.escalate_until_clean() {
                Ok(())
            } else {
                Err(MountError::Unmount(io::Error::other(format!(
                    "mount at {} survived unmount; may require manual cleanup",
                    self.mountpoint.display()
                ))))
            }
        })
    }

    fn is_mounted(&self) -> bool {
        super::is_path_mounted(&self.mountpoint)
    }
}

impl Drop for FuseMountSession {
    fn drop(&mut self) {
        // Dropped without `unmount`: best-effort synchronous teardown, whose
        // outcome can only go to the logs. `unmount` takes both fields, so a
        // session that was unmounted tears down nothing here.
        if self.task.is_some() {
            self.unmount_sync();
        }
    }
}

/// The Linux backend: fuse3's unprivileged libfuse3 mount.
///
/// A unit struct that compiles on every host (F13: the platform decision is
/// `select_backend`'s single `cfg!`, not a `#[cfg]`); only its selection
/// differs at run time.
pub struct LinuxFuse;

/// The macOS backend: macFUSE through fuse3's MFMount/FSKit transport,
/// chosen once in `fuse_platform::mount_options` where it belongs.
pub struct MacFuse;

impl MountBackend for LinuxFuse {
    fn prepare_mountpoint(&self, mountpoint: &Path) -> Result<(), MountError> {
        // libfuse3 mounts an existing empty folder as-is; no uid rule.
        prepare_mountpoint(mountpoint, false)
    }

    fn mount(&self, fs: Arc<dyn UnionFilesystem>, req: MountRequest) -> MountFuture<'_> {
        Box::pin(async move { mount_fuse3(fs, &req).await })
    }

    fn recover_stale(&self, mountpoint: &Path) -> bool {
        super::recover_stale_fuse_mount(mountpoint)
    }

    fn describe(&self, mountpoint: &Path) -> Vec<String> {
        linux_mount_line(mountpoint)
    }
}

impl MountBackend for MacFuse {
    fn prepare_mountpoint(&self, mountpoint: &Path) -> Result<(), MountError> {
        // fskitd only mounts on a folder the user owns, and one made while
        // ownership was off keeps uid 99 on disk after it is turned on —
        // recreate an empty folder before every mount (#369).
        prepare_mountpoint(mountpoint, true)
    }

    fn mount(&self, fs: Arc<dyn UnionFilesystem>, req: MountRequest) -> MountFuture<'_> {
        Box::pin(async move { mount_fuse3(fs, &req).await })
    }

    fn recover_stale(&self, mountpoint: &Path) -> bool {
        super::recover_stale_fuse_mount(mountpoint)
    }

    fn describe(&self, mountpoint: &Path) -> Vec<String> {
        // The readout #362 built in the mount manager: the volume from the
        // mount table (never asked of fuse3), the installed macFUSE version,
        // and whether FSKit serves it.
        let version = super::installed_macfuse_version();
        let version = version.as_deref().unwrap_or("unknown");
        match super::wait_for_macfuse_mount(mountpoint, MOUNT_TABLE_DEADLINE) {
            Some(mount) if mount.fskit => vec![format!(
                "macFUSE FSKit volume mounted at {} (macFUSE {version})",
                mount.path
            )],
            Some(mount) => vec![format!(
                "macFUSE volume mounted at {}, but not served by FSKit: \
                 no fskit flag in the mount table (macFUSE {version})",
                mount.path
            )],
            // "not visible by the deadline": the caller that just mounted
            // warns, per the trait's rule that an empty answer means that.
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::inode::VIRTUAL_INODE_BASE;
    use super::*;
    use crate::vfs::backend::select_backend;
    use crate::vfs::common::{
        virtual_dir_attrs, BoxFuture, DirEntry, Entry, FileAttributes, FsError, NodeKind,
        StatFsInfo,
    };
    use crate::vfs::{DdsFilename, TextureKind};
    use bytes::Bytes;
    use std::sync::Mutex;

    /// A contract filesystem that records every call and answers from a
    /// small fixed script: `.dds` names resolve to one virtual file, `.dsf`
    /// names to real files, other names to directories; the listings of
    /// `has-dds` and `noattr` exist to drive the two error and fallback
    /// paths; nodes whose path says `noattr` refuse `attrs`, and `release`
    /// refuses handle 999.
    struct StubFs {
        calls: Mutex<Vec<String>>,
    }

    impl StubFs {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }

        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    fn calls(stub: &Arc<StubFs>) -> Vec<String> {
        stub.calls.lock().unwrap().clone()
    }

    fn describe(node: &FsNode) -> String {
        match node {
            FsNode::Directory(p) => format!("dir:{}", p.display()),
            FsNode::RealFile(p) => format!("file:{}", p.display()),
            FsNode::VirtualDds(c) => format!("dds:{c}"),
        }
    }

    fn dds_coords() -> DdsFilename {
        DdsFilename {
            row: 1582,
            col: 658,
            zoom: 12,
            map_type: "ZL".to_string(),
            kind: TextureKind::Ortho,
        }
    }

    fn file_attrs(size: u64) -> FileAttributes {
        let mut attrs = virtual_dir_attrs();
        attrs.kind = NodeKind::RegularFile;
        attrs.size = size;
        attrs
    }

    fn child(name: &str, node: FsNode, attrs: FileAttributes) -> DirEntry {
        DirEntry {
            name: OsString::from(name),
            entry: Entry { node, attrs },
        }
    }

    impl UnionFilesystem for StubFs {
        fn lookup<'a>(
            &'a self,
            node: &'a FsNode,
            name: &'a str,
        ) -> BoxFuture<'a, Result<Entry, FsError>> {
            Box::pin(async move {
                self.record(format!("lookup {} {}", describe(node), name));
                if name == "gone" {
                    return Err(FsError::NotFound);
                }
                let FsNode::Directory(parent) = node else {
                    return Err(FsError::NotADirectory);
                };
                if name.ends_with(".dds") {
                    return Ok(Entry {
                        node: FsNode::VirtualDds(dds_coords()),
                        attrs: file_attrs(777),
                    });
                }
                if name.ends_with(".dsf") {
                    return Ok(Entry {
                        node: FsNode::real_file(parent.join(name)),
                        attrs: file_attrs(1),
                    });
                }
                Ok(Entry {
                    node: FsNode::Directory(parent.join(name)),
                    attrs: virtual_dir_attrs(),
                })
            })
        }

        fn attrs<'a>(&'a self, node: &'a FsNode) -> BoxFuture<'a, Result<FileAttributes, FsError>> {
            Box::pin(async move {
                self.record(format!("attrs {}", describe(node)));
                match node {
                    FsNode::VirtualDds(_) => Ok(file_attrs(777)),
                    FsNode::RealFile(p) => {
                        if p.to_string_lossy().contains("noattr") {
                            Err(FsError::Io(io::Error::other("stub refuses")))
                        } else {
                            Ok(file_attrs(777))
                        }
                    }
                    FsNode::Directory(_) => Ok(virtual_dir_attrs()),
                }
            })
        }

        fn read<'a>(
            &'a self,
            node: &'a FsNode,
            fh: u64,
            offset: u64,
            size: usize,
        ) -> BoxFuture<'a, Result<Bytes, FsError>> {
            Box::pin(async move {
                self.record(format!(
                    "read {} fh={fh} off={offset} size={size}",
                    describe(node)
                ));
                const SAMPLE: &[u8] = b"DDSDECODED";
                Ok(Bytes::from_static(SAMPLE).slice(..size.min(SAMPLE.len())))
            })
        }

        fn list_directory<'a>(
            &'a self,
            node: &'a FsNode,
        ) -> BoxFuture<'a, Result<Vec<DirEntry>, FsError>> {
            Box::pin(async move {
                self.record(format!("list {}", describe(node)));
                let FsNode::Directory(path) = node else {
                    return Err(FsError::NotADirectory);
                };
                match path.to_string_lossy().as_ref() {
                    "" => Ok(vec![
                        child(
                            "sub",
                            FsNode::Directory(PathBuf::from("sub")),
                            virtual_dir_attrs(),
                        ),
                        child(
                            "a.dsf",
                            FsNode::real_file(PathBuf::from("a.dsf")),
                            file_attrs(1),
                        ),
                    ]),
                    "has-dds" => Ok(vec![child(
                        "1582_658_ZL12.dds",
                        FsNode::VirtualDds(dds_coords()),
                        file_attrs(777),
                    )]),
                    "noattr" => Ok(vec![child(
                        "noattr.dsf",
                        FsNode::real_file(PathBuf::from("noattr/noattr.dsf")),
                        file_attrs(1),
                    )]),
                    _ => Ok(Vec::new()),
                }
            })
        }

        fn open(&self, node: &FsNode) -> Result<u64, FsError> {
            self.record(format!("open {}", describe(node)));
            match node {
                FsNode::RealFile(p) if p.to_string_lossy().ends_with("fail.dsf") => {
                    Err(FsError::Io(io::Error::other("stub refuses")))
                }
                FsNode::VirtualDds(_) => Ok(42),
                _ => Ok(0),
            }
        }

        fn release(&self, fh: u64) -> Result<(), FsError> {
            self.record(format!("release {fh}"));
            if fh == 999 {
                return Err(FsError::Io(io::Error::other("stub refuses")));
            }
            Ok(())
        }

        fn statfs(&self) -> StatFsInfo {
            StatFsInfo {
                blocks: 1000,
                bfree: 900,
                bavail: 800,
                files: 700,
                ffree: 600,
                bsize: 4096,
                namelen: 255,
                frsize: 4096,
            }
        }
    }

    fn fixture() -> (UnionKernelFs, Arc<StubFs>) {
        let stub = StubFs::new();
        let kernel = UnionKernelFs {
            fs: Arc::clone(&stub) as Arc<dyn UnionFilesystem>,
            inodes: InodeManager::new(PathBuf::from("/")),
            limits: FuseLimits {
                max_background: 48,
                congestion_threshold: 32,
            },
        };
        (kernel, stub)
    }

    fn request() -> fuse3::raw::Request {
        fuse3::raw::Request {
            unique: 1,
            uid: 1000,
            gid: 1000,
            pid: 1000,
        }
    }

    fn dds_name() -> &'static OsStr {
        OsStr::new("1582_658_ZL12.dds")
    }

    #[tokio::test]
    async fn init_answers_the_seam_kernel_limits() {
        let (kernel, _stub) = fixture();
        let reply = kernel.init(request()).await.unwrap();
        assert_eq!(reply.max_background, Some(48));
        assert_eq!(reply.congestion_threshold, Some(32));
    }

    #[tokio::test]
    async fn lookup_of_a_virtual_dds_takes_a_virtual_inode_and_the_entry_attrs() {
        let (kernel, stub) = fixture();
        let reply = kernel.lookup(request(), 1, dds_name()).await.unwrap();

        assert!(InodeManager::is_virtual_inode(reply.attr.ino));
        assert_eq!(
            kernel.inodes.get_virtual_dds(reply.attr.ino).unwrap().row,
            1582
        );
        assert_eq!(reply.attr.size, 777);
        assert_eq!(calls(&stub)[0], "lookup dir: 1582_658_ZL12.dds");
    }

    #[tokio::test]
    async fn lookup_of_a_real_child_registers_the_child_path() {
        let (kernel, _stub) = fixture();
        let parent = kernel.inodes.get_or_create_inode(Path::new("textures"));

        let reply = kernel
            .lookup(request(), parent, OsStr::new("tile.dsf"))
            .await
            .unwrap();

        assert!(!InodeManager::is_virtual_inode(reply.attr.ino));
        assert_eq!(
            kernel.inodes.get_path(reply.attr.ino),
            Some(PathBuf::from("textures/tile.dsf"))
        );
    }

    #[tokio::test]
    async fn lookup_under_an_unregistered_parent_is_enoent() {
        let (kernel, _stub) = fixture();
        let err = kernel
            .lookup(request(), 4242, OsStr::new("whatever"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));
    }

    #[tokio::test]
    async fn getattr_of_the_root_reports_the_contract_attributes() {
        let (kernel, _stub) = fixture();
        let reply = kernel.getattr(request(), 1, None, 0).await.unwrap();
        assert_eq!(reply.attr.ino, 1);
        assert_eq!(reply.attr.size, 4096);
    }

    #[tokio::test]
    async fn getattr_of_an_unregistered_inode_is_enoent() {
        let (kernel, _stub) = fixture();
        let err = kernel.getattr(request(), 4242, None, 0).await.unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));
    }

    #[tokio::test]
    async fn getattr_of_a_virtual_inode_reports_the_contracts_size() {
        let (kernel, _stub) = fixture();
        let entry = kernel.lookup(request(), 1, dds_name()).await.unwrap();

        let reply = kernel
            .getattr(request(), entry.attr.ino, None, 0)
            .await
            .unwrap();

        assert_eq!(reply.attr.size, 777);
    }

    #[tokio::test]
    async fn read_carries_the_handle_offset_and_length_to_the_contract() {
        let (kernel, stub) = fixture();
        let reply = kernel.read(request(), 1, 7, 2, 4).await.unwrap();

        assert_eq!(&reply.data[..], b"DDSD");
        let calls = calls(&stub);
        let last = calls.last().unwrap();
        assert!(last.starts_with("read dir: fh=7 off=2 size=4"), "{last}");
    }

    #[tokio::test]
    async fn readdir_lists_the_root_with_the_dot_entries_first() {
        let (kernel, _stub) = fixture();
        let reply = kernel.readdir(request(), 1, 0, 0).await.unwrap();
        let entries: Vec<_> = reply
            .entries
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|e| e.unwrap())
            .collect();

        let names: Vec<_> = entries
            .iter()
            .map(|e| e.name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![".", "..", "sub", "a.dsf"]);
        assert_eq!(entries[0].inode, 1);
        assert_eq!(entries[1].inode, 1); // root's parent is the root
        assert_eq!(
            entries[2].inode,
            kernel.inodes.get_inode(Path::new("sub")).unwrap()
        );
        assert_eq!(entries[3].kind, FileType::RegularFile);
        let offsets: Vec<_> = entries.iter().map(|e| e.offset).collect();
        assert_eq!(offsets, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn readdir_skips_to_the_requested_offset() {
        let (kernel, _stub) = fixture();
        let reply = kernel.readdir(request(), 1, 0, 2).await.unwrap();
        let entries: Vec<_> = reply.entries.collect().await;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].as_ref().unwrap().name, OsString::from("sub"));
    }

    #[tokio::test]
    async fn readdir_of_an_unregistered_inode_is_enoent() {
        let (kernel, _stub) = fixture();
        // ReplyDirectory carries an opaque stream, so the error is read
        // through Option rather than unwrap_err (which demands a Debug Ok arm).
        let err = kernel.readdir(request(), 4242, 0, 0).await.err().unwrap();
        assert_eq!(err, Errno::from(libc::ENOENT));
    }

    #[tokio::test]
    async fn readdir_reports_enotdir_on_a_listing_that_holds_a_virtual_child() {
        // A contract listing virtual nodes among real children is a core
        // bug, and the shim says so instead of inventing directory identity.
        let (kernel, _stub) = fixture();
        let ino = kernel.inodes.get_or_create_inode(Path::new("has-dds"));
        let err = kernel.readdir(request(), ino, 0, 0).await.err().unwrap();
        assert_eq!(err, Errno::from(libc::ENOTDIR));
    }

    #[tokio::test]
    async fn readdirplus_upgrades_a_real_files_attributes_over_the_listing_guess() {
        let (kernel, _stub) = fixture();
        let reply = kernel.readdirplus(request(), 1, 0, 0, 0).await.unwrap();
        let entries: Vec<_> = reply
            .entries
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|e| e.unwrap())
            .collect();

        assert_eq!(entries[0].inode, 1); // "."
        assert_eq!(entries[2].attr.size, 4096); // directory: the listing's own attrs
        assert_eq!(entries[3].name, OsString::from("a.dsf"));
        assert_eq!(entries[3].attr.size, 777); // upgraded through the contract, not the guess of 1
    }

    #[tokio::test]
    async fn readdirplus_keeps_the_listing_attributes_when_the_contract_refuses() {
        let (kernel, _stub) = fixture();
        let ino = kernel.inodes.get_or_create_inode(Path::new("noattr"));
        let reply = kernel.readdirplus(request(), ino, 0, 0, 0).await.unwrap();
        let entries: Vec<_> = reply
            .entries
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|e| e.unwrap())
            .collect();

        assert_eq!(entries[2].name, OsString::from("noattr.dsf"));
        assert_eq!(entries[2].attr.size, 1); // the listing's guess, kept
    }

    #[tokio::test]
    async fn opening_a_real_file_reports_the_hint_and_wears_no_handle() {
        let (kernel, stub) = fixture();
        let ino = kernel
            .inodes
            .get_or_create_inode(Path::new("Earth nav data/+40-080/+40-080.dsf"));

        let reply = kernel.open(request(), ino, 0).await.unwrap();

        assert_eq!(reply.fh, 0);
        assert_eq!(reply.flags, 0);
        assert!(
            calls(&stub)
                .iter()
                .any(|c| c.starts_with("open file:Earth nav data/+40-080/+40-080.dsf")),
            "the core's open contract must see every real open"
        );
    }

    #[tokio::test]
    async fn opening_a_virtual_file_hands_over_the_contracts_handle_and_flags() {
        let (kernel, _stub) = fixture();
        let entry = kernel.lookup(request(), 1, dds_name()).await.unwrap();

        let reply = kernel.open(request(), entry.attr.ino, 0).await.unwrap();

        assert_eq!(reply.fh, 42);
        assert_eq!(reply.flags, VIRTUAL_DDS_OPEN_FLAGS);
    }

    #[tokio::test]
    async fn opening_an_unmapped_virtual_inode_still_answers_without_a_handle() {
        // A virtual inode number the contract never mapped (open without a
        // preceding lookup, after identity reuse): open has always
        // succeeded, and read is where an unknown one turns into ENOENT.
        let (kernel, _stub) = fixture();
        let reply = kernel
            .open(request(), VIRTUAL_INODE_BASE + 7, 0)
            .await
            .unwrap();
        assert_eq!(reply.fh, 0);
        assert_eq!(reply.flags, VIRTUAL_DDS_OPEN_FLAGS);
    }

    #[tokio::test]
    async fn release_forwards_the_handle_and_maps_refusal_to_eio() {
        let (kernel, stub) = fixture();
        kernel.release(request(), 0, 42, 0, 0, false).await.unwrap();
        assert!(calls(&stub).iter().any(|c| c == "release 42"));

        let err = kernel
            .release(request(), 0, 999, 0, 0, false)
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EIO));
    }

    #[tokio::test]
    async fn statfs_answers_the_contracts_numbers_field_for_field() {
        let (kernel, _stub) = fixture();
        let reply = kernel.statfs(request(), 1).await.unwrap();
        assert_eq!(reply.blocks, 1000);
        assert_eq!(reply.bfree, 900);
        assert_eq!(reply.bavail, 800);
        assert_eq!(reply.files, 700);
        assert_eq!(reply.ffree, 600);
        assert_eq!(reply.bsize, 4096);
        assert_eq!(reply.namelen, 255);
        assert_eq!(reply.frsize, 4096);
    }

    #[test]
    fn mount_io_error_passes_an_os_error_through_and_wraps_the_rest() {
        let e = mount_io_error(Fuse3Error::Io(io::Error::from_raw_os_error(libc::EPERM)));
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));

        let e = mount_io_error(Fuse3Error::MountFailed("fuse: nope".to_string()));
        assert_eq!(e.kind(), io::ErrorKind::Other);
        assert_eq!(e.to_string(), "fuse: nope");

        let e = mount_io_error(Fuse3Error::InvalidPath("no such folder".to_string()));
        assert_eq!(e.to_string(), "no such folder");
    }

    #[test]
    fn the_linux_readout_answers_only_for_a_mounted_path() {
        assert!(linux_mount_line(Path::new("/definitely/not/a/mount-point-xyz")).is_empty());
        if cfg!(target_os = "linux") {
            let lines = linux_mount_line(Path::new("/"));
            assert_eq!(lines.len(), 1);
            assert!(lines[0].starts_with("mounted: "), "{}", lines[0]);
        }
    }

    #[test]
    fn both_backends_describe_nothing_for_a_path_that_is_not_mounted() {
        // Empty answers mean "not visible": the caller that just mounted
        // warns. Off macOS both readouts are empty for every path, and this
        // is the arm that keeps the seam quiet rather than wrong.
        let unmounted = Path::new("/definitely/not/a/mount-point-xyz");
        assert!(LinuxFuse.describe(unmounted).is_empty());
        assert!(MacFuse.describe(unmounted).is_empty());
    }

    #[test]
    fn preparing_a_mountpoint_creates_a_missing_folder_on_both_backends() {
        let dir = tempfile::tempdir().expect("temp dir");
        let for_linux = dir.path().join("linux-ortho");
        let for_mac = dir.path().join("mac-ortho"); // empty: mac's recreate rule may fire

        LinuxFuse
            .prepare_mountpoint(&for_linux)
            .expect("Linux prepares");
        MacFuse
            .prepare_mountpoint(&for_mac)
            .expect("macOS prepares");

        assert!(for_linux.is_dir());
        assert!(for_mac.is_dir());
    }

    #[tokio::test]
    #[ignore = "mounts for real: needs FUSE/macFUSE and a private mountpoint"]
    async fn the_selected_backend_mounts_the_contract_and_unmounts_cleanly() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mountpoint = dir.path().join("mnt");
        let backend = select_backend();
        backend.prepare_mountpoint(&mountpoint).expect("prepared");
        let stub = StubFs::new();

        let session = backend
            .mount(
                Arc::clone(&stub) as Arc<dyn UnionFilesystem>,
                MountRequest {
                    mountpoint: mountpoint.clone(),
                    fuse_limits: FuseLimits {
                        max_background: 16,
                        congestion_threshold: 8,
                    },
                },
            )
            .await
            .expect("mount");

        assert!(session.is_mounted());

        session.unmount().await.expect("mount table clean");

        assert!(!super::super::is_path_mounted(&mountpoint));
    }

    /// The session owns its mount task and unmount signal from birth —
    /// both teardown paths (`unmount` and the `Drop` fallback) act on
    /// exactly those two fields.
    #[tokio::test]
    async fn a_new_session_owns_its_task_and_signal() {
        let mut session = FuseMountSession::spawn(
            std::future::pending::<io::Result<()>>(),
            PathBuf::from("/test/never-mounted"),
        );
        assert!(session.task.is_some());
        assert!(session.unmount_tx.is_some());

        // Take both so Drop finds nothing to tear down: the pending task
        // belongs to the test runtime now, and no mount exists to unmount.
        session.task.take();
        session.unmount_tx.take();
    }

    /// The loop a session is built around: the signal arm ends it, and
    /// `unmount` confirms through the mount table — a path the table never
    /// knew is clean at once, so the fake mountpoint passes immediately and
    /// the escalation ladder never fires.
    #[tokio::test]
    async fn the_mount_loop_ends_on_the_unmount_signal() {
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let session = FuseMountSession::spawn(
            Box::pin(async move {
                let _ = stop_rx.await;
                Ok::<(), io::Error>(())
            }),
            PathBuf::from("/test/never-mounted"),
        );

        let result =
            tokio::time::timeout(Duration::from_secs(2), Box::new(session).unmount()).await;
        result
            .expect("the unmount signal must end the loop")
            .expect("the table never knew the path; unmount reports clean");
    }

    /// fuse3's own exit path: the event loop future finishing on its own (an
    /// external `fusermount -u`) completes the task, and a session whose task
    /// is taken tears nothing down — Drop must not spin in the 5 s poll or
    /// the escalation ladder.
    #[tokio::test]
    async fn a_finished_mount_loop_leaves_the_session_inert() {
        let mut session = FuseMountSession::spawn(
            Box::pin(async { Ok::<(), io::Error>(()) }),
            PathBuf::from("/test/never-mounted"),
        );

        let task = session.task.take().expect("session owns its task");
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the loop ran to completion on its own")
            .expect("the task did not panic");
        assert!(result.is_ok());

        session.unmount_tx.take();
        // Returning here drops the session: with both fields taken, Drop
        // acts on nothing.
    }

    /// The take-then-inert invariant end to end: after `unmount` consumed
    /// the task and the signal, dropping the boxed session's remains runs no
    /// second teardown — the same path the live `MountSession::unmount`
    /// teardown relies on.
    #[tokio::test]
    async fn unmount_after_a_natural_exit_confirms_clean() {
        let session = FuseMountSession::spawn(
            Box::pin(async { Ok::<(), io::Error>(()) }),
            PathBuf::from("/test/never-mounted"),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;

        Box::new(session)
            .unmount()
            .await
            .expect("the table never knew the path; unmount reports clean");
    }
}
