use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};

use musefs_db::convert::usize_from;
use musefs_db::{ChecksumWrite, Db, EmbeddedArt, Format, NewArt, NewTrack, Tag, TrackArt};
use musefs_format::{
    EmbeddedBinaryTag, EmbeddedPicture, Extent, FormatError, Skipped, flac, id3v2, mp3, mp4, ogg,
    wav,
};

use crate::byte_budget::ByteBudget;
use crate::error::Result;
use crate::exclude::Exclusions;
use crate::freshness::{BackingStamp, InodeKeeping};
use musefs_db::limits::{
    MAX_ART_DESCRIPTION_LEN, MAX_ART_MIME_LEN, MAX_TAG_KEY_LEN, MAX_TAG_VALUE_LEN,
};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;

const BATCH_FILES: usize = 256;
const BATCH_BYTES: u64 = 64 << 20; // 64 MiB

/// Initial bounded-read window. Sized to cover most files' metadata in one read;
/// larger metadata (e.g. embedded cover art) triggers a `NeedMore` widen.
const WINDOW: usize = 1 << 16; // 64 KiB
/// A bound the widening loop in [`probe_body`] cannot outrun, not a budget a
/// file spends: every step at least doubles the window (see [`widened`]), so
/// reaching [`MAX_PROBE_BYTES`] from a one-byte window takes 27 of them.
const MAX_WIDEN_STEPS: usize = 64;
/// Hard ceiling on bytes read to probe one file. Real audio metadata fits far
/// below this, so a file still unparsed past the cap is treated as malformed
/// rather than read whole into RAM. Guards against a multi-GB file misnamed with
/// an audio extension, and against a corrupt header whose length field demands a
/// giant `NeedMore` widen.
pub(crate) const MAX_PROBE_BYTES: u64 = 64 << 20; // 64 MiB

/// The artwork-size ceiling. Enforced here at ingest (a file carrying oversize
/// art fails, see [`check_storable`]) and at resolve in
/// `mapping::track_art_to_inputs` (oversize art from any writer is rejected).
/// Sized to clear FLAC's 24-bit block length with headroom for the
/// picture-block framing.
pub(crate) const MAX_ART_BYTES: usize = 16 * 1024 * 1024 - 64 * 1024;

/// Per-frame cap for opaque binary tags, mirroring `MAX_ART_BYTES`. A file with
/// an oversize payload (e.g. a GEOB embedding a multi-MB file) fails.
pub(crate) const MAX_BINARY_TAG_BYTES: usize = MAX_ART_BYTES;

/// Outcome of probing one backing file. `Failed` carries the reason and the
/// line to log for a file that was supported and then lost — unparseable bytes,
/// oversize metadata, a caught parser panic — and is counted as a scan `failed`;
/// the caller tallies and logs it rather than the probe, so the warns can be
/// capped per reason (#651). `Raced` means the file changed under us between the
/// pre- and post-probe `fstat` — the probe may be torn, so nothing is committed
/// for it (#276).
#[derive(Debug)]
enum ProbeOutcome {
    Probed(Probed, BackingStamp, Checksums),
    Failed(Failure),
    Raced,
}

/// The content identities one probe derived for one file. Both are produced
/// from the probe's own descriptor inside its fstat sandwich, so neither can
/// describe a generation of the file that the stamp, geometry and tags stored
/// beside it do not (#690).
#[derive(Debug, Default, PartialEq, Eq)]
struct Checksums {
    fingerprint: Option<String>,
    content_hash: Option<String>,
}

#[cfg(test)]
thread_local! {
    static AFTER_S1_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn fire_after_s1() {
    AFTER_S1_HOOK.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f();
        }
    });
}
#[cfg(test)]
fn set_after_s1_hook(f: impl FnMut() + 'static) {
    AFTER_S1_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}
#[cfg(test)]
fn clear_after_s1_hook() {
    AFTER_S1_HOOK.with(|h| *h.borrow_mut() = None);
}

/// A hook that runs on a scan worker before it probes a path the walk resolved,
/// for the one resolved path it names (#684, #766). Process-wide rather
/// than `thread_local!` like the one above, because the workers are threads the
/// test never touches; keyed by path so a scan in a parallel test cannot fire it.
#[cfg(test)]
type ResolveHook = (PathBuf, Box<dyn FnMut() + Send>);
#[cfg(test)]
static AFTER_RESOLVE_HOOK: std::sync::Mutex<Option<ResolveHook>> = std::sync::Mutex::new(None);
#[cfg(test)]
fn fire_after_resolve(walked: &Path) {
    let mut hook = AFTER_RESOLVE_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((path, f)) = hook.as_mut()
        && path == walked
    {
        f();
    }
}
#[cfg(test)]
fn set_after_resolve_hook(walked: PathBuf, f: impl FnMut() + Send + 'static) {
    *AFTER_RESOLVE_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((walked, Box::new(f)));
}
#[cfg(test)]
fn clear_after_resolve_hook() {
    *AFTER_RESOLVE_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// A checksum I/O error injected into one probed path's checksum reads (#690),
/// standing in for a read that fails partway through a file that parsed — which
/// the suite cannot provoke on a real filesystem. Process-wide and keyed by path
/// for the same reason as the resolve hook above.
#[cfg(test)]
static CHECKSUM_FAULTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
fn checksum_fault(probed: &Path) -> Option<std::io::Error> {
    CHECKSUM_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|p| p == probed)
        .then(|| std::io::Error::other("injected checksum read failure"))
}
#[cfg(test)]
fn set_checksum_fault(path: &Path, on: bool) {
    let mut faults = CHECKSUM_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    faults.retain(|p| p != path);
    faults.extend(on.then(|| path.to_path_buf()));
}

/// A progress event emitted during a scan or revalidate. Borrows the current
/// path to avoid a per-file allocation in the writer; the saved allocation is
/// negligible next to the existing per-file `to_string_lossy` + DB write, so do
/// not contort the API to preserve the borrow.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum ScanProgress<'a> {
    /// An entry of a folder was looked at, or the file of a stored track. There is
    /// nothing to count yet, only that the run goes on.
    Looked,
    /// A supported-audio file was found during the walk; `found` is the running
    /// count of collected files.
    Discovered { found: u64 },
    /// The walk (and, for revalidate, the skip-unchanged pass) finished;
    /// `total` files will be ingested and tracked by the determinate bar.
    Walked { total: u64 },
    /// A file was committed. `done` runs 1..=total; `path` is its absolute path.
    Ingested {
        done: u64,
        total: u64,
        path: &'a Path,
    },
    /// A dispatched file finished without being committed — it failed to probe,
    /// raced, or was no song but a file of macOS beside one (#892). `done` shares
    /// the same 1..=total sequence as [`Self::Ingested`], so together they always
    /// reach `total` however many files fail (#655).
    ///
    /// There is no `path`: the failure was recorded on a probe worker, and only
    /// the count crosses back to the writer thread a [`ProgressSink`] may be
    /// invoked from. The `warn` line naming the file is the record of *which*.
    Failed { done: u64, total: u64 },
    /// A file was read and nothing was written for it, because something else had added
    /// its track by then, or deleted it (#841). `done` is of the same sequence.
    Left { done: u64, total: u64 },
}

/// UI-agnostic progress callback for [`ScanOptions`]. Invoked only from the
/// caller's thread (the walk and the single writer), never from probe workers.
/// The `Send + Sync` bound is not required by today's code; it is deliberate
/// future-proofing and free here (`indicatif::ProgressBar` is `Send + Sync`).
#[derive(Clone)]
pub struct ProgressSink(Arc<dyn for<'a> Fn(ScanProgress<'a>) + Send + Sync>);

impl ProgressSink {
    pub fn new(f: impl for<'a> Fn(ScanProgress<'a>) + Send + Sync + 'static) -> Self {
        ProgressSink(Arc::new(f))
    }

    fn emit(&self, ev: ScanProgress<'_>) {
        (self.0)(ev);
    }
}

impl fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProgressSink")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScanStats {
    /// Files stored. `moved` and `replaced` of them had a track before, and the others are new.
    pub scanned: u64,
    /// Files whose track was found by their fingerprint, under a path that is gone.
    pub moved: u64,
    /// Files whose track was written anew, which takes [`ScanOptions::force`].
    pub replaced: u64,
    pub skipped: u64,
    /// Files skipped because a track already exists at that path.
    pub already_present: u64,
    pub failed: u64,
    /// Files that changed while they were read, so nothing was stored of what was read.
    pub raced: u64,
    /// Folders, links and other entries that the walk could not read. What is in them, or
    /// behind them, is not known.
    pub unread: u64,
}

impl ScanStats {
    /// How much the scan left undone: files that failed or changed while they were read, and
    /// what the walk could not read.
    pub fn undone(&self) -> u64 {
        self.failed + self.raced + self.unread
    }
}

#[cfg(test)]
mod scan_stats_tests {
    use super::*;

    #[test]
    fn what_is_undone_is_what_failed_raced_or_was_not_read() {
        let stats = ScanStats {
            scanned: 100,
            moved: 200,
            replaced: 400,
            skipped: 800,
            already_present: 1600,
            failed: 1,
            raced: 2,
            unread: 4,
        };
        assert_eq!(stats.undone(), 7);
    }
}

/// Per-extension tally of files skipped during the directory walk because their
/// extension is not a supported audio format. Backs the end-of-scan summary log
/// line (#341) that breaks the single `skipped` count down by extension, so an
/// operator can tell expected sidecars (cover art, `.cue`, `.log`, `.nfo`) from
/// genuinely unexpected files. Not part of `ScanStats`: the breakdown is
/// log-only and does not affect the CLI summary.
#[derive(Debug, Default)]
struct SkipTally {
    total: u64,
    by_ext: BTreeMap<String, u64>,
}

impl SkipTally {
    /// Record one skipped file, bucketed by its lowercased extension
    /// (`<none>` when the file has no extension or a non-UTF-8 one).
    fn record(&mut self, path: &Path) {
        self.total += 1;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map_or_else(|| "<none>".to_string(), str::to_ascii_lowercase);
        *self.by_ext.entry(ext).or_insert(0) += 1;
    }

    /// Record `n` files that [`is_appledouble`] found, under a name of their own: by their
    /// extension they would look like songs that were left out.
    fn record_appledouble(&mut self, n: u64) {
        if n > 0 {
            self.total += n;
            *self.by_ext.entry("appledouble".into()).or_insert(0) += n;
        }
    }

    /// The end-of-scan summary line, e.g. `skipped 42: jpg=20, cue=10, log=8,
    /// <none>=4` — buckets ordered by descending count, ties broken by extension
    /// name. `None` when nothing was skipped, so there is no line to emit.
    fn summary(&self) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let mut buckets: Vec<(&String, &u64)> = self.by_ext.iter().collect();
        buckets.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let breakdown = buckets
            .iter()
            .map(|(ext, n)| format!("{ext}={n}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("skipped {}: {breakdown}", self.total))
    }
}

/// Warn budget per skip reason, per scan. The first `SCAN_WARN_BURST` skips of
/// a kind are logged individually at their natural level; the rest fall to
/// `debug` and are carried by the end-of-scan breakdown instead. Without a cap,
/// an unreadable subtree or a share that vanished mid-scan emits one line per
/// file (#651). Mirrors the serve path's `rate_limited_warn` burst
/// (`musefs-fuse`), but a scan is a bounded operation rather than a long-lived
/// mount, so the budget is a plain per-reason count and not a sliding window.
const SCAN_WARN_BURST: u64 = 10;

/// Why one entry was passed over. Buckets the end-of-scan breakdowns and keys
/// the per-reason warn budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipReason {
    /// Supported extension, but the bytes did not parse.
    Unparseable,
    /// Understood, but in a shape musefs refuses to serve, such as a chained Ogg
    /// (#722): see [`FormatError::is_unsupported`]. A property of the file rather
    /// than of the attempt, which is what lets `revalidate --prune` act on it (#747).
    Unsupported,
    /// Metadata over a storage cap — art, tag field, or binary frame (#644).
    Oversize,
    /// The store refused this file's rows on a constraint the scanner does not
    /// pre-check — a `CHECK`, `UNIQUE` or primary-key violation raised inside
    /// the ingest transaction (#662).
    Rejected,
    /// `open`/`stat`/`canonicalize` failed on a file the walk had accepted.
    Io,
    /// A parser panic caught by [`probe_file_caught`] (#425).
    Panicked,
    /// `--checksum=full` could not hash the file, so the row would have
    /// committed without the identity the tier promises (#690).
    Checksum,
    /// `revalidate` has evidence that the file is not the song of its track (#890): see
    /// [`distrust`].
    Distrusted,
    /// `revalidate` could not read the file to see whether it is the song of its track, and
    /// then could: see [`distrust`].
    Unchecked,
    /// `revalidate` could not read another file, which may be what the track of this one had
    /// (#935): see [`distrust`].
    PossiblyMoved,
    /// The file changed under the probe, so nothing was committed (#276).
    Raced,
    /// A directory or directory entry the walk could not read or classify.
    WalkUnreadable,
    /// A symlink the walk could not resolve.
    WalkSymlink,
    /// A symlink to a folder that the walk has been to: nothing is left out for it.
    WalkCycle,
    /// Not a file passed over but part of one: it is stored without the tags or
    /// pictures that could not be read (#815, #816).
    PartialMetadata,
}

impl SkipReason {
    /// Every reason, in [`FailureTally`]'s array order (each reason indexes that
    /// array by its discriminant).
    const ALL: [SkipReason; 15] = [
        SkipReason::Unparseable,
        SkipReason::Unsupported,
        SkipReason::Oversize,
        SkipReason::Rejected,
        SkipReason::Io,
        SkipReason::Panicked,
        SkipReason::Checksum,
        SkipReason::Distrusted,
        SkipReason::Unchecked,
        SkipReason::PossiblyMoved,
        SkipReason::Raced,
        SkipReason::WalkUnreadable,
        SkipReason::WalkSymlink,
        SkipReason::WalkCycle,
        SkipReason::PartialMetadata,
    ];

    /// The reasons that increment `ScanStats::failed`. They partition it
    /// exactly, which is what makes the `failed N: ...` breakdown trustworthy.
    const FAILED: [SkipReason; 10] = [
        SkipReason::Unparseable,
        SkipReason::Unsupported,
        SkipReason::Oversize,
        SkipReason::Rejected,
        SkipReason::Io,
        SkipReason::Panicked,
        SkipReason::Checksum,
        SkipReason::Distrusted,
        SkipReason::Unchecked,
        SkipReason::PossiblyMoved,
    ];

    /// Walk-time entries, counted in no `ScanStats` field: no file was ever
    /// queued for them, so they are neither `skipped` (the unsupported-extension
    /// tally) nor `failed` (a probe or ingest that ran and lost).
    const WALK: [SkipReason; 3] = [
        SkipReason::WalkUnreadable,
        SkipReason::WalkSymlink,
        SkipReason::WalkCycle,
    ];

    /// Counted in no `ScanStats` field either: the file itself was stored.
    const STORED: [SkipReason; 1] = [SkipReason::PartialMetadata];

    fn label(self) -> &'static str {
        match self {
            SkipReason::Unparseable => "unparseable",
            SkipReason::Unsupported => "unsupported",
            SkipReason::Oversize => "oversize",
            SkipReason::Rejected => "rejected",
            SkipReason::Io => "io",
            SkipReason::Panicked => "panicked",
            SkipReason::Checksum => "checksum-failed",
            SkipReason::Distrusted => "another-track",
            SkipReason::Unchecked => "not-checked",
            SkipReason::PossiblyMoved => "possibly-moved",
            SkipReason::Raced => "changed-during-probe",
            SkipReason::WalkUnreadable => "unreadable",
            SkipReason::WalkSymlink => "symlink",
            SkipReason::WalkCycle => "symlink-cycle",
            SkipReason::PartialMetadata => "metadata-read-in-part",
        }
    }

    /// The level the in-budget lines for this reason are logged at. A caught
    /// parser panic keeps `error`: it is a musefs bug, not a property of the
    /// library being scanned.
    fn level(self) -> log::Level {
        match self {
            SkipReason::Panicked => log::Level::Error,
            _ => log::Level::Warn,
        }
    }
}

/// What the warn budget says about one skip. Split out of [`FailureTally::record`]
/// so the policy is testable without a capturing logger, mirroring
/// `WarnLimiter::decide` on the serve path.
#[derive(Debug, PartialEq, Eq)]
enum WarnBudget {
    /// In budget: log the line at the reason's own level.
    Spend(log::Level),
    /// The first line over budget: say once that the rest are going to `debug`.
    Exhausted,
    /// Over budget: `debug` only.
    Over,
}

/// Per-reason tally of everything a scan passed over, doing two jobs off one
/// counter: it caps the per-file warns (the first [`SCAN_WARN_BURST`] of each
/// reason at their natural level, the rest at `debug`) and it backs the
/// end-of-scan breakdown that explains the otherwise bare `failed N` — the
/// number the CLI reports and the one that drives the exit-2 partial-failure
/// signal, so the one users most need explained (#651).
///
/// Distinct from [`SkipTally`], which buckets *unsupported-extension* files by
/// extension: that breakdown is log-only and must never reach `ScanStats`
/// (#341), whereas these failure counts partition `ScanStats::failed` exactly.
///
/// Shared across probe workers through `&self` — relaxed counters, no lock. The
/// summaries are read after every worker has joined, and the warn budget only
/// needs each caller to draw a distinct sequence number.
#[derive(Debug, Default)]
struct FailureTally {
    counts: [AtomicU64; SkipReason::ALL.len()],
}

impl FailureTally {
    /// Count one skip and decide its log level, spending this reason's warn
    /// budget. Counting and deciding are the same atomic step: two callers can
    /// never draw the same sequence number, so the "rest are at debug" notice is
    /// emitted exactly once per reason however many workers race here.
    fn decide(&self, reason: SkipReason) -> WarnBudget {
        let prior = self.counts[reason as usize].fetch_add(1, Ordering::Relaxed);
        // Fully qualified: the atomic `Ordering` is what this module imports.
        match prior.cmp(&SCAN_WARN_BURST) {
            std::cmp::Ordering::Less => WarnBudget::Spend(reason.level()),
            std::cmp::Ordering::Equal => WarnBudget::Exhausted,
            std::cmp::Ordering::Greater => WarnBudget::Over,
        }
    }

    /// Record one skip and log `message` under this reason's warn budget: the
    /// first [`SCAN_WARN_BURST`] go out at [`SkipReason::level`], then one line
    /// says where the rest went, and the remainder are `debug`.
    fn record(&self, reason: SkipReason, message: fmt::Arguments<'_>) {
        match self.decide(reason) {
            WarnBudget::Spend(level) => log::log!(level, "{message}"),
            WarnBudget::Exhausted => {
                log::warn!(
                    "further \"{}\" skips are logged at debug ({SCAN_WARN_BURST} already reported); \
                     the end-of-scan summary has the totals",
                    reason.label()
                );
                log::debug!("{message}");
            }
            WarnBudget::Over => log::debug!("{message}"),
        }
    }

    fn count(&self, reason: SkipReason) -> u64 {
        self.counts[reason as usize].load(Ordering::Relaxed)
    }

    /// Everything counted toward `ScanStats::failed`.
    fn failed_total(&self) -> u64 {
        SkipReason::FAILED.iter().map(|r| self.count(*r)).sum()
    }

    /// `failed 37: unparseable=30, io=5, oversize=2` — the breakdown of
    /// `ScanStats::failed`. `None` when nothing failed.
    fn failed_summary(&self) -> Option<String> {
        self.summary("failed", &SkipReason::FAILED)
    }

    /// `walk errors 12: unreadable=9, symlink=3` — entries the walk could not
    /// read or classify, counted in no `ScanStats` field. `None` when the walk
    /// was clean.
    fn walk_summary(&self) -> Option<String> {
        self.summary("walk errors", &SkipReason::WALK)
    }

    /// How much the walk could not read: see [`ScanStats::unread`].
    fn unread(&self) -> u64 {
        self.count(SkipReason::WalkUnreadable) + self.count(SkipReason::WalkSymlink)
    }

    /// `stored with problems 4: metadata-read-in-part=4`. `None` when there were none.
    fn stored_summary(&self) -> Option<String> {
        self.summary("stored with problems", &SkipReason::STORED)
    }

    /// One summary line over `group`: `<label> <total>: reason=n, ...`, buckets
    /// ordered by descending count with ties broken by reason name (matching
    /// [`SkipTally::summary`]) and empty buckets omitted. `None` when the group
    /// is empty, so there is no line to emit.
    ///
    /// [`SkipReason::Raced`] belongs to no group: it has exactly one cause, so a
    /// breakdown would only repeat its own name, and its total is already
    /// reported as `ScanStats::raced`.
    fn summary(&self, label: &str, group: &[SkipReason]) -> Option<String> {
        let mut buckets: Vec<(&'static str, u64)> = group
            .iter()
            .map(|r| (r.label(), self.count(*r)))
            .filter(|(_, n)| *n > 0)
            .collect();
        let total: u64 = buckets.iter().map(|(_, n)| *n).sum();
        if total == 0 {
            return None;
        }
        buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let breakdown = buckets
            .iter()
            .map(|(reason, n)| format!("{reason}={n}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("{label} {total}: {breakdown}"))
    }
}

/// Outcome of [`probe_body`]'s per-format dispatch: a parse, or the [`Failure`]
/// for the caller to tally and log.
#[derive(Debug)]
enum ProbeBody {
    Parsed(Probed),
    Failed(Failure),
}

/// One per-file failure on its way from the probe to the tally: the bucket it
/// counts toward and the line to log for it. Carried out of the probe rather
/// than logged where it happens so the tally — which lives with the worker
/// pool — sees every failure and can cap the warns (#651).
#[derive(Debug)]
struct Failure {
    reason: SkipReason,
    message: String,
    /// The file's stamp, when the verdict came from a probe that held the file
    /// still across it (`probe_file`'s fstat sandwich). `revalidate --prune`
    /// deletes a refused row only while its file still carries this (#747).
    stamp: Option<BackingStamp>,
    /// Why, by itself, for a file refused as [`SkipReason::Unsupported`].
    refusal: Option<String>,
}

impl Failure {
    fn new(reason: SkipReason, message: String) -> Failure {
        Failure {
            reason,
            message,
            stamp: None,
            refusal: None,
        }
    }

    /// The file at `path` is in a form musefs does not serve.
    fn unsupported(path: &Path, why: String) -> Failure {
        let message = format!("skipping {}: {why}", path.display());
        Failure {
            refusal: Some(why),
            ..Failure::new(SkipReason::Unsupported, message)
        }
    }
}

/// A stored file the probe refused, and its stamp then.
struct Refused {
    path: PathBuf,
    stamp: BackingStamp,
    why: String,
}

/// The tallies threaded through the directory walk: the owned per-extension skip
/// breakdown handed back to the caller, plus a borrow of the scan-wide
/// [`FailureTally`] (shared with the probe workers) for entries the walk itself
/// cannot read. Bundled into one parameter so the recursion's argument list
/// stays inside clippy's limit.
struct WalkTally<'a> {
    skips: SkipTally,
    failures: &'a FailureTally,
    /// The directories of [`ScanOptions::nested`] that the walk has not got to.
    nested: HashSet<PathBuf>,
    /// Paths left out because the walk has their file by another one.
    doubles: Vec<Double>,
    /// The folder the walk began with.
    root: &'a Path,
    exclude: &'a Exclusions,
    /// How much each exclusion left out.
    excluded: Vec<u64>,
}

impl WalkTally<'_> {
    fn is_excluded(&mut self, path: &Path) -> bool {
        let found = self.exclude.find(path, self.root);
        if let Some(n) = found {
            log::debug!("excluded: {}", path.display());
            self.excluded[n] += 1;
        }
        found.is_some()
    }
}

/// A path that the walk came to and left out, or was asked for and did not come to.
#[derive(Debug, PartialEq, Eq)]
struct Double {
    path: PathBuf,
    /// Where in the walk's files the one is that it took for the same file.
    of: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RevalidateStats {
    pub updated: u64,
    pub unchanged: u64,
    /// Tracks under the root whose file is gone at the end of the pass, and that it did not
    /// prune. Those that `kept` counts are among them. A file that goes once the pass has found
    /// it unchanged, or a prune has seen that it is there, is left to the next pass: to count it
    /// would take a second look at every file.
    pub missing: u64,
    pub pruned: u64,
    /// Tracks a prune left although their file is gone, because its folder is
    /// missing or empty too. See [`revalidate_with`].
    pub kept: u64,
    pub failed: u64,
    /// Files that changed while they were read, so nothing was stored of what was read.
    pub raced: u64,
    /// Folders, links and other entries that the walk could not read. What is in them, or
    /// behind them, is not known.
    pub unread: u64,
}

impl RevalidateStats {
    /// How much the pass left undone: files that failed or changed while they were read,
    /// what the walk could not read, and tracks that a prune kept.
    pub fn undone(&self) -> u64 {
        self.failed + self.raced + self.unread + self.kept
    }
}

#[cfg(test)]
mod revalidate_stats_tests {
    use super::*;

