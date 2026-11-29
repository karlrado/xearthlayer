//! Live-mount tests for the mount seam — the mount is real and the reads
//! go through the kernel.
//!
//! These cover what unit and conformance tests cannot: a real mount, a real
//! unmount, and the OS mount table's verdict on both, driven through
//! `select_backend()` so whichever backend this host selects is the one
//! under proof. The suite was `tests/macfuse_smoke.rs` until the backend
//! split (`docs/dev/filesystem-backend-split.md`) made the seam the thing
//! under test; the macFUSE-specific cases (volume name, the `fskit` flag)
//! survive here as the macOS backend's cases, read through the same
//! mount-table parser `xearthlayer diagnostics` uses (#362).
//!
//! Every test is `#[ignore]`d: they mount. Run them through `make
//! live-fuse` (Linux: the `fuse3` package and `/dev/fuse) or `make
//! verify-macos` (macOS: macFUSE 5.3.3+ with the FSKit extension approved).
//! Both run them one at a time — each test mounts a volume, and overlapping
//! mounts confuse each other's mount-table assertions.
//!
//! macOS note: run from a GUI terminal. Through SSH the mount can fail with
//! `EPERM` from `sshd-keygen-wrapper`; grant the terminal Full Disk Access
//! (System Settings → Privacy & Security) if it does.
//!
//! One test directly:
//! ```text
//! cargo test -p xearthlayer --test fuse_smoke -- --ignored --nocapture \
//!     --test-threads=1 the_live_mount_serves_real_files_listings_and_generated_textures
//! ```

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use xearthlayer::coord::TileCoord;
use xearthlayer::executor::{DdsClient, DdsClientError, Priority};
use xearthlayer::manager::ORTHO_MOUNT_FOLDER;
use xearthlayer::ortho_union::OrthoUnionIndexBuilder;
use xearthlayer::runtime::{DdsResponse, JobRequest, RequestOrigin};
use xearthlayer::vfs::backend::{
    is_path_mounted, select_backend, FuseLimits, MountBackend, MountRequest, MountSession,
};
use xearthlayer::vfs::common::{OrthoUnionCore, UnionFilesystem};
use xearthlayer::vfs::EXPECTED_DDS_SIZE;

#[cfg(target_os = "macos")]
use xearthlayer::vfs::backend::{
    installed_macfuse_version, macfuse_mount_in, macos_mount_table, MacfuseMount,
};

/// How long a mount-table transition may take before the wait gives up.
/// Generous because it counts both backends' detach paths: fuse3's own
/// unmount thread, and fskitd's asynchronous teardown.
const MOUNT_TABLE_DEADLINE: Duration = Duration::from_secs(10);

/// Kernel limits for the test mounts; the production defaults, never a
/// stress value — this suite proves the mount, not the queue depth.
const TEST_FUSE_LIMITS: FuseLimits = FuseLimits {
    max_background: 12,
    congestion_threshold: 9,
};

const DSF_NAME: &str = "+33-119.dsf";
const DSF_CONTENT: &[u8] = b"fake dsf payload for the live mount suite";
const NOTES_NAME: &str = "notes.txt";

/// A DDS name the pattern in `vfs/filename.rs` accepts, naming nothing that
/// exists on disk: reading it through the mount must generate it.
const VIRTUAL_DDS_NAME: &str = "15_2412_ZL12.dds";

/// Answers every tile request from memory with one synthetic texture, and
/// counts the requests, so a test can tell a served tile from an empty one.
struct FakeDdsClient {
    tile: Bytes,
    served: AtomicU64,
}

