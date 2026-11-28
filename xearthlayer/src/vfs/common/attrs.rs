//! Neutral attribute and entry types.
//!
//! These describe *what a node is* to any caller: [`FileAttributes`] carries
//! the same facts a kernel's attribute reply needs, [`Entry`] pairs a node's
//! identity ([`FsNode`](super::node::FsNode)) with them, [`DirEntry`] adds
//! the name a listing gave it, and [`StatFsInfo`] answers the whole-tree
//! statistics query. No field here is kernel-shaped beyond what every
//! backend must answer with; translating to a kernel's own attribute
//! structure (and its error numbers) is the adapter's job.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::time::{SystemTime, UNIX_EPOCH};

use super::node::FsNode;

/// The kind of a node.
///
/// Mirrors every file type a kernel can report (the seven `S_IFMT` kinds), so
/// a backend's attribute mapping onto this type is exhaustive rather than
/// defaulted, even for kinds this filesystem never serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// Named pipe.
    NamedPipe,
    /// Character device.
    CharDevice,
    /// Block device.
    BlockDevice,
    /// Directory.
    Directory,
    /// Regular file.
    RegularFile,
    /// Symbolic link.
    Symlink,
    /// Unix domain socket.
    Socket,
}

/// The attributes of one node: size, block count, timestamps and the
/// permission and ownership fields a kernel reports.
///
/// Carries no inode: identity is [`FsNode`]'s; a backend assigns inodes in
/// its own table when it builds a kernel reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAttributes {
    /// Size in bytes.
    pub size: u64,
    /// Disk blocks allocated (512-byte units, as kernels count them).
    pub blocks: u64,
    /// Last access time.
    pub atime: SystemTime,
    /// Last modification time.
    pub mtime: SystemTime,
    /// Status-change time.
    pub ctime: SystemTime,
    /// Creation time. macFUSE reports it; a kernel that has no such field
    /// ignores this value — the adapter's choice, never a branch in the core.
    pub crtime: SystemTime,
    /// Node kind.
    pub kind: NodeKind,
    /// Permission bits (`mode & 0o7777`).
    pub perm: u16,
    /// Hard link count.
    pub nlink: u32,
    /// Owner uid.
    pub uid: u32,
    /// Owner gid.
    pub gid: u32,
    /// Device number, for device nodes.
    pub rdev: u32,
    /// Preferred I/O block size.
    pub blksize: u32,
}

impl FileAttributes {
    /// Attributes from a source file's on-disk metadata, as the union view
    /// presents it. Times unknown to `std::fs` fall back to the epoch, and
    /// the kind mapping follows the source's own stat: directory, symlink,
    /// or regular file.
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let kind = if metadata.is_dir() {
            NodeKind::Directory
        } else if metadata.is_symlink() {
            NodeKind::Symlink
        } else {
            NodeKind::RegularFile
        };
        FileAttributes {
            size: metadata.len(),
            blocks: metadata.blocks(),
            atime: metadata.accessed().unwrap_or(UNIX_EPOCH),
            mtime: metadata.modified().unwrap_or(UNIX_EPOCH),
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind,
            perm: (metadata.mode() & 0o7777) as u16,
            nlink: metadata.nlink() as u32,
            uid: metadata.uid(),
            gid: metadata.gid(),
            rdev: metadata.rdev() as u32,
            blksize: 4096,
        }
    }

    /// Attributes of a directory the union view synthesizes — the root and
    /// every directory above virtual content.
    pub fn virtual_directory(now: SystemTime) -> Self {
        FileAttributes {
            size: 4096,
            blocks: 1,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: NodeKind::Directory,
            perm: 0o555,
            nlink: 2,
            uid: process_uid(),
            gid: process_gid(),
            rdev: 0,
            blksize: 4096,
        }
    }

    /// Attributes of a virtual DDS texture: the given size and block
    /// geometry (from the layout the generator will produce), read-only,
    /// stamped `now`.
    pub fn virtual_dds(size: u64, blocks: u64, blksize: u32, now: SystemTime) -> Self {
        FileAttributes {
            size,
            blocks,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: NodeKind::RegularFile,
            perm: 0o444,
            nlink: 1,
            uid: process_uid(),
            gid: process_gid(),
            rdev: 0,
            blksize,
        }
    }
}