    #[test]
    fn what_is_undone_is_what_failed_raced_was_not_read_or_was_kept() {
        let stats = RevalidateStats {
            updated: 100,
            unchanged: 200,
            missing: 400,
            pruned: 800,
            kept: 1,
            failed: 2,
            raced: 4,
            unread: 8,
        };
        assert_eq!(stats.undone(), 15);
    }
}

/// A track a prune would delete: see [`preview_prune`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrunedTrack {
    pub path: PathBuf,
    pub reason: PruneReason,
}

/// Why a prune deletes a track.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PruneReason {
    /// Its file is gone.
    Gone,
    /// Its file is there, in a form musefs does not serve: this says which.
    Unsupported(String),
}

impl std::fmt::Display for PruneReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PruneReason::Gone => f.write_str("the file is gone"),
            PruneReason::Unsupported(why) => f.write_str(why),
        }
    }
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// True if `path` has one of the extensions carrying an Ogg bitstream.
fn has_ogg_ext(path: &Path) -> bool {
    has_ext(path, "ogg") || has_ext(path, "oga") || has_ext(path, "opus")
}

/// True if `path` has an extension for a format the scanner can probe.
fn is_supported_audio(path: &Path) -> bool {
    has_ext(path, "flac")
        || has_ext(path, "mp3")
        || has_ext(path, "m4a")
        || has_ext(path, "m4b")
        || has_ogg_ext(path)
        || has_ext(path, "wav")
}

/// How an AppleDouble file begins: its number, and version 2. The number alone is not
/// enough, since an M4A whose first box has that size begins with it too.
const APPLEDOUBLE: [u8; 8] = [0x00, 0x05, 0x16, 0x07, 0x00, 0x02, 0x00, 0x00];

/// Is this one of the files that macOS writes beside each song on a drive or share that has
/// no room for its extra file data (#892)? `scan` counts those as skipped, not as failed.
///
/// This is an exception for one kind of file, and no precedent. It is made because
///
/// 1. the system writes them, not the user, who has nothing to fix, and they come back;
/// 2. the system gives them the extension of music, `._01.flac` for `01.flac`, which is the
///    only reason why a scan takes them for songs at all;
/// 3. they are known by a fixed signature, not guessed to be no music as they did not parse;
/// 4. no real song has that name and those bytes. An M4A can be constructed that does.
///
/// A file that is common, a nuisance or probably junk is still a failure if it does not
/// parse. The contents still do not choose the parser. Another exception needs the
/// maintainer's sign-off, as this one did (`scan-skips-appledouble` in the sign-offs in `docs/`),
/// and meeting these four points does not grant it.
///
/// One that cannot be read is not known to be one, and is left to the probe to report.
fn is_appledouble(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    if !(path.file_name()).is_some_and(|name| name.as_bytes().starts_with(b"._")) {
        return false;
    }
    let mut start = [0; APPLEDOUBLE.len()];
    crate::freshness::open_backing(path)
        .and_then(|file| file.read_exact_at(&mut start, 0))
        .is_ok_and(|()| start == APPLEDOUBLE)
}

/// Walk `root` with a throwaway failure tally — the callers that do not
/// aggregate walk errors (the legacy oracle scan, unit tests).
#[cfg(any(test, feature = "test-support"))]
fn collect_audio(
    root: &Path,
    out: &mut Vec<PathBuf>,
    follow_symlinks: bool,
) -> std::io::Result<SkipTally> {
    let failures = FailureTally::default();
    let exclude = Exclusions::default();
    collect_audio_with(root, &[], &exclude, out, follow_symlinks, None, &failures)
        .map(|(skips, _)| skips)
}

/// Walk `root`, and those of `nested` that this does not get to. Also returns the paths to
/// give to [`prefer_tracked`].
fn collect_audio_with(
    root: &Path,
    nested: &[PathBuf],
    exclude: &Exclusions,
    out: &mut Vec<PathBuf>,
    follow_symlinks: bool,
    progress: Option<&ProgressSink>,
    failures: &FailureTally,
) -> std::io::Result<(SkipTally, Vec<Double>)> {
    let mut visited = HashSet::new();
    let mut files_visited = HashMap::new();
    let (mut dirs, files): (Vec<_>, Vec<_>) = nested.iter().cloned().partition(|t| t.is_dir());
    // One inside another comes after it, and may have been walked with it.
    dirs.sort();
    let mut tally = WalkTally {
        skips: SkipTally::default(),
        failures,
        nested: dirs.iter().cloned().collect(),
        // Whatever else is there now is not for opening: a FIFO would never answer.
        doubles: (files.into_iter())
            .filter(|path| path.is_file())
            .map(|path| Double { path, of: None })
            .collect(),
        root,
        exclude,
        excluded: vec![0; exclude.len()],
    };
    if follow_symlinks && let Ok(meta) = std::fs::metadata(root) {
        visited.insert(dir_key(&meta));
    }
    for dir in std::iter::once(root).chain(dirs.iter().map(PathBuf::as_path)) {
        if dir != root && !tally.nested.contains(dir) {
            continue;
        }
        collect_audio_inner(
            dir,
            out,
            follow_symlinks,
            &mut visited,
            &mut files_visited,
            &mut tally,
            progress,
        )?;
    }
    if let Some(summary) = exclude.summary(&tally.excluded) {
        log::info!("{summary}");
    }
    Ok((tally.skips, tally.doubles))
}

/// Add those of `doubles` that have a track to `files`, unless they are there already, and
/// take out the ones without that the walk came to first.
///
/// A file with several names is ingested once when links are followed (#302). But where
/// more than one of them has a track, each is a row of its own to keep up to date. And
/// where one has, the file is in the store: another name for it is not to get a second
/// track, whichever of them the folder happens to list first.
///
/// Returns the names without a track that are left out.
fn prefer_tracked<M>(
    db: &Db<M>,
    files: &mut Vec<PathBuf>,
    doubles: Vec<Double>,
) -> Result<HashSet<PathBuf>> {
    if doubles.is_empty() {
        return Ok(HashSet::new());
    }
    let mut have: HashSet<PathBuf> = files.iter().cloned().collect();
    let mut stored_otherwise = HashSet::new();
    let mut untracked = Vec::new();
    for Double { path, of } in doubles {
        if !is_supported_audio(&path) {
            continue;
        }
        if db.get_track_by_path(&path)?.is_none() {
            untracked.push(path);
            continue;
        }
        if let Some(of) = of
            && db.get_track_by_path(&files[of])?.is_none()
        {
            stored_otherwise.insert(files[of].clone());
        }
        if have.insert(path.clone()) {
            files.push(path);
        }
    }
    files.retain(|path| !stored_otherwise.contains(path));
    stored_otherwise.extend(untracked);
    Ok(stored_otherwise)
}

fn collect_audio_inner(
    root: &Path,
    out: &mut Vec<PathBuf>,
    follow_symlinks: bool,
    visited: &mut HashSet<(u64, u64)>,
    files_visited: &mut HashMap<(u64, u64), usize>,
    tally: &mut WalkTally<'_>,
    progress: Option<&ProgressSink>,
) -> std::io::Result<()> {
    // A single unreadable subtree or vanished entry must drop only that entry,
    // not abort the whole ingest — matching the log-and-continue resilience of
    // the symlink arm below and `probe_file` (#534). The top-level root is
    // validated upstream by `scan_directory_with`'s canonicalize, so a genuine
    // bad root is still reported there.
    tally.nested.remove(root);
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            tally.failures.record(
                SkipReason::WalkUnreadable,
                format_args!("skipping directory {}: {e}", root.display()),
            );
            return Ok(());
        }
    };
    for entry in entries {
        if let Some(p) = progress {
            p.emit(ScanProgress::Looked);
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tally.failures.record(
                    SkipReason::WalkUnreadable,
                    format_args!("skipping unreadable entry in {}: {e}", root.display()),
                );
                continue;
            }
        };
        let path = entry.path();
        if tally.is_excluded(&path) {
            continue;
        }
        let ftype = match entry.file_type() {
            Ok(ftype) => ftype,
            Err(e) => {
                tally.failures.record(
                    SkipReason::WalkUnreadable,
                    format_args!("skipping {}: {e}", path.display()),
                );
                continue;
            }
        };
        if ftype.is_dir() {
            descend(
                &path,
                out,
                follow_symlinks,
                visited,
                files_visited,
                tally,
                progress,
            )?;
        } else if ftype.is_file() {
            if is_supported_audio(&path) {
                push_file(
                    &path,
                    out,
                    follow_symlinks,
                    files_visited,
                    &mut tally.doubles,
                    None,
                    progress,
                );
            } else {
                tally.skips.record(&path);
            }
        } else if ftype.is_symlink() {
            if !follow_symlinks {
                // Routine and expected (symlinks are off by default); a library
                // sitting next to symlinked dirs would otherwise flood stderr at
                // the default `warn` floor. The end-of-scan skip tally still
                // surfaces what was passed over.
                log::debug!(
                    "skipping symlink {} (pass --follow-symlinks to scan it)",
                    path.display()
                );
                continue;
            }
            // Resolved once, here, and the resolved path carried onward: the
            // target's name decides eligibility, the skip tally buckets it, dedup
            // and the already-present filter key on it, and the worker probes
            // and stores it (#766). The link's own name decides nothing, so a
            // link is ingested the same whether walked or passed as the root. A
            // directory is descended by its resolved path too, which keeps every
            // path under it canonical: nothing downstream resolves again, so the
            // probe reads exactly what was resolved (#684).
            let resolved = std::fs::canonicalize(&path)
                .and_then(|target| std::fs::metadata(&target).map(|meta| (target, meta)));
            match resolved {
                Ok((target, _)) if tally.is_excluded(&target) => {}
                Ok((target, meta)) if meta.is_dir() => {
                    descend(
                        &target,
                        out,
                        follow_symlinks,
                        visited,
                        files_visited,
                        tally,
                        progress,
                    )?;
                }
                Ok((target, meta)) if meta.is_file() => {
                    if is_supported_audio(&target) {
                        push_file(
                            &target,
                            out,
                            follow_symlinks,
                            files_visited,
                            &mut tally.doubles,
                            Some(&meta),
                            progress,
                        );
                    } else {
                        tally.skips.record(&target);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tally.failures.record(
                        SkipReason::WalkSymlink,
                        format_args!("skipping broken symlink {}: {e}", path.display()),
                    );
                }
            }
        } else {
            // A direct special file (FIFO, char/block device, socket) — not a
            // file, dir, or symlink. The audio invariant is unaffected (it is
            // never opened), but tally it so it surfaces in the skip breakdown
            // rather than vanishing without a trace, matching unsupported
            // regular files above (#544).
            tally.skips.record(&path);
        }
    }
    Ok(())
}

fn descend(
    path: &Path,
    out: &mut Vec<PathBuf>,
    follow_symlinks: bool,
    visited: &mut HashSet<(u64, u64)>,
    files_visited: &mut HashMap<(u64, u64), usize>,
    tally: &mut WalkTally<'_>,
    progress: Option<&ProgressSink>,
) -> std::io::Result<()> {
    if !follow_symlinks {
        return collect_audio_inner(
            path,
            out,
            follow_symlinks,
            visited,
            files_visited,
            tally,
            progress,
        );
    }
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            // `path` is a directory or a symlink to one; a failed `stat` cannot
            // tell them apart, so it buckets with the walk's other unreadables.
            tally.failures.record(
                SkipReason::WalkUnreadable,
                format_args!("skipping directory {}: {e}", path.display()),
            );
            return Ok(());
        }
    };
    if !visited.insert(dir_key(&meta)) {
        tally.failures.record(
            SkipReason::WalkCycle,
            format_args!("skipping symlink cycle at {}", path.display()),
        );
        return Ok(());
    }
    collect_audio_inner(
        path,
        out,
        follow_symlinks,
        visited,
        files_visited,
        tally,
        progress,
    )
}

fn dir_key(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// Collect one supported-extension file into `out`, deduplicating by target
/// identity when following symlinks so a real file and a symlink to it (or a
/// file reached via two symlink paths) are ingested once. `known_meta` is the
/// already-resolved target metadata when the caller has it (the symlink arm),
/// avoiding a second `stat`. This also combines hard links; for why, see "Hard links" in
/// `docs/src/architecture/tree-scanning.md`. Dedup is best-effort: if the target cannot be
/// `stat`ed we push it and let the probe pipeline count it rather than dropping
/// it silently.
fn push_file(
    path: &Path,
    out: &mut Vec<PathBuf>,
    follow_symlinks: bool,
    files_visited: &mut HashMap<(u64, u64), usize>,
    doubles: &mut Vec<Double>,
    known_meta: Option<&std::fs::Metadata>,
    progress: Option<&ProgressSink>,
) {
    if !follow_symlinks {
        out.push(path.to_path_buf());
        if let Some(p) = progress {
            p.emit(ScanProgress::Discovered {
                found: out.len() as u64,
            });
        }
        return;
    }
    let key = match known_meta {
        Some(m) => Some(dir_key(m)),
        None => std::fs::metadata(path).ok().map(|m| dir_key(&m)),
    };
    if let Some(&of) = key.and_then(|key| files_visited.get(&key)) {
        log::debug!("skipping duplicate backing target {}", path.display());
        doubles.push(Double {
            path: path.to_path_buf(),
            of: Some(of),
        });
        return;
    }
    if let Some(key) = key {
        files_visited.insert(key, out.len());
    }
    out.push(path.to_path_buf());
    if let Some(p) = progress {
        p.emit(ScanProgress::Discovered {
            found: out.len() as u64,
        });
    }
}

/// A backing file parsed into the fields a track row needs, plus its raw
/// `(key, value)` tags to seed.
#[derive(Debug)]
pub(crate) struct Probed {
    format: Format,
    audio_offset: u64,
    audio_length: u64,
    tags: Vec<(String, String)>,
    pictures: Vec<EmbeddedPicture>,
    binary_tags: Vec<EmbeddedBinaryTag>,
    /// FLAC STREAMINFO/SEEKTABLE as (kind, body) pairs; empty for other formats.
    structural_blocks: Vec<(String, Vec<u8>)>,
    /// The tags and pictures that could not be read, and so are not among these.
    skipped: Skipped,
    /// A digest of the file's bytes that are not audio; see [`digest_of_parts`].
    outside_audio: [u8; 32],
}

/// The digest of the `parts` of a file outside its audio, as they are in the file: all that
/// comes before the audio, or an M4A's `ftyp` and `moov`, and the tags after it.
///
/// It is what the fingerprint knows of the tags, so that it does not depend on how they are
/// read (#949), and of what a served header copies from the file's own (#837). So which
/// parts there are may not depend on it either, nor on how much of the file was read.
fn digest_of_parts<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in parts {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().into()
}

/// The bytes of `prefix` that come before the audio.
fn before_audio(prefix: &[u8], audio_offset: u64) -> &[u8] {
    prefix.get(..usize_from(audio_offset)).unwrap_or(prefix)
}

/// Assemble a WAV [`Probed`] from located audio bounds, reading tags and pictures
/// from `metadata`: the file, or what [`wav::read_without_audio`] made of it. `front` is
/// all that comes before the audio.
///
/// ID3v2 tags in front of the container (#809) are a fallback, as for a FLAC (see
/// [`flac_probed`]): the `id3 ` chunk and the INFO lists win per key.
fn wav_probed(metadata: &[u8], front: &[u8], bounds: &wav::WavBounds) -> Probed {
    let own = wav::read_metadata(metadata);
    let (mut tags, mut pictures) = (own.tags, own.pictures);
    let (mut binary_tags, mut skipped) = (own.binary_tags, own.skipped);
    if id3v2::starts_with_tag(front) {
        let id3 = mp3::read_leading(front);
        fill_absent_keys(&mut tags, id3.tags);
        if pictures.is_empty() {
            pictures = id3.pictures;
        }
        let present: HashSet<_> = binary_tags.iter().map(|t| t.key.clone()).collect();
        skipped.extend(id3.skipped);
        let absent = id3.binary_tags.into_iter();
        binary_tags.extend(absent.filter(|t| !present.contains(&t.key)));
    }
    let after = wav::tag_chunks_after_audio(metadata);
    Probed {
        format: Format::Wav,
        audio_offset: bounds.audio_offset,
        audio_length: bounds.audio_length,
        tags,
        pictures,
        binary_tags,
        structural_blocks: Vec::new(),
        skipped,
        outside_audio: digest_of_parts([front].into_iter().chain(after)),
    }
}

/// `probed`, all of whose tags are merged, with the credits of an MP3 or a WAV as text, so that
/// an edit can replace one (#937). They stay the frames they are if text cannot hold them, or if
/// the file would be over a limit with them as text and is not without.
///
/// For after the fingerprint: that is of the file, and a store has it from before.
fn with_credits_as_text(mut probed: Probed) -> Probed {
    if !matches!(probed.format, Format::Mp3 | Format::Wav) {
        return probed;
    }
    let keys: Vec<_> = stored_text(&probed).map(|(key, _)| key).collect();
    let room = musefs_db::limits::MAX_TAGS_PER_TRACK.saturating_sub(keys.len());
    let Some(credits) = mp3::credits_as_text(&keys, &probed.binary_tags, room) else {
        return probed;
    };
    let before = probed.tags.len();
    probed.tags.extend(credits);
    let (frames, others): (Vec<_>, _) = std::mem::take(&mut probed.binary_tags)
        .into_iter()
        .partition(|b| mp3::is_credits_frame(&b.key));
    probed.binary_tags = others;
    // The error goes nowhere, so neither does the path. Whatever else is wrong with the file
    // is found again when it is stored.
    if check_storable(Path::new(""), &probed).is_err() {
        probed.tags.truncate(before);
        probed.binary_tags.extend(frames);
    }
    probed
}

/// Assemble an MP3 [`Probed`] from located audio bounds, merging every ID3v2 tag
/// the locator found at either end of the file (#767, #768). `front` holds the
/// file from offset 0 and `tail` its last bytes, of a file `file_len` long.
/// Shared by the bounded and full-buffer probe paths.
fn mp3_probed(front: &[u8], tail: &[u8], file_len: u64, bounds: &mp3::Mp3Bounds) -> Probed {
    let metadata = mp3::read_metadata(front, tail, file_len, bounds);
    let tail_start = file_len - tail.len() as u64;
    // Found from the end of the file, so `tail` has them whole.
    let after = bounds
        .id3v2_tags
        .iter()
        .filter(|tag| tag.start >= bounds.audio_offset)
        .map(|tag| &tail[usize_from(tag.start - tail_start)..usize_from(tag.end - tail_start)]);
    let before = before_audio(front, bounds.audio_offset);
    Probed {
        format: Format::Mp3,
        audio_offset: bounds.audio_offset,
        audio_length: bounds.audio_length,
        tags: metadata.tags,
        pictures: metadata.pictures,
        binary_tags: metadata.binary_tags,
        structural_blocks: Vec::new(),
        skipped: metadata.skipped,
        outside_audio: digest_of_parts([before].into_iter().chain(after)),
    }
}

/// Assemble the FLAC `Probed` for an already-located audio region, reading tags
/// and pictures out of `prefix`.
///
/// A FLAC carrying a leading ID3v2 tag (#602) has that tag's contents ingested
/// too, as a *fallback*: the Vorbis comments are authoritative, and ID3 frames
/// only fill keys the Vorbis block does not define. So a file tagged both ways
/// keeps what a FLAC-aware editor wrote, while a file whose tags live only in
/// the ID3 header still lands in the store instead of being skipped. Pictures
/// follow the same rule — `PICTURE` blocks win outright, ID3 `APIC` frames are
/// the fallback. Several leading tags are merged first, by MP3's rule (#773), and
/// an ID3 comment or lyrics is the FLAC's `comment`/`lyrics` in any language.
///
/// The ID3 tag itself is not preserved: like MP3's, it is metadata, and the
/// synthesized file is regenerated metadata in front of untouched audio.
fn flac_probed(prefix: &[u8], scan: &flac::FlacScan) -> Probed {
    let (structural_blocks, binary_tags) = flac::split_preserved(&scan.preserved);
    // Neither fails here: the audio was located past every block they walk.
    let comments = flac::read_vorbis_comments_reporting(prefix).unwrap_or_default();
    let (mut tags, mut skipped) = (comments.tags, comments.skipped);
    let (mut pictures, bad) = flac::read_pictures_reporting(prefix).unwrap_or_default();
    skipped.extend(bad);
    fill_from_leading_id3(prefix, &mut tags, &mut pictures, &mut skipped);
    Probed {
        format: Format::Flac,
        audio_offset: scan.audio_offset,
        audio_length: scan.audio_length,
        tags,
        pictures,
        binary_tags,
        structural_blocks,
        skipped,
        outside_audio: digest_of_parts([before_audio(prefix, scan.audio_offset)]),
    }
}

/// Assemble the Ogg `Probed`, reading tags and pictures out of `prefix`, with any
/// ID3v2 tags in front of the stream (#809) as the fallback they are for a FLAC
/// (see [`flac_probed`]).
fn ogg_probed(prefix: &[u8], codec: ogg::Codec, audio_offset: u64, audio_length: u64) -> Probed {
    let comments = ogg::read_tags_reporting(prefix).unwrap_or_default();
    let (mut tags, mut skipped) = (comments.tags, comments.skipped);
    let (mut pictures, bad) = ogg::read_pictures_reporting(prefix).unwrap_or_default();
    for d in bad {
        skipped.add(|| format!("a picture ({} bytes): {}", d.bytes, d.reason));
    }
    fill_from_leading_id3(prefix, &mut tags, &mut pictures, &mut skipped);
    Probed {
        format: match codec {
            ogg::Codec::Opus => Format::Opus,
            ogg::Codec::Vorbis => Format::Vorbis,
            ogg::Codec::OggFlac => Format::OggFlac,
        },
        audio_offset,
        audio_length,
        tags,
        pictures,
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
        skipped,
        outside_audio: digest_of_parts([before_audio(prefix, audio_offset)]),
    }
}

/// Add what the ID3v2 tags in front of a FLAC or Ogg stream hold and the stream's
/// own metadata does not.
fn fill_from_leading_id3(
    prefix: &[u8],
    tags: &mut Vec<(String, String)>,
    pictures: &mut Vec<EmbeddedPicture>,
    skipped: &mut Skipped,
) {
    if !id3v2::starts_with_tag(prefix) {
        return;
    }
    let id3 = mp3::read_leading_text(prefix);
    skipped.extend(id3.skipped);
    let text = id3.tags.into_iter();
    fill_absent_keys(
        tags,
        text.map(|(k, v)| (mp3::key_outside_id3(k), v)).collect(),
    );
    if pictures.is_empty() {
        *pictures = id3.pictures;
    }
}

/// Append the `fallback` pairs whose key is absent from `tags`, comparing keys as
/// they are stored ([`storable_key`]) and case-insensitively, as the store does.
///
/// All-or-nothing per key: a key already in `tags` keeps every one of its values
/// and takes none from `fallback`, so two sources never interleave values for one
/// key (which would silently double a multi-value field like `artist`).
fn fill_absent_keys(tags: &mut Vec<(String, String)>, fallback: Vec<(String, String)>) {
    if fallback.is_empty() {
        return;
    }
    let stored_as = |key: &str| storable_key(key).map(|k| k.to_ascii_lowercase());
    let present: HashSet<_> = tags.iter().map(|(k, _)| stored_as(k)).collect();
    tags.extend(
        fallback
            .into_iter()
            .filter(|(k, _)| !present.contains(&stored_as(k))),
    );
}

/// Full-buffer probe (legacy path). Retained as the reference implementation the
/// bounded path is checked against (see the equivalence property test); the
/// bounded probe no longer falls back on it, since over a prefix cut short at
/// the probe ceiling it takes the prefix's end for the file's.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn probe_full(path: &Path, bytes: &[u8]) -> Option<Probed> {
    if has_ext(path, "flac") {
        Some(flac_probed(bytes, &flac::locate_audio(bytes).ok()?))
    } else if has_ext(path, "mp3") {
        let bounds = mp3::locate_audio(bytes).ok()?;
        Some(mp3_probed(bytes, bytes, bytes.len() as u64, &bounds))
    } else if has_ext(path, "m4a") || has_ext(path, "m4b") {
        let bounds = mp4::locate_audio(bytes).ok()?;
        let scan = mp4::read_structure(bytes).ok()?;
        let (pictures, art_drops) = mp4::read_pictures_reporting(bytes, MAX_ART_BYTES);
        let (tags, skipped) = mp4::read_tags_reporting(bytes);
        let (binary_tags, bin_drops) = mp4::read_binary_tags_reporting(bytes, MAX_BINARY_TAG_BYTES);
        // Oversize `covr`/`----` payloads fail the file (#644). This oracle path
        // has no error channel, so it reports the same verdict as `None` — which
        // its caller already counts as `failed`, matching the bounded probe.
        if let Some(e) = mp4_oversize_error(path, &art_drops, &bin_drops) {
            log::warn!("skipping {e}");
            return None;
        }
        Some(Probed {
            format: Format::M4a,
            audio_offset: bounds.audio_offset,
            audio_length: bounds.audio_length,
            tags,
            pictures,
            binary_tags,
            structural_blocks: Vec::new(),
            skipped,
            outside_audio: digest_of_parts([&*scan.ftyp, &*scan.moov]),
        })
    } else if has_ogg_ext(path) {
        let scan = ogg::locate_audio(bytes).ok()?;
        Some(ogg_probed(
            bytes,
            scan.codec,
            scan.audio_offset,
            scan.audio_length,
        ))
    } else if has_ext(path, "wav") {
        let bounds = wav::locate_audio(bytes).ok()?;
        let front = before_audio(bytes, bounds.audio_offset);
        Some(wav_probed(bytes, front, &bounds))
    } else {
        None
    }
}

