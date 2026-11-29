//! The neutral conformance suite for the [`UnionFilesystem`] contract.
//!
//! These cases pin what every mount backend inherits from the core, driven
//! through `Arc<dyn UnionFilesystem>` so the contract - not the concrete
//! type - is under test. They live in `common/` because they name nothing a
//! backend owns: no fuse3 types, no inodes, no kernel flags, no errno.
//!
//! Scope decisions from the split review (`docs/dev/filesystem-backend-split.md`):
//!
//! - **Post-F11 wording.** A backend that cannot map one of its own inodes
//!   answers ENOENT before the filesystem is consulted at all; that is a
//!   backend duty and is tested in the adapters. The contract's neutral
//!   invariant, pinned here, is the other half: a read naming a handle the
//!   filesystem never issued is still served the tile - a missing handle
//!   must never become a wrong texture.
//! - **DSF road-light hints** are core behavior (F4): a backend that dropped
//!   the hint would serve everything correctly and silently lose road
//!   lights, so the hint cases below are the only place in the tree that
//!   catches it end to end.
//! - **Listing attrs are provisional for source-backed children** (F21):
//!   the core lists them with the virtual-template attributes because
//!   `readdirplus` upgrades are the backend's job (only some backends have a
//!   `readdirplus` at all). The suite asserts the template values and says
//!   so; a backend that upgrades them does it in its own tests.
//! - **Pruning rule.** The suite runs once per pinned-budget policy (ample,
//!   exhausted) - the fh=0 contract cases are the policy-dependent part,
//!   and everything else would be re-running the same code. Adapters keep
//!   only their errno-translation and inode-mapping tests.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::coord::TileCoord;
use crate::executor::{DdsClient, DdsClientError};
use crate::night::LitTextureSource;
use crate::ortho_union::OrthoUnionIndexBuilder;
use crate::pinned_budget::PinnedTileBudget;
use crate::runtime::{DdsResponse, JobRequest};
use crate::vfs::{get_default_placeholder, DdsFilename, TextureKind, EXPECTED_DDS_SIZE};

use super::attrs::{FileAttributes, NodeKind};
use super::core::OrthoUnionCore;
use super::node::FsNode;
use super::union::{BoxFuture, UnionFilesystem};

/// The patch layout every fixture shares: one DSF and one plain file inside
/// a region directory, exactly the shape `dsf_tile_of_path` reads.
const REGION: &str = "Earth nav data/+30-120";
const DSF_NAME: &str = "+33-119.dsf";
const DSF_CONTENT: &[u8] = b"fake dsf data";
const NOTES_NAME: &str = "notes.txt";
const DDS_NAME: &str = "16_32_BI12.dds";
const LIT_NAME: &str = "16_32_BI12_LIT.dds";

/// A DSF at `+33,-119` lives under the block `+30-120`, as the names require.
const DSF_TILE: (i32, i32) = (33, -119);

/// Lit payloads are much smaller than an ortho tile; the fixture's fake size
/// must not coincide with the ortho template or the lit-routing case proves
/// nothing.
const LIT_PAYLOAD_LEN: usize = 1024;

/// A DDS-shaped tile the fake client serves: right magic, right length,
/// filler that no placeholder byte pattern produces.
fn mock_tile() -> Bytes {
    let mut tile = vec![0xA5u8; EXPECTED_DDS_SIZE];
    tile[..4].copy_from_slice(b"DDS ");
    Bytes::from(tile)
}

fn fake_lit_payload() -> Bytes {
    let mut payload = vec![0x5Au8; LIT_PAYLOAD_LEN];
    payload[..4].copy_from_slice(b"DDS ");
    Bytes::from(payload)
}

/// Answers every tile request from memory and counts them, so a test can
/// assert the lit path never reached the executor.
struct ServingDdsClient {
    tile: Bytes,
    served: AtomicU64,
}

impl ServingDdsClient {
    fn new(tile: Bytes) -> Self {
        ServingDdsClient {
            tile,
            served: AtomicU64::new(0),
        }
    }

    fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    fn reply(&self) -> oneshot::Receiver<DdsResponse> {
        self.served.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(DdsResponse::new(
            self.tile.clone(),
            false,
            Duration::ZERO,
            true,
        ));
        rx
    }
}

impl DdsClient for ServingDdsClient {
    fn submit(&self, _request: JobRequest) -> Result<(), DdsClientError> {
        Ok(())
    }

    fn request_dds(
        &self,
        _tile: TileCoord,
        _cancellation: CancellationToken,
    ) -> oneshot::Receiver<DdsResponse> {
        self.reply()
    }

    fn request_dds_with_options(
        &self,
        _tile: TileCoord,
        _priority: crate::executor::Priority,
        _origin: crate::runtime::RequestOrigin,
        _cancellation: CancellationToken,
    ) -> oneshot::Receiver<DdsResponse> {
        self.reply()
    }

    fn is_connected(&self) -> bool {
        true
    }
}

/// Records every `dsf_seen` call and answers `wants_dsf_hints` on command:
/// the hint cases are only meaningful with a source that wants hints, and
/// the latch is what a backend can silently drop.
struct FakeLitSource {
    payload: Bytes,
    wants_hints: bool,
    seen: Mutex<Vec<(i32, i32)>>,
}

impl FakeLitSource {
    fn new(wants_hints: bool) -> Self {
        FakeLitSource {
            payload: fake_lit_payload(),
            wants_hints,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<(i32, i32)> {
        self.seen.lock().unwrap().clone()
    }
}

impl LitTextureSource for FakeLitSource {
    fn size<'a>(&'a self, _name: &'a DdsFilename) -> BoxFuture<'a, u64> {
        let len = self.payload.len() as u64;
        Box::pin(async move { len })
    }

    fn read<'a>(&'a self, _name: &'a DdsFilename, offset: u64, len: u32) -> BoxFuture<'a, Bytes> {
        let payload = self.payload.clone();
        Box::pin(async move {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(payload.len());
            let end = start.saturating_add(len as usize).min(payload.len());
            payload.slice(start..end)
        })
    }

    fn dsf_seen(&self, lat: i32, lon: i32) {
        self.seen.lock().unwrap().push((lat, lon));
    }

    fn wants_dsf_hints(&self) -> bool {
        self.wants_hints
    }
}

/// A core over a one-patch union index, mounted as a trait object: the only
/// filesystem the cases below touch.
struct Fixture {
    fs: Arc<dyn UnionFilesystem>,
    core: Arc<OrthoUnionCore>,
    client: Arc<ServingDdsClient>,
    lit: Arc<FakeLitSource>,
    tile: Bytes,
    _temp: TempDir,
}

impl Fixture {
    /// `exhausted` pre-pins one whole tile against a one-tile ceiling, so an
    /// ortho `open` there answers fh 0 the way the budget rule requires.
    fn new(exhausted: bool, wants_hints: bool) -> Self {
        let temp = TempDir::new().expect("temp dir");
        let patch = temp.path().join("ConformancePatch");
        std::fs::create_dir_all(patch.join(REGION)).unwrap();
        std::fs::write(patch.join(REGION).join(DSF_NAME), DSF_CONTENT).unwrap();
        std::fs::write(patch.join(REGION).join(NOTES_NAME), b"conformance notes").unwrap();

        let index = OrthoUnionIndexBuilder::new()
            .with_patches_dir(temp.path())
            .build()
            .unwrap();

        let tile = mock_tile();
        let client = Arc::new(ServingDdsClient::new(tile.clone()));
        let lit = Arc::new(FakeLitSource::new(wants_hints));

        let budget = if exhausted {
            let budget = Arc::new(PinnedTileBudget::with_ceiling(EXPECTED_DDS_SIZE as u64));
            budget.pin(EXPECTED_DDS_SIZE as u64);
            budget
        } else {
            Arc::new(PinnedTileBudget::new())
        };

        let core = Arc::new(
            OrthoUnionCore::new(index, client.clone(), EXPECTED_DDS_SIZE)
                .with_lit_source(lit.clone())
                .with_pinned_budget(budget),
        );
        let fs: Arc<dyn UnionFilesystem> = core.clone();

        Fixture {
            fs,
            core,
            client,
            lit,
            tile,
            _temp: temp,
        }
    }

    fn ample() -> Self {
        Self::new(false, true)
    }

    fn ample_without_hints() -> Self {
        Self::new(false, false)
    }

    fn exhausted() -> Self {
        Self::new(true, true)
    }
}

fn region_dir() -> FsNode {
    FsNode::directory(PathBuf::from(REGION))
}

fn dsf_node() -> FsNode {
    FsNode::real_file(PathBuf::from(format!("{REGION}/{DSF_NAME}")))
}

fn notes_node() -> FsNode {
    FsNode::real_file(PathBuf::from(format!("{REGION}/{NOTES_NAME}")))
}

fn dds_node() -> FsNode {
    FsNode::VirtualDds(DdsFilename {
        row: 16,
        col: 32,
        zoom: 12,
        map_type: "BI".to_string(),
        kind: TextureKind::Ortho,
    })
}

fn lit_node() -> FsNode {
    FsNode::VirtualDds(DdsFilename {
        row: 16,
        col: 32,
        zoom: 12,
        map_type: "BI".to_string(),
        kind: TextureKind::Lit,
    })
}

/// The fields a virtual node's attrs must hold steady across calls; times
/// are built from `SystemTime::now()` per call and are deliberately out.
fn stable_fields_match(a: &FileAttributes, b: &FileAttributes) -> bool {
    a.kind == b.kind
        && a.size == b.size
        && a.blocks == b.blocks
        && a.perm == b.perm
        && a.nlink == b.nlink
        && a.uid == b.uid
        && a.gid == b.gid
        && a.rdev == b.rdev
        && a.blksize == b.blksize
}

// The fh=0 contract cases.

#[tokio::test]
async fn open_of_a_real_file_or_directory_pins_nothing() {
    let f = Fixture::ample();

    assert_eq!(f.fs.open(&dsf_node()).unwrap(), 0);
    assert_eq!(f.fs.open(&region_dir()).unwrap(), 0);
    assert_eq!(f.fs.open(&FsNode::root()).unwrap(), 0);
    assert_eq!(f.core.open_dds_handles(), 0);

    // release(0) is the contract's no-op, not an error, and drops nothing.
    f.fs.release(0).unwrap();
    assert_eq!(f.core.open_dds_handles(), 0);
}

#[tokio::test]
async fn open_of_a_lit_texture_pins_nothing() {
    let f = Fixture::ample();

    assert_eq!(f.fs.open(&lit_node()).unwrap(), 0);
    assert_eq!(f.core.open_dds_handles(), 0);
}

#[tokio::test]
async fn open_of_an_ortho_texture_under_an_exhausted_budget_answers_zero() {
    let f = Fixture::exhausted();

    assert_eq!(f.fs.open(&dds_node()).unwrap(), 0);
    assert_eq!(f.core.open_dds_handles(), 0);

    // fh 0 still serves: reads resolve the tile per call, slower but correct.
    let served = f.fs.read(&dds_node(), 0, 0, 1024).await.unwrap();
    assert_eq!(served, f.tile.slice(0..1024));

    // A per-call resolution pins nothing new.
    assert_eq!(f.core.pinned_tile_bytes(), EXPECTED_DDS_SIZE as u64);
}

#[tokio::test]
async fn a_handle_the_filesystem_never_issued_still_serves_the_tile() {
    let f = Fixture::ample();

    let placeholder = get_default_placeholder();
    for fh in [0u64, u64::MAX] {
        let served = f.fs.read(&dds_node(), fh, 0, 1024).await.unwrap();
        assert_eq!(
            served,
            f.tile.slice(0..1024),
            "fh {fh} must not derail the read"
        );
        assert_ne!(
            served,
            placeholder.slice(0..1024),
            "fh {fh} must never fall through to the placeholder"
        );
    }
    // Serving an unknown handle was a per-call resolution, not a handle.
    assert_eq!(f.core.open_dds_handles(), 0);
}

// Handle lifecycle under an ample budget.

#[tokio::test]
async fn open_pins_a_handle_and_reads_come_from_the_memoised_tile() {
    let f = Fixture::ample();

    let fh = f.fs.open(&dds_node()).unwrap();
    assert_ne!(fh, 0);
    assert_eq!(f.core.open_dds_handles(), 1);
    // The handle pins nothing until a read materialises the tile.
    assert_eq!(f.core.pinned_tile_bytes(), 0);

    let served =
        f.fs.read(&dds_node(), fh, 0, EXPECTED_DDS_SIZE)
            .await
            .unwrap();
    assert_eq!(served, f.tile);
    assert_eq!(f.core.pinned_tile_bytes(), EXPECTED_DDS_SIZE as u64);
    assert_eq!(f.client.served(), 1, "the tile resolves once per handle");

    let again = f.fs.read(&dds_node(), fh, 0, 1024).await.unwrap();
    assert_eq!(again, f.tile.slice(0..1024));
    assert_eq!(
        f.client.served(),
        1,
        "the second read comes from the handle"
    );

    f.fs.release(fh).unwrap();
    assert_eq!(f.core.open_dds_handles(), 0);
    assert_eq!(f.core.pinned_tile_bytes(), 0);

    // A second release of a closed handle is a no-op, not an error.
    f.fs.release(fh).unwrap();
}

// Reads reach the right source.

#[tokio::test]
async fn a_real_file_read_under_fh_zero_serves_the_disk_bytes() {
    let f = Fixture::ample();

    let served = f.fs.read(&dsf_node(), 0, 0, 4096).await.unwrap();
    assert_eq!(served, Bytes::from_static(DSF_CONTENT));
}

#[tokio::test]
async fn lit_reads_are_served_by_the_lit_source_and_never_the_executor() {
    let f = Fixture::ample();

    let whole = f.fs.read(&lit_node(), 0, 0, LIT_PAYLOAD_LEN).await.unwrap();
    assert_eq!(whole, f.lit.payload);

    let tail = f.fs.read(&lit_node(), 0, 4, 8).await.unwrap();
    assert_eq!(tail, f.lit.payload.slice(4..12));

    assert_eq!(
        f.client.served(),
        0,
        "a lit read must not reach the tile executor"
    );
}

// Entry attributes: lookup and attrs must agree.

#[tokio::test]
async fn attrs_match_lookup_field_for_field_for_source_backed_nodes() {
    let f = Fixture::ample();

    let entry = f.fs.lookup(&region_dir(), DSF_NAME).await.unwrap();
    assert_eq!(entry.node, dsf_node());
    assert_eq!(entry.attrs.kind, NodeKind::RegularFile);

    // Source-backed attrs come from one metadata read on both paths, so they
    // are equal to the byte, times included.
    let direct = f.fs.attrs(&entry.node).await.unwrap();
    assert_eq!(entry.attrs, direct);
}

#[tokio::test]
async fn attrs_match_lookup_on_the_stable_fields_for_virtual_nodes() {
    let f = Fixture::ample();

    let entry = f.fs.lookup(&region_dir(), DDS_NAME).await.unwrap();
    assert_eq!(entry.node, dds_node());

    let direct = f.fs.attrs(&entry.node).await.unwrap();
    assert!(
        stable_fields_match(&entry.attrs, &direct),
        "lookup {entry:?} vs attrs {direct:?}"
    );
    assert_eq!(entry.attrs.size, f.core.virtual_dds_config().size());
}

#[tokio::test]
async fn a_lit_texture_reports_its_source_size_not_the_ortho_template() {
    let f = Fixture::ample();

    let entry = f.fs.lookup(&region_dir(), LIT_NAME).await.unwrap();
    assert_eq!(entry.node, lit_node());
    assert_eq!(entry.attrs.size, LIT_PAYLOAD_LEN as u64);
    assert_eq!(
        entry.attrs.blocks,
        (LIT_PAYLOAD_LEN as u64).div_ceil(u64::from(entry.attrs.blksize))
    );
    assert_ne!(entry.attrs.size, f.core.virtual_dds_config().size());
}

// Listing attrs are provisional for source-backed children (F21).

#[tokio::test]
async fn listing_reports_template_attrs_for_source_backed_children() {
    let f = Fixture::ample();

    let listing = f.fs.list_directory(&region_dir()).await.unwrap();
    let dsf = listing
        .iter()
        .find(|e| e.name == DSF_NAME)
        .expect("the DSF is listed");

    assert_eq!(dsf.entry.node, dsf_node());
    assert_eq!(dsf.entry.attrs.kind, NodeKind::RegularFile);
    // Provisional by design: the listing carries the virtual-template
    // attributes, not the file's 13 bytes on disk. Only a backend with a
    // readdirplus can upgrade them per entry, and that is backend-side code
    // with its own tests; the contract pins the template and this comment
    // says so.
    assert_eq!(dsf.entry.attrs.size, f.core.virtual_dds_config().size());
    assert_eq!(dsf.entry.attrs.perm, 0o444);
    assert_eq!(dsf.entry.attrs.nlink, 1);

    let notes = listing
        .iter()
        .find(|e| e.name == NOTES_NAME)
        .expect("the plain file is listed too");
    assert_eq!(notes.entry.node, notes_node());
}

// DSF road-light hints: the only end-to-end guard against a silent loss of
// road lights (F4).

#[tokio::test]
async fn lookup_and_open_of_a_real_dsf_report_the_tile_once_each() {
    let f = Fixture::ample();
    assert!(f.core.dsf_hints(), "the latch follows the source");

    let earth_nav = FsNode::directory(PathBuf::from("Earth nav data"));

    // Walking down reports nothing; the region directory is not a tile.
    let dir_entry =
        f.fs.lookup(&FsNode::root(), "Earth nav data")
            .await
            .unwrap();
    assert_eq!(dir_entry.node, earth_nav);
    let region_entry = f.fs.lookup(&earth_nav, "+30-120").await.unwrap();
    assert_eq!(region_entry.node, region_dir());
    assert!(f.lit.seen().is_empty());

    // The DSF's lookup reports its tile once...
    let dsf_entry = f.fs.lookup(&region_dir(), DSF_NAME).await.unwrap();
    assert_eq!(dsf_entry.node, dsf_node());
    assert_eq!(f.lit.seen(), vec![DSF_TILE]);

    // ...and the open reports it once more. A backend that routed lookups
    // and opens somewhere the core never sees would pass every other test
    // while road lights never appear.
    f.fs.open(&dsf_node()).unwrap();
    assert_eq!(f.lit.seen(), vec![DSF_TILE, DSF_TILE]);
}

#[tokio::test]
async fn non_dsf_paths_never_report() {
    let f = Fixture::ample();
    assert!(f.core.dsf_hints());

    f.fs.lookup(&FsNode::root(), "Earth nav data")
        .await
        .unwrap();
    let notes = f.fs.lookup(&region_dir(), NOTES_NAME).await.unwrap();
    f.fs.open(&notes.node).unwrap();
    let dds = f.fs.lookup(&region_dir(), DDS_NAME).await.unwrap();
    f.fs.open(&dds.node).unwrap();
    f.fs.read(&dsf_node(), 0, 0, 4096).await.unwrap();

    assert!(f.lit.seen().is_empty(), "only real DSFs report");
}

#[tokio::test]
async fn nothing_reports_when_the_lit_source_does_not_want_hints() {
    let f = Fixture::ample_without_hints();
    assert!(!f.core.dsf_hints());

    f.fs.lookup(&region_dir(), DSF_NAME).await.unwrap();
    f.fs.open(&dsf_node()).unwrap();

    assert!(f.lit.seen().is_empty());
}