/// A resolved node: its neutral identity and current attributes, exactly as
/// [`UnionFilesystem::lookup`](super::union::UnionFilesystem::lookup)
/// answers, and as each [`DirEntry`] of a listing carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The node's identity.
    pub node: FsNode,
    /// Its attributes.
    pub attrs: FileAttributes,
}

/// One line of a directory listing: the name as listed, and the entry it
/// resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's name within its directory.
    pub name: OsString,
    /// What the name resolves to.
    pub entry: Entry,
}

/// Whole-filesystem statistics for the kernel's statistics query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatFsInfo {
    /// Total data blocks.
    pub blocks: u64,
    /// Free blocks.
    pub bfree: u64,
    /// Free blocks available to unprivileged callers.
    pub bavail: u64,
    /// Total file nodes.
    pub files: u64,
    /// Free file nodes.
    pub ffree: u64,
    /// Block size.
    pub bsize: u32,
    /// Maximum name length.
    pub namelen: u32,
    /// Fragment size.
    pub frsize: u32,
}

fn process_uid() -> u32 {
    // The process's own credentials, as the mount serves everything as the
    // mounting user (the existing behavior, kept through the split).
    #[allow(clippy::undocumented_unsafe_blocks)] // getuid/getgid are always safe to call.
    unsafe {
        libc::getuid()
    }
}

fn process_gid() -> u32 {
    #[allow(clippy::undocumented_unsafe_blocks)] // getuid/getgid are always safe to call.
    unsafe {
        libc::getgid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_directory_attributes_match_the_union_convention() {
        let now = SystemTime::UNIX_EPOCH;
        let attrs = FileAttributes::virtual_directory(now);
        assert_eq!(attrs.kind, NodeKind::Directory);
        assert_eq!((attrs.size, attrs.blocks, attrs.blksize), (4096, 1, 4096));
        assert_eq!(attrs.perm, 0o555);
        assert_eq!(attrs.nlink, 2);
        assert_eq!(attrs.atime, now);
        assert_eq!(attrs.crtime, now);
        assert_eq!(attrs.rdev, 0);
    }

    #[test]
    fn virtual_dds_attributes_carry_the_given_geometry() {
        let now = SystemTime::UNIX_EPOCH;
        let attrs = FileAttributes::virtual_dds(11_184_952, 2185, 4096, now);
        assert_eq!(attrs.kind, NodeKind::RegularFile);
        assert_eq!(attrs.size, 11_184_952);
        assert_eq!(attrs.blocks, 2185);
        assert_eq!(attrs.blksize, 4096);
        assert_eq!(attrs.perm, 0o444);
        assert_eq!(attrs.nlink, 1);
    }

    #[test]
    fn from_metadata_reads_the_source_stat() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tile.dds");
        std::fs::write(&file, b"0123456789").unwrap();

        let meta = std::fs::metadata(&file).unwrap();
        let file_attrs = FileAttributes::from_metadata(&meta);
        assert_eq!(file_attrs.kind, NodeKind::RegularFile);
        assert_eq!(file_attrs.size, 10);
        // The perm bits are the source mode, masked — not invented here
        // (the file's own bits depend on the ambient umask).
        assert_eq!(file_attrs.perm, (meta.mode() & 0o7777) as u16);

        let dir_attrs = FileAttributes::from_metadata(&std::fs::metadata(dir.path()).unwrap());
        assert_eq!(dir_attrs.kind, NodeKind::Directory);
    }

    #[test]
    fn entries_compose_identity_attributes_and_names() {
        let entry = Entry {
            node: FsNode::real_file("Earth nav data/+37-122/Ortho4XP_Overlays/x.dds".into()),
            attrs: FileAttributes::virtual_dds(1, 1, 512, SystemTime::UNIX_EPOCH),
        };
        let dir_entry = DirEntry {
            name: OsString::from("x.dds"),
            entry: entry.clone(),
        };
        assert_eq!(dir_entry.entry, entry);
        assert_eq!(dir_entry.name, OsString::from("x.dds"));
        // Entries are values: usable as map keys of identity and compared.
        assert_eq!(dir_entry.clone(), dir_entry);
    }

    #[test]
    fn statfs_is_a_plain_value() {
        let a = StatFsInfo {
            blocks: 1_000_000,
            bfree: 500,
            bavail: 480,
            files: 10_000,
            ffree: 9_000,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        };
        assert_eq!(a, a);
    }
}