/// Grow `prefix`, the file's bytes from offset 0, toward `len` bytes, reading
/// only the part it does not hold yet, and counting the read. A short read is
/// fine: the probe sees a shorter prefix, asks for more, and the next widening
/// reads on from wherever this one stopped. `len` must not be below
/// `prefix.len()`.
fn extend_window(file: &std::fs::File, prefix: &mut Vec<u8>, len: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let start = prefix.len();
    prefix.resize(usize_from(len), 0);
    let n = file.read_at(&mut prefix[start..], start as u64)?;
    prefix.truncate(start + n);
    crate::metrics::on_scan_read(n as u64);
    Ok(())
}

/// A backing file read through `Read` and `Seek`, with each read counted.
struct Counted<'a>(&'a std::fs::File);

impl std::io::Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        crate::metrics::on_scan_read(n as u64);
        Ok(n)
    }
}

impl std::io::Seek for Counted<'_> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

/// The window to read after a probe over `have` bytes answered
/// `NeedMore { up_to }`: what it asked for, but at least twice what it had, and
/// never past `cap`.
///
/// The doubling is what keeps a file with large metadata out of trouble. FLAC
/// asks for exactly the end of the next block header or body, so growing to
/// `up_to` alone cost two reads per block past the first window; a few large
/// cover scans used up the eight retries the probe allowed, and the
/// whole-buffer fallback behind them took its 64 MiB buffer's length for the
/// file's, storing the audio region of any larger file cut short at the
/// ceiling. Doubling covers any metadata below the ceiling in a few dozen
/// steps at most, each read only what the window lacks, so the probe needs no
/// fallback at all.
fn widened(have: u64, up_to: u64, cap: u64) -> u64 {
    up_to.max(have.saturating_mul(2)).min(cap)
}

/// Append exactly `len` bytes read at `offset` to `out`, counting the read.
///
/// `read_exact_at` rather than a tolerated short read (which is what
/// `extend_window` wants for a probe prefix that may run past EOF): the only
/// caller feeds this to a content fingerprint, which has to be deterministic,
/// so a window that cannot be filled is an error rather than a shorter sample.
/// Every window asked for lies inside the declared audio region, which the
/// store's geometry `CHECK` in turn requires to lie inside the file — so a
/// short one means a torn or mis-declared file, and failing it is the honest
/// answer.
fn read_into(
    file: &std::fs::File,
    offset: u64,
    len: usize,
    out: &mut Vec<u8>,
) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let base = out.len();
    out.resize(base + len, 0);
    file.read_exact_at(&mut out[base..], offset)?;
    crate::metrics::on_scan_read(len as u64);
    Ok(())
}

/// The file's end, for [`flac::locate_audio_bounded`] to look for an ID3v1 trailer in:
/// `None` where no `TAG` says there may be one, and the last frame of the audio with it
/// where one does.
fn read_flac_tail(file: &std::fs::File, file_len: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::os::unix::fs::FileExt;
    if !read_tail_128(file, file_len)?.is_some_and(|tail| tail.starts_with(b"TAG")) {
        return Ok(None);
    }
    let want = file_len.min(flac::FRAME_SEARCH_LEN + ID3V1_TRAILER_BYTES);
    let mut bytes = vec![0; usize_from(want)];
    file.read_exact_at(&mut bytes, file_len - want)?;
    crate::metrics::on_scan_read(want);
    Ok(Some(bytes))
}

/// Read the file's last 128 bytes, where an ID3v1 trailer would be, or `None`
/// if the file is shorter than 128 bytes.
fn read_tail_128(file: &std::fs::File, file_len: u64) -> std::io::Result<Option<[u8; 128]>> {
    if file_len < 128 {
        return Ok(None);
    }
    use std::os::unix::fs::FileExt;
    let mut buf = [0u8; 128];
    file.read_exact_at(&mut buf, file_len - 128)?;
    crate::metrics::on_scan_read(128);
    Ok(Some(buf))
}

/// The first window an MP3's tail read takes: an ID3v1 trailer, and the ID3v2.4
/// footer of a tag appended in front of it.
const MP3_TAIL_WINDOW: u64 = 138;

/// Most reads [`read_mp3_tail`] makes: the first window, two per appended tag the
/// format layer walks (it stops at 64), of which one is to see whether an audio frame
/// runs through it, one for the ID3v1 trailer, and one spare.
const MAX_MP3_TAIL_READS: usize = 131;

/// An MP3's trailing tags, and the window on the end of the file that holds them.
struct Mp3Tail {
    bytes: Vec<u8>,
    trailer: mp3::Mp3Trailer,
}

/// Read the end of an MP3 until every tag trailing its audio lies inside the
/// window (#768): [`MP3_TAIL_WINDOW`] bytes first, then back to wherever the
/// footers say the appended tags begin, plus one first window more for a further
/// footer or an ID3v1 trailer in front of them. The MPEG payload is never read.
///
/// Held to the probe ceiling, like the front of the file: `Ok(None)` when the
/// trailing tags reach further back than it, or do not walk, which the MP3 arm
/// of [`probe_prefix`] reports as unparseable.
fn read_mp3_tail(file: &std::fs::File, file_len: u64) -> std::io::Result<Option<Mp3Tail>> {
    use std::os::unix::fs::FileExt;
    let cap = file_len.min(MAX_PROBE_BYTES);
    let mut want = MP3_TAIL_WINDOW.min(cap);
    // The file's last `bytes.len()` bytes. `locate_trailer` only asks for more
    // than it was given, so each pass under the ceiling reads further back than
    // the last, and only the bytes in front of what it already holds: the whole
    // tail is read once, not once per widening.
    let mut bytes = Vec::new();
    for _ in 0..MAX_MP3_TAIL_READS {
        let fresh = want - bytes.len() as u64;
        let mut widened = vec![0u8; usize_from(want)];
        let (front, held) = widened.split_at_mut(usize_from(fresh));
        file.read_exact_at(front, file_len - want)?;
        crate::metrics::on_scan_read(fresh);
        held.copy_from_slice(&bytes);
        bytes = widened;
        match mp3::locate_trailer(&bytes, file_len) {
            Ok(Extent::Complete(trailer)) => return Ok(Some(Mp3Tail { bytes, trailer })),
            Ok(Extent::NeedMore { up_to }) => {
                let next = (up_to + MP3_TAIL_WINDOW).min(cap);
                // Short of what was asked for only when the ceiling cut it off.
                if up_to > next {
                    return Ok(None);
                }
                want = next;
            }
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

/// Take a file that ends sooner than it says, or than it did a moment ago, for one that
/// failed: the disk is not at fault. The s2 check of [`probe_file`] tells the two apart. Any
/// other error of a read stays one.
fn or_too_short(path: &Path, probed: std::io::Result<ProbeBody>) -> std::io::Result<ProbeBody> {
    match probed {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            Ok(ProbeBody::Failed(skipped(path, &e.to_string())))
        }
        probed => probed,
    }
}

/// Bounded probe of one backing file: open once, fstat before and after the
/// probe, and report `Raced` when the file moved mid-probe — so the stored
/// stamp, the probed bytes and the derived checksums provably share one inode
/// held still across the whole probe. Reads no more of the audio payload than
/// `tier` asks for (M4A uses the seek reader; front-anchored formats read only
/// the metadata extent, plus the fingerprint's bounded audio samples).
///
/// `tier`'s checksums are computed *here*, not by the caller, and from this
/// descriptor rather than by reopening the pathname. Both used to sit outside
/// the sandwich, which let a row pair one generation's stamp, geometry and tags
/// with another generation's hash (#690).
///
/// Returns `ProbeOutcome::Failed` for a supported-extension file that does not
/// parse, cannot be stored, or (at `--checksum=full`) cannot be hashed — all
/// counted as `failed` — and `ProbeOutcome::Raced` if the file changed under us.
/// A race outranks a failure, since a torn probe says nothing about whether the
/// settled file would parse or hash.
fn probe_file(
    path: &Path,
    window: usize,
    tier: ChecksumTier,
    inodes: &InodeKeeping,
) -> std::io::Result<ProbeOutcome> {
    let file = crate::freshness::open_backing(path)?;
    crate::metrics::on_scan_open();
    let meta = file.metadata()?;
    // Asked once per filesystem per pass: both stats below read this
    // descriptor, so the filesystem cannot change between them, and where it
    // renumbers files neither may record an inode the next remount changes
    // (#757).
    let keeps_inodes = inodes.of_file(&file, &meta);
    let s1 = BackingStamp::from_metadata(&meta).recordable(keeps_inodes);
    #[cfg(test)]
    fire_after_s1();

    let probed = or_too_short(path, probe_body(path, &file, s1.size, window))?;
    // Inside the sandwich: the s2 check below covers the checksum reads too.
    let settled = match probed {
        ProbeBody::Failed(f) => Err(f),
        ProbeBody::Parsed(p) => {
            let checksums = checksums_of(&file, &p, tier);
            #[cfg(test)]
            let checksums = checksum_fault(path)
                .filter(|_| tier != ChecksumTier::None)
                .map_or(checksums, Err);
            match checksums {
                Ok(c) => Ok((p, c)),
                Err(e) => Err(checksum_failure(path, &e)),
            }
        }
    };

    let s2 = BackingStamp::from_metadata(&file.metadata()?).recordable(keeps_inodes);
    if s1 != s2 {
        return Ok(ProbeOutcome::Raced);
    }
    Ok(match settled {
        Ok((p, c)) => ProbeOutcome::Probed(with_credits_as_text(p), s1, c),
        Err(f) => ProbeOutcome::Failed(Failure {
            stamp: Some(s1),
            ..f
        }),
    })
}

/// The failure a file gets when the checksum its tier asked for could not be
/// produced. Its own reason, so it lands in `ScanStats::failed` and in the
/// end-of-scan breakdown: a `--checksum=full` run that cannot hash a file used
/// to commit the row anyway, one tier below what the flag promised, behind a
/// warn nothing counted (#690).
fn checksum_failure(path: &Path, e: &std::io::Error) -> Failure {
    Failure::new(
        SkipReason::Checksum,
        format!("skipping {}: checksum failed: {e}", path.display()),
    )
}

/// The checksums `tier` asks for, read from the probe's own descriptor.
fn checksums_of(
    file: &std::fs::File,
    p: &Probed,
    tier: ChecksumTier,
) -> std::io::Result<Checksums> {
    Ok(match tier {
        ChecksumTier::None => Checksums::default(),
        ChecksumTier::Fingerprint => Checksums {
            fingerprint: Some(fingerprint_of(p.identity(), &audio_sample(file, p)?)),
            content_hash: None,
        },
        ChecksumTier::Full => Checksums {
            fingerprint: Some(fingerprint_of(p.identity(), &audio_sample(file, p)?)),
            content_hash: Some(full_file_hash(file)?),
        },
    })
}

/// Run [`probe_file`] under a panic boundary so a residual parser panic — one
/// the format layer's own bounds don't catch — drops just that file instead of
/// unwinding the scan worker thread. An unwound
/// worker would skip its `failed.fetch_add`, and a crafted directory could kill
/// every worker, closing the channel so the writer reports success while
/// silently truncating the rest of the library (#425). A caught panic is folded
/// into a `Panicked` `ProbeOutcome::Failed`, which the worker already counts as
/// `failed` — and which keeps its `error` level when the caller logs it, since a
/// panic is a musefs bug rather than a property of the library being scanned.
/// Mirrors the read path's `read_outcome` boundary (#359).
fn probe_file_caught(
    path: &Path,
    window: usize,
    tier: ChecksumTier,
    inodes: &InodeKeeping,
) -> std::io::Result<ProbeOutcome> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        probe_file(path, window, tier, inodes)
    })) {
        Ok(res) => res,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("<non-string panic>");
            Ok(ProbeOutcome::Failed(Failure::new(
                SkipReason::Panicked,
                format!(
                    "scan worker panicked probing {}: {msg}; counting as failed",
                    path.display()
                ),
            )))
        }
    }
}

/// The stamp to serve `track` at when ctime is all that has moved since it was
/// scanned, or `None` when the file is no longer the one the row describes.
///
/// The proof is the one `revalidate` goes by when it keeps `content_version`
/// across such a change: the fingerprint covers the audio bounds, the bytes
/// with the tags and the art, and samples of the audio, so an equal one means the stored layout still
/// fits the file. A rewrite between the samples, at the same size and with its
/// mtime put back, passes here. That is so for a row with a full hash as well, which a
/// revalidate would hold to it: this runs while something waits to open or list the
/// file, and one `chmod -R` would have every listing read the library from end to end.
/// The next `revalidate --checksum full` finds such a rewrite. A row with no
/// fingerprint has nothing to be checked against.
pub(crate) fn same_content(
    track: &musefs_db::Track,
    row_stamp: &BackingStamp,
) -> Option<BackingStamp> {
    let stored = track.fingerprint.as_deref()?;
    let outcome = probe_file_caught(
        &track.backing_path,
        WINDOW,
        ChecksumTier::Fingerprint,
        &InodeKeeping::default(),
    );
    let Ok(ProbeOutcome::Probed(_, probed_at, checksums)) = outcome else {
        return None;
    };
    // The probe's own stamp, not the caller's: it is the one the bytes just read
    // were held to.
    let moved = BackingStamp {
        ctime_ns: probed_at.ctime_ns,
        ..*row_stamp
    };
    let same = checksums.fingerprint.as_deref() == Some(stored) && moved.matches_live(&probed_at);
    same.then_some(moved)
}

/// The per-format metadata dispatch for one already-opened backing file, over
/// its first `file_len` bytes. Split out of `probe_file` so the fstat-sandwich
/// wrapper stays legible. Never reads the audio payload (M4A and WAV use a seek
/// reader; front-anchored formats read only the metadata extent).
/// `ProbeBody::Failed` is an unsupported/unparseable/oversize file — a verdict
/// for the caller to tally and log, distinct from the outer `Err`, which is an
/// I/O error on the already-open file.
fn probe_body(
    path: &Path,
    file: &std::fs::File,
    file_len: u64,
    window: usize,
) -> std::io::Result<ProbeBody> {
    // M4A: seek reader, never touches mdat.
    if has_ext(path, "m4a") || has_ext(path, "m4b") {
        let mut f = Counted(file);
        let scan = match mp4::read_structure_from(&mut f, file_len) {
            Ok(s) => s,
            Err(mp4::Mp4ScanError::Io(e)) => return Err(e),
            Err(e) => {
                return Ok(ProbeBody::Failed(match e {
                    // 1.3.0 stored these, and no open of one can succeed.
                    mp4::Mp4ScanError::Format(ref e) if e.is_unsupported() => {
                        Failure::unsupported(path, e.to_string())
                    }
                    _ => skipped(path, &e.to_string()),
                }));
            }
        };
        let (pictures, art_drops) = mp4::read_pictures_reporting(&scan.moov, MAX_ART_BYTES);
        let (tags, skipped) = mp4::read_tags_reporting(&scan.moov);
        let (binary_tags, bin_drops) =
            mp4::read_binary_tags_reporting(&scan.moov, MAX_BINARY_TAG_BYTES);
        // Oversize `covr`/`----` payloads fail the file (#644). Reported as
        // "no probe result", which the caller counts as `failed` — the same
        // verdict `check_storable` produces for every other format, reached one
        // layer earlier because the payload is never materialized here.
        if let Some(e) = mp4_oversize_error(path, &art_drops, &bin_drops) {
            return Ok(ProbeBody::Failed(Failure::new(
                SkipReason::Oversize,
                format!("skipping {e}"),
            )));
        }
        return Ok(ProbeBody::Parsed(Probed {
            format: Format::M4a,
            audio_offset: scan.mdat_payload_offset,
            audio_length: scan.mdat_payload_len,
            tags,
            pictures,
            binary_tags,
            structural_blocks: Vec::new(),
            skipped,
            outside_audio: digest_of_parts([&*scan.ftyp, &*scan.moov]),
        }));
    }

    // WAV: seeks from chunk to chunk, past the audio, since tags may follow it.
    if has_ext(path, "wav") {
        let mut f = Counted(file);
        let failure = match wav::read_without_audio(&mut f, file_len, MAX_PROBE_BYTES) {
            Ok(wav) => {
                let probed = wav_probed(&wav.metadata, &wav.front, &wav.bounds);
                return Ok(ProbeBody::Parsed(probed));
            }
            Err(wav::WavReadError::Io(e)) => return Err(e),
            Err(wav::WavReadError::Format(e)) => match refused(&e) {
                Probe::Unsupported(why) => Failure::unsupported(path, why),
                Probe::Skip(why) => skipped(path, &why),
                Probe::Done(_) | Probe::NeedMore(_) => unreachable!("a refusal"),
            },
            Err(e) => skipped(path, &e.to_string()),
        };
        return Ok(ProbeBody::Failed(failure));
    }

    // Front-anchored formats: read a window, widen on NeedMore.
    // Never read past the probe ceiling, however large the file or whatever a
    // (possibly corrupt) header asks for via `NeedMore`.
    let probe_cap = file_len.min(MAX_PROBE_BYTES);
    let mut prefix = Vec::new();
    // At least the `ID3` magic, which decides below what to read of the file's end.
    extend_window(file, &mut prefix, (window as u64).max(3).min(probe_cap))?;
    // Only the FLAC arm of probe_prefix consumes the 128-byte ID3v1 tail, for the
    // rare file that puts an ID3v2 tag in front of the `fLaC` marker (#602) — a
    // stock .flac still pays no tail read (#67). An Ogg file finds its own in the
    // tail read for the chain check below. The
    // `ID3` magic sits in the first 3 bytes, so this verdict does not change as
    // the window widens below.
    let tail = if has_ext(path, "flac") && flac::has_leading_id3(&prefix) {
        read_flac_tail(file, file_len)?
    } else {
        None
    };
    // An MP3 reads its trailing tags whole, as far back as their footers say.
    let mp3_tail = if has_ext(path, "mp3") {
        read_mp3_tail(file, file_len)?
    } else {
        None
    };
    // Ogg's chain check reads the file's final page; nothing else needs a tail
    // that wide, and no other format reads one at all.
    let ogg_tail = if has_ogg_ext(path) {
        Some(read_ogg_tail(file, file_len, &prefix)?)
    } else {
        None
    };
    for _ in 0..MAX_WIDEN_STEPS {
        match probe_prefix(
            path,
            &prefix,
            file_len,
            tail.as_deref(),
            mp3_tail.as_ref(),
            ogg_tail.as_ref(),
        ) {
            Probe::Done(p) => return Ok(ProbeBody::Parsed(p)),
            Probe::Skip(why) => {
                return Ok(ProbeBody::Failed(skipped(path, &why)));
            }
            Probe::Unsupported(why) => {
                return Ok(ProbeBody::Failed(Failure::unsupported(path, why)));
            }
            Probe::NeedMore(up_to) => {
                // Read everything we're willing to probe? Widening can't help.
                let have = prefix.len() as u64;
                if have >= probe_cap {
                    break;
                }
                extend_window(file, &mut prefix, widened(have, up_to, probe_cap))?;
            }
        }
    }
    // Nothing parsed within the ceiling. There is no whole-buffer re-parse to
    // fall back on: the dispatch above has already judged every byte up to the
    // ceiling, against the real file length and the real tails, and a re-parse
    // of the same prefix could only agree with it — or, for a file longer than
    // the ceiling, mistake the prefix's end for the file's, which stored the
    // audio region cut short and ran the Ogg chain check mid-file.
    Ok(ProbeBody::Failed(unparseable(path, file_len)))
}

/// The verdict on a file that musefs cannot make out, and `why`.
fn skipped(path: &Path, why: &str) -> Failure {
    let message = format!("skipping {}: {why}", path.display());
    Failure::new(SkipReason::Unparseable, message)
}

/// The "nothing parsed" verdict for one file, naming the probe ceiling when the
/// file is large enough that the ceiling is the likely reason.
fn unparseable(path: &Path, file_len: u64) -> Failure {
    let message = if file_len > MAX_PROBE_BYTES {
        format!(
            "skipping {}: no parseable metadata within first {MAX_PROBE_BYTES} bytes",
            path.display()
        )
    } else {
        format!("skipping {}: no parseable audio metadata", path.display())
    };
    Failure::new(SkipReason::Unparseable, message)
}

/// Outcome of a single bounded dispatch attempt against the current `prefix`.
enum Probe {
    Done(Probed),
    NeedMore(u64),
    /// The file is not servable, for the reason named — which reaches the user as
    /// `skipping <path>: <reason>`.
    Skip(String),
    /// The file parsed, but is in a shape musefs refuses to serve. Reported the
    /// same way as [`Probe::Skip`], under its own reason (#747).
    Unsupported(String),
}

/// What [`Probe::Skip`] says when nothing about a file parsed at all.
const UNPARSEABLE: &str = "no parseable audio metadata";

/// The verdict on a file whose format-layer probe failed: one musefs knows and does
/// not serve is refused by name, and one that contradicts itself with what is wrong.
fn refused(e: &FormatError) -> Probe {
    if e.is_unsupported() {
        Probe::Unsupported(e.to_string())
    } else if matches!(e, FormatError::Damaged(_)) {
        Probe::Skip(e.to_string())
    } else {
        Probe::Skip(UNPARSEABLE.into())
    }
}

