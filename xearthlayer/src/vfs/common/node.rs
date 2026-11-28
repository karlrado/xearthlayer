//! Neutral filesystem-node identity.
//!
//! [`FsNode`] names a node in the union view without reference to any
//! backend's inode table or kernel handle: a directory or real file by its
//! path relative to the mount root, or a generatable virtual DDS texture by
//! its parsed name. Backends that carry inode tables map inodes to and from
//! these values, and answer ENOENT for inodes they cannot map before the
//! filesystem is consulted at all; the core never sees an inode.

use std::path::{Path, PathBuf};

use crate::vfs::filename::DdsFilename;

/// A node in the union filesystem, addressed neutrally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsNode {
    /// A directory of the union view. The mount root is the empty path.
    Directory(PathBuf),
    /// A real file from one of the union's sources, addressed by its virtual
    /// path (relative to the mount root).
    RealFile(PathBuf),
    /// A generatable virtual DDS texture: ortho or night-lit (`kind`).
    VirtualDds(DdsFilename),
}

impl FsNode {
    /// The mount root: a directory with the empty path.
    pub fn root() -> Self {
        FsNode::Directory(PathBuf::new())
    }

    /// A directory node for `path`. The two root spellings — the empty path
    /// (the core's) and `/` (a kernel's) — normalize to the same node, so a
    /// backend may hand over whatever its kernel reports.
    pub fn directory(path: PathBuf) -> Self {
        FsNode::Directory(normalize_relative(path))
    }

    /// A real-file node for `path`, with the same root normalization as
    /// [`FsNode::directory`] (a file cannot be the root; the rule only keeps
    /// the empty-path spelling canonical).
    pub fn real_file(path: PathBuf) -> Self {
        FsNode::RealFile(normalize_relative(path))
    }

    /// Whether this node is a directory (of any path, root included).
    pub fn is_directory(&self) -> bool {
        matches!(self, FsNode::Directory(_))
    }

    /// Whether this node is the mount root.
    pub fn is_root(&self) -> bool {
        matches!(self, FsNode::Directory(p) if p.as_os_str().is_empty())
    }

    /// The node's path relative to the mount root (the empty path for the
    /// root itself), or `None` for a virtual texture, which has no path —
    /// its identity is its coordinates and kind.
    pub fn path(&self) -> Option<&Path> {
        match self {
            FsNode::Directory(p) | FsNode::RealFile(p) => Some(p),
            FsNode::VirtualDds(_) => None,
        }
    }
}

/// Canonicalize the root spelling: `""` and `/` both denote the root, which
/// the core holds as the empty path. No other rewriting happens — paths here
/// are already union-relative except for a kernel's root `/`.
fn normalize_relative(path: PathBuf) -> PathBuf {
    if path == Path::new("/") {
        PathBuf::new()
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dds_name() -> DdsFilename {
        DdsFilename {
            row: 1582,
            col: 658,
            zoom: 12,
            map_type: "BI".to_string(),
            kind: crate::vfs::TextureKind::Ortho,
        }
    }

    #[test]
    fn root_is_a_directory_with_the_empty_path() {
        let root = FsNode::root();
        assert!(root.is_root());
        assert_eq!(root.path(), Some(Path::new("")));
    }

    #[test]
    fn the_slash_root_spelling_normalizes_to_the_empty_path() {
        assert_eq!(FsNode::directory(PathBuf::from("/")), FsNode::root());
        assert_eq!(FsNode::directory(PathBuf::new()), FsNode::root());
        assert!(FsNode::directory(PathBuf::from("/")).is_root());
    }

    #[test]
    fn non_root_paths_are_kept_as_given() {
        let dir = FsNode::directory(PathBuf::from("Earth nav data/+37-122"));
        assert!(!dir.is_root());
        assert_eq!(dir.path(), Some(Path::new("Earth nav data/+37-122")));
    }

    #[test]
    fn variants_are_distinct_and_compare_by_value() {
        let a = FsNode::VirtualDds(dds_name());
        let b = FsNode::VirtualDds(dds_name());
        assert_eq!(a, b);
        assert_ne!(a, FsNode::root());
        assert_ne!(FsNode::root(), FsNode::directory(PathBuf::from("/x")));
    }

    #[test]
    fn virtual_nodes_have_no_path() {
        assert_eq!(FsNode::VirtualDds(dds_name()).path(), None);
    }

    #[test]
    fn only_the_directory_variant_is_a_directory() {
        assert!(FsNode::root().is_directory());
        assert!(FsNode::directory(PathBuf::from("textures")).is_directory());
        assert!(!FsNode::real_file(PathBuf::from("textures/tile.dsf")).is_directory());
        assert!(!FsNode::VirtualDds(dds_name()).is_directory());
    }
}
