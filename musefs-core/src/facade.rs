use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use musefs_db::Db;
use musefs_db::convert::usize_from;

use crate::db_pool::DbPool;
use crate::error::{CoreError, Result};
use crate::freshness::BackingStamp;
use crate::reader::{HeaderCache, ResolvedFile, read_at_into, read_at_with_file_into};
use crate::template::Template;
use crate::tree::{InodeAllocator, NodeKind, VirtualTree, track_of_inode};

use folder_times::FolderTimes;

/// How the mount serves file *contents*. The virtual tree is identical either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Splice a freshly synthesized metadata region in front of the backing audio.
    Synthesis,
    /// Pure passthrough: serve the original backing file bytes unchanged.
    /// Where the kernel supports FUSE passthrough (6.9+) and the daemon holds
    /// CAP_SYS_ADMIN (the kernel gates backing-fd registration), reads are
    /// served directly from the backing fd registered at open — open-time
    /// validation only: a handle held across a backing-file replacement keeps
    /// serving the inode it opened (plain POSIX fd semantics); new opens
    /// re-resolve. Without the capability, reads fall back to the daemon.
    StructureOnly,
}

/// Per-mount configuration for rendering the virtual hierarchy.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // independent mount toggles, not a state machine
#[non_exhaustive]
pub struct MountConfig {
    pub template: String,
    pub fallbacks: BTreeMap<String, String>,
    pub default_fallback: String,
    pub mode: Mode,
    /// Minimum time between `data_version` polls; a metadata-op storm within this
    /// window skips the poll entirely. `Duration::ZERO` disables debouncing.
    pub poll_interval: std::time::Duration,
    /// Compare filenames case-insensitively (dirs merge, files disambiguate).
    /// Set by the CLI (`--case-insensitive`), default true on macOS.
    pub case_insensitive: bool,
    /// Global read-ahead RAM envelope in bytes. `0` disables read-ahead.
    pub read_ahead_budget: u64,
    /// Enable Phase-2 background prefetch threads. Off by default: Phase-1 read
    /// amplification carries the read-ahead win on local and low-latency backing,
    /// where the threads only re-read the stream speculatively (#255). They pay
    /// for themselves once per-read latency is high enough for the overlap to
    /// hide something — ~30% on a 200 ms-RTT NFS mount, measured after the
    /// prefetch amplification bug was fixed (#671).
    pub read_ahead_prefetch: bool,
    /// Drop a track from the mount when a top-level template field is unresolved,
    /// instead of substituting `default_fallback`. Per-field fallback chains and
    /// `[...]` sections are unaffected. Set by the CLI (`--skip-on-missing`).
    pub skip_on_missing: bool,
    /// Serve `getattr` straight from the size cache on a hit, skipping the
    /// backing re-stat that would otherwise catch an on-disk change made
    /// without a `content_version` bump (#279). Off by default; set by the CLI
    /// (`--trust-backing-mtime`) for high-latency backings, where that stat is
    /// a network round trip or a head seek paid once per track per traversal,
    /// on every traversal after the first (#668).
    ///
    /// Scoped to `getattr` alone: `open` and the read paths validate
    /// unconditionally, so a changed backing is still caught before musefs
    /// serves any byte of it and the `BackingChanged` guarantee is untouched.
    /// Reads the kernel answers without musefs are outside that either way: a
    /// `StructureOnly` passthrough handle is validated at `open` only, and pages
    /// cached under `--keep-cache` never reach the read path.
    /// What the flag
    /// trades away is the freshness of the size and mtime a `stat` reports
    /// between the change and the next `open`.
    pub trust_backing_mtime: bool,
}

/// What `musefs mount` does with no flags, so code outside this crate — which
/// cannot build a `#[non_exhaustive]` struct with a literal — starts from the
/// CLI's behaviour and assigns only what it changes. `musefs-cli` pins the two
/// together in a test, so they cannot drift.
impl Default for MountConfig {
    fn default() -> Self {
        Self {
            template: "$albumartist/$album/$title".to_string(),
            fallbacks: BTreeMap::new(),
            default_fallback: "Unknown".to_string(),
            mode: Mode::Synthesis,
            poll_interval: std::time::Duration::from_secs(1),
            case_insensitive: cfg!(target_os = "macos"),
            read_ahead_budget: 64 * 1024 * 1024,
            read_ahead_prefetch: false,
            skip_on_missing: false,
            trust_backing_mtime: false,
        }
    }
}

/// The modification time of a node that has one, and everything needed to
/// render it as an OS timestamp.
///
/// `secs` is the whole second the mount advertises: the later of the backing
/// file's second and the row's `updated_at`, because a metadata edit changes
/// the synthesized bytes without touching the backing file. It may be negative
/// — a pre-epoch backing file is legitimate (an archival rip, a restored
/// backup, anything whose mtime came from the original media), and the store
/// stopped refusing one in v4 (#696).
///
/// `content_version` rides alongside because whole seconds are not enough
/// (#725). Every trigger stamps `updated_at` with `strftime('%s','now')`, so
/// two metadata edits inside one wall-clock second expose the same
/// `(size, mtime)` whenever they happen to synthesize to the same length —
/// which same-length tag rewrites routinely do. Worse, `max` means a backing
/// mtime in the future masks *every* edit for as long as the skew lasts.
/// musefs itself is unaffected: every internal cache keys on `content_version`.
/// What breaks is the contract presented outward, to the size-plus-mtime change
/// detectors — rsync without `--checksum`, Syncthing, media scanners.
///
/// The fix is not a second stored column. `content_version` is already the
/// store's monotonic counter for exactly this question, so the mount derives
/// the sub-second part from it rather than recording a nanosecond nobody wrote.
/// Nothing in the store claims to hold nanoseconds; the precision appears only
/// where a timestamp does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualMtime {
    pub secs: i64,
    pub content_version: i64,
}

impl VirtualMtime {
    /// The nanoseconds this timestamp reports: `content_version`, folded into
    /// the sub-second range.
    ///
    /// Not a duration, and not claiming to be one — it is a change counter in
    /// the only field a `stat` has left to carry one. What it has to do is
    /// *differ* whenever the synthesized bytes differ, which it does for every
    /// bump; the value itself means nothing else.
    ///
    /// `rem_euclid` rather than `%` so the result is non-negative for any input
    /// — the column's `CHECK` forbids a negative `content_version`, but a
    /// reader that trusted that and was wrong would produce a `tv_nsec` the
    /// kernel rejects rather than a wrong-but-valid one. Two versions one
    /// billion apart collide; at that point the second has almost certainly
    /// moved, and nothing is worse off than before this existed.
    #[must_use]
    pub fn nanos(&self) -> u32 {
        const NANOS_PER_SEC: i64 = 1_000_000_000;
        u32::try_from(self.content_version.rem_euclid(NANOS_PER_SEC))
            .expect("rem_euclid by 1e9 is in 0..1e9, which fits a u32")
    }
}