/// The last page-sized window of a file, for the Ogg final-page check (#722).
struct OggTail {
    bytes: Vec<u8>,
    start: u64,
}

/// Read the last [`ogg::MAX_PAGE_BYTES`] of the file (or all of it, if shorter),
/// which is wide enough to hold the final page whole whatever its size. `front` is the
/// start of the file: where [`ogg::classify_end`] will look for a trailer, there is
/// room for one too.
fn read_ogg_tail(file: &std::fs::File, file_len: u64, front: &[u8]) -> std::io::Result<OggTail> {
    use std::os::unix::fs::FileExt;
    let trailer = if id3v2::starts_with_tag(front) {
        ID3V1_TRAILER_BYTES
    } else {
        0
    };
    let want = file_len.min(ogg::MAX_PAGE_BYTES + trailer);
    let start = file_len - want;
    let mut bytes = vec![0u8; usize_from(want)];
    file.read_exact_at(&mut bytes, start)?;
    crate::metrics::on_scan_read(want);
    Ok(OggTail { bytes, start })
}

/// Dispatch the front-anchored formats against `prefix` + `file_len`.
fn probe_prefix(
    path: &Path,
    prefix: &[u8],
    file_len: u64,
    tail: Option<&[u8]>,
    mp3_tail: Option<&Mp3Tail>,
    ogg_tail: Option<&OggTail>,
) -> Probe {
    if has_ext(path, "flac") {
        match flac::locate_audio_bounded(prefix, file_len, tail) {
            Ok(Extent::Complete(scan)) => Probe::Done(flac_probed(prefix, &scan)),
            Ok(Extent::NeedMore { up_to }) => Probe::NeedMore(up_to),
            Err(e) => refused(&e),
        }
    } else if has_ext(path, "mp3") {
        // No tail: its trailing tags reach past the probe ceiling, or do not walk.
        let Some(mp3_tail) = mp3_tail else {
            return Probe::Skip(UNPARSEABLE.into());
        };
        match mp3::locate_audio_bounded(prefix, file_len, &mp3_tail.trailer) {
            Ok(Extent::Complete(b)) => {
                Probe::Done(mp3_probed(prefix, &mp3_tail.bytes, file_len, &b))
            }
            Ok(Extent::NeedMore { up_to }) => Probe::NeedMore(up_to),
            Err(e) => refused(&e),
        }
    } else if has_ogg_ext(path) {
        match ogg::read_metadata_bounded(prefix, file_len) {
            Ok(Extent::Complete(header)) => {
                let (audio_end, chaining) = ogg_tail
                    .map_or((file_len, ogg::Chaining::Unknown), |t| {
                        ogg::classify_end(prefix, &t.bytes, t.start, header.serial)
                    });
                let Some(audio_length) = audio_end.checked_sub(header.audio_offset) else {
                    return Probe::Skip(UNPARSEABLE.into());
                };
                // The header region only proves the file is not multiplexed. A
                // chain's second bitstream begins after the first one's audio, so
                // it is the *final* page that gives it away (#722).
                //
                // Matched exhaustively rather than compared with `==`: `Chaining`
                // stays exhaustive so that a verdict added to it has to be placed
                // here, as refused or served, instead of being served by default.
                match chaining {
                    ogg::Chaining::Chained => {
                        return Probe::Unsupported(
                            "chained Ogg (more than one logical bitstream)".to_string(),
                        );
                    }
                    ogg::Chaining::Single | ogg::Chaining::Unknown => {}
                }
                Probe::Done(ogg_probed(
                    prefix,
                    header.codec,
                    header.audio_offset,
                    audio_length,
                ))
            }
            Ok(Extent::NeedMore { up_to }) => Probe::NeedMore(up_to),
            Err(e) => refused(&e),
        }
    } else {
        Probe::Skip(UNPARSEABLE.into())
    }
}

/// How much checksum work a scan does per file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChecksumTier {
    /// No checksums (legacy behavior).
    None,
    /// Compute the cheap fingerprint only. Rides the probe: the hash covers the
    /// bytes outside the audio, which the probe has read, plus three bounded audio
    /// windows from the descriptor it already holds (see `audio_sample`), so the
    /// extra I/O is a per-file constant rather than a pass over the file.
    Fingerprint,
    /// Fingerprint plus an eager full-file SHA-256. A file this tier cannot
    /// hash is failed under `SkipReason::Checksum` rather than ingested one
    /// tier lower (#690).
    Full,
}

/// How a fingerprint match is confirmed before a retarget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MatchStrictness {
    /// Confirm with the full hash when the candidate has one; else trust the
    /// fingerprint.
    Auto,
    /// Fingerprint match is always sufficient; never read the full file.
    Fast,
    /// Require a full-hash match; refuse the retarget if the candidate has no
    /// stored content_hash.
    Strict,
}

/// Whether the writer overwrites curated metadata or only refreshes structural
/// serving facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WritePolicy {
    /// Full upsert: track row, checksums, tags, binary tags, structural blocks,
    /// and art. What `scan --force` asks for.
    Full,
    /// The same for a file that has no track, and nothing for one that has: a plain
    /// scan. It leaves out the files it knows before it reads any, but a track can be
    /// added while it reads (#841).
    Add,
    /// Layer-A-only refresh: track row, checksums, and structural blocks. Of a track
    /// that is there: one that was deleted meanwhile is not brought back.
    StructuralOnly,
}

impl WritePolicy {
    /// Does it write tags and art?
    fn writes_metadata(self) -> bool {
        self != WritePolicy::StructuralOnly
    }
}

/// What became of a probed file.
enum Ingested {
    Written,
    /// Written over the track that was at this path.
    Replaced,
    /// Given the track of a file that is gone from this path.
    Moved(PathBuf),
    /// The [`WritePolicy`] had nothing to write: the track was added, or deleted, by
    /// something else since the pass began.
    Left,
    /// Nothing yet: it may have moved, and it takes its full hash to tell. That is for the
    /// caller to work out while it does not keep the store from others, and to try again.
    Unhashed(Box<Unit>),
    /// The file is no longer the one that was probed.
    Raced,
}

/// Knobs for a scan. `jobs == 0` means "use available parallelism".
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(clippy::struct_excessive_bools)] // independent scan toggles, not a state machine
pub struct ScanOptions {
    pub jobs: usize,
    /// Initial probe read window in bytes; widened on `NeedMore`.
    pub window: usize,
    /// In-flight art-byte budget and per-batch byte-flush threshold.
    pub batch_bytes: u64,
    /// Follow symlinks during collection. Off by default: symlinks are logged
    /// and skipped, which keeps the walk immune to directory-symlink cycles.
    pub follow_symlinks: bool,
    /// Optional progress callback. `None` (the default) disables reporting.
    pub progress: Option<ProgressSink>,
    /// Which checksums to compute and store this scan.
    pub checksum: ChecksumTier,
    /// How a refind fingerprint match is confirmed before retargeting.
    pub strictness: MatchStrictness,
    /// Scan only: re-ingest files already present in the DB, overwriting
    /// curated metadata. Off by default; bare scan is additive.
    pub force: bool,
    /// Revalidate only: delete tracks whose backing file is gone, and tracks
    /// whose file is present but refused as unsupported (#747), then GC
    /// orphaned art. Off by default.
    pub prune: bool,
    /// With `prune`, also delete the tracks whose folder is gone along with the file.
    pub prune_recursive: bool,
    /// With `prune`, the caller has seen to it that the storage is there: also delete
    /// the tracks that went with a folder now empty, and those of a root where no
    /// track has its file, which otherwise fails as
    /// [`CoreError::LibraryMissing`](crate::error::CoreError::LibraryMissing).
    pub prune_confirmed: bool,
    /// Revalidate only: canonical paths below the root that were asked for by name. The
    /// walk of the root can miss one, behind a folder that cannot be listed. They are part
    /// of the same pass, so each track below the root is updated and pruned once.
    pub nested: Vec<PathBuf>,
    /// What below the root to leave alone: it is not read, and what is stored of it stays.
    pub exclude: Exclusions,
    /// Revalidate only: the root was resolved before, and `nested` along with it. If it
    /// leads elsewhere by now, the pass fails before it does anything, as it does for one of
    /// `nested` in any case.
    pub root_resolved: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            jobs: 0,
            window: WINDOW,
            batch_bytes: BATCH_BYTES,
            follow_symlinks: false,
            progress: None,
            checksum: ChecksumTier::Fingerprint,
            strictness: MatchStrictness::Auto,
            force: false,
            prune: false,
            prune_recursive: false,
            prune_confirmed: false,
            nested: Vec::new(),
            exclude: Exclusions::default(),
            root_resolved: false,
        }
    }
}

fn effective_jobs(jobs: usize) -> usize {
    if jobs != 0 {
        return jobs;
    }
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// One file for the pipeline to probe.
struct Queued {
    path: PathBuf,
    /// Its stamp when the pass decided to update it. That holds for no other file, so one
    /// with another stamp by the time it is probed counts as raced (#890).
    decided_at: Option<BackingStamp>,
    /// Whether it could not be read for that decision. It is probed all the same, for why it
    /// fails, but not stored if it does not.
    unchecked: bool,
}

/// One probed file ready to write, plus its art-byte weight for backpressure.
struct Unit {
    abs_path: PathBuf,
    stamp: BackingStamp,
    probed: Probed,
    weight: u64,
    fingerprint: Option<String>,
    content_hash: Option<String>,
    arrival: Arrival,
    /// The line to log of it once stored: see [`partial_metadata`].
    partial: Option<String>,
}

/// What [`hash_arrival`] found of a file at a path that has no track.
enum Arrival {
    /// Nothing has asked for its hash yet.
    NotLookedAt,
    /// Its full hash, or that there is none to be had.
    Hashed(Option<String>),
}

/// In-memory byte weight of a `Probed`, used for batch backpressure
/// (`ScanOptions::batch_bytes`). Counts every buffered payload — pictures plus FLAC
/// structural blocks and binary tags — so large preserved blocks can't slip the
/// budget the way picture-only accounting did.
fn payload_weight(p: &Probed) -> u64 {
    let pictures: u64 = p.pictures.iter().map(|pic| pic.data.len() as u64).sum();
    let binary: u64 = p.binary_tags.iter().map(|t| t.payload.len() as u64).sum();
    let structural: u64 = p
        .structural_blocks
        .iter()
        .map(|(_, body)| body.len() as u64)
        .sum();
    pictures + binary + structural
}

/// The universal `tags.key` floor, mirrored from the DB `CHECK` exactly: a key
/// must be non-empty and contain no byte below 0x20 (the control chars the DB
/// rejects via its GLOB range; NUL also fails here, the DB's documented blind
/// spot). DEL (0x7F) and high/non-ASCII bytes are accepted, matching the DB.
/// Distinct from the strict Vorbis `is_valid_key` (which also bars `=`, 0x7E,
/// 0x7F, and non-ASCII) — applying that here would wrongly drop legal MP3/M4A
/// custom keys containing `=`/`:`/space.
fn key_passes_floor(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b >= 0x20)
}

/// The tag the Lidarr plugin marks its own rows with, and deletes rows by. It is
/// served like any other, so a file copied out of a mount carries it, and only the
/// plugin may say a row is Lidarr's: a scan never stores it (#829).
const LIDARR_MARKER: &str = "musefs_lidarr_managed";

/// `key` as the store can hold it: each run of control characters is a space, or
/// nothing at either end. `None` when that leaves no name.
fn storable_key(key: &str) -> Option<Cow<'_, str>> {
    if key_passes_floor(key) {
        return Some(key.into());
    }
    let words: Vec<&str> = key
        .split(|c: char| c.is_ascii_control() && c != '\x7f')
        .filter(|word| !word.is_empty())
        .collect();
    (!words.is_empty()).then(|| words.join(" ").into())
}

/// Every store cap the scanner can trip on an honest read of a legal file,
/// checked in one place before anything is written (#644).
///
/// A violation fails **that file**, not the scan. The caps are DB `CHECK`
/// constraints, so before this existed an over-cap tag surfaced as
/// `CHECK constraint failed: ...` from inside a batch commit — fatal, and with
/// the per-file context already gone. Checking here instead means the caller
/// counts one `failed` file, names it, and keeps going.
///
/// It also replaces the older drop-and-warn treatment of oversize art and
/// binary tags (#284): silently omitting a payload from the store leaves the
/// user with a mount that is quietly missing data, and a `warn` buried in a
/// scan of ten thousand files is easy to miss. Refusing the file is louder and
/// leaves no state nobody asked for.
///
/// Units are not uniform and the messages say which applies: SQLite's `length()`
/// counts **characters** on a TEXT column but **bytes** on a blob, and the
/// schema deliberately uses `length(CAST(value AS BLOB))` for `tags.value` so
/// its cap is a real memory bound (#505).
fn check_storable(abs_path: &Path, probed: &Probed) -> Result<()> {
    // The two scanner-owned caps are `usize` consts; the DB's are `i64` because
    // they are compared against SQLite `length()`. Convert once here so the
    // per-field checks below all read the same way.
    let art_cap = i64::try_from(MAX_ART_BYTES).expect("art cap fits i64");
    let binary_cap = i64::try_from(MAX_BINARY_TAG_BYTES).expect("binary tag cap fits i64");
    let too_large = |item: String, len: usize, cap: i64, unit: &'static str| {
        crate::error::CoreError::TrackFieldTooLarge {
            path: abs_path.to_path_buf(),
            item,
            len: len as u64,
            cap: cap.unsigned_abs(),
            unit,
        }
    };

    // What the mount reads of one track. More rows than that are no error to the store.
    let (tags_cap, art_cap_rows) = (
        musefs_db::limits::MAX_TAGS_PER_TRACK,
        musefs_db::limits::MAX_ART_ROWS_PER_TRACK,
    );
    let binary_tags = (probed.binary_tags.iter())
        .filter(|b| !b.payload.is_empty() && storable_key(&b.key).is_some())
        .count();
    for (what, count, cap) in [
        ("tags", stored_text(probed).count(), tags_cap),
        ("binary tags", binary_tags, tags_cap),
        ("pictures", probed.pictures.len(), art_cap_rows),
    ] {
        if count > cap {
            return Err(crate::error::CoreError::TrackHasTooMany {
                path: abs_path.to_path_buf(),
                what,
                count,
                cap,
            });
        }
    }

    for (key, value) in stored_text(probed) {
        let key_chars = key.chars().count();
        if i64::try_from(key_chars).unwrap_or(i64::MAX) > MAX_TAG_KEY_LEN {
            return Err(too_large(
                format!("tag key {key:?}"),
                key_chars,
                MAX_TAG_KEY_LEN,
                "characters",
            ));
        }
        if i64::try_from(value.len()).unwrap_or(i64::MAX) > MAX_TAG_VALUE_LEN {
            return Err(too_large(
                format!("tag {key:?}"),
                value.len(),
                MAX_TAG_VALUE_LEN,
                "bytes",
            ));
        }
    }

    for b in &probed.binary_tags {
        if b.payload.len() > MAX_BINARY_TAG_BYTES {
            return Err(too_large(
                format!("binary tag {:?}", b.key),
                b.payload.len(),
                binary_cap,
                "bytes",
            ));
        }
    }

    for p in &probed.pictures {
        if p.data.len() > MAX_ART_BYTES {
            return Err(too_large(
                format!("embedded {} art", p.mime),
                p.data.len(),
                art_cap,
                "bytes",
            ));
        }
        let mime_chars = p.mime.chars().count();
        if i64::try_from(mime_chars).unwrap_or(i64::MAX) > MAX_ART_MIME_LEN {
            return Err(too_large(
                "art MIME type".to_string(),
                mime_chars,
                MAX_ART_MIME_LEN,
                "characters",
            ));
        }
        let desc_chars = p.description.chars().count();
        if i64::try_from(desc_chars).unwrap_or(i64::MAX) > MAX_ART_DESCRIPTION_LEN {
            return Err(too_large(
                format!("description of the embedded {} art", p.mime),
                desc_chars,
                MAX_ART_DESCRIPTION_LEN,
                "characters",
            ));
        }
    }

    check_metadata_fits_format(abs_path, probed)
}

/// Reject a file whose tags, taken together, cannot fit the metadata container
/// its format synthesizes into.
///
/// Only the FLAC family needs this, and the reachable case is narrower than it
/// looks. A stock FLAC cannot trip it: its whole `VORBIS_COMMENT` body is
/// length-prefixed with 24 bits, so the comments inside can never sum past the
/// ceiling they were read from. What breaks that arithmetic is a **second tag
/// source merged into the first** — a FLAC or Ogg FLAC carrying a leading ID3v2 tag (#602, #809),
/// whose absent keys `fill_absent_keys` appends. ID3v2's synchsafe tag size is
/// 256 MiB, so the merged set can exceed what a FLAC comment block can hold.
///
/// Left unchecked, such a file scans clean and then fails synthesis with
/// `FormatError::TooLarge`, serving `EIO` on every read — a file that is
/// present in the mount and unreadable, with nothing in the scan log to explain
/// it. That is precisely the unanticipated state the fail-the-file policy
/// exists to prevent, so the arithmetic runs here, where it can still name the
/// file.
///
/// The length is the one the comment block will have.
///
/// An MP3 or a WAV gets an ID3v2 tag, whose length is 28 bits. A file with two tags near
/// that can hold more than fits in one. Where it comes anywhere near, the tag is made as
/// for serving, without the payloads.
///
/// The remaining formats need no equivalent. Ogg Opus/Vorbis comment packets
/// carry 32-bit lengths and span pages, and MP4 uses 32-bit box lengths.
fn check_metadata_fits_format(abs_path: &Path, probed: &Probed) -> Result<()> {
    let format_name = match probed.format {
        Format::Flac => "FLAC",
        Format::OggFlac => "Ogg FLAC",
        Format::Mp3 | Format::Wav => return check_id3_tag_fits(abs_path, probed),
        _ => return Ok(()),
    };
    let cap = musefs_format::flac::MAX_BLOCK_BODY;
    let keys: Vec<_> = stored_text(probed).collect();
    let len = musefs_format::flac::comment_block_len(keys.iter().map(|(k, v)| (&**k, *v)));
    if len > cap {
        return Err(crate::error::CoreError::TrackMetadataTooLarge {
            path: abs_path.to_path_buf(),
            what: "its tag block would be",
            format: format_name,
            len,
            cap,
        });
    }
    Ok(())
}

/// The text tags that are stored of `probed`.
fn stored_text(probed: &Probed) -> impl Iterator<Item = (Cow<'_, str>, &str)> {
    (probed.tags.iter())
        .filter_map(|(key, value)| Some((storable_key(key)?, value.as_str())))
        .filter(|(key, _)| !key.eq_ignore_ascii_case(LIDARR_MARKER))
}

fn check_id3_tag_fits(abs_path: &Path, probed: &Probed) -> Result<()> {
    use musefs_format::{ArtInput, BinaryTagInput, BlobLen, TagInput, mp3};

    let tags: Vec<TagInput> = stored_text(probed)
        .map(|(key, value)| TagInput::new(&key, value))
        .collect();
    let length = |bytes: &[u8]| BlobLen::new(bytes.len() as u64);
    let binary: Vec<BinaryTagInput> = (probed.binary_tags.iter())
        .filter(|b| storable_key(&b.key).is_some())
        .filter_map(|b| {
            Some(BinaryTagInput {
                key: b.key.clone(),
                payload_id: 0,
                len: length(&b.payload)?,
            })
        })
        .collect();
    let arts: Vec<ArtInput> = (probed.pictures.iter())
        .filter_map(|p| {
            Some(ArtInput {
                art_id: 0,
                mime: p.mime.clone(),
                description: p.description.clone(),
                picture_type: p.picture_type,
                width: p.width,
                height: p.height,
                depth: p.depth,
                colors: p.colors,
                data_len: length(&p.data)?,
            })
        })
        .collect();
    match mp3::synthesize_layout(0, 1, &tags, &binary, &arts) {
        Err(musefs_format::FormatError::TooLarge) => {
            let text = (probed.tags.iter()).map(|(k, v)| k.len() + v.len());
            let binary = probed.binary_tags.iter().map(|b| b.payload.len());
            let pictures =
                (probed.pictures.iter()).map(|p| p.data.len() + p.mime.len() + p.description.len());
            let len = text.chain(binary).chain(pictures).sum::<usize>() as u64;
            Err(crate::error::CoreError::TrackMetadataTooLarge {
                path: abs_path.to_path_buf(),
                what: "its tags and pictures, without the headers of their frames, are",
                format: "ID3",
                len,
                cap: mp3::MAX_TAG_BODY,
            })
        }
        // Any other error is not about the size, and is not this check's to report.
        _ => Ok(()),
    }
}

/// Hand out the next `ordinal` for `key` from the shared per-key counter in
/// `ordinals`, starting at 0.
///
/// One counter serves a track's text *and* binary tag rows. The store numbers the two
/// apart, so either way is valid to it, and with one counter a key that both have (a FLAC
/// `CUESHEET` comment beside a CUESHEET block) never has a number twice.
fn next_ordinal(ordinals: &mut HashMap<String, u64>, key: &str) -> u64 {
    let ord = ordinals.entry(key.to_string()).or_insert(0);
    let assigned = *ord;
    *ord += 1;
    assigned
}

/// [`storable_key`], logging a tag of `path` it leaves without a name.
fn named_key(path: &Path, key: &str) -> Option<String> {
    let stored = storable_key(key).map(Cow::into_owned);
    if stored.is_none() {
        log::warn!("{}: skipping a tag with no name", path.display());
    }
    stored
}

/// Assign storage ordinals to the binary tags worth keeping, continuing the
/// per-key numbering `ordinals` already holds for the track's text tags (see
/// [`next_ordinal`]). Empty payloads are dropped silently: they carry nothing
/// to serve, so unlike an oversize payload their absence costs the user
/// nothing. Size is not decided here — that is [`check_storable`]'s job, and by
/// the time this runs the file has passed it.
fn storable_binary_tags(
    path: &Path,
    tags: Vec<EmbeddedBinaryTag>,
    ordinals: &mut HashMap<String, u64>,
) -> Vec<musefs_db::BinaryTag> {
    tags.into_iter()
        .filter(|b| !b.payload.is_empty())
        .filter_map(|b| {
            let key = named_key(path, &b.key)?;
            Some(musefs_db::BinaryTag {
                ordinal: next_ordinal(ordinals, &key),
                key,
                payload: b.payload,
            })
        })
        .collect()
}

/// The line that says what of a file's metadata could not be read, or `None` when all
/// of it was. Without it, a track appears with tags or art missing and no explanation
/// (#673, #815, #816).
fn partial_metadata(path: &Path, skipped: &Skipped) -> Option<String> {
    (!skipped.is_empty()).then(|| {
        format!(
            "{}: stored without what could not be read of its metadata: {skipped}",
            path.display()
        )
    })
}

/// Build the [`CoreError`](crate::error::CoreError) for an mp4 payload the
/// format layer skipped before materialization (#343).
///
/// These drops happen inside `mp4::read_pictures_reporting` /
/// `mp4::read_binary_tags_reporting` — deliberately earlier than
/// [`check_storable`], to avoid building a large image out of a large `moov`
/// just to reject it. Only the *report* reaches here, never the payload, so the
/// decision is made at the probe site instead; routing the message through this
/// one helper keeps it identical to the ingest-time refusals.
fn mp4_oversize_error(
    path: &Path,
    art: &[mp4::OversizeDrop],
    binary: &[mp4::OversizeDrop],
) -> Option<crate::error::CoreError> {
    let (item, bytes, cap) = if let Some(d) = art.first() {
        (
            format!("embedded {} art", d.descriptor),
            d.bytes,
            MAX_ART_BYTES,
        )
    } else {
        let d = binary.first()?;
        (
            format!("binary tag {:?}", d.descriptor),
            d.bytes,
            MAX_BINARY_TAG_BYTES,
        )
    };
    Some(crate::error::CoreError::TrackFieldTooLarge {
        path: path.to_path_buf(),
        item,
        len: bytes as u64,
        cap: cap as u64,
        unit: "bytes",
    })
}

