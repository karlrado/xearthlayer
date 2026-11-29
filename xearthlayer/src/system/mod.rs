//! System hardware detection and recommendation utilities.
//!
//! This module provides platform-independent detection of system hardware
//! (CPU, memory, storage) and recommends optimal XEarthLayer configuration
//! based on the detected capabilities.
//!
//! # Example
//!
//! ```
//! use std::path::Path;
//! use xearthlayer::system::SystemInfo;
//!
//! let cache_path = Path::new("/home/user/.xearthlayer/cache");
//! let info = SystemInfo::detect(cache_path);
//!
//! println!("CPU cores: {}", info.cpu_cores);
//! println!("Memory: {}", info.memory_display());
//! println!("Storage: {}", info.storage_display());
//! println!("Recommended cache: {}", info.recommended_memory_cache_display());
//! ```
//!
//! The mount-table and macFUSE readout that lived here (`unmount`,
//! `macfuse`, `mount_folder`) moved into `vfs/fuse3/` with the backend
//! split: the mount backend owns that code, and
//! [`crate::vfs::backend`] re-exports what the rest of the process reads.
//!
//! # Design Notes
//!
//! This module is designed to be reusable across different frontends:
//! - CLI setup wizard (`xearthlayer setup`)
//! - GTK4 desktop application (future)
//! - Any other UI that needs hardware detection

pub mod encoder_policy;
pub mod filesystem;
pub mod gpu;
mod hardware;
pub mod process;
mod recommendations;
mod storage_detect;

pub use encoder_policy::{
    CompressorKind, DefaultEncoderPolicy, EncoderDecision, EncoderPolicy, HardwareProfile,
};
pub use filesystem::{fs_info, is_immutable_os, FilesystemInfo};
pub use gpu::{
    disown_display, enumerate as enumerate_gpus, enumerate_raw as enumerate_gpus_raw,
    exclude_implicit_vulkan_layers, find_adapter as find_gpu, GpuAdapter, GpuKind, GpuSelectError,
    GpuSelection,
};
pub use hardware::{detect_cpu_cores, detect_total_memory, StorageType, SystemInfo};
pub use recommendations::{
    recommended_disk_cache, recommended_memory_cache, RecommendedSettings, MIN_DISK_CACHE_BYTES,
    MIN_MEMORY_CACHE_BYTES,
};