/// Attributes the FUSE layer maps onto `fuser::FileAttr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub inode: u64,
    pub is_dir: bool,
    pub size: u64,
    /// `None` for a synthetic node — a virtual directory, which has no row. Its time
    /// is [`Musefs::folder_time`].
    ///
    /// This used to be a bare `i64` where `0` meant both "synthetic" and "the
    /// Unix epoch", and the FUSE layer substituted the mount time for anything
    /// `<= 0` (#696). That made a legitimate epoch-zero file wrong, and made
    /// every pre-epoch file wrong the moment the store stopped refusing one.
    pub mtime: Option<VirtualMtime>,
}

/// One pinned generation of the virtual tree, handed out by
/// [`Musefs::tree_snapshot`]. Holding it keeps that generation alive, so every
/// read taken through it describes the same tree even if a refresh publishes a
/// newer one meanwhile.
///
/// Its [`generation`](TreeSnapshot::generation) is a cache key that needs no snapshot to
/// stay valid: the FUSE layer keys shared `readdir` listings on it, so handles
/// opened on one directory at one generation collapse onto a single listing
/// instead of one copy each (#675).
#[derive(Clone)]
pub struct TreeSnapshot(Arc<PublishedTree>);

/// A virtual tree as [`Musefs`] publishes it: the tree, where it falls in the order of
/// publication, and when its folders last changed.
///
/// Those two sit beside the tree rather than in it because they are no part
/// of what the tree *is*: two builds of the same store compare equal, and must.
struct PublishedTree {
    generation: u64,
    tree: VirtualTree,
    folder_times: FolderTimes,
    _counted: Counted,
}

/// Adds one to a count for as long as it lives.
struct Counted(Arc<AtomicU64>);

impl Counted {
    fn new(count: &Arc<AtomicU64>) -> Counted {
        count.fetch_add(1, Ordering::Relaxed);
        Counted(Arc::clone(count))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl std::ops::Deref for PublishedTree {
    type Target = VirtualTree;

    fn deref(&self) -> &VirtualTree {
        &self.tree
    }
}

/// Something a kernel may have cached that a refresh made untrue.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Invalidation {
    /// What this file serves has changed, or it is gone: its pages and attributes.
    File { inode: u64 },
    /// This entry of the folder `parent` is gone, or is another file or folder now.
    Name { parent: u64, name: Arc<str> },
    /// The entries of this folder have changed, and with them its time: its attributes.
    Folder { inode: u64 },
}

impl TreeSnapshot {
    /// The child of `parent` that `name` finds, and whether that is the name it is
    /// listed under. On a case-insensitive mount other spellings find it too, and a
    /// refresh reports only the listed one when the name goes ([`Invalidation::Name`]),
    /// so no other may be cached.
    pub fn lookup(&self, parent: u64, name: &str) -> Option<(u64, bool)> {
        let child = self.0.lookup(parent, name)?;
        Some((child, self.0.lists(parent, name, child)))
    }

    /// Whether `parent` lists `child` as `name`.
    pub fn lists(&self, parent: u64, name: &str, child: u64) -> bool {
        self.0.lists(parent, name, child)
    }

    /// Where the pinned generation falls in the order of publication: every
    /// tree a refresh publishes has a higher one than every tree before it, and
    /// clones of one snapshot agree.
    ///
    /// No number is used twice, so it says which tree something was made from without
    /// keeping that tree (#864). And the FUSE layer needs the order: a worker that
    /// loaded its snapshot just before a refresh must not be able to pass that
    /// older generation off as the current one.
    pub fn generation(&self) -> u64 {
        self.0.generation
    }

    /// The parent inode of `inode` (root's parent is itself), from this
    /// generation.
    pub fn parent(&self, inode: u64) -> Option<u64> {
        self.0.parent(inode)
    }

    /// Directory entries as `(name, child_inode, is_dir)`, from this generation.
    pub fn readdir(&self, inode: u64) -> Result<Vec<(String, u64, bool)>> {
        let children = match self.0.children(inode) {
            Some(children) => children,
            // Only directories have a children map; tell apart a known
            // non-directory (ENOTDIR) from an unknown inode (ENOENT).
            None if self.0.node(inode).is_some() => return Err(CoreError::NotADir(inode)),
            None => return Err(CoreError::NoEntry(inode)),
        };
        Ok(children
            .map(|(name, child)| (name.to_owned(), child, self.0.is_dir(child)))
            .collect())
    }
}

/// What a handle reads by: the layout, the file it was made for, and the `layout_gen` it
/// was resolved in, which is the value from *before* the resolve, so that a refresh in
/// between leaves it behind and the next read resolves again. The three are one value
/// because reads of a handle run at the same time. Kept apart, a slow one could put its
/// old layout under the generation that a faster one had just recorded for the new, or
/// read the old file by the new layout.
struct HeldLayout {
    generation: u64,
    resolved: Arc<ResolvedFile>,
    backing: Arc<HeldBacking>,
}

struct Handle {
    track_id: i64,
    layout: arc_swap::ArcSwap<HeldLayout>,
}

/// A backing file that a handle has open, and everything that was read from it ahead of
/// time. The windows are keyed by offset alone, so they stay with the file that they came
/// from.
struct HeldBacking {
    file: Arc<std::fs::File>,
    readahead: Arc<Mutex<crate::readahead::ReadAhead>>,
    registered: AtomicBool,
    epoch: Arc<AtomicU64>,
    /// Absolute backing offset through which prefetch jobs were already
    /// dispatched, so a sequential stream does not re-request buffered windows.
    prefetched_upto: AtomicU64,
    /// Shared so the read-ahead pool registration is cleaned up on the FINAL drop, not
    /// eagerly in `release_handle`. A read that races a release holds this, so the buffer
    /// (and its budget charge) stays alive until that read finishes; deregistering here,
    /// keyed by the buffer's address, then frees exactly that stream's charge with no leak
    /// or reuse.
    pool: Arc<crate::readahead::ReadAheadPool>,
}

impl HeldBacking {
    /// Open the file that `resolved` describes, and see that it is the one.
    fn open(
        resolved: &ResolvedFile,
        pool: &Arc<crate::readahead::ReadAheadPool>,
    ) -> Result<Arc<HeldBacking>> {
        crate::metrics::on_open();
        // Opens the semi-trusted DB path verbatim — see the trust-boundary note
        // on `ResolvedFile::backing_path` in `HeaderCache::build` (#551).
        let file = crate::freshness::open_backing(&resolved.backing_path)
            .map_err(|e| CoreError::backing_io(&resolved.backing_path, e))?;
        validate_opened_backing(&file, resolved)?;
        Ok(Arc::new(HeldBacking {
            file: Arc::new(file),
            readahead: Arc::new(Mutex::new(crate::readahead::ReadAhead::new(
                pool.per_stream_cap(),
            ))),
            registered: AtomicBool::new(false),
            epoch: Arc::new(AtomicU64::new(0)),
            prefetched_upto: AtomicU64::new(0),
            pool: Arc::clone(pool),
        }))
    }

