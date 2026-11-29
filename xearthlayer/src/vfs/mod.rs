//! FUSE filesystem for on-demand DDS texture generation.
//!
//! Provides a virtual filesystem that intercepts X-Plane texture reads
//! and generates satellite imagery DDS files on demand.
//!
//! # Implementation
//!
//! Uses [`fuse3::Fuse3OrthoUnionFS`] - an async multi-threaded union filesystem that
//! merges all ortho sources into one mount while generating DDS textures on-demand.

// The mount seam (docs/dev/filesystem-backend-split.md): the neutral mount
// API, and — as the backend move lands — its re-exports for diagnostics.
pub mod backend;
// Backend-neutral types and contract; the core lands here as the split
// proceeds (docs/dev/filesystem-backend-split.md).
pub mod common;

mod coalesce;
mod filename;
pub mod fuse3;
mod placeholder;

// Re-export types for public API
pub use backend::{FuseLimits, MountBackend, MountError, MountFuture, MountRequest, MountSession};
pub use coalesce::{CoalesceResult, CoalescedResult, CoalescerStats, RequestCoalescer};
pub use common::{DdsHandler, DdsRequest, DdsResponse, UnionFilesystem};
pub use filename::{parse_dds_filename, DdsFilename, ParseError, TextureKind};
pub use fuse3::{Fuse3Error, Fuse3Result, MountHandle, SpawnedMountHandle};
pub use placeholder::{
    get_default_placeholder, init_placeholder_cache, validate_dds_or_placeholder, EXPECTED_DDS_SIZE,
};