fn structural_blocks_from(blocks: Vec<(String, Vec<u8>)>) -> Vec<musefs_db::StructuralBlock> {
    let mut ordinals: HashMap<String, u64> = HashMap::new();
    blocks
        .into_iter()
        .map(|(kind, body)| {
            let ord = ordinals.entry(kind.clone()).or_insert(0);
            let block = musefs_db::StructuralBlock {
                kind,
                ordinal: *ord,
                body,
            };
            *ord += 1;
            block
        })
        .collect()
}

/// The write surface `ingest_into` drives: satisfied by both a direct `&Db`
/// (its methods take `&self`) and a batched `&mut BulkWriter` (`&mut self`), so
/// the upsert body lives in exactly one place. Each method delegates through the
/// concrete type path (`Db::`/`BulkWriter::`), which names the inherent method
/// unambiguously so the same-named trait method can't recurse into itself.
trait TrackSink {
    /// Write the track row and its checksums in one statement. One statement is
    /// the point: the store bumps `content_version` for a changed ctime unless a
    /// checksum written by the same statement vouches for the bytes, and a
    /// trigger sees only the statement that fired it.
    fn upsert_track_with_checksums(
        &mut self,
        t: &NewTrack,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<i64>;
    fn replace_tags(&mut self, track_id: i64, tags: &[Tag]) -> musefs_db::Result<()>;
    fn set_binary_tags(
        &mut self,
        track_id: i64,
        tags: &[musefs_db::BinaryTag],
    ) -> musefs_db::Result<()>;
    fn set_structural_blocks(
        &mut self,
        track_id: i64,
        blocks: &[musefs_db::StructuralBlock],
    ) -> musefs_db::Result<()>;
    fn upsert_art(&mut self, a: &NewArt) -> musefs_db::Result<i64>;
    fn set_track_art(&mut self, track_id: i64, items: &[TrackArt]) -> musefs_db::Result<()>;
    fn refresh_embedded_art(
        &mut self,
        track_id: i64,
        pictures: &[EmbeddedArt],
    ) -> musefs_db::Result<usize>;
    /// The row already stored at `path`, if any. Returns the whole row rather
    /// than a bool because the ingest paths decide their [`ChecksumWrite`]
    /// intents by comparing the stored stamp and geometry against the probe's.
    fn existing_track(&mut self, path: &Path) -> musefs_db::Result<Option<musefs_db::Track>>;
    fn tracks_by_fingerprint(&mut self, fp: &str) -> musefs_db::Result<Vec<musefs_db::Track>>;
    #[allow(clippy::too_many_arguments)]
    fn retarget_track(
        &mut self,
        id: i64,
        new_backing_path: &Path,
        stamp: BackingStamp,
        audio_offset: u64,
        audio_length: u64,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<()>;
}

impl TrackSink for &Db {
    fn upsert_track_with_checksums(
        &mut self,
        t: &NewTrack,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<i64> {
        Db::upsert_track_with_checksums(self, t, fingerprint, content_hash)
    }
    fn replace_tags(&mut self, track_id: i64, tags: &[Tag]) -> musefs_db::Result<()> {
        Db::replace_tags(self, track_id, tags)
    }
    fn set_binary_tags(
        &mut self,
        track_id: i64,
        tags: &[musefs_db::BinaryTag],
    ) -> musefs_db::Result<()> {
        Db::set_binary_tags(self, track_id, tags)
    }
    fn set_structural_blocks(
        &mut self,
        track_id: i64,
        blocks: &[musefs_db::StructuralBlock],
    ) -> musefs_db::Result<()> {
        Db::set_structural_blocks(self, track_id, blocks)
    }
    fn upsert_art(&mut self, a: &NewArt) -> musefs_db::Result<i64> {
        Db::upsert_art(self, a)
    }
    fn set_track_art(&mut self, track_id: i64, items: &[TrackArt]) -> musefs_db::Result<()> {
        Db::set_track_art(self, track_id, items)
    }
    fn refresh_embedded_art(
        &mut self,
        track_id: i64,
        pictures: &[EmbeddedArt],
    ) -> musefs_db::Result<usize> {
        Db::refresh_embedded_art(self, track_id, pictures)
    }
    fn existing_track(&mut self, path: &Path) -> musefs_db::Result<Option<musefs_db::Track>> {
        Db::get_track_by_path(self, path)
    }
    fn tracks_by_fingerprint(&mut self, fp: &str) -> musefs_db::Result<Vec<musefs_db::Track>> {
        Db::tracks_by_fingerprint(self, fp)
    }
    fn retarget_track(
        &mut self,
        id: i64,
        new_backing_path: &Path,
        stamp: BackingStamp,
        audio_offset: u64,
        audio_length: u64,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<()> {
        Db::retarget_track(
            self,
            id,
            new_backing_path,
            stamp.size,
            stamp.mtime_ns,
            stamp.ctime_ns,
            stamp.ino,
            audio_offset,
            audio_length,
            fingerprint,
            content_hash,
        )
    }
}

impl TrackSink for &mut musefs_db::BulkWriter<'_> {
    fn upsert_track_with_checksums(
        &mut self,
        t: &NewTrack,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<i64> {
        musefs_db::BulkWriter::upsert_track_with_checksums(self, t, fingerprint, content_hash)
    }
    fn replace_tags(&mut self, track_id: i64, tags: &[Tag]) -> musefs_db::Result<()> {
        musefs_db::BulkWriter::replace_tags(self, track_id, tags)
    }
    fn set_binary_tags(
        &mut self,
        track_id: i64,
        tags: &[musefs_db::BinaryTag],
    ) -> musefs_db::Result<()> {
        musefs_db::BulkWriter::set_binary_tags(self, track_id, tags)
    }
    fn set_structural_blocks(
        &mut self,
        track_id: i64,
        blocks: &[musefs_db::StructuralBlock],
    ) -> musefs_db::Result<()> {
        musefs_db::BulkWriter::set_structural_blocks(self, track_id, blocks)
    }
    fn upsert_art(&mut self, a: &NewArt) -> musefs_db::Result<i64> {
        musefs_db::BulkWriter::upsert_art(self, a)
    }
    fn set_track_art(&mut self, track_id: i64, items: &[TrackArt]) -> musefs_db::Result<()> {
        musefs_db::BulkWriter::set_track_art(self, track_id, items)
    }
    fn refresh_embedded_art(
        &mut self,
        track_id: i64,
        pictures: &[EmbeddedArt],
    ) -> musefs_db::Result<usize> {
        musefs_db::BulkWriter::refresh_embedded_art(self, track_id, pictures)
    }
    fn existing_track(&mut self, path: &Path) -> musefs_db::Result<Option<musefs_db::Track>> {
        musefs_db::BulkWriter::get_track_by_path(self, path)
    }
    fn tracks_by_fingerprint(&mut self, fp: &str) -> musefs_db::Result<Vec<musefs_db::Track>> {
        musefs_db::BulkWriter::tracks_by_fingerprint(self, fp)
    }
    fn retarget_track(
        &mut self,
        id: i64,
        new_backing_path: &Path,
        stamp: BackingStamp,
        audio_offset: u64,
        audio_length: u64,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> musefs_db::Result<()> {
        musefs_db::BulkWriter::retarget_track(
            self,
            id,
            new_backing_path,
            stamp.size,
            stamp.mtime_ns,
            stamp.ctime_ns,
            stamp.ino,
            audio_offset,
            audio_length,
            fingerprint,
            content_hash,
        )
    }
}

/// Upsert a track from a probed backing file into `w`: write the track row,
/// replace its seeded tags, and ingest its embedded art (capped, deduped,
/// clamped). The single source of the ingest body shared by `ingest` (direct
/// `&Db`), `ingest_unit` (production batch path), and `ingest_bulk` (test-only
/// `BulkWriter` wrapper). Takes `probed` by value so
/// picture/binary-tag/structural-block bytes are moved, not cloned (#68).
fn ingest_into(
    mut w: impl TrackSink,
    abs_path: &Path,
    stamp: BackingStamp,
    probed: Probed,
    fingerprint: ChecksumWrite<'_>,
    content_hash: ChecksumWrite<'_>,
) -> Result<()> {
    // The pipeline already rejected an over-cap file in the worker, before the
    // payload was ever buffered. Re-checking here is what makes the direct
    // `ingest` / `ingest_bulk` entry points honour the same contract instead of
    // writing a row the `CHECK` will reject mid-transaction.
    check_storable(abs_path, &probed)?;

    let track_id = w.upsert_track_with_checksums(
        &NewTrack {
            backing_path: abs_path.to_path_buf(),
            format: probed.format,
            audio_offset: probed.audio_offset,
            audio_length: probed.audio_length,
            backing_size: stamp.size,
            backing_mtime_ns: stamp.mtime_ns,
            backing_ctime_ns: stamp.ctime_ns,
            backing_ino: stamp.ino,
        },
        fingerprint,
        content_hash,
    )?;

    // Text rows first, then binary rows continuing the same per-key counters —
    // the `tags` primary key spans both classes (see `next_ordinal`).
    let mut ordinals: HashMap<String, u64> = HashMap::new();
    let mut tags = Vec::new();
    for (key, value) in probed.tags {
        let Some(key) = named_key(abs_path, &key) else {
            continue;
        };
        if key.eq_ignore_ascii_case(LIDARR_MARKER) {
            continue;
        }
        let ordinal = next_ordinal(&mut ordinals, &key);
        tags.push(Tag::new(&key, &value, ordinal));
    }
    w.replace_tags(track_id, &tags)?;

    let binary_tags = storable_binary_tags(abs_path, probed.binary_tags, &mut ordinals);
    w.set_binary_tags(track_id, &binary_tags)?;

    let structural_blocks = structural_blocks_from(probed.structural_blocks);
    w.set_structural_blocks(track_id, &structural_blocks)?;

    let mut track_arts = Vec::new();
    for (ordinal, pic) in probed.pictures.into_iter().map(embedded_art).enumerate() {
        let art_id = w.upsert_art(&NewArt { data: pic.data })?;
        // The picture metadata goes on the link, where it describes this file's
        // block rather than the bytes every file sharing the blob holds (#716).
        track_arts.push(TrackArt {
            art_id,
            picture_type: pic.picture_type,
            description: pic.description,
            mime: pic.mime,
            width: pic.width,
            height: pic.height,
            depth: pic.depth,
            colors: pic.colors,
            ordinal: ordinal as u64,
        });
    }
    w.set_track_art(track_id, &track_arts)?;
    Ok(())
}

/// What a file's embedded picture declares, in the store's terms. The one
/// conversion both ingest and the structural refresh use, so a link a scan
/// wrote is one the refresh recognises as the file's (#746).
fn embedded_art(pic: EmbeddedPicture) -> EmbeddedArt {
    // Zero stays the "not declared" sentinel the formats themselves use: `None`
    // for the dimensions, which the model makes nullable, and 0 for depth and
    // colours, which the FLAC block spells that way.
    EmbeddedArt {
        picture_type: pic.picture_type.get(),
        description: pic.description,
        mime: pic.mime,
        width: (pic.width != 0).then_some(pic.width),
        height: (pic.height != 0).then_some(pic.height),
        depth: pic.depth,
        colors: pic.colors,
        data: pic.data,
    }
}

/// Refresh only the structural serving facts for an already-probed file, plus
/// what the file declares about its own embedded pictures. Leaves curated tags,
/// binary tags, and art untouched: a picture link is restored only where it is
/// the file's own (see `Db::refresh_embedded_art`).
fn refresh_structural_into(
    mut w: impl TrackSink,
    abs_path: &Path,
    stamp: BackingStamp,
    probed: Probed,
    fingerprint: ChecksumWrite<'_>,
    content_hash: ChecksumWrite<'_>,
) -> Result<()> {
    // One statement for the stamp and its checksums, as in `ingest_into`: a
    // re-probe of a file whose ctime moved bumps `content_version` exactly when no
    // checksum written with the new stamp vouches for the bytes.
    let track_id = w.upsert_track_with_checksums(
        &NewTrack {
            backing_path: abs_path.to_path_buf(),
            format: probed.format,
            audio_offset: probed.audio_offset,
            audio_length: probed.audio_length,
            backing_size: stamp.size,
            backing_mtime_ns: stamp.mtime_ns,
            backing_ctime_ns: stamp.ctime_ns,
            backing_ino: stamp.ino,
        },
        fingerprint,
        content_hash,
    )?;
    let structural_blocks = structural_blocks_from(probed.structural_blocks);
    w.set_structural_blocks(track_id, &structural_blocks)?;
    // The V4 migration could only copy each blob's shared metadata onto every
    // link, with FLAC's depth and colours at 0; this pass is the one `migrate`
    // offers afterwards, so it is where the file's own values come back (#746).
    let pictures: Vec<EmbeddedArt> = probed.pictures.into_iter().map(embedded_art).collect();
    w.refresh_embedded_art(track_id, &pictures)?;
    Ok(())
}

/// Does this ingest error fail one file, or the whole run?
///
/// A constraint violation is decided by the values in the statement, so it
/// belongs to the file whose rows were being written: the scanner fails that
/// file and carries on. Everything else — a corrupt, full, read-only or
/// I/O-failing store, and any error this build does not recognise — still
/// aborts, because carrying on would produce one identical failure per
/// remaining file rather than useful work (#662).
///
/// The classification lives here rather than being enumerated ahead of time as
/// pre-checks: [`check_storable`] covers the caps the scanner knows to look
/// for, and adding one pre-check per newly discovered constraint does not
/// converge.
fn is_store_rejection(e: &crate::error::CoreError) -> bool {
    // A digest mismatch is the store refusing this file's picture too (#724): the
    // row it would link holds another image's bytes, and only this file's rows
    // are affected, so it fails the file like a constraint rather than the scan.
    matches!(
        e,
        crate::error::CoreError::Db(db)
            if db.is_constraint_violation()
                || matches!(db, musefs_db::DbError::ArtDigestMismatch { .. })
    )
}

/// Do the bytes this unit records look like the ones a stored row already
/// describes?
///
/// Keyed on the freshness stamp — size, nanosecond mtime, ctime and inode, the
/// same identity serving fails closed on, compared the same sentinel-aware way
/// — widened with the parsed geometry, so a re-parse that moves the audio
/// region also counts as new content.
///
/// A checksum outranks all of that, when this pass computed one of a kind the row has:
/// two that differ are two different files, whatever the stamp says. Where timestamps
/// are coarse and inode numbers are not kept, a rewrite can leave the stamp as it was,
/// and a full hash then stayed beside a fingerprint that contradicted it (#837).
///
/// A `false` here is what turns an uncomputed checksum into `Clear` rather than
/// `Keep`: a pass below the `full` tier must not leave the previous bytes'
/// `content_hash` sitting beside the new ones (#689).
///
/// The stored row must record an inode exactly when the probe did. The probe
/// records one only where the filesystem's inode numbers are kept (#757), so
/// there an unrecorded stored inode is not proof: `matches_live` lets it match
/// any live inode, which is right for "is this row still safe to serve" and too
/// weak for "have these bytes been proved the same". Every row an upgraded store
/// starts with has none, and a stamp agreeing on the other three fields cannot
/// vouch for a hash an older musefs may have left stale, so such a row's
/// uncomputed checksums are cleared.
///
/// Where the filesystem's inode numbers are not recorded, neither side has one
/// and the other fields decide. Demanding one there cleared the checksums of
/// every unchanged file on every cheap pass — a `--checksum none` rescan even
/// took the fingerprint that move recovery needs — and it guarded against
/// nothing: the V4 migration clears every stored hash and fingerprint, so no
/// value an older musefs wrote survives to be vouched for.
fn records_same_bytes(unit: &Unit, existing: Option<&musefs_db::Track>) -> bool {
    existing.is_some_and(|t| {
        let stored = BackingStamp::from_track(t);
        stored.ino.is_some() == unit.stamp.ino.is_some()
            && stored.matches_live(&unit.stamp)
            && t.format == unit.probed.format
            && t.bounds.audio_offset() == unit.probed.audio_offset
            && t.bounds.audio_length() == unit.probed.audio_length
            && !contradicts(t.fingerprint.as_deref(), unit.fingerprint.as_deref())
            && !contradicts(t.content_hash.as_deref(), unit.content_hash.as_deref())
    })
}

/// Whether two checksums of one kind belong to different bytes. One that was never
/// computed says nothing either way.
fn contradicts(stored: Option<&str>, computed: Option<&str>) -> bool {
    matches!((stored, computed), (Some(stored), Some(computed)) if stored != computed)
}

/// Whose files are gone, for one that has moved to be found among.
fn missing(tracks: Vec<musefs_db::Track>) -> Vec<musefs_db::Track> {
    tracks
        .into_iter()
        .filter(|t| match std::fs::symlink_metadata(&t.backing_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Ok(_) => false,
            Err(e) => {
                log::warn!(
                    "skipping retarget candidate {}: cannot stat backing path ({e})",
                    t.backing_path.display()
                );
                false
            }
        })
        .collect()
}

/// Whether it takes the full hash of a file to tell that it is the one `gone` had.
fn needs_hash(strictness: MatchStrictness, gone: &musefs_db::Track) -> bool {
    match strictness {
        MatchStrictness::Fast => false,
        MatchStrictness::Auto | MatchStrictness::Strict => gone.content_hash.is_some(),
    }
}

/// The full hash of the file of `unit`: from the probe if it has it, or else read now.
fn arrival_hash(unit: &Unit) -> Option<String> {
    if let Some(hash) = &unit.content_hash {
        return Some(hash.clone());
    }
    match hash_confirm(&unit.abs_path, unit.stamp) {
        Ok(Some(hash)) => Some(hash),
        // Hashed a file that is no longer the one the probe
        // stamped, so a comparison would decide an identity
        // question on torn bytes (#690). Refuse to answer.
        Ok(None) => {
            log::warn!(
                "hash confirm for {} saw the file change under it",
                unit.abs_path.display()
            );
            None
        }
        Err(e) => {
            log::warn!("hash confirm failed for {}: {e}", unit.abs_path.display());
            None
        }
    }
}

/// Hash the file of `unit` if [`ingest_unit`] is going to ask for that, to see whether it
/// is one that has moved. It takes as long as reading the file, so it is done before the
/// batch keeps every other writer from the store (#876).
///
/// The look at the candidates is not wasted on a file that needs no hash. [`ingest_unit`]
/// looks again under the lock, and what the kernel still remembers of this one it does not
/// ask a slow disk or a network share for again. So this cannot be left to
/// [`Ingested::Unhashed`] alone, though that would find the same files (#898).
fn hash_arrival(
    db: &Db,
    unit: &mut Unit,
    strictness: MatchStrictness,
    is_excluded: &dyn Fn(&Path) -> bool,
) -> Result<()> {
    let Some(fingerprint) = unit.fingerprint.as_deref() else {
        return Ok(());
    };
    let mut store = db;
    if store.existing_track(&unit.abs_path)?.is_some() {
        return Ok(());
    }
    if let [gone] = &missing(store.tracks_by_fingerprint(fingerprint)?)[..]
        && needs_hash(strictness, gone)
        && !is_excluded(&gone.backing_path)
    {
        unit.arrival = Arrival::Hashed(arrival_hash(unit));
    }
    Ok(())
}

/// Decide how to ingest one probed unit: retarget a relocated row when a unique
/// fingerprint match exists whose backing file is gone, otherwise ingest fresh.
/// The strict/auto confirm hash, if computed here, is persisted on the retarget
/// (so a fingerprint-tier strict move doesn't re-read the file next scan).
fn ingest_unit(
    mut w: impl TrackSink,
    unit: Unit,
    strictness: MatchStrictness,
    policy: WritePolicy,
    is_excluded: &dyn Fn(&Path) -> bool,
) -> Result<Ingested> {
    let existing = w.existing_track(&unit.abs_path)?;
    #[cfg(test)]
    fire_hook(&DURING_INGEST_HOOK);
    match (policy, &existing) {
        (WritePolicy::Add, Some(_)) => {
            log::info!(
                "kept {}: something else added its track meanwhile",
                unit.abs_path.display()
            );
            return Ok(Ingested::Left);
        }
        (WritePolicy::StructuralOnly, None) => {
            log::info!(
                "left out {}: its track was deleted meanwhile",
                unit.abs_path.display()
            );
            return Ok(Ingested::Left);
        }
        _ => {}
    }
    // It can have been a while since the file was read. What was read of one that has been
    // replaced since is not to be stored, over what another scan has read of the newer one,
    // over someone's tags, or as a track of its own, which the next scan would pass by. So
    // this is asked as the last thing before each write.
    let replaced = || !still_as_probed(&unit.abs_path, unit.stamp);
    // One decision serves both columns and every write path below: `Set` what
    // this pass computed, and for what it did not, `Keep` only where the row's
    // bytes are provably the same ones. Tier alone cannot make that call — it
    // was the old `COALESCE`'s mistake (#689).
    let unchanged = records_same_bytes(&unit, existing.as_ref());
    let fp_write = ChecksumWrite::from_computed(unit.fingerprint.as_deref(), unchanged);
    let hash_write = ChecksumWrite::from_computed(unit.content_hash.as_deref(), unchanged);

    if policy == WritePolicy::StructuralOnly {
        if replaced() {
            return Ok(Ingested::Raced);
        }
        refresh_structural_into(
            w,
            &unit.abs_path,
            unit.stamp,
            unit.probed,
            fp_write,
            hash_write,
        )?;
        return Ok(Ingested::Written);
    }
    // A known path is an ordinary upsert, the re-scan of a file in place. For any other,
    // see whether it is a file that has moved.
    if existing.is_none()
        && let Some(fp) = unit.fingerprint.as_deref()
    {
        let candidates = missing(w.tracks_by_fingerprint(fp)?);
        #[cfg(test)]
        fire_hook(&AFTER_MISSING_HOOK);
        // One that is excluded counts among them: leaving it out makes none of the others the
        // one that has moved.
        if let [gone] = &candidates[..]
            && is_excluded(&gone.backing_path)
        {
            log::warn!(
                "{} may be {}, moved, but the track of that is excluded; inserting fresh",
                unit.abs_path.display(),
                gone.backing_path.display(),
            );
        } else if candidates.len() == 1 {
            let cand = &candidates[0];
            // Worked out before the batch took the store ([`hash_arrival`]), unless
            // something in it, or just before it, has made this a candidate since. A file
            // that cannot be hashed fails the confirm.
            let new_hash = match &unit.arrival {
                Arrival::Hashed(hash) => hash.clone(),
                Arrival::NotLookedAt => {
                    if unit.content_hash.is_none() && needs_hash(strictness, cand) {
                        return Ok(Ingested::Unhashed(Box::new(unit)));
                    }
                    unit.content_hash.clone()
                }
            };
            let confirmed = match strictness {
                MatchStrictness::Fast => true,
                MatchStrictness::Auto | MatchStrictness::Strict => match &cand.content_hash {
                    // Strict with no stored hash => refuse; Auto with none => fingerprint is enough.
                    None => matches!(strictness, MatchStrictness::Auto),
                    Some(stored) => new_hash.as_deref() == Some(stored.as_str()),
                },
            };
            // All of that can have taken a while, the look at the other candidates too, and a
            // drive can have come back. A file that is there again keeps its track,
            // and this one is a copy (#842).
            let back = confirmed && !is_gone(&cand.backing_path);
            // `existing` is None here, and the batch holds the write lock, so
            // the retarget cannot collide with a row already at this path.
            if confirmed && !back {
                // One that is no longer what the probe saw is not to get this track's tags,
                // whatever it is that confirmed it.
                if replaced() {
                    return Ok(Ingested::Raced);
                }
                w.retarget_track(
                    cand.id,
                    &unit.abs_path,
                    unit.stamp,
                    unit.probed.audio_offset,
                    unit.probed.audio_length,
                    ChecksumWrite::Set(fp),
                    // The candidate's stored hash described the file that left
                    // this row, so unless this retarget produced one for the
                    // file arriving, the column has to go — never `Keep`.
                    // `--match=fast` confirms nothing by design and so inherits
                    // nothing either (#689).
                    ChecksumWrite::from_computed(new_hash.as_deref(), false),
                )?;
                return Ok(Ingested::Moved(cand.backing_path.clone()));
            }
            if back {
                log::warn!(
                    "{} is back, so {} is a copy of it; inserting fresh",
                    cand.backing_path.display(),
                    unit.abs_path.display(),
                );
            } else {
                log::warn!(
                    "fingerprint match for {} not confirmed (strictness {:?}); inserting fresh",
                    unit.abs_path.display(),
                    strictness,
                );
            }
        } else if candidates.len() > 1 {
            log::warn!(
                "ambiguous fingerprint match for {} ({} missing candidates); inserting fresh",
                unit.abs_path.display(),
                candidates.len(),
            );
        }
    }
    if replaced() {
        return Ok(Ingested::Raced);
    }
    ingest_into(
        w,
        &unit.abs_path,
        unit.stamp,
        unit.probed,
        fp_write,
        hash_write,
    )?;
    Ok(if existing.is_some() {
        Ingested::Replaced
    } else {
        Ingested::Written
    })
}

/// Upsert a track from a probed backing file through a direct `&Db`. Thin
/// wrapper over [`ingest_into`]; the `oracle`/non-bulk scan path. Computes no
/// checksums, so both columns are left exactly as they are.
#[cfg(any(test, feature = "test-support"))]
fn ingest(db: &Db, abs_path: &Path, meta: &std::fs::Metadata, probed: Probed) -> Result<()> {
    ingest_into(
        db,
        abs_path,
        BackingStamp::from_metadata(meta),
        probed,
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
}

/// Like [`ingest`], but writes through a batch `BulkWriter`. Thin wrapper over
/// [`ingest_into`]; the `stamp` is captured once by the caller's `fstat`. The
/// production batch path inlines `ingest_into` (it threads per-unit checksums),
/// so this wrapper now only serves the hardening tests' bulk-writer coverage.
#[cfg(test)]
fn ingest_bulk(
    bw: &mut musefs_db::BulkWriter<'_>,
    abs_path: &Path,
    stamp: BackingStamp,
    probed: Probed,
) -> Result<()> {
    ingest_into(
        bw,
        abs_path,
        stamp,
        probed,
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
}

/// Public entry: parallel-probe / single-writer scan of `root`.
///
/// Insert/update a track row for each supported audio file (FLAC, MP3, M4A,
/// Opus, Vorbis, FLAC-in-Ogg) under `root` (with audio bounds and validation
/// stamps), seeding its tags from the file's existing metadata. `root` may be
/// a single audio file (only that file is scanned) or a directory (walked
/// recursively). Files whose extension is not a supported audio format
/// increment `ScanStats::skipped` and are tallied by extension for the
/// end-of-scan summary log line (#341), and so do the files that macOS writes
/// beside songs (#892); supported-extension files with a
/// per-file I/O or parse error increment `ScanStats::failed` and do not abort
/// the scan. Those failures are tallied by reason and summarized at the end too
/// (#651), and their per-file warns are capped per reason so a whole unreadable
/// subtree cannot scale the log with the library.
pub fn scan_directory_with(db: &Db, root: &Path, opts: &ScanOptions) -> Result<ScanStats> {
    scan_directory_in(db, root, opts, &Arc::default())
}

/// [`scan_directory_with`], asking whether each filesystem keeps inode numbers
/// through `inodes`, which a test can hold to see what the pass asked.
fn scan_directory_in(
    db: &Db,
    root: &Path,
    opts: &ScanOptions,
    inodes: &Arc<InodeKeeping>,
) -> Result<ScanStats> {
    // Canonicalize the root once. Every path the walk yields is then already
    // absolute and symlink-free — i.e. canonical — so the workers need not
    // canonicalize each probed file (#440). With symlinks followed that holds
    // too: the walk resolves each link it follows and yields the resolved path
    // (#766), so a link's target decides its eligibility here exactly as it
    // does for a link passed as the root.
    opts.exclude.check_name(root)?;
    let canon = std::fs::canonicalize(root)?;
    let root = canon.as_path();
    opts.exclude.check_target(root, root)?;
    let mut files = Vec::new();
    let mut tally = SkipTally::default();
    let failures = Arc::new(FailureTally::default());
    if root.is_file() {
        if is_supported_audio(root) {
            files.push(root.to_path_buf());
        } else {
            tally.record(root);
        }
    } else {
        let (skips, doubles) = collect_audio_with(
            root,
            &[],
            &opts.exclude,
            &mut files,
            opts.follow_symlinks,
            opts.progress.as_ref(),
            &failures,
        )?;
        tally = skips;
        prefer_tracked(db, &mut files, doubles)?;
    }
    let mut already_present = 0u64;
    if !opts.force {
        // A file target asks about one row, so it reads one: a plugin passes every
        // file it synced as its own target, and a pass over the store for each
        // would cost files times tracks. For a directory, projected to the one
        // column this set needs: a full `list_tracks` would materialize every row's
        // checksum strings just to drop them (#621).
        let existing: HashSet<PathBuf> = if root.is_file() {
            db.get_track_by_path(root)?
                .map(|t| t.backing_path)
                .into_iter()
                .collect()
        } else {
            db.list_backing_paths()?.into_iter().collect()
        };
        let before = files.len();
        // Walked paths are canonical, followed or not, so each is its own key.
        files.retain(|path| !existing.contains(path));
        already_present = (before - files.len()) as u64;
    }
    #[cfg(test)]
    fire_hook(&AFTER_KNOWN_HOOK);
    if let Some(p) = &opts.progress {
        p.emit(ScanProgress::Walked {
            total: files.len() as u64,
        });
    }
    db.apply_bulk_pragmas_self()?; // scan-scoped tuning on the caller's connection
    let files = files
        .into_iter()
        .map(|path| Queued {
            path,
            decided_at: None,
            unchecked: false,
        })
        .collect();
    let mut stats = run_pipeline(
        Some(db),
        root,
        files,
        opts,
        if opts.force {
            WritePolicy::Full
        } else {
            WritePolicy::Add
        },
        &failures,
        &Arc::default(),
        inodes,
    )?;
    // The rest of the skipped files is tallied during the walk, not the pipeline.
    tally.record_appledouble(stats.skipped);
    stats.skipped = tally.total;
    stats.already_present += already_present;
    // Per-extension breakdown of the skip count, so a large `skipped` is
    // diagnosable (#341). Log-only: never folded into `stats`/the CLI summary.
    //
    // `info`, not `warn`: every ordinary library has cover art, `.cue` and
    // `.log` sidecars, so a `warn` here fires on every healthy scan and teaches
    // operators to tune warnings out. The count itself is never hidden — the CLI
    // prints `skipped N` regardless of log level — so `-v` gates only the
    // breakdown, which is a diagnostic you go looking for (#651).
    if let Some(summary) = tally.summary() {
        log::info!("{summary}");
    }
    log_failure_summaries(&failures);
    Ok(stats)
}

/// Emit the end-of-scan breakdowns of everything that went wrong, at `warn`:
/// unlike the skip summary these do not fire on a healthy library, and `failed`
/// is what drives the CLI's exit-2 partial-failure signal, so it must be legible
/// at the default log floor (#651).
fn log_failure_summaries(failures: &FailureTally) {
    if let Some(summary) = failures.failed_summary() {
        log::warn!("{summary}");
    }
    if let Some(summary) = failures.walk_summary() {
        log::warn!("{summary}");
    }
    if let Some(summary) = failures.stored_summary() {
        log::warn!("{summary}");
    }
}

/// Probed files that finished without being committed: probe failures plus
/// races. Both leave the writer with nothing to persist, so both have to
/// advance the progress sequence for it to reach the walked total (#655).
///
/// A free function rather than an inline sum so the arithmetic is reachable
/// from a unit test: the pipeline cannot produce `raced > 0` under test at all,
/// because the probe's mid-read race hook is a `thread_local!` and the probes
/// run on worker threads the test never touches. Left inline, the sum would be
/// indistinguishable from a difference in every test that can be written.
fn uncommitted_total(failed: u64, raced: u64) -> u64 {
    failed + raced
}

/// [`scan_directory_with`] at the default options. Test scaffolding, behind
/// `test-support` (#710): the CLI builds its options.
#[cfg(any(test, feature = "test-support"))]
pub fn scan_directory(db: &Db, root: &Path) -> Result<ScanStats> {
    scan_directory_with(db, root, &ScanOptions::default())
}

/// Probe `files` across `jobs` workers (no DB access) and write the results from a
/// single writer (this thread) in batched transactions. Per-file errors are
/// counted, not fatal: every one of them is recorded in `failures` (which also
/// caps their warns) so the reason breakdown its caller logs partitions
/// `ScanStats::failed` exactly.
///
/// Without a `writer` nothing is written, and `scanned` counts the files that would
/// have been. Checksums are computed all the same: a file that cannot be hashed counts
/// as failed, and a preview has to count what the pass would.
#[allow(clippy::too_many_arguments)]
fn run_pipeline(
    writer: Option<&Db>,
    root: &Path,
    files: Vec<Queued>,
    opts: &ScanOptions,
    policy: WritePolicy,
    failures: &Arc<FailureTally>,
    unsupported: &Arc<std::sync::Mutex<Vec<Refused>>>,
    inodes: &Arc<InodeKeeping>,
) -> Result<ScanStats> {
    use std::sync::atomic::AtomicUsize;

    let jobs = effective_jobs(opts.jobs);
    let total = files.len() as u64;
    let progress = opts.progress.as_ref();
    let window = opts.window;
    let tier = opts.checksum;
    let strictness = opts.strictness;
    let is_excluded = |path: &Path| opts.exclude.protects(path, root);
    let cap = opts.batch_bytes;
    let budget = Arc::new(ByteBudget::new(cap));
    let failed = Arc::new(AtomicU64::new(0));
    let raced = Arc::new(AtomicU64::new(0));
    let appledouble = Arc::new(AtomicU64::new(0));
    let failed_before = failures.failed_total();

    // Work queue: a shared slice with an atomic cursor — each worker claims the
    // next index with a single relaxed `fetch_add`, no per-file lock contention.
    let files = Arc::new(files);
    let cursor = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = sync_channel::<Unit>(jobs * 2);

    let mut workers = Vec::with_capacity(jobs);
    for _ in 0..jobs {
        let files = Arc::clone(&files);
        let cursor = Arc::clone(&cursor);
        let tx = tx.clone();
        let budget = Arc::clone(&budget);
        let failed = Arc::clone(&failed);
        let raced = Arc::clone(&raced);
        let appledouble = Arc::clone(&appledouble);
        let failures = Arc::clone(failures);
        let unsupported = Arc::clone(unsupported);
        let inodes = Arc::clone(inodes);
        workers.push(std::thread::spawn(move || {
            loop {
                let i = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(Queued {
                    path,
                    decided_at,
                    unchecked,
                }) = files.get(i)
                else {
                    break;
                };
                // Every path here is canonical: the root was canonicalized up
                // front (#440), and the symlink walk resolved each link it
                // followed once and handed on the resolved path (#766). The probe
                // reads that path and nothing resolves it again: probing a link's
                // name and canonicalizing it separately were two lookups, and a
                // retarget between them stored one target's geometry and stamp
                // against another's path (#684).
                let abs_path = path.clone();
                #[cfg(test)]
                fire_after_resolve(path);
                // Only a scan: a revalidate gets here with the file of a track, and if that
                // is no song any more, it has to say so.
                if policy.writes_metadata() && is_appledouble(path) {
                    log::debug!("skipping {}: an AppleDouble file of macOS", path.display());
                    appledouble.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let outcome = probe_file_caught(&abs_path, window, tier, &inodes);
                let stamp = match &outcome {
                    Ok(ProbeOutcome::Probed(_, stamp, _)) => Some(*stamp),
                    Ok(ProbeOutcome::Failed(failure)) => failure.stamp,
                    _ => None,
                };
                let is_another =
                    (decided_at.zip(stamp)).is_some_and(|(then, now)| !is_stamp(then, now));
                match outcome {
                    Ok(_) if is_another => {
                        failures.record(
                            SkipReason::Raced,
                            format_args!(
                                "skipping {}: changed since it was looked at",
                                path.display()
                            ),
                        );
                        raced.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ProbeOutcome::Probed(..)) if *unchecked => {
                        failures.record(
                            SkipReason::Unchecked,
                            format_args!(
                                "skipping {}: it could not be read when it was checked",
                                path.display()
                            ),
                        );
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ProbeOutcome::Probed(probed, stamp, checksums)) => {
                        // Reject an over-cap file here, before its payload is
                        // charged to the budget and buffered into a batch: a
                        // `CHECK` violation discovered at commit time is fatal
                        // to the whole scan and has lost the path by then
                        // (#644). Full-write policy only — `StructuralOnly`
                        // (revalidate) writes no tags and links no art, so
                        // failing a stored track for them would be inventing a
                        // failure. It only restores metadata onto links the file
                        // already supplied (#746), which the store still checks.
                        if policy.writes_metadata()
                            && let Err(e) = check_storable(&abs_path, &probed)
                        {
                            failures.record(SkipReason::Oversize, format_args!("skipping {e}"));
                            failed.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let partial = policy
                            .writes_metadata()
                            .then(|| partial_metadata(&abs_path, &probed.skipped))
                            .flatten();
                        let weight = payload_weight(&probed);
                        budget.acquire(weight); // backpressure on in-flight art bytes
                        // Both checksums came back from the probe, derived from
                        // its descriptor inside its fstat sandwich — computing
                        // them here reopened the pathname outside it (#690).
                        let unit = Unit {
                            abs_path,
                            stamp,
                            probed,
                            weight,
                            fingerprint: checksums.fingerprint,
                            content_hash: checksums.content_hash,
                            arrival: Arrival::NotLookedAt,
                            partial,
                        };
                        if tx.send(unit).is_err() {
                            budget.release(weight);
                            break;
                        }
                    }
                    Ok(ProbeOutcome::Failed(f)) => {
                        // A refusal of the file's shape, from a probe that held
                        // it still: what `revalidate --prune` may act on (#747).
                        if let (Some(why), Some(stamp)) = (f.refusal, f.stamp) {
                            unsupported
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(Refused {
                                    path: abs_path,
                                    stamp,
                                    why,
                                });
                        }
                        failures.record(f.reason, format_args!("{}", f.message));
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        failures.record(
                            SkipReason::Io,
                            format_args!("skipping {}: {e}", path.display()),
                        );
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ProbeOutcome::Raced) => {
                        // Its own bucket, capped like the rest but left out of the
                        // failure breakdown: a race has exactly one cause and is
                        // already reported whole as `ScanStats::raced`.
                        failures.record(
                            SkipReason::Raced,
                            format_args!("skipping {}: changed during probe", path.display()),
                        );
                        raced.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    drop(tx); // close the channel once all clones (workers) finish

    // Writer: this thread. Batch by file count and accumulated art bytes.
    let mut scanned = 0u64;
    // Files the pipeline is finished with, committed *or* failed. Both progress
    // events report it, so the bar converges on `total` however many files fail
    // (#655): a bar stalled at 93% reads as "this was aborted", which is the
    // wrong story for a scan that completed and is about to report `failed N`.
    let mut finished = 0u64;
    let mut left = 0u64;
    let mut moved = 0u64;
    let mut replaced = 0u64;
    // Failures already folded into `finished`. Workers tally on their own
    // threads; only the counts cross back here, because a `ProgressSink` may be
    // invoked from the writer and the walk but never from a probe worker.
    let mut failures_seen = 0u64;
    let mut batch: Vec<Unit> = Vec::new();
    let mut batch_bytes = 0u64;
    // Write a batch in one transaction. Returns the files that have to be hashed first.
    let mut store = |batch: &mut Vec<Unit>,
                     scanned: &mut u64,
                     finished: &mut u64|
     -> Result<Vec<Unit>> {
        let mut bw = writer.map(Db::bulk_writer).transpose()?;
        // Budget weights are released only after commit, and ingest_unit consumes
        // the Probed — capture each unit's weight before the move (#68).
        let mut released = 0u64;
        // `Ingested` reports committed files, so buffer the paths and emit only
        // after `bw.commit()` succeeds — a failed commit aborts the scan without
        // having advanced the progress bar past unpersisted files.
        let mut committed: Vec<(PathBuf, Option<String>, Ingested)> = Vec::new();
        let mut unhashed = Vec::new();
        for mut unit in batch.drain(..) {
            let weight = unit.weight;
            let partial = unit.partial.take();
            let abs_path = unit.abs_path.clone();
            // One savepoint per file. A constraint the scanner cannot pre-check
            // is discovered here, with the rest of the batch's rows already in
            // the transaction, so the offending file's writes have to be undone
            // without taking the batch down with them (#662).
            let written = match &mut bw {
                Some(bw) => bw.item(|bw| ingest_unit(bw, unit, strictness, policy, &is_excluded)),
                None => Ok(Ingested::Written),
            };
            match written {
                // It keeps its place in the budget, and the line to log of it.
                Ok(Ingested::Unhashed(mut unit)) => {
                    unit.partial = partial;
                    unhashed.push(*unit);
                    continue;
                }
                Ok(Ingested::Raced) => {
                    failures.record(
                        SkipReason::Raced,
                        format_args!("skipping {}: changed since it was read", abs_path.display()),
                    );
                    raced.fetch_add(1, Ordering::Relaxed);
                }
                Ok(what) => committed.push((abs_path, partial, what)),
                // The store refused this file's rows, and only this file's: the
                // savepoint has rolled them back, so the batch is still
                // committable. Count it like any other per-file failure and
                // name the constraint, so a file musefs will not store is
                // visible rather than quietly missing from the mount (#284).
                Err(e) if is_store_rejection(&e) => {
                    failures.record(
                        SkipReason::Rejected,
                        format_args!(
                            "skipping {}: the store rejected its rows: {e}",
                            abs_path.display()
                        ),
                    );
                    failed.fetch_add(1, Ordering::Relaxed);
                }
                // Anything else says the run itself cannot proceed (a corrupt,
                // full, read-only or I/O-failing store), so it stays fatal —
                // but it must say which file it died on, since issue #644 was
                // reported as an unattributed `CHECK constraint failed`.
                Err(e) => {
                    log::error!("aborting scan while ingesting {}: {e}", abs_path.display());
                    return Err(e);
                }
            }
            released += weight;
        }
        if let Some(bw) = bw {
            bw.commit()?;
        }
        for (abs_path, partial, what) in committed {
            *finished += 1;
            let done = *finished;
            let event = if matches!(what, Ingested::Left) {
                left += 1;
                ScanProgress::Left { done, total }
            } else {
                if let Some(line) = partial {
                    failures.record(SkipReason::PartialMetadata, format_args!("{line}"));
                }
                *scanned += 1;
                match what {
                    Ingested::Moved(from) => {
                        moved += 1;
                        log::info!("moved {} to {}", from.display(), abs_path.display());
                    }
                    Ingested::Replaced => replaced += 1,
                    _ => {}
                }
                ScanProgress::Ingested {
                    done,
                    total,
                    path: &abs_path,
                }
            };
            if let Some(p) = progress {
                p.emit(event);
            }
        }
        // Coalesce into one wakeup: the commit frees the whole batch, so a single
        // release avoids waking every blocked producer once per committed file.
        budget.release(released);
        Ok(unhashed)
    };
    let mut flush = |batch: &mut Vec<Unit>,
                     batch_bytes: &mut u64,
                     scanned: &mut u64,
                     finished: &mut u64|
     -> Result<()> {
        if let Some(db) = writer {
            for unit in &mut *batch {
                hash_arrival(db, unit, strictness, &is_excluded)?;
            }
        }
        // Once more at most: what comes back unhashed is hashed then.
        while let [_, ..] = &batch[..] {
            let mut unhashed = store(batch, scanned, finished)?;
            for unit in &mut unhashed {
                unit.arrival = Arrival::Hashed(arrival_hash(unit));
            }
            *batch = unhashed;
        }
        *batch_bytes = 0;
        Ok(())
    };

    // Fold any failures the workers have tallied since the last check into the
    // progress sequence. Called at the top of each writer iteration (so the bar
    // tracks failures as they happen) and once more after the final flush (so a
    // tail of failures with no commit behind them still lands).
    let catch_up = |finished: &mut u64, failures_seen: &mut u64| {
        let tallied = uncommitted_total(
            failed.load(Ordering::Relaxed),
            raced.load(Ordering::Relaxed),
        ) + appledouble.load(Ordering::Relaxed);
        // A bounded `for` rather than a `while` advancing its own cursor: the
        // loop cannot outrun the tally, and it holds no increment whose failure
        // to advance would spin forever.
        for _ in *failures_seen..tallied {
            *finished += 1;
            if let Some(p) = progress {
                p.emit(ScanProgress::Failed {
                    done: *finished,
                    total,
                });
            }
        }
        *failures_seen = tallied;
    };

    // Drain the channel, batching by file count and accumulated art bytes. The
    // budget cap equals the byte-flush threshold, so a worker calling
    // `budget.acquire` (which it does *before* `send`) could block while the
    // writer's pending batch sits just below the threshold — if the writer then
    // parked on a blocking `recv`, neither side could make progress (the held
    // budget is never released, the batch never reaches the threshold). To avoid
    // that, whenever the channel momentarily drains we flush the pending batch —
    // releasing the budget so blocked producers proceed — *before* blocking on the
    // next item.
    // A fatal flush error leaves the loop through `fatal` rather than `?`: the
    // pipeline must be torn down (below) before it propagates.
    let mut fatal: Option<crate::error::CoreError> = None;
    loop {
        catch_up(&mut finished, &mut failures_seen);
        match rx.try_recv() {
            Ok(unit) => {
                batch_bytes += unit.weight;
                batch.push(unit);
                if (batch.len() >= BATCH_FILES || batch_bytes >= cap)
                    && let Err(e) = flush(&mut batch, &mut batch_bytes, &mut scanned, &mut finished)
                {
                    fatal = Some(e);
                    break;
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if let Err(e) = flush(&mut batch, &mut batch_bytes, &mut scanned, &mut finished) {
                    fatal = Some(e);
                    break;
                }
                match rx.recv() {
                    Ok(unit) => {
                        batch_bytes += unit.weight;
                        batch.push(unit);
                        if (batch.len() >= BATCH_FILES || batch_bytes >= cap)
                            && let Err(e) =
                                flush(&mut batch, &mut batch_bytes, &mut scanned, &mut finished)
                        {
                            fatal = Some(e);
                            break;
                        }
                    }
                    Err(_) => break, // all workers finished; channel closed
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        }
    }
    let outcome = match fatal {
        Some(e) => Err(e),
        None => flush(&mut batch, &mut batch_bytes, &mut scanned, &mut finished),
    };
    if outcome.is_ok() {
        // Every worker has exited by now, so the tallies are final: this is the
        // catch-up that matters when the tail of the run is failures with no
        // commit behind them to drive the loop (the whole-target failure case,
        // where nothing was ever sent and the loop ran once).
        catch_up(&mut finished, &mut failures_seen);
    }
    if outcome.is_err() {
        // A DB-write failure aborts the whole scan, but the workers must still be
        // wound down before the error propagates: `scan_directory_with` /
        // `revalidate_with` are public API, and an embedder that catches the error
        // and carries on would otherwise leak a thread — plus its in-flight art
        // bytes — per worker parked in `budget.acquire`, waiting on a release the
        // failed batch will never make (#618). Dropping the receiver unblocks
        // `send`; closing the budget unblocks `acquire`; both make the workers exit.
        drop(rx);
        budget.close();
    }
    // On the success path every worker has already exited (the work queue drained
    // and `drop(tx)` closed the channel), so these joins return promptly.
    for w in workers {
        let _ = w.join();
    }
    outcome?;

    let stats = ScanStats {
        scanned,
        moved,
        replaced,
        // Those that the walk skipped are added by scan_directory_with.
        skipped: appledouble.load(Ordering::Relaxed),
        already_present: left, // and those known before, by scan_directory_with
        failed: failed.load(Ordering::Relaxed),
        raced: raced.load(Ordering::Relaxed),
        unread: failures.unread(),
    };
    // Every `failed` increment must be paired with a `failures.record`, or the
    // breakdown would silently understate the number it exists to explain.
    // Checked as a delta: the tally may already carry the walk's errors, or
    // revalidate's pre-dispatch skip-pass failures.
    debug_assert_eq!(
        failures.failed_total() - failed_before,
        stats.failed,
        "every scan failure must be tallied by reason"
    );
    // The companion invariant for the progress bar: every dispatched file is
    // committed, failed, raced, or skipped here, so the two progress events must together
    // account for the walked total. If this ever trips, the bar has silently
    // gone back to stalling short of 100% (#655).
    debug_assert_eq!(
        finished, total,
        "progress must reach the walked total (scanned {} + left {} + skipped {} + failed {} + raced {})",
        stats.scanned, left, stats.skipped, stats.failed, stats.raced
    );
    Ok(stats)
}

/// Test/oracle only: scan using the legacy whole-file probe (`probe_full`). The
/// equivalence property compares this against the bounded `scan_directory`.
#[cfg(any(test, feature = "test-support"))]
pub fn scan_directory_full_oracle(db: &Db, root: &Path) -> Result<ScanStats> {
    let mut files = Vec::new();
    let mut skipped = 0u64;
    if root.is_file() {
        if is_supported_audio(root) {
            files.push(root.to_path_buf());
        } else {
            skipped += 1;
        }
    } else {
        skipped += collect_audio(root, &mut files, false)?.total;
    }
    let mut stats = ScanStats {
        scanned: 0,
        moved: 0,
        replaced: 0,
        skipped,
        already_present: 0,
        failed: 0,
        raced: 0,
        unread: 0,
    };
    for path in files {
        let bytes = std::fs::read(&path)?;
        let Some(probed) = probe_full(&path, &bytes) else {
            stats.failed += 1;
            continue;
        };
        let meta = std::fs::metadata(&path)?;
        let abs = std::fs::canonicalize(&path)?;
        ingest(db, &abs, &meta, probed)?;
        stats.scanned += 1;
    }
    Ok(stats)
}

/// Re-validate an already-scanned library root: re-probe only files whose
/// size/mtime/ctime changed since the last scan (skipping unchanged ones so external
/// tag edits in the DB are preserved), then delete tracks **under `root`** whose
/// backing file is gone (cascading tags/art links) and garbage-collect
/// now-unreferenced art. `root` may be a single audio file (only that file is
/// revalidated) or a directory (walked recursively). Pruning is scoped to
/// `root`, so revalidating one library root never removes tracks belonging to
/// another.
///
/// Uses `opts` to configure the probe pipeline (e.g. `jobs` for parallelism).
/// The skip-unchanged decision runs on the calling thread before workers are
/// dispatched, so workers remain DB-free. A `stat`/`canonicalize` failure on a
/// candidate during the skip pass is counted in `failed` (and the file is left
/// for the next revalidation) rather than re-probed or pruned.
///
/// With `prune`, a root under which stored tracks' files are gone and none is there fails,
/// and nothing is deleted, unless `prune_confirmed` is set: that is what a library that is
/// not mounted looks like. A track whose file is gone from a folder that still has
/// something in it is deleted. One whose folder went too takes `prune_recursive`, and
/// one below a folder left empty, or with only hidden files, as an unmounted drive's is,
/// `prune_confirmed`; without them it is kept, and counted in `kept`. So are those of a
/// folder in [`ScanOptions::nested`] that has none of its stored files left: it is a root
/// as well, only of a pass it shares.
///
/// With `prune`, a track whose file is present but refused as unsupported
/// (chained Ogg an older binary stored) is deleted as well, provided the file
/// is unchanged since the refusing probe (#747). It still counts in `failed`
/// for that pass: the file was refused.
pub fn revalidate_with(db: &Db, root: &Path, opts: &ScanOptions) -> Result<RevalidateStats> {
    revalidate_in(db, root, opts, &Arc::default())
}

/// Whether `path` is confirmed absent, and not just out of reach. A link that leads nowhere
/// is not: it can lead to a drive that is not there.
fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Whether there is a file at `path` itself, and not somewhere that a link leads to from
/// there or from a folder above. Stored paths have no links in them, so that would be
/// another place, which says nothing of the storage that the file was on. `links` remembers
/// which folders are links.
fn is_there(path: &Path, links: &mut HashMap<PathBuf, bool>) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        && linked_folder(path, links).is_none()
}

/// The highest folder above `path` that has become a link. That can be the root of the pass,
/// which was none when the pass began.
fn linked_folder<'a>(path: &'a Path, links: &mut HashMap<PathBuf, bool>) -> Option<&'a Path> {
    path.ancestors()
        .skip(1)
        .filter(|dir| *(links.entry(dir.to_path_buf())).or_insert_with(|| dir.is_symlink()))
        .last()
}

/// What a prune has to be told before it deletes a track whose file is gone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PruneNeeds {
    /// `prune_recursive`: the track's folder is gone as well.
    recursive: bool,
    /// `prune_confirmed`: nothing shows that the storage is there.
    confirmed: bool,
    /// Why not, or that the folder is gone, for the report.
    folder: FolderState,
}

/// What a prune found of a folder whose tracks' files are gone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FolderState {
    #[default]
    Gone,
    Empty,
    /// It has nothing but hidden files in it, which systems leave behind by themselves.
    OnlyHidden,
    Unlistable,
    /// It is a target by itself, and not one stored file is left under it.
    AllGone,
    /// It is a link now. What is where that leads does not show that the storage is there.
    Link,
}

impl std::fmt::Display for FolderState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FolderState::Gone => "gone too",
            FolderState::Empty => "empty, as when a drive is not mounted",
            FolderState::OnlyHidden => "empty but for hidden files, as when a drive is not mounted",
            FolderState::Unlistable => "there but cannot be listed",
            FolderState::AllGone => {
                "without any of its stored files, as when a drive is not mounted"
            }
            FolderState::Link => "a link now, and they are not where it leads",
        })
    }
}

/// What there is of `dir`, or `None` if it has something in it that shows its storage is
/// there. A hidden file does not: macOS leaves a `.DS_Store` in a drive's folder when the
/// drive goes. But music has names like `...And Justice for All` too, and those of them that
/// a stored file is at are in `dotted`.
fn folder_state(dir: &Path, dotted: &HashSet<PathBuf>) -> Option<FolderState> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(FolderState::Gone),
        Err(_) => return Some(FolderState::Unlistable),
    };
    let mut state = FolderState::Empty;
    for entry in entries {
        match entry {
            Ok(entry) if is_dotted(&entry.file_name()) && !dotted.contains(&entry.path()) => {
                state = FolderState::OnlyHidden;
            }
            Ok(_) => return None,
            Err(_) => return Some(FolderState::Unlistable),
        }
    }
    Some(state)
}

fn is_dotted(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

impl PruneNeeds {
    fn met_by(self, opts: &ScanOptions) -> bool {
        (!self.recursive || opts.prune_recursive) && (!self.confirmed || opts.prune_confirmed)
    }

    fn flags(self) -> &'static str {
        match (self.recursive, self.confirmed) {
            (true, false) => "--recursive",
            (false, true) => "--confirm",
            _ => "--recursive --confirm",
        }
    }
}

/// The highest folder above `path`, up to `root`, that is missing or empty along with
/// every folder below it, and what deleting the track then needs. `None` when the
/// folder `path` is in has something in it.
///
/// `dotted` is for [`folder_state`], and `seen` remembers the folders already looked at. One that cannot be listed
/// has not shown that the storage is there, so it takes the same word for it as an
/// empty one.
fn vanished_folder(
    path: &Path,
    root: &Path,
    dotted: &HashSet<PathBuf>,
    seen: &mut HashMap<PathBuf, Option<FolderState>>,
) -> Option<(PathBuf, PruneNeeds)> {
    let (path_of, folder) = path
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        .map_while(|dir| {
            let state =
                *(seen.entry(dir.to_path_buf())).or_insert_with(|| folder_state(dir, dotted));
            Some((dir, state?))
        })
        .last()?;
    let needs = PruneNeeds {
        recursive: path.parent().is_some_and(is_gone),
        confirmed: folder != FolderState::Gone,
        folder,
    };
    Some((path_of.to_path_buf(), needs))
}

/// The tracks a prune left, counted by the folder [`vanished_folder`] names.
#[derive(Default)]
struct Kept(BTreeMap<PathBuf, (u64, PruneNeeds)>);

impl Kept {
    fn add(&mut self, folder: PathBuf, needs: PruneNeeds) {
        // `recursive` is each track's; the rest is the folder's own.
        let (tracks, all) = self.0.entry(folder).or_insert((0, needs));
        *tracks += 1;
        all.recursive |= needs.recursive;
    }

    fn tracks(&self) -> u64 {
        self.0.values().map(|(tracks, _)| tracks).sum()
    }

    /// What to say of them, with what would delete them. Bounded, since every album
    /// of a library can have lost its own folder.
    fn report(&self) -> Vec<String> {
        const NAMED: usize = 10;
        let mut lines: Vec<String> = self
            .0
            .iter()
            .take(NAMED)
            .map(|(folder, (tracks, needs))| {
                format!(
                    "kept {tracks} track(s) whose files are gone, because {} is {}; if they \
                     were deleted for good, add {}",
                    folder.display(),
                    needs.folder,
                    needs.flags()
                )
            })
            .collect();
        if self.0.len() > NAMED {
            lines.push(format!("and in {} more folder(s)", self.0.len() - NAMED));
        }
        lines
    }
}

/// What [`revalidate_with`] would do with `prune` set, whatever `opts` says of it, and
/// the tracks it would delete, in the order it would. Writes nothing.
///
/// It is the same pass over the same files, so it takes about as long, fails where the
/// prune would, and counts in `updated` and `pruned` what would have been. Only what
/// the store itself would refuse to write is not foreseen.
///
/// `before` is what the passes over other roots would have done by then. This one is added
/// to it. It does not say which fingerprints they would have stored, so a file that is refused
/// only because it is what one of them has just updated a track to is not foreseen either.
pub fn preview_prune<M>(
    db: &Db<M>,
    root: &Path,
    opts: &ScanOptions,
    before: &mut Previewed,
) -> Result<(RevalidateStats, Vec<PrunedTrack>)> {
    let updated: Arc<std::sync::Mutex<Vec<PathBuf>>> = Arc::default();
    let (seen, forward) = (Arc::clone(&updated), opts.progress.clone());
    let opts = ScanOptions {
        prune: true,
        progress: Some(ProgressSink::new(move |event| {
            if let ScanProgress::Ingested { path, .. } = event {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(path.to_path_buf());
            }
            if let Some(forward) = &forward {
                forward.emit(event);
            }
        })),
        ..opts.clone()
    };
    let result = revalidate_pass(db, None, root, &opts, &Arc::default(), before);
    // A pass that then refuses to prune has stored its updates by that time.
    before.updated.extend(std::mem::take(
        &mut *updated
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    ));
    let (stats, pruned) = result?;
    before
        .pruned
        .extend(pruned.iter().map(|track| track.path.clone()));
    Ok((stats, pruned))
}

/// What previews of several roots, one after the other, would have changed in the store.
/// With links followed two roots can lead to one track, and a file that the pass over the
/// first updates is unchanged to the second.
#[derive(Debug, Default)]
pub struct Previewed {
    updated: BTreeSet<PathBuf>,
    pruned: BTreeSet<PathBuf>,
}

/// [`revalidate_with`], asking whether each filesystem keeps inode numbers
/// through `inodes`, which a test can hold to see what the pass asked.
fn revalidate_in(
    db: &Db,
    root: &Path,
    opts: &ScanOptions,
    inodes: &Arc<InodeKeeping>,
) -> Result<RevalidateStats> {
    revalidate_pass(db, Some(db), root, opts, inodes, &Previewed::default()).map(|(stats, _)| stats)
}

/// A stored track whose file `revalidate` is about to update.
struct Changed {
    path: PathBuf,
    id: i64,
    /// What the file was when the pass looked at it.
    live: BackingStamp,
    /// What it was when its track was last updated.
    stored: BackingStamp,
}

/// Files that may be what a track had, going by their stamps alone. It takes the same size,
/// and the same mtime or inode. That is no proof: it only ever keeps a track as it is, and
/// never gives it a file.
#[derive(Default)]
struct Lookalikes {
    by_mtime: HashMap<(u64, i64), PathBuf>,
    by_inode: HashMap<(u64, u64), PathBuf>,
}

impl Lookalikes {
    fn add(&mut self, path: &Path, live: BackingStamp) {
        self.by_mtime
            .insert((live.size, live.mtime_ns), path.to_path_buf());
        if let Some(ino) = live.ino {
            self.by_inode.insert((live.size, ino), path.to_path_buf());
        }
    }

    /// One that may be the file `stored` was recorded for. The inode counts only where the
    /// store has one, and with the size: numbers are used again, and every drive has its own.
    fn of(&self, stored: BackingStamp) -> Option<&Path> {
        (self.by_mtime.get(&(stored.size, stored.mtime_ns)))
            .or_else(|| self.by_inode.get(&(stored.size, stored.ino?)))
            .map(PathBuf::as_path)
    }
}

/// What [`distrust`] found.
#[derive(Default)]
struct Distrusted {
    /// The files that are not to be accepted for their tracks, with why, and a line on each.
    refused: HashMap<PathBuf, (SkipReason, String)>,
    /// The fingerprint that each of them has now, and which file that is. A prune keeps the
    /// tracks these belong to: they are the evidence.
    held: HashMap<String, PathBuf>,
    /// The files that could not be read, so that nothing is known of them.
    unchecked: HashSet<PathBuf>,
    /// Those of them that may be what another track had (#935). That track is left as it is:
    /// its fingerprint is what tells, once the file can be read.
    unread: Lookalikes,
}

/// Which of the `changed` files there is evidence against: that they are not a new version
/// of the song of their track, but another song (#890).
///
/// The evidence is that a file no longer has the fingerprint its track has, and has that of
/// another track, or that another track has the one it had. What happened to the files is
/// not worked out. It takes the store as it is before the first update, since an update
/// replaces the fingerprint that could be the evidence for another file.
///
/// Every changed file is probed for this. Its size does not tell which of them need not be:
/// an ID3v1 tag after the audio changes the size and not the fingerprint.
///
/// A file that cannot be read has only its stamp to go by. If it may be what another track
/// had, an update of that one is held back where it would replace the fingerprint (#935).
///
/// `known` says whether a track is still as the store has it: a preview leaves out what the
/// passes before it would have changed.
fn distrust<M>(
    db: &Db<M>,
    changed: &[Changed],
    opts: &ScanOptions,
    inodes: &InodeKeeping,
    known: &dyn Fn(&Path) -> bool,
    looked: &dyn Fn(),
) -> Result<Distrusted> {
    // Only the fingerprint is kept of each probe, and whether the file could not be read. One
    // that was read and is no song that musefs serves is not among those.
    let mut found_now: HashMap<i64, String> = HashMap::new();
    let mut unreadable: HashSet<i64> = HashSet::new();
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..effective_jobs(opts.jobs).min(changed.len()) {
            let (tx, cursor) = (tx.clone(), &cursor);
            scope.spawn(move || {
                while let Some(file) = changed.get(cursor.fetch_add(1, Ordering::Relaxed)) {
                    let tier = ChecksumTier::Fingerprint;
                    let outcome = probe_file_caught(&file.path, opts.window, tier, inodes);
                    let (fingerprint, unreadable) = match outcome {
                        Ok(ProbeOutcome::Probed(_, _, checksums)) => (checksums.fingerprint, false),
                        Ok(ProbeOutcome::Failed(f)) => (None, f.reason == SkipReason::Checksum),
                        Ok(ProbeOutcome::Raced) => (None, false),
                        Err(_) => (None, true),
                    };
                    if tx.send((file.id, fingerprint, unreadable)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (id, fingerprint, failed) in rx {
            looked();
            unreadable.extend(failed.then_some(id));
            found_now.extend(fingerprint.map(|fingerprint| (id, fingerprint)));
        }
    });

    // Of several files with one fingerprint any will do: a file that this is asked for does
    // not have it itself.
    let holders: HashMap<&str, &Path> = (changed.iter())
        .filter_map(|file| Some((found_now.get(&file.id)?.as_str(), file.path.as_path())))
        .collect();
    let other_track = |fp: &str, wanted: &dyn Fn(i64) -> bool| {
        let track =
            db.track_with_fingerprint(fp, |track| known(&track.backing_path) && wanted(track.id))?;
        Ok::<_, crate::error::CoreError>(track.map(|track| track.backing_path))
    };
    // Where each fingerprint is that a file no longer has. Asked once for each: the answer is
    // the same for all tracks that had it, and there can be many.
    let mut elsewhere: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut found = Distrusted::default();
    for file in changed.iter().filter(|file| unreadable.contains(&file.id)) {
        // One that may as well be its own track's file, after a `chmod`, is taken for that.
        let mut own = Lookalikes::default();
        own.add(&file.path, file.live);
        if own.of(file.stored).is_none() {
            found.unread.add(&file.path, file.live);
        }
    }
    for file in changed {
        let Some(now) = found_now.get(&file.id) else {
            found.unchecked.insert(file.path.clone());
            continue;
        };
        let stored = db.get_track(file.id)?.and_then(|track| track.fingerprint);
        let Some(stored) = stored else {
            continue;
        };
        let path = file.path.display();
        // Decided below, if the fingerprints do not decide it.
        let possibly = (found.unread.of(file.stored)).map(|other| {
            let line = format!(
                "skipping {path}: what its track had may be {} now, which cannot be read; it goes \
                 by the size and times, so this is not certain",
                other.display()
            );
            (SkipReason::PossiblyMoved, line)
        });
        if stored == *now {
            // Without checksums the update can clear the fingerprint.
            if let Some(possibly) = possibly.filter(|_| opts.checksum == ChecksumTier::None) {
                found.refused.insert(file.path.clone(), possibly);
            }
            continue;
        }
        let line = if let Some(other) = other_track(now, &|id| id != file.id)? {
            format!(
                "skipping {path}: it is now what the track of {} had",
                other.display()
            )
        } else {
            let holder = match elsewhere.entry(stored) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    // Not a track whose file this pass has found to be something else as well:
                    // two names of one file, say, that was given new tags.
                    let holder = match holders.get(new.key().as_str()) {
                        Some(path) => Some(path.to_path_buf()),
                        None => other_track(new.key(), &|id| !found_now.contains_key(&id))?,
                    };
                    new.insert(holder)
                }
            };
            let Some(holder) = holder else {
                found
                    .refused
                    .extend(possibly.map(|possibly| (file.path.clone(), possibly)));
                continue;
            };
            format!(
                "skipping {path}: it has changed, and what its track had is now {}",
                holder.display()
            )
        };
        (found.refused).insert(file.path.clone(), (SkipReason::Distrusted, line));
        found.held.insert(now.clone(), file.path.clone());
    }
    Ok(found)
}

/// One revalidate of `root`, writing through `writer`, or a preview of it without one.
/// Also returns the tracks pruned. `before` is for a preview: see [`preview_prune`].
fn revalidate_pass<M>(
    db: &Db<M>,
    writer: Option<&Db>,
    root: &Path,
    opts: &ScanOptions,
    inodes: &Arc<InodeKeeping>,
    before: &Previewed,
) -> Result<(RevalidateStats, Vec<PrunedTrack>)> {
    // Canonicalize once; see scan_directory_with (#440). The prune pass below reuses
    // this canonical root for its `starts_with` scope check.
    opts.exclude.check_name(root)?;
    let canon = std::fs::canonicalize(root)?;
    let elsewhere = |path: &Path, canon: &Path| {
        std::io::Error::other(format!(
            "{} has come to lead to {} meanwhile; nothing was done there",
            path.display(),
            canon.display()
        ))
    };
    if opts.root_resolved && canon != root {
        return Err(elsewhere(root, &canon).into());
    }
    // One that is gone is seen to by the prune.
    for target in &opts.nested {
        if let Ok(leads_to) = std::fs::canonicalize(target)
            && leads_to != *target
        {
            return Err(elsewhere(target, &leads_to).into());
        }
    }
    let root = canon.as_path();
    for target in std::iter::once(&canon).chain(&opts.nested) {
        opts.exclude.check_target(target, root)?;
    }
    // Before the walk, which can take long: the prune keeps what has changed since this. A
    // file target reads its one row, as in `scan_directory_in`.
    let single = root.is_file();
    let rows = if single {
        db.get_track_by_path(root)?.into_iter().collect()
    } else {
        db.list_tracks()?
    };
    let mut files = Vec::new();
    let mut other_names = HashSet::new();
    let failures = Arc::new(FailureTally::default());
    if single {
        if is_supported_audio(root) {
            files.push(root.to_path_buf());
        }
    } else {
        let (_, doubles) = collect_audio_with(
            root,
            &opts.nested,
            &opts.exclude,
            &mut files,
            opts.follow_symlinks,
            opts.progress.as_ref(),
            &failures,
        )?;
        other_names = prefer_tracked(db, &mut files, doubles)?;
    }
    if let Some(writer) = writer {
        writer.apply_bulk_pragmas_self()?;
    }

    /// What the skip pass needs to know about one stored row.
    #[derive(Clone, Copy)]
    struct Stored {
        stamp: BackingStamp,
        id: i64,
        content_version: i64,
        format: Format,
        has_fingerprint: bool,
        has_content_hash: bool,
        /// Where the stored audio region ends: `audio_offset + audio_length`.
        audio_end: u64,
    }

    // Main-thread pre-dispatch skip pass: take each existing row's `Stored`
    // once, stat each candidate, keep only changed files. Workers stay DB-free.
    let mut existing: HashMap<PathBuf, Stored> = rows
        .into_iter()
        .filter(|t| !before.pruned.contains(&t.backing_path))
        .map(|t| {
            let stored = Stored {
                stamp: BackingStamp::from_track(&t),
                id: t.id,
                content_version: t.content_version,
                format: t.format,
                has_fingerprint: t.fingerprint.is_some(),
                has_content_hash: t.content_hash.is_some(),
                audio_end: t
                    .bounds
                    .audio_offset()
                    .saturating_add(t.bounds.audio_length()),
            };
            (t.backing_path, stored)
        })
        .collect();
    // Legacy backfill (spec §1): FLAC tracks scanned under V1 have no structural
    // blocks. Re-scan them even when the backing file is unchanged so the V2
    // structural store + binary tags get populated by the ingest path.
    let have_structural = if single {
        let mut have = HashSet::new();
        for row in existing.values() {
            if db.has_structural_blocks(row.id)? {
                have.insert(row.id);
            }
        }
        have
    } else {
        db.track_ids_with_structural_blocks()?
    };
    #[cfg(test)]
    fire_hook(&AFTER_KNOWN_HOOK);

    let mut unchanged = 0u64;
    let mut skip_failed = 0u64;
    let mut changed: Vec<Changed> = Vec::new();
    // The files without a track. One can be a missing file under a new name, which no scan has
    // read there (#987). With links followed the walk leads out of `root`, and a prune does not
    // (#840).
    let mut untracked = Lookalikes::default();
    let mut without_track = |path: &Path, meta: &std::fs::Metadata| {
        if opts.prune && path.starts_with(root) {
            untracked.add(path, BackingStamp::from_metadata(meta));
        }
    };
    let looked = || {
        if let Some(p) = &opts.progress {
            p.emit(ScanProgress::Looked);
        }
    };
    for path in files {
        looked();
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                failures.record(
                    SkipReason::Io,
                    format_args!("skipping {}: {e}", path.display()),
                );
                skip_failed += 1;
                continue;
            }
        };
        // The walk yields canonical paths, followed or not (#766), so the walked
        // path is the stored `backing_path` it is looked up under.
        if let Some(row) = existing.get(&path).copied() {
            let stamp = row.stamp;
            let needs_backfill = row.format == Format::Flac && !have_structural.contains(&row.id);
            let needs_checksum = match opts.checksum {
                ChecksumTier::None => false,
                ChecksumTier::Fingerprint => !row.has_fingerprint,
                ChecksumTier::Full => !row.has_fingerprint || !row.has_content_hash,
            };
            // A row with no recorded inode is one this build cannot fully
            // validate (#674): `matches_live` has to ignore the field, so the
            // stamp passes on three columns where it should pass on four. That
            // is exactly what revalidate is for, so it re-probes rather than
            // skipping — which makes this the complete repopulation path for a
            // store migrated into V4, alongside the structural and checksum
            // backfills it already covered.
            //
            // Not where the filesystem's inode numbers are not recorded (#757):
            // there a re-probe records none either, so re-probing would never
            // converge, and would rewrite the row — moving its served mtime —
            // on every pass. The filesystem is asked live rather than the
            // answer stored, so the model needs no third state for "cannot be
            // known": the answer belongs to the filesystem and cannot go stale.
            // A stat that supplies no inode at all still re-probes each pass;
            // that is slower, never wrong, and only reachable on a filesystem
            // whose stat is malformed.
            let needs_ino = stamp.ino.is_none() && inodes.at_path(&path, &meta);
            let live = BackingStamp::from_metadata(&meta);
            let needs_bounds = cut_short_at_the_ceiling(row.format, stamp.size, row.audio_end);
            if before.updated.contains(&path)
                || stamp.matches_live(&live)
                    && !needs_backfill
                    && !needs_checksum
                    && !needs_ino
                    && !needs_bounds
            {
                unchanged += 1;
                // What is left at the end is looked at again, for whether it is missing. A
                // prune looks at all tracks by itself, and needs these to compare them with.
                if !opts.prune {
                    existing.remove(&path);
                }
                continue;
            }
            changed.push(Changed {
                path,
                id: row.id,
                live,
                stored: stamp,
            });
        } else {
            without_track(&path, &meta);
        }
    }
    for path in &other_names {
        if let Ok(meta) = std::fs::metadata(path) {
            without_track(path, &meta);
        }
    }

    let distrusted = if changed.is_empty() {
        Distrusted::default()
    } else {
        let known = |path: &Path| !before.pruned.contains(path) && !before.updated.contains(path);
        distrust(db, &changed, opts, inodes, &known, &looked)?
    };
    let mut queue = Vec::with_capacity(changed.len());
    let mut left_out = Vec::new();
    for Changed { path, live, .. } in changed {
        if let Some((reason, line)) = distrusted.refused.get(&path) {
            failures.record(*reason, format_args!("{line}"));
            skip_failed += 1;
            left_out.push((path, live));
        } else {
            queue.push(Queued {
                unchecked: distrusted.unchecked.contains(&path),
                path,
                decided_at: Some(live),
            });
        }
    }
    let others = failures.count(SkipReason::Distrusted);
    if others > 0 {
        log::warn!(
            "{others} track(s) were not updated, because their files seem to be other songs; put the \
             files back, or run `musefs scan --force` to take the tags from the files, which \
             replaces the edited ones"
        );
    }
    #[cfg(test)]
    fire_hook(&AFTER_DISTRUST_HOOK);

    if let Some(p) = &opts.progress {
        p.emit(ScanProgress::Walked {
            total: queue.len() as u64,
        });
    }

    let mut pruned = Vec::new();
    // Each track that is kept for its folder, with that folder.
    let mut spared: Vec<(PathBuf, PathBuf, PruneNeeds)> = Vec::new();
    let mut found_gone: Vec<PathBuf> = Vec::new();
    let unsupported: Arc<std::sync::Mutex<Vec<Refused>>> = Arc::default();
    let scan = run_pipeline(
        writer,
        root,
        queue,
        opts,
        WritePolicy::StructuralOnly,
        &failures,
        &unsupported,
        inodes,
    )?;
    let mut refused = std::mem::take(
        &mut *unsupported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    // With links followed the walk leads out of `root`, and a prune does not (#840).
    refused.retain(|refused| refused.path.starts_with(root));

    // Whether a track is the one that this pass began with. Someone may have tagged it
    // since, and it is their tags that a prune would take with it, or another scan may
    // have found its file. A new ctime alone does not count as a new `content_version`.
    let as_begun = |track: &musefs_db::Track| {
        if existing.get(&track.backing_path).is_some_and(|read| {
            (read.id, read.content_version, read.stamp)
                == (
                    track.id,
                    track.content_version,
                    BackingStamp::from_track(track),
                )
        }) {
            return true;
        }
        log::info!(
            "kept {}: its track has changed meanwhile",
            track.backing_path.display()
        );
        false
    };

    if opts.prune {
        // One row for a file target here too.
        let rows = if single {
            db.get_track_by_path(root)?.into_iter().collect()
        } else {
            db.list_tracks()?
        };
        let mut stored = 0u64;
        let mut there = 0u64;
        let mut gone = Vec::new();
        // Each target inside this one, with how many of the tracks below it have a file.
        // One that is a file has none below it. The disk is not asked which it is: a drive
        // can have gone since and taken the folder with it.
        let mut nested: BTreeMap<&Path, u64> = (opts.nested.iter())
            .map(|target| (target.as_path(), 0))
            .collect();
        let mut dotted = HashSet::new();
        let mut links = HashMap::new();
        for track in rows {
            let path = &track.backing_path;
            if !path.starts_with(root)
                || before.pruned.contains(path)
                || opts.exclude.find(path, root).is_some()
            {
                continue;
            }
            stored += 1;
            looked();
            // What is out of reach, or has something else in its place, is neither. That is
            // no sign that it was deleted, and none that the storage is there.
            if is_there(path, &mut links) {
                there += 1;
                for dir in path.ancestors() {
                    if let Some(there) = nested.get_mut(dir) {
                        *there += 1;
                    }
                    if dir.file_name().is_some_and(is_dotted) {
                        dotted.insert(dir.to_path_buf());
                    }
                }
            } else if is_gone(path) {
                gone.push(track);
            }
        }
        found_gone.extend(gone.iter().map(|track| track.backing_path.clone()));

        // An unmounted drive leaves its empty mount point behind, and every file
        // under it reads as deleted. Before anything is.
        if !gone.is_empty() && there == 0 && !opts.prune_confirmed {
            return Err(crate::error::CoreError::LibraryMissing {
                root: root.to_path_buf(),
                tracks: stored,
            });
        }

        // One of several drives leaves an empty folder too, or none, so only a file
        // whose folder still has something in it is known to have been deleted. The
        // files were all looked at first, and are again after their folder: a drive
        // that comes or goes meanwhile then shows in one or the other.
        let mut seen = HashMap::new();
        gone.retain(|track| {
            looked();
            let path = &track.backing_path;
            // The refusal above, for a target that shares this pass with one around it.
            let all_gone = path
                .ancestors()
                .skip(1)
                .filter(|dir| nested.get(dir) == Some(&0));
            let unproven = (all_gone.last().map(|dir| (dir, FolderState::AllGone)))
                .or_else(|| Some((linked_folder(path, &mut links)?, FolderState::Link)));
            if let Some((dir, folder)) = unproven
                && !opts.prune_confirmed
            {
                let needs = PruneNeeds {
                    recursive: path.parent().is_some_and(is_gone),
                    confirmed: true,
                    folder,
                };
                spared.push((path.clone(), dir.to_path_buf(), needs));
                return false;
            }
            if let Some((folder, needs)) = vanished_folder(path, root, &dotted, &mut seen)
                && !needs.met_by(opts)
            {
                spared.push((path.clone(), folder, needs));
                return false;
            }
            is_gone(path) && as_begun(track)
        });

        // A stored file this build refuses to serve — a chained Ogg an older
        // binary accepted (#722) — can be neither re-probed nor rescanned into a
        // row, so it failed every revalidate for as long as it existed (#747).
        // Only that refusal counts, never a file that failed to parse or could
        // not be read, and only while the file still carries the stamp the
        // refusing probe saw: one rewritten since deserves the next pass.
        #[cfg(test)]
        fire_hook(&BEFORE_PRUNE_REFUSED_HOOK);
        // What is at the path of such a file now may be what another track had. The pipeline
        // has not looked at those that were refused.
        let changed_since = (left_out.iter()).filter(|(path, live)| !still_as_probed(path, *live));
        let unknown = failures.count(SkipReason::Unchecked)
            + failures.count(SkipReason::Raced)
            + changed_since.count() as u64;
        let mut unscanned = 0u64;
        // `still` is why the track goes. It is asked again once nothing else can write.
        let mut prune = |track: musefs_db::Track,
                         reason: PruneReason,
                         still: &dyn Fn(&Path) -> bool|
         -> Result<()> {
            let path = &track.backing_path;
            let holder = (track.fingerprint.as_ref()).and_then(|fp| distrusted.held.get(fp));
            if let Some(holder) = holder {
                log::warn!(
                    "kept {}: what its track had is now {}",
                    path.display(),
                    holder.display()
                );
                return Ok(());
            }
            let stamp = BackingStamp::from_track(&track);
            if let Some(file) = distrusted.unread.of(stamp) {
                log::warn!(
                    "kept {}: what its track had may be {} now, which cannot be read; it goes by \
                     the size and times, so this is not certain",
                    path.display(),
                    file.display()
                );
                return Ok(());
            }
            if let Some(file) = untracked.of(stamp).filter(|_| reason == PruneReason::Gone) {
                log::warn!(
                    "kept {}: it may be {} now, which has no track; run `musefs scan`",
                    path.display(),
                    file.display()
                );
                unscanned += 1;
                return Ok(());
            }
            if unknown > 0 {
                log::warn!(
                    "kept {}: {unknown} file(s) could not be checked or changed meanwhile, and one \
                     may be what its track had; run it again",
                    path.display()
                );
                return Ok(());
            }
            if let Some(writer) = writer {
                if !writer.delete_track_if(&track, || still(path))? {
                    log::info!(
                        "kept {}: its file or its track has changed meanwhile",
                        path.display()
                    );
                    return Ok(());
                }
                log::info!("pruned {}: {reason}", path.display());
            } else if !still(path) {
                return Ok(());
            }
            pruned.push(PrunedTrack {
                path: track.backing_path,
                reason,
            });
            Ok(())
        };
        for Refused { path, stamp, why } in refused {
            let Some(track) = db.get_track_by_path(&path)? else {
                continue;
            };
            if !as_begun(&track) {
                continue;
            }
            prune(track, PruneReason::Unsupported(why), &|path| {
                still_as_probed(path, stamp) && is_there(path, &mut HashMap::new())
            })?;
        }
        #[cfg(test)]
        fire_hook(&BEFORE_DELETE_HOOK);
        for track in gone {
            looked();
            // The folders too: one can have been replaced by a link since.
            prune(track, PruneReason::Gone, &|path| {
                is_gone(path)
                    && (opts.prune_confirmed || linked_folder(path, &mut HashMap::new()).is_none())
            })?;
        }
        if unscanned > 0 {
            // Such a scan takes the names of a hard-linked file for one, and moves no track.
            let how = if opts.follow_symlinks {
                " without --follow-symlinks"
            } else {
                ""
            };
            log::warn!(
                "{unscanned} track(s) were kept because their files may have moved; run `musefs \
                 scan`{how}, and see that their tracks moved along before you prune again, or the tags \
                 you edited go with them"
            );
        }
        // That goes through all pictures and links. A plugin gives each file of a query as a
        // target of its own, so for one it is done only if there can be something new.
        if let Some(writer) = writer
            && (!single || !pruned.is_empty())
        {
            writer.gc_orphan_art()?;
        }
    } else if !refused.is_empty() {
        log::warn!(
            "{} stored track(s) are in a form this version refuses to serve and fail every \
             revalidate; `musefs revalidate --prune` removes them",
            refused.len()
        );
    }

    if !opts.prune {
        found_gone.extend(
            (existing.into_keys())
                .filter(|path| path.starts_with(root) && opts.exclude.find(path, root).is_none()),
        );
    }
    // What is true at the end counts: a file can have come back meanwhile, or another scan
    // have moved its track. A preview leaves the tracks that it would prune in the store.
    let would_go: HashSet<&Path> = pruned.iter().map(|track| track.path.as_path()).collect();
    let mut missing: HashSet<&Path> = HashSet::new();
    for path in &found_gone {
        looked();
        if !would_go.contains(path.as_path())
            && is_gone(path)
            && db.get_track_by_path(path)?.is_some()
        {
            missing.insert(path);
        }
    }
    let mut kept = Kept::default();
    for (path, folder, needs) in spared {
        if missing.contains(path.as_path()) {
            kept.add(folder, needs);
        }
    }
    for line in kept.report() {
        log::warn!("{line}");
    }
    log_failure_summaries(&failures);
    let stats = RevalidateStats {
        updated: scan.scanned,
        unchanged,
        missing: missing.len() as u64,
        pruned: pruned.len() as u64,
        kept: kept.tracks(),
        failed: scan.failed + skip_failed,
        raced: scan.raced,
        unread: failures.unread(),
    };
    Ok((stats, pruned))
}

/// The most a correct FLAC or Ogg probe leaves between the end of the audio and the
/// end of the file: an ID3v1 trailer.
const ID3V1_TRAILER_BYTES: u64 = 128;

/// Does this stored row look like one an earlier scan cut short at the probe
/// ceiling?
///
/// That scan's probe fell back, past eight widening retries, to parsing its
/// first [`MAX_PROBE_BYTES`] as though they were the whole file, so a FLAC or
/// Ogg file larger than that was stored with its audio ending at the ceiling.
/// Nothing else about such a row asks `revalidate` to re-probe it — its stamp,
/// checksums and structural blocks all describe the file — so this does, as the
/// FLAC structural backfill does, refreshing the bounds and leaving curated tags
/// and art alone. A correct probe of those formats takes the audio to the end of
/// the file, less at most an ID3v1 trailer, so a correct row never
/// matches and a re-probed one stops matching: each row is re-probed once. MP3
/// is left out, since its bounds may legitimately leave out more than a
/// trailer.
fn cut_short_at_the_ceiling(format: Format, backing_size: u64, audio_end: u64) -> bool {
    matches!(
        format,
        Format::Flac | Format::Opus | Format::Vorbis | Format::OggFlac
    ) && backing_size > MAX_PROBE_BYTES
        && backing_size.saturating_sub(audio_end) > ID3V1_TRAILER_BYTES
}

/// [`revalidate_with`] at the default options. Test scaffolding, behind
/// `test-support` (#710): the CLI builds its options.
#[cfg(any(test, feature = "test-support"))]
pub fn revalidate(db: &Db, root: &Path) -> Result<RevalidateStats> {
    revalidate_with(db, root, &ScanOptions::default())
}

/// Bytes per sampled audio window in the cheap fingerprint. Three windows, so
/// at most 24 KiB of extra positioned reads per file, against a descriptor the
/// probe already holds — a bounded constant, not a whole-file stream, so the
/// tier still rides the probe rather than becoming a second pass over the
/// library.
const AUDIO_SAMPLE_BYTES: u64 = 8 << 10;

/// The audio bytes the cheap fingerprint folds in: the start, middle and end of
/// the file's audio region, concatenated.
///
/// This is what makes a non-FLAC fingerprint content-discriminating (#691).
/// Before it, the fingerprint hashed only what the probe *parsed* — tags,
/// art, audio bounds — plus structural blocks, which are FLAC-only and carry
/// STREAMINFO's MD5 of the unencoded audio. Every other format therefore
/// contributed no audio bytes at all, so two different MP3/M4A/Ogg/WAV files
/// with the same tags, the same art and an equal audio length collided — and
/// the default strictness accepts a fingerprint-only candidate, so the
/// collision could retarget a curated row onto audio it never described. That
/// is a collision in a small input domain, not a SHA-256 collision.
///
/// Reads are positioned against the probe's descriptor and stay inside its
/// fstat sandwich, so they see the same generation of the file the parse did.
fn audio_sample(file: &std::fs::File, p: &Probed) -> std::io::Result<Vec<u8>> {
    let (off, len) = (p.audio_offset, p.audio_length);
    // A declared region running past `u64`, or an empty one, samples nothing.
    // The overflow case is a malformed header the store's geometry `CHECK`
    // rejects at commit anyway; refusing to sample it keeps the offset
    // arithmetic below — which is all relative to `off + len` — in range on
    // untrusted input, rather than relying on the probe's panic boundary.
    if len == 0 || off.checked_add(len).is_none() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    // Short region: one read covers it, and three windows would overlap anyway.
    if len <= 3 * AUDIO_SAMPLE_BYTES {
        read_into(file, off, usize_from(len), &mut out)?;
        return Ok(out);
    }
    let span = usize_from(AUDIO_SAMPLE_BYTES);
    for at in [
        off,
        off + (len - AUDIO_SAMPLE_BYTES) / 2,
        off + len - AUDIO_SAMPLE_BYTES,
    ] {
        read_into(file, at, span, &mut out)?;
    }
    Ok(out)
}

/// Domain separator for the fingerprint's hash input. Bumped when the input
/// domain changes, so a value computed under an older definition is
/// structurally distinct rather than silently reinterpreted. `MIGRATION_V4`
/// retired the v1 values this way (audio sampling made every one of them stale).
/// No release had v2, which hashed the tags as they were read (#949).
///
/// Once a release has a version, a new one takes a migration that clears the stored
/// values: nothing else has them computed again for files that did not change.
const FINGERPRINT_DOMAIN: &[u8] = b"musefs-fingerprint-v3";

/// What a fingerprint is of, but for the samples of the audio. The tags are not in it as
/// they were read, only as the bytes they are in, so that a file keeps its fingerprint when
/// a later version reads them in another way (#949).
#[derive(Clone, Copy)]
struct Identity {
    format: Format,
    audio_offset: u64,
    audio_length: u64,
    outside_audio: [u8; 32],
}

impl Probed {
    fn identity(&self) -> Identity {
        Identity {
            format: self.format,
            audio_offset: self.audio_offset,
            audio_length: self.audio_length,
            outside_audio: self.outside_audio,
        }
    }
}

/// SHA-256 of `file` and of `audio_sample`'s bytes, hex-encoded. This is the cheap content
/// fingerprint: deterministic per file (none of it depends on how much the probe read at
/// once), and without any filesystem-stamp field. Each field of variable length has its
/// length in front of it, so concatenation can't alias.
///
/// `tests/fingerprints.rs` has values of it written down, and how they are computed.
fn fingerprint_of(file: Identity, audio_sample: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut feed = |bytes: &[u8]| {
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    feed(FINGERPRINT_DOMAIN);
    feed(file.format.as_str().as_bytes());
    feed(&file.audio_offset.to_le_bytes());
    feed(&file.audio_length.to_le_bytes());
    feed(&file.outside_audio);
    feed(audio_sample);
    format!("{:x}", base16ct::HexDisplay(&h.finalize()))
}

/// Streaming SHA-256 of an entire backing file, hex-encoded. The authoritative
/// content identity; reads the whole file, so callers gate it on the `Full` tier
/// or a strict-confirmation need.
///
/// Takes the descriptor, not a path, and reads it positionally: reopening the
/// pathname hashed whatever was at that name *now*, which need not be the inode
/// the caller stamped and parsed (#690). Every caller therefore has to hold the
/// file open across its own stability check.
pub(crate) fn full_file_hash(file: &std::fs::File) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::FileExt;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    // `checked_add`, not `+=`: the offset must advance by exactly what was read
    // or the loop is unbounded, and this says so rather than leaving a silent
    // `at` that a wrong-operator edit could pin at zero forever.
    let mut at = 0u64;
    loop {
        let n = file.read_at(&mut buf, at)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        at = at
            .checked_add(n as u64)
            .expect("a file offset reached by reading fits u64");
        crate::metrics::on_scan_read(n as u64);
        #[cfg(test)]
        fire_hook(&DURING_FULL_HASH_HOOK);
    }
    Ok(format!("{:x}", base16ct::HexDisplay(&h.finalize())))
}

/// Full-hash a retarget destination, refusing to answer if the file is not the
/// one `expect` describes.
///
/// The retarget confirm decides an *identity* question — is this new file the
/// candidate row's old file? — so it must not compare a torn hash against the
/// stored one. Unlike the ingest path there is no stamp mismatch downstream to
/// fail closed on later, because a confirmed retarget writes the stamp it was
/// handed. So the descriptor is fstat'd before and after hashing and both must
/// equal the stamp the probe committed to; `Ok(None)` means "changed under us,
/// cannot confirm", which the caller treats as an unconfirmed match (#690).
fn hash_confirm(path: &Path, expect: BackingStamp) -> std::io::Result<Option<String>> {
    let file = crate::freshness::open_backing(path)?;
    crate::metrics::on_scan_open();
    if !describes(&file.metadata()?, expect) {
        return Ok(None);
    }
    let hash = full_file_hash(&file)?;
    if !describes(&file.metadata()?, expect) {
        return Ok(None);
    }
    Ok(Some(hash))
}

/// Whether `meta` is of the file that the probe stamped with `expect`.
///
/// `expect` is a stamp the probe recorded, so this side records the same way
/// (#757): where the filesystem's inode numbers are not recorded it holds
/// none, and a live one would never equal it. Whether it holds one says how
/// the probe recorded it, so the filesystem need not be asked again.
fn describes(meta: &std::fs::Metadata, expect: BackingStamp) -> bool {
    is_stamp(BackingStamp::from_metadata(meta), expect)
}

/// [`describes`], of a live stamp that was taken before.
fn is_stamp(live: BackingStamp, expect: BackingStamp) -> bool {
    live.recordable(expect.ino.is_some()) == expect
}

fn still_as_probed(path: &Path, expect: BackingStamp) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| describes(&meta, expect))
}

/// Test-only hooks for two windows the barrier tests reach into: a full-file
/// hash already under way (#690), and a revalidate's refused files between the
/// probe that refused them and the prune that acts on it (#747). Thread-local
/// like `AFTER_S1_HOOK`, since both fire on the thread that called in.
#[cfg(test)]
type TestHook = std::cell::RefCell<Option<Box<dyn FnMut()>>>;
#[cfg(test)]
thread_local! {
    static DURING_FULL_HASH_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    static BEFORE_PRUNE_REFUSED_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    /// A scan or revalidate has read which tracks there are, and not yet any file.
    static AFTER_KNOWN_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    /// A revalidate has decided which files to update, and probed none for that yet.
    static AFTER_DISTRUST_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    /// The writer has looked at the row for a file, and is about to write it.
    static DURING_INGEST_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    /// The writer has looked for tracks whose files are gone, and is about to choose one.
    static AFTER_MISSING_HOOK: TestHook = const { std::cell::RefCell::new(None) };
    /// A prune has looked at every file, and deleted nothing yet.
    static BEFORE_DELETE_HOOK: TestHook = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn fire_hook(hook: &'static std::thread::LocalKey<TestHook>) {
    // Taken, not borrowed: each hook fires once, so one that rewrites the file
    // it watches cannot fire again on the next loop iteration.
    let armed = hook.with(|h| h.borrow_mut().take());
    if let Some(mut f) = armed {
        f();
    }
}
#[cfg(test)]
fn set_hook(hook: &'static std::thread::LocalKey<TestHook>, f: impl FnMut() + 'static) {
    hook.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}
#[cfg(test)]
fn clear_hook(hook: &'static std::thread::LocalKey<TestHook>) {
    hook.with(|h| *h.borrow_mut() = None);
}

#[cfg(test)]
mod appledouble_tests;
#[cfg(test)]
mod bounded_probe_tests;
#[cfg(test)]
mod credits_tests;
#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod ogg_probe_tests;
#[cfg(test)]
mod refusal_tests;
#[cfg(test)]
mod scan_unit_tests;
#[cfg(test)]
mod second_writer_tests;
#[cfg(test)]
mod wav_probe_tests;
