//! The fuse3 backend's platform decisions, in one file.
//!
//! The split design (docs/dev/filesystem-backend-split.md, "Platform policy")
//! names five decisions the mount makes differently per OS, and they live
//! here together — nowhere else in `vfs/` may a `#[cfg(target_os)]` appear
//! (the transitional exception is `fuse3/unmount.rs`, F18):
//!
//! 1. **Virtual-DDS open flags** — [`VIRTUAL_DDS_OPEN_FLAGS`],
//!    `FOPEN_DIRECT_IO` on Linux, `0` on macOS (#204).
//! 2. **The mount-API call** — [`mount_filesystem`], fuse3's
//!    `mount_with_unprivileged` on Linux, `mount` elsewhere.
//! 3. **The macFUSE transport** — [`mount_options`] always selects
//!    `MacFuseBackend::FsKit` (fuse3's `MFMount` channel transport).
//! 4. **`volname`** — [`mount_options`] names the macOS volume after its
//!    mount-point folder (#305).
//! 5. **The `FileAttr` constructor** — [`file_attr`], the crate's only
//!    `FileAttr` literal, macOS's `crtime`/`flags` fields included.
//!
//! The branching style is `cfg!` wherever both arms type-check on every host
//! (F13): open flags, the mount-API call (both fuse3 methods exist on Linux
//! and macOS), and the `volname` flag argument. `#[cfg(target_os)]` remains
//! only where the fuse3 crate itself gates the item away — `macfuse_backend`
//! exists on macOS only, and `FileAttr`'s `crtime`/`flags` fields likewise —
//! so those lines cannot compile on the other host at all.

use super::types::Fuse3Error;
use crate::vfs::common::attrs::FileAttributes;
use crate::vfs::common::NodeKind;
use fuse3::raw::prelude::FileType;
use fuse3::raw::reply::FileAttr;
use fuse3::raw::{Filesystem, MountHandle as Fuse3MountHandle};
use fuse3::MountOptions;
use std::path::Path;

/// FUSE open flag: bypass kernel page cache for this file.
///
/// From `linux/fuse.h`: `#define FOPEN_DIRECT_IO (1 << 0)`
///
/// When set in `ReplyOpen::flags`, the kernel sends every `read()` through
/// the FUSE handler instead of serving from its page cache. Used for virtual
/// DDS files so that every X-Plane read is counted (`MetricEvent::FuseRead`)
/// and none is answered from a cache this filesystem cannot invalidate.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const FOPEN_DIRECT_IO: u32 = 1;

/// Open flags reported for virtual DDS files.
///
/// Linux uses [`FOPEN_DIRECT_IO`]: every `read()` reaches this handler, so the
/// FUSE read counters are exact and the page cache never holds a second copy
/// of a tile the memory cache already has.
///
/// **macOS must not.** X-Plane memory-maps texture files, and macFUSE faults
/// with `EXC_BAD_ACCESS` when a `direct_io` file is `mmap`ed, because `mmap`
/// needs the page cache that `direct_io` bypasses. macOS therefore serves
/// virtual DDS through the page cache, trading per-read visibility for not
/// crashing the sim's texture loader. The one consequence is that the FUSE
/// read counters under-report there: a tile's cold first read reaches this
/// handler and repeat reads are answered by the kernel. Nothing functional
/// depends on seeing every read (#204): prefetch is driven by telemetry, and
/// the cold reads that trigger generation still arrive.
pub(crate) const VIRTUAL_DDS_OPEN_FLAGS: u32 = if cfg!(target_os = "macos") {
    0
} else {
    FOPEN_DIRECT_IO
};

/// Mount the filesystem at `mountpoint`, the platform's fuse3 mount call.
///
/// The session is built by [`mount_options`]. Linux mounts unprivileged
/// (the fork's `unprivileged` feature; XEL never runs as root); elsewhere
/// the plain `mount` is used. Both methods exist on both shipped hosts, so
/// this branch is `cfg!` and each host type-checks both arms (F13).
///
/// Returns the raw fuse3 handle; the caller wraps it in its own session
/// type — the seam's [`FuseMountSession`](super::adapters::FuseMountSession),
/// the only holder of a live mount.
///
/// [`mount_options`]: mount_options
pub(crate) async fn mount_filesystem<FS>(
    filesystem: FS,
    mountpoint: &Path,
) -> Result<Fuse3MountHandle, Fuse3Error>
where
    FS: Filesystem + Send + Sync + 'static,
{
    let session = fuse3::raw::Session::new(mount_options(mountpoint));
    let mounted = if cfg!(target_os = "linux") {
        session
            .mount_with_unprivileged(filesystem, mountpoint)
            .await
    } else {
        session.mount(filesystem, mountpoint).await
    };
    mounted.map_err(|e| Fuse3Error::MountFailed(e.to_string()))
}