impl FakeDdsClient {
    fn new() -> Self {
        // Right magic, right length, filler no placeholder byte pattern
        // produces.
        let mut tile = vec![0xA5u8; EXPECTED_DDS_SIZE];
        tile[..4].copy_from_slice(b"DDS ");
        FakeDdsClient {
            tile: Bytes::from(tile),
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

impl DdsClient for FakeDdsClient {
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
        _priority: Priority,
        _origin: RequestOrigin,
        _cancellation: CancellationToken,
    ) -> oneshot::Receiver<DdsResponse> {
        self.reply()
    }

    fn is_connected(&self) -> bool {
        true
    }
}

/// The fixture every test mounts: a patch source holding a real DSF and a
/// real file under `textures/`, a core wired to the fake DDS client, and a
/// mount point named after the production mount folder.
///
/// The `textures/` file is load-bearing, not scenery: a virtual DDS is
/// synthesized only under a directory the union index knows (F20), so the
/// source must really contain `textures/` for the generated-texture read to
/// be a test of synthesis rather than of ENOENT.
struct Fixture {
    backend: Box<dyn MountBackend>,
    dds_client: Arc<FakeDdsClient>,
    _patches: TempDir,
    _mount_root: TempDir,
    mountpoint: PathBuf,
    /// The path the OS mount table names the mount point by: canonicalized,
    /// because on macOS a `/var` tempdir is `/private/var` there.
    in_table: PathBuf,
}

impl Fixture {
    /// Build the source and select the backend; the mount point is prepared
    /// but nothing is mounted yet.
    fn new() -> Self {
        // One patch source folder under the patches dir: the scanner treats
        // each subdirectory as a source, and the union presents sources
        // merged at their roots — the folder name never appears in the mount.
        let patches = TempDir::new().expect("patches temp dir");
        let source = patches.path().join("TestPatch");
        let region_dir = source.join("Earth nav data/+30-120");
        std::fs::create_dir_all(&region_dir).expect("create region dir");
        std::fs::write(region_dir.join(DSF_NAME), DSF_CONTENT).expect("write DSF");
        let textures = source.join("textures");
        std::fs::create_dir_all(&textures).expect("create textures dir");
        std::fs::write(textures.join(NOTES_NAME), b"a real file under textures")
            .expect("write textures file");

        let backend = select_backend();
        let mount_root = TempDir::new().expect("mount root temp dir");
        let mountpoint = mount_root.path().join(ORTHO_MOUNT_FOLDER);
        backend
            .prepare_mountpoint(&mountpoint)
            .expect("backend prepares the mount point");
        let in_table = mountpoint
            .canonicalize()
            .expect("canonicalize the mount point");

        Fixture {
            backend,
            dds_client: Arc::new(FakeDdsClient::new()),
            _patches: patches,
            _mount_root: mount_root,
            mountpoint,
            in_table,
        }
    }

    /// Mount the fixture's core through the selected backend, waiting for
    /// nothing: the caller polls the mount table itself.
    async fn mount(&self) -> Box<dyn MountSession> {
        let index = OrthoUnionIndexBuilder::new()
            .with_patches_dir(self._patches.path())
            .build()
            .expect("build the fixture index");
        assert!(
            index.file_count() > 0,
            "the fixture index must see the patch files"
        );
        let client: Arc<dyn DdsClient> = self.dds_client.clone();
        let core = OrthoUnionCore::new(index, client, EXPECTED_DDS_SIZE);
        self.backend
            .mount(
                Arc::new(core) as Arc<dyn UnionFilesystem>,
                MountRequest {
                    mountpoint: self.mountpoint.clone(),
                    fuse_limits: TEST_FUSE_LIMITS,
                },
            )
            .await
            .expect("mount through the selected backend")
    }
}

/// Poll the OS mount table until it agrees with `mounted` about `path`.
///
/// Mounting reports after the mount exists; unmounting may not (fuse3's
/// unmount thread, fskitd's async detach), which is exactly why
/// [`MountSession::unmount`] must confirm for its own backends and the
/// F19 test below asserts the table is already clean without this poll.
async fn wait_for_mount_table(path: &Path, mounted: bool) {
    let deadline = Instant::now() + MOUNT_TABLE_DEADLINE;
    while is_path_mounted(path) != mounted {
        assert!(
            Instant::now() < deadline,
            "{} still {} the mount table after {:?}",
            path.display(),
            if mounted { "missing from" } else { "in" },
            MOUNT_TABLE_DEADLINE
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Prove the host can mount at all before a mount test spends its time in
/// the kernel: the FUSE device and the unprivileged mount helper (Linux),
/// or the installed macFUSE bundle (macOS, whose FSKit extension must also
/// be approved — see the module docs).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mount suite: probes this host's FUSE environment"]
async fn the_host_can_mount() {
    #[cfg(target_os = "linux")]
    {
        assert!(
            Path::new("/dev/fuse").exists(),
            "no /dev/fuse: run on a host with FUSE, with the fuse3 package installed"
        );
        let version = std::process::Command::new("fusermount3")
            .arg("--version")
            .output()
            .expect("fusermount3 must be installed (the fuse3 package) for unprivileged mounts");
        assert!(version.status.success(), "fusermount3 --version failed");
    }
    #[cfg(target_os = "macos")]
    {
        let version = installed_macfuse_version()
            .expect("macFUSE 5.3.3+ must be installed with its FSKit extension approved (\"macFUSE (local)\" under File System Extensions); see docs/macos.md");
        assert!(!version.is_empty(), "macFUSE version string is empty");
    }

    // The seam's one OS decision answers on this host, and the chosen
    // backend reports on a path it never mounted: an empty report, not a
    // panic — a backend's `describe` runs on the failure paths too.
    let report = select_backend().describe(Path::new("/"));
    let _ = report;
}

/// The mount's whole reason to exist, read through the live mount point: a
/// real file byte for byte, the merged directory listings, and a virtual
/// DDS that exists nowhere on disk — generated by the core's DDS client and
/// read back complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mount test: mounts and reads through the kernel"]
async fn the_live_mount_serves_real_files_listings_and_generated_textures() {
    let fixture = Fixture::new();
    let session = fixture.mount().await;
    wait_for_mount_table(&fixture.in_table, true).await;

    let dsf = std::fs::read(
        fixture
            .mountpoint
            .join("Earth nav data/+30-120")
            .join(DSF_NAME),
    )
    .expect("read the real DSF through the live mount");
    assert_eq!(
        dsf, DSF_CONTENT,
        "the real DSF must read back byte for byte"
    );

    let root: Vec<_> = std::fs::read_dir(&fixture.mountpoint)
        .expect("list the mount root")
        .map(|entry| entry.expect("root dir entry").file_name())
        .collect();
    assert!(
        root.iter().any(|name| name == "Earth nav data")
            && root.iter().any(|name| name == "textures"),
        "the root must list the merged sources, listed {root:?}"
    );

    // A nested listing of a fully scanned geospatial directory. `terrain/`
    // and `textures/` are deliberately not listable — the index holds them
    // empty and resolves their files lazily by name
    // (`ortho_union/parallel.rs` LAZY_DIRECTORIES), which is how X-Plane
    // uses them: it asks for names its `.ter` files name, never a listing.
    let region: Vec<_> = std::fs::read_dir(fixture.mountpoint.join("Earth nav data/+30-120"))
        .expect("list the region directory")
        .map(|entry| entry.expect("region dir entry").file_name())
        .collect();
    assert!(
        region.iter().any(|name| name == DSF_NAME),
        "the region directory must list the real DSF, listed {region:?}"
    );

    // Under `textures/`, both reads go by name — lookup, not listing.
    let notes = std::fs::read(fixture.mountpoint.join("textures").join(NOTES_NAME))
        .expect("read the real file under textures/ by name (lazy resolution)");
    assert!(
        !notes.is_empty(),
        "the real file under textures/ must read back"
    );

    let dds = std::fs::read(fixture.mountpoint.join("textures").join(VIRTUAL_DDS_NAME))
        .expect("read the virtual DDS through the live mount");
    assert_eq!(
        dds.len(),
        EXPECTED_DDS_SIZE,
        "the virtual file is sized by the DDS template"
    );
    assert_eq!(&dds[..4], b"DDS ", "the served bytes carry the DDS magic");
    assert_eq!(
        &dds[4..5],
        &[0xA5],
        "the served bytes are the client's tile, not a placeholder"
    );
    assert!(
        fixture.dds_client.served() >= 1,
        "the read must have gone through the core's DDS client"
    );

    session
        .unmount()
        .await
        .expect("unmount the test mount; the mount table must come clean");
}

/// F19 at the seam: a successful [`MountSession::unmount`] means the mount
/// table is *already* clean — no polling window, on any backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mount test: mounts and unmounts through the kernel"]
async fn an_unmounted_session_leaves_the_mount_table_clean() {
    let fixture = Fixture::new();
    let session = fixture.mount().await;
    wait_for_mount_table(&fixture.in_table, true).await;

    session
        .unmount()
        .await
        .expect("unmount reports the mount table clean");

    assert!(
        !is_path_mounted(&fixture.in_table),
        "{} is still in the mount table although unmount reported success (F19)",
        fixture.in_table.display()
    );
}

/// The trait's other promise: a session dropped without unmounting still
/// unmounts best-effort — Drop cannot report, so the outcome goes to the
/// logs and only the mount table can be asserted, within the deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mount test: mounts and relies on Drop to unmount"]
async fn a_dropped_session_still_unmounts() {
    let fixture = Fixture::new();
    let session = fixture.mount().await;
    wait_for_mount_table(&fixture.in_table, true).await;

    drop(session);

    wait_for_mount_table(&fixture.in_table, false).await;
}

/// The macOS backend's facts (#305, #362, #210), read through the same
/// mount-table parser diagnostics uses: the volume is named after its mount
/// folder — the production name, which the mount options turn into the
/// `volname` — and the table's `fskit` flag says macFUSE's FSKit extension
/// serves it, the only transport XEarthLayer mounts with.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mount test: mounts on macFUSE (FSKit)"]
async fn the_macos_volume_is_named_after_its_mount_point_folder_and_served_by_fskit() {
    let fixture = Fixture::new();
    let session = fixture.mount().await;
    wait_for_mount_table(&fixture.in_table, true).await;

    let name = volume_name(&fixture.mountpoint);
    let served = served_by(&fixture.in_table);

    session
        .unmount()
        .await
        .expect("unmount the test mount; the mount table must come clean");
    wait_for_mount_table(&fixture.in_table, false).await;

    assert_fskit_mount(&fixture.in_table, served);
    assert_eq!(
        name, ORTHO_MOUNT_FOLDER,
        "the volume name is derived from the mount folder name"
    );
}

#[cfg(target_os = "macos")]
fn served_by(dir: &Path) -> Option<MacfuseMount> {
    let table = macos_mount_table().expect("run mount");
    macfuse_mount_in(&table, &dir.to_string_lossy())
}

#[cfg(target_os = "macos")]
fn assert_fskit_mount(dir: &Path, served: Option<MacfuseMount>) {
    let served = served.unwrap_or_else(|| {
        panic!(
            "{} is not a macFUSE volume in the mount table",
            dir.display()
        )
    });
    assert!(served.fskit, "not an FSKit mount: {served:?}");
}

/// The volume name of the mounted filesystem at `path`, via `getattrlist`.
#[cfg(target_os = "macos")]
fn volume_name(path: &Path) -> String {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_NAME,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buf = [0u8; 1024];
    let rc = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut request as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
        )
    };
    assert_eq!(rc, 0, "getattrlist: {}", std::io::Error::last_os_error());

    // The returned attrlist buffer is an i32 offset from the start of the
    // data area, followed by the name; the data area begins after that
    // 4-byte offset field.
    const REF_AT: usize = 4;
    let offset = i32::from_ne_bytes(buf[REF_AT..REF_AT + 4].try_into().unwrap()) as usize;
    let name = &buf[REF_AT + offset..];
    CStr::from_bytes_until_nul(name)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}