    /// Stable pool key for this read-ahead buffer: its heap address,
    /// unique for the buffer's lifetime (this holds the `Arc`, so the
    /// address can't be reused while still registered).
    fn pool_key(&self) -> usize {
        Arc::as_ptr(&self.readahead) as usize
    }
}

impl Handle {
    /// Publish a freshly resolved layout for this handle's reads, resolved in
    /// `generation`.
    ///
    /// The open file goes on being used as it is only if the row still says what it said of
    /// it: the same path, stamp and checksums. A retag changes none of the three, and keeps
    /// the file and what was read ahead of it. Otherwise the file at the path is opened and
    /// checked, as for a new handle, and the two are compared:
    ///
    /// - If they are one file, it was rewritten in place, moved, or only looked at again.
    ///   The handle goes on with it, and without the windows, which are old ([#837],
    ///   [#830]).
    /// - If another file has taken its place, the handle fails until it is closed. To go
    ///   over to the new one would give a program that is copying the file the first half of
    ///   one and the second half of the other. The stamp cannot always tell that this
    ///   happened: where a filesystem keeps no inodes none is recorded, and two files can
    ///   agree on everything else. Two files that are both open can always be told apart.
    ///
    /// `drifted` says that a read has just found the open file to be another than its
    /// layout describes, so it is compared whatever the row says.
    ///
    /// `!=` rather than `matches_live`, since neither side is a live stat.
    ///
    /// [#830]: https://github.com/Sohex/musefs/issues/830
    /// [#837]: https://github.com/Sohex/musefs/issues/837
    fn publish(
        &self,
        generation: u64,
        fresh: Arc<ResolvedFile>,
        drifted: bool,
    ) -> Result<Arc<HeldLayout>> {
        let layout = self.layout.load();
        let held = &layout.resolved;
        let backing = if drifted
            || held.stamp != fresh.stamp
            || held.checksums != fresh.checksums
            || held.backing_path != fresh.backing_path
        {
            let now = HeldBacking::open(&fresh, &layout.backing.pool)?;
            let same = is_same_file(&layout.backing.file, &now.file)
                .map_err(|e| CoreError::backing_io(&fresh.backing_path, e))?;
            if !same {
                return Err(CoreError::BackingChanged(fresh.backing_path.clone()));
            }
            now
        } else {
            Arc::clone(&layout.backing)
        };
        let fresh = Arc::new(HeldLayout {
            generation,
            resolved: fresh,
            backing,
        });
        self.layout.store(Arc::clone(&fresh));
        Ok(fresh)
    }
}

impl Drop for HeldBacking {
    fn drop(&mut self) {
        // Runs with the last use of the file, which can be a read in flight that
        // re-registered the buffer after a release, so the budget never leaks. A prefetch
        // can still be under way, and what it brings must not be counted once the pool has
        // forgotten the buffer (#867).
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.pool.deregister(self.pool_key());
    }
}

/// The backing file of a handle that [`Musefs::detach_handle`] took out of the table, to be
/// dropped. Nothing else of the handle is in it, for it may have to wait: a header can take
/// megabytes, and hundreds of files can be waiting to be closed.
#[must_use = "dropping it here closes the file here"]
pub struct DetachedHandle(#[expect(dead_code, reason = "held to be dropped")] Arc<std::fs::File>);

/// An owned view of an open handle's backing fd, for FUSE passthrough
/// registration. Keeps the file open by itself, so the fd outlives a concurrent
/// slab removal while the registration ioctl is in flight.
pub struct PassthroughFd(Arc<std::fs::File>);

impl std::os::fd::AsFd for PassthroughFd {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A cached file size/attr entry: validated at `content_version`, plus the
/// backing-file stamp it was built from so `getattr` can re-stat on a hit and
/// catch an on-disk backing change that left `content_version` untouched (#279),
/// and can tell a re-stamped row from a live one (#679).
#[derive(Clone, Copy)]
struct SizeEntry {
    content_version: i64,
    total_len: u64,
    /// The timestamp the cached attrs report — both halves, so a hit cannot
    /// rebuild one from a stale copy of the other.
    mtime: VirtualMtime,
    /// The stamp to hold the file to, and the row's own; see [`ResolvedFile`].
    stamp: BackingStamp,
    row_stamp: BackingStamp,
}

// Runs between a read acquiring its backing bytes and validating the backing
// file, on both read paths (#682). Thread-local: a read under test runs on the
// test's own thread.
#[cfg(test)]
thread_local! {
    static AFTER_BACKING_READ: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub(crate) fn fire_after_backing_read() {
    AFTER_BACKING_READ.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f();
        }
    });
}
#[cfg(test)]
pub(crate) fn set_after_backing_read_hook(f: impl FnMut() + 'static) {
    AFTER_BACKING_READ.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}
#[cfg(test)]
pub(crate) fn clear_after_backing_read_hook() {
    AFTER_BACKING_READ.with(|h| *h.borrow_mut() = None);
}

/// Whether two open files are one. While a file is open its inode is not given to another,
/// also where inodes mean nothing after a remount. A filesystem that has no numbers at all
/// reports 0, which is no answer, and counts as a no.
fn is_same_file(a: &std::fs::File, b: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok(a.ino() != 0 && (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn validate_opened_backing(file: &std::fs::File, resolved: &ResolvedFile) -> Result<()> {
    let meta = file
        .metadata()
        .map_err(|e| CoreError::backing_io(&resolved.backing_path, e))?;
    if !resolved
        .stamp
        .matches_live(&BackingStamp::from_metadata(&meta))
    {
        return Err(CoreError::BackingChanged(resolved.backing_path.clone()));
    }
    Ok(())
}

/// The composed read-only filesystem: the store, the rendered tree, and the
/// lazy synthesis cache. All methods take `&self`; the tree is swapped
/// atomically on refresh, the cache is internally sharded (each shard mutex-guarded),
/// and the data-version stamp is atomic. This makes `Musefs` `Sync`, so the FUSE
/// layer can later share it across a worker pool.
pub struct Musefs {
    pool: DbPool,
    config: MountConfig,
    /// Compiled once from `config.template`; rendering never re-parses.
    template: Template,
    tree: ArcSwap<PublishedTree>,
    /// How many trees are in memory: this one, and older ones that something still uses.
    trees: Arc<AtomicU64>,
    cache: HeaderCache,
    last_data_version: AtomicI64,
    /// Moved by every refresh that found a change, before it has the kernel drop
    /// anything (see `retire_and_notify`). Open handles stamp their `generation` with
    /// the current value at `open_handle` and re-resolve when this one moves ahead of
    /// theirs, so a held handle cannot serve a layout the refresh has retired.
    layout_gen: AtomicU64,
    /// Moved by the same refresh once it is over, notifications and all. This is the
    /// one that telemetry reports, so whoever waits for a refresh waits for all of it.
    refresh_gen: AtomicU64,
    handles: sharded_slab::Slab<Arc<Handle>>,
    readahead_pool: Arc<crate::readahead::ReadAheadPool>,
    prefetch: Option<crate::readahead::PrefetchWorkers>,

    /// Live count of entries in `handles` (telemetry: `sharded_slab` has no O(1)
    /// `len()`). Incremented only on a successful slab insert, decremented only on
    /// a successful remove, so it tracks slab occupancy exactly (#394).
    handles_open: std::sync::atomic::AtomicUsize,
    /// `SizeEntry` keyed by track id. Tiny entries, effectively unbounded; serves
    /// getattr/lookup without a backing stat or full synthesis. Self-invalidates on
    /// a content_version change.
    size_cache: dashmap::DashMap<i64, SizeEntry>,
    /// Timestamp of the last `data_version` poll; gated by `poll_interval`.
    last_poll: Mutex<std::time::Instant>,
    /// How and when the last look for edits ended: what [`Musefs::until_next_look`] goes by,
    /// and what keeps requests from trying a failed one again in a tight loop.
    last_look: Mutex<refresh::LastLook>,
    /// Minimum time between `data_version` polls (`Duration::ZERO` disables debouncing).
    poll_interval: std::time::Duration,
    refresh_retry_backoff: std::time::Duration,
    /// Single-flight guard: only the thread that flips this `false → true`
    /// performs the rebuild; concurrent callers see it set and return immediately.
    refreshing: AtomicBool,
    /// Persistent inode allocator: carries stable inodes across tree rebuilds.
    inodes: Mutex<InodeAllocator>,
    /// Last-seen render state per track, snapshotted on each rebuild. Drives the
    /// incremental change diff and the `on_changed` cache-invalidation callbacks.
    snapshot: Mutex<refresh::Snapshot>,
    /// What refreshes have changed and not yet reported. Empty but during a refresh, and
    /// after one that a panic cut short.
    undelivered: Mutex<std::collections::VecDeque<Invalidation>>,
    force_rebuild_error: AtomicBool,
    /// Forces the poll `data_version` read to fail, so a test can exercise the
    /// read-error backoff stamp without a really-broken poll connection (#369).
    force_poll_read_error: AtomicBool,
    /// Has the read of the changelog's last number fail, before the full rebuild after a gap.
    #[cfg(test)]
    force_gap_read_error: AtomicBool,
    force_apply_fail: AtomicBool,
    /// Forces the next N binary-tag `content_version` guard checks in
    /// `read_into` to report a stale layout, simulating a writer committing to
    /// the same track on every retry. Lets a test pin the exact retry bound
    /// without racing a real concurrent writer (the mismatch window is too
    /// narrow to hit deterministically). Counts down; 0 disables. Test-only:
    /// the field and its hot-path check are absent from release builds.
    #[cfg(test)]
    force_version_mismatch: AtomicU64,
    /// Polls that took the changelog-gap full-rebuild path (observability for
    /// tests: incremental vs gap is invisible in the resulting tree).
    gap_fallbacks: AtomicU64,
    /// Set when a poisoned VFS-state lock is recovered; the next `poll_refresh`
    /// forces a full rebuild from the DB and clears it (#96).
    needs_rebuild: AtomicBool,
    /// Changelog watermark: the highest `seq` consumed by a successful refresh.
    /// Drives the O(changed) changelog path in `rebuild_incremental`.
    last_seq: AtomicI64,
}

/// A FUSE file handle: the sharded-slab key offset by one, so the wire value
/// is never 0 (`0` on the wire means "no handle" — `read` falls back to inode
/// resolution).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fh(NonZeroU64);

impl Fh {
    /// Sole site of the `+1`: slab key → wire-safe non-zero handle.
    /// `NonZeroU64::MIN.saturating_add` is panic-free, overflow-proof, and
    /// non-zero by construction.
    fn from_slab_key(key: usize) -> Fh {
        Fh(NonZeroU64::MIN.saturating_add(key as u64))
    }

    /// Sole site of the `-1`: handle → slab key.
    fn slab_key(self) -> usize {
        usize_from(self.0.get() - 1)
    }

    /// The raw wire value handed to the kernel.
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

/// Wire → type, for the FUSE layer's boundary conversion.
impl From<NonZeroU64> for Fh {
    fn from(raw: NonZeroU64) -> Fh {
        Fh(raw)
    }
}

/// Map a `sharded_slab::Slab` insert result to a file handle. `None` means the
/// slab is at capacity, surfaced as an explicit error rather than a panic.
fn fh_from_key(key: Option<usize>) -> Result<Fh> {
    key.map(Fh::from_slab_key).ok_or(CoreError::HandleTableFull)
}

impl Musefs {
    pub fn open(db: Db, config: MountConfig) -> Result<Musefs> {
        let mut alloc = InodeAllocator::new(config.case_insensitive);
        // Capture both freshness stamps BEFORE the build: a write landing during
        // build_full then leaves data_version > stamp (the first poll triggers)
        // and seq > watermark (the changelog replays it) — at worst one redundant
        // refresh. Stamping after the build could record the writer's
        // data_version/seq against a tree that predates it: a permanently missed
        // update, since the next poll would see both stamps as current.
        let last_data_version = db.data_version()?;
        let last_seq = db.changelog_since(i64::MAX)?.max_seq;
        let template = Template::parse(&config.template)?;
        let (tree, snapshot) = Self::build_full(&db, &template, &config, &mut alloc)?;
        let poll_interval = config.poll_interval;
        let read_ahead_budget = config.read_ahead_budget;
        let read_ahead_prefetch = config.read_ahead_prefetch;
        let trees = Arc::default();
        Ok(Musefs {
            cache: HeaderCache::new(config.mode),
            last_data_version: AtomicI64::new(last_data_version),
            layout_gen: AtomicU64::new(0),
            refresh_gen: AtomicU64::new(0),
            tree: ArcSwap::from_pointee(PublishedTree {
                generation: 0,
                tree,
                folder_times: FolderTimes::new(std::time::SystemTime::now()),
                _counted: Counted::new(&trees),
            }),
            trees,
            pool: DbPool::new(db)?,
            config,
            template,
            handles: sharded_slab::Slab::new(),
            readahead_pool: Arc::new(crate::readahead::ReadAheadPool::new(read_ahead_budget)),
            // Phase 2 (background prefetch threads) runs only when read-ahead is
            // on AND explicitly opted in. Off by default: on local and
            // low-latency backing, Phase-1 amplification carries the whole win
            // and the threads only re-read the stream speculatively (#255). They
            // earn their keep on high-latency network backing — ~30% on a
            // 200 ms-RTT NFS mount, once the prefetcher stopped amplifying
            // (#671).
            prefetch: if read_ahead_budget > 0 && read_ahead_prefetch {
                Some(crate::readahead::PrefetchWorkers::new(2))
            } else {
                None
            },
            handles_open: std::sync::atomic::AtomicUsize::new(0),
            size_cache: dashmap::DashMap::new(),
            last_poll: Mutex::new(std::time::Instant::now()),
            last_look: Mutex::new(refresh::LastLook::now(false)),
            poll_interval,
            refresh_retry_backoff: refresh::retry_backoff_for(poll_interval),
            refreshing: AtomicBool::new(false),
            inodes: Mutex::new(alloc),
            snapshot: Mutex::new(snapshot),
            undelivered: Mutex::default(),
            force_rebuild_error: AtomicBool::new(false),
            force_poll_read_error: AtomicBool::new(false),
            #[cfg(test)]
            force_gap_read_error: AtomicBool::new(false),
            force_apply_fail: AtomicBool::new(false),
            #[cfg(test)]
            force_version_mismatch: AtomicU64::new(0),
            gap_fallbacks: AtomicU64::new(0),
            needs_rebuild: AtomicBool::new(false),
            last_seq: AtomicI64::new(last_seq),
        })
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Option<u64> {
        self.tree.load().lookup(parent, name)
    }

    /// The parent inode of `inode` (root's parent is itself). Forwards to the tree.
    /// Test scaffolding (#710): the FUSE layer asks a pinned `TreeSnapshot`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn parent(&self, inode: u64) -> Option<u64> {
        self.tree.load().parent(inode)
    }

    /// Pin the current virtual-tree generation, so a caller that needs several
    /// reads to agree with one another — a directory's children and its parent,
    /// say — takes them from one view instead of racing a refresh between two
    /// `ArcSwap` loads. See [`TreeSnapshot`].
    pub fn tree_snapshot(&self) -> TreeSnapshot {
        TreeSnapshot(self.tree.load_full())
    }

    /// When this mount was opened.
    pub fn mounted_at(&self) -> std::time::SystemTime {
        self.tree.load().folder_times.mounted
    }

    /// When the entries of the folder `inode` last changed: when the mount was opened, if
    /// they have not since.
    pub fn folder_time(&self, inode: u64) -> std::time::SystemTime {
        self.tree.load().folder_times.of(inode)
    }

    /// Publish `tree` as the next generation, in which the entries of `changed_folders` are
    /// not those of the one before. Callers are serialized — every
    /// publish runs inside a refresh, and refreshes never overlap — so reading
    /// the current generation and storing its successor cannot interleave with
    /// another publish, and generations strictly increase.
    fn publish_tree(&self, tree: VirtualTree, changed_folders: &[u64]) {
        let old = self.tree.load();
        let now = std::time::SystemTime::now();
        self.tree.store(Arc::new(PublishedTree {
            generation: old.generation + 1,
            folder_times: old.folder_times.after_change(changed_folders, &tree, now),
            tree,
            _counted: Counted::new(&self.trees),
        }));
    }

    /// The layout of a track, from the header cache or for it.
    fn resolve(&self, db: &Db<impl Sized>, track_id: i64) -> Result<Arc<ResolvedFile>> {
        let resolved = self.cache.resolve(db, track_id)?;
        self.uncache_if_gone(track_id);
        Ok(resolved)
    }

    /// To be called after putting something of a track in a cache. A refresh takes what is
    /// gone out of the caches, once, after it has published the tree. If the track was
    /// deleted while this was being worked out, that has happened already, and nothing
    /// would look for the entry again (#867).
    fn uncache_if_gone(&self, track_id: i64) {
        if self.tree.load().inode_of_track(track_id).is_none() {
            self.cache.remove(track_id);
            self.size_cache.remove(&track_id);
        }
    }

    /// Does this mount fold case ([`MountConfig::case_insensitive`])?
    pub fn folds_case(&self) -> bool {
        self.config.case_insensitive
    }

    /// The attributes of a folder or a file. A file that `skip_on_missing` has hidden
    /// still has some: one that is open is still read, and the kernel asks for its size
    /// first, by inode alone.
    pub fn getattr(&self, inode: u64) -> Result<Attr> {
        let track_id = {
            let tree = self.tree.load();
            match tree.node(inode) {
                None => self.hidden_track(inode).ok_or(CoreError::NoEntry(inode))?,
                Some(node) => match &node.kind {
                    NodeKind::Dir => {
                        return Ok(Attr {
                            inode,
                            is_dir: true,
                            size: 0,
                            // Synthetic: no row. See `folder_time`.
                            mtime: None,
                        });
                    }
                    NodeKind::File { track_id } => *track_id,
                },
            }
        };
        // The whole timestamp travels with the size, because the mount reports
        // its sub-second part from the store's change counter (#725) and the two
        // halves are only meaningful together — `resolve` derives them side by
        // side, per mount mode.
        let (size, mtime) = self.pool.with(|db| {
            // Cheap, indexed: the row's identity columns drive lazy invalidation.
            // Only what the validation needs — no full-row materialization.
            let identity = db
                .track_identity(track_id)?
                .ok_or(CoreError::TrackNotFound(track_id))?;
            // `.map(|e| *e)` copies the SizeEntry (Copy) so the shard Ref drops
            // before the miss-path insert below — same key → same shard, and
            // holding the Ref across the re-lock would deadlock.
            if let Some(e) = self.size_cache.get(&track_id).map(|e| *e)
                && e.content_version == identity.content_version
                // The backing-source axis too, not just the content one. A scan
                // that retargets the row — onto a moved file, or onto the same
                // path with a fresh stamp — rewrites the stamp and deliberately
                // leaves content_version alone, and the hit below validates the
                // live file against the stamp the entry was built from. Taking
                // such a hit would compare the file to a superseded stamp and
                // fail forever (#679). The row's path needs no comparison of its
                // own: the re-stat below reads the live path, and an entry
                // agreeing on both versions describes the same bytes wherever
                // they now live.
                // `==` and not `matches_live`: both sides are stored stamps read
                // from this store, so an unrecorded inode on one is a real
                // difference from a recorded one rather than a field with
                // nothing to say. The sentinel rule is for stored-vs-live only.
                && e.row_stamp == BackingStamp::from_identity(&identity)
            {
                // Hit. `--trust-backing-mtime` takes the cached attrs as-is and
                // skips the re-stat below, for backings where that stat is a
                // network round trip rather than a microsecond (#668). The
                // opt-out stops here: the miss path below still stats, and so do
                // `open` and the read paths, so musefs serves no byte of a
                // changed backing file. Reads the kernel answers itself never
                // reach it: pages cached under `--keep-cache`, and a
                // `StructureOnly` passthrough handle, validated at `open` only.
                if self.config.trust_backing_mtime {
                    return Ok((e.total_len, e.mtime));
                }
                // Re-stat the backing file (no synthesis) and compare to the
                // stamp the cached attrs were built from. An on-disk change
                // that left content_version untouched would otherwise let
                // getattr advertise stale attrs — the one metadata surface that
                // could outrun a backing change (read/open already re-stat).
                crate::metrics::on_stat();
                let meta = std::fs::metadata(&identity.backing_path)
                    .map_err(|err| CoreError::backing_io(&identity.backing_path, err))?;
                let live = BackingStamp::from_metadata(&meta);
                if e.stamp.matches_live(&live) {
                    return Ok((e.total_len, e.mtime));
                }
                // Proved wrong: drop it rather than re-stat and re-reject it on
                // every later call. The next `getattr` takes the miss path, which
                // resolves against the live file — and so does this one when only
                // ctime moved, since the resolve may vouch for the bytes (#830).
                self.size_cache.remove(&track_id);
                if e.stamp.at_ctime_of(&live).is_none() {
                    return Err(CoreError::BackingChanged(identity.backing_path));
                }
            }
            // Miss: full resolve (validates via stat, builds + caches the layout).
            let resolved = self.resolve(db, track_id)?;
            self.size_cache.insert(
                track_id,
                SizeEntry {
                    content_version: identity.content_version,
                    total_len: resolved.total_len,
                    mtime: resolved.mtime,
                    stamp: resolved.stamp,
                    row_stamp: resolved.row_stamp,
                },
            );
            self.uncache_if_gone(track_id);
            Ok((resolved.total_len, resolved.mtime))
        })?;
        Ok(Attr {
            inode,
            is_dir: false,
            size,
            mtime: Some(mtime),
        })
    }

    /// Directory entries as `(name, child_inode, is_dir)`.
    pub fn readdir(&self, inode: u64) -> Result<Vec<(String, u64, bool)>> {
        self.tree_snapshot().readdir(inode)
    }

    /// Serve a read into `out` (cleared first). The FUSE layer passes a reused
    /// per-worker buffer so the hot path allocates nothing per read (#70).
    /// Wait for the Phase-2 prefetch pool to finish every job it accepted, or
    /// `timeout` to elapse; reports whether it reached idle (trivially true when
    /// prefetch is off). Serving never needs this — prefetch is speculative and
    /// fire-and-forget — but a caller that samples the prefetch counters, or
    /// that owns the backing filesystem itself and is about to tear it down,
    /// does. See `PrefetchWorkers::drain`. Test scaffolding,
    /// behind `test-support` (#710).
    #[cfg(any(test, feature = "test-support"))]
    pub fn drain_prefetch(&self, timeout: std::time::Duration) -> bool {
        self.prefetch.as_ref().is_none_or(|pf| pf.drain(timeout))
    }

    /// Serve `[offset, offset+size)` through the per-handle read-ahead buffer,
    /// then (when Phase-2 prefetch is enabled and the stream is sequential)
    /// enqueue depth-adaptive next-window jobs. Shared by the binary-tag
    /// (snapshotted) and plain read branches of `read_into`.
    fn serve_backing<M>(
        &self,
        h: &HeldBacking,
        db: Option<&musefs_db::Db<M>>,
        r: &ResolvedFile,
        offset: u64,
        size: u64,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        // Keyed by the buffer address (not the slab key) so its Drop can
        // deregister it after a racing release; see HeldBacking::pool_key / Drop.
        let key = h.pool_key();
        if !h.registered.swap(true, Ordering::AcqRel) {
            self.readahead_pool.register(key, Arc::clone(&h.readahead));
        }
        let backing_len = r.stamp.size;
        let mut br = crate::readahead::BackingReader::new(
            &h.file,
            &h.readahead,
            &self.readahead_pool,
            key,
            backing_len,
            &h.epoch,
        );
        // Only capture prefetch-planning inputs (and size the eviction ring)
        // when Phase-2 prefetch is on; otherwise the ring must stay at the
        // single Phase-1 window.
        if self.prefetch.is_some() {
            br = br.with_prefetch_planning();
        }
        read_at_with_file_into(r, db, &br, offset, size, out)?;

        let Some(pf) = &self.prefetch else {
            return Ok(());
        };
        // Adaptive depth: keep roughly one per-stream budget share in flight.
        // The window grows geometrically while sequential, so `cap / window`
        // windows of the current size sum to about `cap`; clamp the thread
        // fan-out to a small bound. A seek resets `window` to the floor, which
        // raises depth again — no separate ramp counter is needed. `plan_prefetch`
        // deduplicates against the per-handle watermark so a sequential stream
        // enqueues only the freshly-exposed tail rather than re-requesting
        // already-buffered windows. The backing read above already sized the
        // eviction ring and captured the post-read frontier/window under the
        // per-handle lock (see `BackingReader::with_prefetch_planning`), so this
        // planning runs without re-locking that mutex (#429).
        let cap = self.readahead_pool.per_stream_cap();
        let (start, window) = br.prefetch_plan();
        let depth = crate::readahead::prefetch_depth(cap, window);
        // Publish the advanced watermark with a CAS rather than a non-atomic
        // load-plan-store: FUSE dispatches reads on one fh concurrently across
        // workers, so two reads observing the same `prefetched_upto` would both
        // plan and enqueue the same windows (duplicate preads), and a plain
        // `store` could clobber a more-advanced watermark from the other read.
        // On contention, re-plan against the watermark the winner published so
        // we enqueue only the still-unclaimed tail (#550).
        let starts = loop {
            let prev = h.prefetched_upto.load(Ordering::Relaxed);
            let (starts, upto) =
                crate::readahead::plan_prefetch(prev, start, window, depth, backing_len);
            if h.prefetched_upto
                .compare_exchange_weak(prev, upto, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break starts;
            }
        };
        if starts.is_empty() {
            return Ok(());
        }
        let dispatched_epoch = h.epoch.load(Ordering::Acquire);
        // All windows in this dispatch share one context, so each job bumps a
        // single refcount instead of re-cloning four Arcs per window (#431).
        let ctx = Arc::new(crate::readahead::PrefetchContext {
            file: Arc::clone(&h.file),
            buf: Arc::clone(&h.readahead),
            pool: Arc::clone(&self.readahead_pool),
            epoch: Arc::clone(&h.epoch),
            dispatched_epoch,
            len: window,
            backing_len,
        });
        for s in starts {
            pf.request(crate::readahead::PrefetchJob {
                ctx: Arc::clone(&ctx),
                start: s,
            });
        }
        Ok(())
    }

    /// Serve a read, retiring this track's cached attrs if the read reports the
    /// backing file changed under it.
    ///
    /// The invalidation sits here, at the boundary, rather than at the handful
    /// of places inside that can raise `BackingChanged` — the per-read stamp
    /// check, either re-resolve, a segment that no longer matches its index, the
    /// retry loops giving up. Every one of those means the same thing to
    /// `getattr`, and a rule that has to be re-applied at each new one is a rule
    /// that will be missed (#668).
    pub fn read_into(
        &self,
        inode: u64,
        fh: Option<Fh>,
        offset: u64,
        size: u64,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        // Which track the read actually worked on, recorded by the inner path as
        // soon as it commits to one. Looking the inode up again out here would
        // be a different question: an open handle carries the track it was
        // opened on, and a refresh landing mid-read can re-point the inode or
        // retire it — so the answer could name another track, or none, and the
        // entry the read just proved wrong would survive.
        let mut served_track = None;
        let served = self.read_into_inner(inode, fh, offset, size, out, &mut served_track);
        if let Err(err) = &served
            && let Some(track_id) = served_track
        {
            self.forget_attrs_on_drift(track_id, err);
        }
        served
    }

    fn read_into_inner(
        &self,
        inode: u64,
        fh: Option<Fh>,
        offset: u64,
        size: u64,
        out: &mut Vec<u8>,
        served_track: &mut Option<i64>,
    ) -> Result<()> {
        out.clear();
        // Fast path: serve from the per-handle fd + cached layout (no open/stat).
        if let Some(fh) = fh {
            let handle = self.handles.get(fh.slab_key()).map(|g| Arc::clone(&g));
            if let Some(h) = handle {
                // The handle's track, fixed when it was opened, is the one this
                // path serves from here on.
                *served_track = Some(h.track_id);
                // Bounded retry absorbs a refresh or same-track re-tag landing
                // mid-read. A batch import touching distinct tracks won't loop
                // here, but a writer tight-looping commits to *this* track can
                // race every attempt and exhaust the bound — see the
                // `BackingChanged` return below for what that surfaces.
                for _attempt in 0..4 {
                    out.clear();
                    let cur = self.layout_gen.load(Ordering::Acquire);
                    let mut layout = h.layout.load();
                    if layout.generation != cur {
                        // A refresh changed something; re-resolve (cheap content_version
                        // cache hit when this track is unchanged) and re-stamp.
                        let fresh = self.pool.with(|db| self.resolve(db, h.track_id))?;
                        // If a refresh raced the resolve, `fresh` may already be stale;
                        // don't publish it under `cur` — retry against the newer gen.
                        if self.layout_gen.load(Ordering::Acquire) != cur {
                            continue;
                        }
                        layout = arc_swap::Guard::from_inner(h.publish(cur, fresh, false)?);
                    }
                    let r: &ResolvedFile = &layout.resolved;
                    let backing = &*layout.backing;
                    let served = if r.streams_db_rowid {
                        // Snapshot-consistent: version check + DB-rowid reads
                        // (binary tags AND art) see one WAL snapshot, so a reused
                        // rowid can't be served mid-read (#502).
                        self.pool.with(|db| -> Result<Option<()>> {
                            db.begin_read()?;
                            let res = (|| {
                                // A test seam forces the first N checks stale to
                                // drive the same-track retry-exhaustion path
                                // deterministically; compiled out of release builds.
                                #[cfg(test)]
                                let forced = self
                                    .force_version_mismatch
                                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                        n.checked_sub(1)
                                    })
                                    .is_ok();
                                #[cfg(not(test))]
                                let forced = false;
                                if forced
                                    || db.track_content_version(h.track_id)? != r.content_version
                                {
                                    return Ok(None); // stale layout — retry after re-resolve
                                }
                                self.serve_backing(backing, Some(db), r, offset, size, out)?;
                                Ok(Some(()))
                            })();
                            let _ = db.end_read(); // always release the snapshot
                            res
                        })
                    } else {
                        // No DB-backed segment (the steady state once the header is
                        // served, where the remainder is a single backing/Ogg-audio
                        // segment): the read is pure positioned backing I/O and never
                        // touches the connection, so skip the pool lookup+lock (#520).
                        self.serve_backing::<musefs_db::ReadOnly>(
                            backing, None, r, offset, size, out,
                        )
                        .map(|()| Some(()))
                    };
                    #[cfg(test)]
                    fire_after_backing_read();
                    // Re-stat the held fd on every read, after its bytes are
                    // acquired rather than before (#682). A pure in-place backing
                    // rewrite (same inode) leaves both DB-side staleness signals
                    // unchanged, so this is the only check that catches it — and
                    // checking first left the rewrite free to land between the
                    // check and the pread, so that read spliced new-generation
                    // bytes into the old layout and only the next one noticed. A
                    // change that predated or overlapped the read is caught here;
                    // one that begins after it cannot touch bytes already acquired.
                    // Read-ahead bytes were acquired by an earlier read whose own
                    // check covered them. A later change moves ctime, so every read
                    // after it fails too — until the row is restamped to match, and
                    // `Handle::publish` then drops what was read ahead. The drift
                    // outranks whatever
                    // the read reported, since a rewrite can surface as a short read
                    // first. Resolving again then decides: it fails, and so does
                    // this read, unless ctime is all that moved and it vouches for
                    // the bytes, or the row has been restamped since (#830).
                    if let Err(drift) = validate_opened_backing(&backing.file, r) {
                        if !matches!(drift, CoreError::BackingChanged(_)) {
                            return Err(drift);
                        }
                        let fresh = self.pool.with(|db| self.resolve(db, h.track_id))?;
                        h.publish(cur, fresh, true)?;
                        continue;
                    }
                    if served?.is_some() {
                        return Ok(());
                    }
                    // Stale layout: force a re-resolve next iteration against the live version.
                    let fresh = self.pool.with(|db| self.resolve(db, h.track_id))?;
                    h.publish(cur, fresh, false)?;
                }
                // Pathological constant re-tagging raced every attempt; surface a
                // retryable error rather than risk wrong bytes.
                return Err(CoreError::BackingChanged(
                    h.layout.load().resolved.backing_path.clone(),
                ));
            }
        }
        // Fallback (no prior open, or unknown handle): resolve by inode and open.
        // Bounded retry mirrors the handle fast path: a refresh or same-track
        // re-tag landing between the resolve and the snapshot's content_version
        // recheck makes `read_at_into` return a retryable `BackingChanged`;
        // re-resolving (a cheap content_version-cache hit when unchanged) picks
        // up the new version and re-serves transparently, rather than mapping a
        // perfectly servable file to a spurious EIO (#541). A genuine backing
        // drift re-resolves to the same stale stamp and surfaces after the bound.
        let track_id = self.track_id_for(inode)?;
        *served_track = Some(track_id);
        let mut last = None;
        for _attempt in 0..4 {
            out.clear();
            // A test seam forces the first N attempts stale to drive the
            // retry-exhaustion path deterministically; compiled out of release.
            #[cfg(test)]
            let forced = self
                .force_version_mismatch
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok();
            #[cfg(not(test))]
            let forced = false;
            let r = self.pool.with(|db| -> Result<()> {
                let resolved = self.resolve(db, track_id)?;
                if forced {
                    return Err(CoreError::BackingChanged(resolved.backing_path.clone()));
                }
                read_at_into(&resolved, db, offset, size, out)
            });
            match r {
                Ok(()) => return Ok(()),
                // Stale layout under the race — re-resolve next iteration.
                Err(e @ (CoreError::BackingChanged(_) | CoreError::DerivedStateStale(_))) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        // Pathological constant re-tagging raced every attempt; surface the
        // retryable error rather than risk wrong bytes.
        Err(last.expect("the retry loop runs at least once"))
    }

    /// Allocating form of `read_into`. Test scaffolding, behind `test-support`
    /// (#710): the FUSE layer reads into a reused buffer.
    #[cfg(any(test, feature = "test-support"))]
    pub fn read(&self, inode: u64, fh: Option<Fh>, offset: u64, size: u64) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read_into(inode, fh, offset, size, &mut out)?;
        Ok(out)
    }

    /// The track that has `inode`, which is not in the tree.
    fn hidden_track(&self, inode: u64) -> Option<i64> {
        track_of_inode(inode).or_else(|| {
            crate::lock::lock_or_flag(&self.inodes, &self.needs_rebuild, "inodes")
                .stray_track(inode)
        })
    }

    /// Resolve a file `inode` to its `track_id` for the read/open fast paths,
    /// erroring on an unknown inode (`NoEntry`) or a directory (`IsDir`). The
    /// `read_into` fallback and `open_handle` share this; `getattr` deliberately
    /// diverges (it returns an attr for directories rather than erroring).
    fn track_id_for(&self, inode: u64) -> Result<i64> {
        let tree = self.tree.load();
        match tree.node(inode) {
            None => Err(CoreError::NoEntry(inode)),
            Some(node) => match &node.kind {
                NodeKind::Dir => Err(CoreError::IsDir(inode)),
                NodeKind::File { track_id } => Ok(*track_id),
            },
        }
    }

    /// Drop a track's cached `getattr` attrs once a serve path has proved them
    /// wrong. Called at the two serve boundaries — [`Musefs::read_into`] and
    /// [`Musefs::open_handle`] — plus `getattr`'s own re-stat.
    ///
    /// The size cache is validated against the row's identity, not against the
    /// file, so nothing in it expires when the backing file changes underneath a
    /// `content_version` that did not move. `getattr` re-stats on a hit to catch
    /// exactly that — but under `--trust-backing-mtime` it does not, and then a
    /// resolve, an `open`, or a read hitting `BackingChanged` is the only thing
    /// that ever proves the entry wrong. Dropping it here is what bounds the
    /// staleness that flag admits: it ends at the next open of the file, rather
    /// than running until the store is updated (#668).
    fn forget_attrs_on_drift(&self, track_id: i64, err: &CoreError) {
        if matches!(
            err,
            CoreError::BackingChanged(_) | CoreError::DerivedStateStale(_)
        ) {
            self.size_cache.remove(&track_id);
        }
    }

    /// Open a file handle: resolve + validate the layout and open the backing fd
    /// once, store it, and return a handle. Subsequent `read`s with this handle
    /// reuse the fd (no per-read open/stat).
    ///
    /// Like [`Musefs::read_into`], a `BackingChanged` from anywhere inside
    /// retires this track's cached attrs on the way out (#668).
    pub fn open_handle(&self, inode: u64) -> Result<Fh> {
        let track_id = self.track_id_for(inode)?;
        self.open_handle_inner(track_id)
            .inspect_err(|err| self.forget_attrs_on_drift(track_id, err))
    }

    fn open_handle_inner(&self, track_id: i64) -> Result<Fh> {
        // Snapshot the generation BEFORE resolving: if a refresh lands during the
        // resolve, stamping the post-refresh gen onto this (pre-refresh) layout
        // would make the first read skip re-resolution and serve stale bytes. With
        // the pre-resolve gen, a racing refresh leaves gen behind layout_gen, so
        // the next read re-resolves.
        let generation = self.layout_gen.load(Ordering::Acquire);
        let resolved = self.pool.with(|db| self.resolve(db, track_id))?;
        let backing = HeldBacking::open(&resolved, &self.readahead_pool)?;
        let key = self.handles.insert(Arc::new(Handle {
            track_id,
            layout: arc_swap::ArcSwap::from_pointee(HeldLayout {
                generation,
                resolved,
                backing,
            }),
        }));
        if key.is_some() {
            self.handles_open.fetch_add(1, Ordering::Relaxed);
        }
        fh_from_key(key)
    }

    /// Drop an open handle, and close its backing file with the last use of it.
    pub fn release_handle(&self, fh: Fh) {
        drop(self.detach_handle(fh));
    }

    /// Take an open handle out of the table, and free what it held in memory. `fh` means
    /// nothing after this. Dropping what this returns closes the backing file, unless a read
    /// still has it, and on some filesystems that takes a while (#863).
    pub fn detach_handle(&self, fh: Fh) -> Option<DetachedHandle> {
        let key = fh.slab_key();
        let handle = Arc::clone(&*self.handles.get(key)?);
        let backing = Arc::clone(&handle.layout.load().backing);
        backing.epoch.fetch_add(1, Ordering::AcqRel);
        // Pool deregistration is `HeldBacking`'s Drop responsibility, not done here:
        // a read racing this release still holds one, so eagerly
        // deregistering would drop the entry before that read's charge lands,
        // leaking it. Drop runs once the last reference (the in-flight read) goes.
        if self.handles.remove(key) {
            self.handles_open.fetch_sub(1, Ordering::Relaxed);
        }
        Some(DetachedHandle(Arc::clone(&backing.file)))
    }

    /// Test accessor: are the Phase-2 prefetch worker threads running?
    #[cfg(test)]
    pub(crate) fn prefetch_workers_active(&self) -> bool {
        self.prefetch.is_some()
    }

    /// Test accessor: bytes currently charged against the read-ahead budget.
    #[cfg(test)]
    pub(crate) fn pool_charged(&self) -> u64 {
        self.readahead_pool.charged()
    }

    /// The backing fd behind `fh`, for kernel passthrough registration. `Some`
    /// only in StructureOnly mode, where the served bytes ARE the backing file;
    /// in Synthesis mode the bytes are spliced, so no single fd represents
    /// them. `None` also for a stale or released handle.
    pub fn passthrough_fd(&self, fh: Fh) -> Option<PassthroughFd> {
        if self.config.mode != Mode::StructureOnly {
            return None;
        }
        let handle = self.handles.get(fh.slab_key())?;
        let layout = handle.layout.load();
        Some(PassthroughFd(Arc::clone(&layout.backing.file)))
    }

    /// The mount's serving mode (how file contents are produced).
    pub fn mode(&self) -> Mode {
        self.config.mode
    }

    /// `(files, directories)` in the current virtual tree — the operator's
    /// "is it serving the right library?" answer, surfaced on a successful
    /// mount so an empty or wrong DB is not silent (#522).
    pub fn entry_counts(&self) -> (u64, u64) {
        self.tree.load().entry_counts()
    }

    /// Snapshot the core-owned telemetry for the `.musefs-metrics` surface (#394).
    /// Cheap: atomic loads plus three length reads (the `inodes` mutex is taken
    /// briefly; a poisoned lock flags `needs_rebuild` via `lock_or_flag`, the same
    /// self-heal contract as every other VFS-state lock site).
    pub fn telemetry(&self) -> crate::telemetry::CoreTelemetry {
        let tree_nodes = self.tree.load().node_count() as u64;
        let inode_paths = crate::lock::lock_or_flag(&self.inodes, &self.needs_rebuild, "inodes")
            .interned_path_count() as u64;
        crate::telemetry::CoreTelemetry {
            handles_open: self.handles_open.load(Ordering::Relaxed) as u64,
            cache_header_entries: self.cache.entry_count(),
            cache_header_bytes: self.cache.weight_bytes(),
            cache_header_bytes_max: self.cache.budget_bytes(),
            cache_header_hits: self.cache.raw_hits(),
            cache_header_misses: self.cache.raw_misses(),
            cache_size_entries: self.size_cache.len() as u64,
            readahead_budget_bytes: self.readahead_pool.budget(),
            readahead_charged_bytes: self.readahead_pool.charged(),
            header_bytes_held: self.cache.held_bytes(),
            trees: self.trees.load(Ordering::Relaxed),
            tree_nodes,
            inode_paths,
            refresh_generation: self.refresh_gen.load(Ordering::Acquire),
            refresh_gap_fallbacks: self.gap_fallbacks.load(Ordering::Relaxed),
            refresh_needs_rebuild: self.needs_rebuild.load(Ordering::Relaxed),
            serve_warns_suppressed: crate::warn_limit::serve_warns_suppressed(),
            trust_backing_mtime: self.config.trust_backing_mtime,
        }
    }
}

mod folder_times;
mod refresh;

#[cfg(test)]
mod tests;
