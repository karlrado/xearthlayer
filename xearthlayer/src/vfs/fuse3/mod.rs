//! Async multi-threaded FUSE filesystem using fuse3.
//!
//! This module provides a fully async FUSE implementation that leverages
//! the Tokio runtime for concurrent filesystem operations. All operations
//! run as async tasks, enabling true parallel processing of X-Plane's DDS
//! requests.
//!
//! # Architecture
//!
//! ```text
//! X-Plane                    Tokio Runtime (multi-threaded)
//!    │                              │
//!    ├── read(file1.dds) ──────────►├── spawn task ──► generate_dds()
//!    ├── read(file2.dds) ──────────►├── spawn task ──► generate_dds()
//!    ├── read(file3.dds) ──────────►├── spawn task ──► generate_dds()
//!    │   [All run concurrently]     │   [All process in parallel]
//!    │◄── responses ────────────────┤
//! ```
//!
//! # Design
//!
//! - **Threading**: multi-threaded via the Tokio runtime
//! - **Async**: native `async`/`await` (no blocking `block_on()`)
//! - **Concurrency**: DDS requests processed in parallel
//! - **Self reference**: `&self` (immutable), enabling shared concurrent access

mod adapters;
mod fuse_platform;
mod inode;
mod macfuse;
mod mount_folder;
mod ortho_union_fs;
mod shared;
mod types;
mod unmount;

pub use adapters::{LinuxFuse, MacFuse};
// The mount-table and macFUSE readout, moved from `system/` with the backend
// split: this backend owns that code, and `vfs::backend` is the door the rest
// of the process reads it through. The escalation machinery used only inside
// `fuse3` (`unmount_fuse`, `is_stale_fuse_mount`) is reached there by module
// path and stays out of the door.
pub use macfuse::{installed_macfuse_version, MACFUSE_BUNDLE, MACFUSE_MFMOUNT};
pub use mount_folder::{
    external_volume_root, prepare_mount_folder, volume_ignores_ownership, MountFolder,
};
pub use ortho_union_fs::Fuse3OrthoUnionFS;
pub use shared::{chunk_to_tile_coords, DdsRequestor, VirtualDdsConfig, TTL};
pub use types::{Fuse3Error, Fuse3Result, MountHandle, SpawnedMountHandle};
pub use unmount::{
    is_path_mounted, macfuse_mount_in, macfuse_mounts_in, macos_mount_table,
    recover_stale_fuse_mount, wait_for_macfuse_mount, MacfuseMount,
};