/// Mount options: the transport and `volname` decisions.
///
/// On macOS the volume is always served by macFUSE's FSKit backend (fuse3's
/// `MFMount` transport). It is set explicitly because fuse3's own default is
/// macFUSE's other transport, which XEarthLayer does not use. The call is
/// `#[cfg]`-gated because `macfuse_backend` itself exists only on macOS.
fn mount_options(mount_path: &Path) -> MountOptions {
    let mut mount_options = MountOptions::default();
    #[cfg(target_os = "macos")]
    mount_options.macfuse_backend(fuse3::MacFuseBackend::FsKit);
    mount_options.read_only(true);
    mount_options.force_readdir_plus(false);
    // Tell kernel we don't implement opendir - it should call readdir directly
    mount_options.no_open_dir_support(true);
    if let Some(volname) = volume_name_option(mount_path, cfg!(target_os = "macos")) {
        mount_options.custom_options(volname);
    }
    mount_options
}

/// The macFUSE `volname` option naming the volume after its mount-point
/// folder (#305).
///
/// Finder shows a mounted volume's name in place of the folder it is mounted
/// on, and macFUSE's default is `macFUSE Volume 0 (<process>)`, so without
/// this `zzXEL_ortho` appears in Custom Scenery under that name. `None` off
/// macOS, which has no volume names, and for a folder name containing a
/// comma, which macFUSE would split into a second option.
fn volume_name_option(mount_path: &Path, macos: bool) -> Option<String> {
    if !macos {
        return None;
    }
    let name = mount_path.file_name()?.to_str()?;
    (!name.contains(',')).then(|| format!("volname={name}"))
}

/// Neutral attributes plus the kernel inode → FUSE `FileAttr`.
///
/// The crate's only `FileAttr` literal: `ino` is the kernel identity the core
/// does not know, and `flags` (macFUSE's BSD file flags) stays 0 as the
/// `FileAttrBuilder` methods this replaced had it. Every other field is a
/// copy — the core's constructors already fill `ctime`/`crtime` and the
/// process owner exactly as the FUSE answers did. The macOS field lines are
/// `#[cfg]`-gated because fuse3's `FileAttr` has `crtime`/`flags` only there.
pub(crate) fn file_attr(attrs: &FileAttributes, ino: u64) -> FileAttr {
    FileAttr {
        ino,
        size: attrs.size,
        blocks: attrs.blocks,
        atime: attrs.atime.into(),
        mtime: attrs.mtime.into(),
        ctime: attrs.ctime.into(),
        kind: match attrs.kind {
            NodeKind::Directory => FileType::Directory,
            NodeKind::RegularFile => FileType::RegularFile,
            NodeKind::Symlink => FileType::Symlink,
        },
        perm: attrs.perm,
        nlink: attrs.nlink,
        uid: attrs.uid,
        gid: attrs.gid,
        rdev: attrs.rdev,
        blksize: attrs.blksize,
        #[cfg(target_os = "macos")]
        crtime: attrs.crtime.into(),
        #[cfg(target_os = "macos")]
        flags: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The open-flag decision itself, apart from the filesystem that reports
    /// it: the answer differs by platform, and both arms compile here.
    #[test]
    fn virtual_dds_open_flags_follow_the_platform() {
        if cfg!(target_os = "macos") {
            assert_eq!(VIRTUAL_DDS_OPEN_FLAGS, 0);
        } else {
            assert_eq!(VIRTUAL_DDS_OPEN_FLAGS, FOPEN_DIRECT_IO);
        }
    }

    /// #305: Finder shows a mounted volume's name in place of its mount-point
    /// folder, and macFUSE's default is `macFUSE Volume 0 (<process>)`.
    #[test]
    fn on_macos_the_volume_is_named_after_the_mount_point_folder() {
        let mount = Path::new("/X-Plane 12/Custom Scenery/zzXEL_ortho");

        assert_eq!(
            volume_name_option(mount, true).as_deref(),
            Some("volname=zzXEL_ortho")
        );
    }

    #[test]
    fn off_macos_there_is_no_volume_name() {
        let mount = Path::new("/X-Plane 12/Custom Scenery/zzXEL_ortho");

        assert_eq!(volume_name_option(mount, false), None);
    }

    /// macFUSE splits its option list on commas, so a name containing one
    /// would leak its tail in as a separate option.
    #[test]
    fn a_folder_name_with_a_comma_is_not_passed_as_a_volume_name() {
        let mount = Path::new("/Custom Scenery/zzXEL_ortho,allow_other");

        assert_eq!(volume_name_option(mount, true), None);
    }
}
