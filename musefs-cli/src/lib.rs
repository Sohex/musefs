//! The `musefs` command-line interface: `scan` (ingest a backing directory into a
//! SQLite store), `revalidate` (re-check stored tracks against their backing
//! files), `mount` (serve a read-only FUSE view of that store), and the store
//! maintenance commands `vacuum` and `migrate`.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use indicatif::{HumanBytes, HumanDuration};
use musefs_core::{Exclusions, MountConfig, Musefs};
use musefs_db::{Db, PendingMigration, Rejections};

use crate::progress::ScanReporter;

mod logging;
mod progress;
mod prompt;
mod signal;

pub use crate::logging::install_logger;

/// Mount content mode (CLI surface for `musefs_core::Mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum CliMode {
    /// Synthesize a fresh metadata region in front of the audio (default).
    Synthesis,
    /// Serve the original backing file bytes unchanged.
    StructureOnly,
}

impl From<CliMode> for musefs_core::Mode {
    fn from(m: CliMode) -> musefs_core::Mode {
        match m {
            CliMode::Synthesis => musefs_core::Mode::Synthesis,
            CliMode::StructureOnly => musefs_core::Mode::StructureOnly,
        }
    }
}

/// CLI surface for `musefs_core::ChecksumTier`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum ChecksumMode {
    /// No checksums.
    None,
    /// Cheap fingerprint only (default).
    Fingerprint,
    /// Fingerprint plus full-file SHA-256.
    Full,
}

impl From<ChecksumMode> for musefs_core::ChecksumTier {
    fn from(m: ChecksumMode) -> musefs_core::ChecksumTier {
        match m {
            ChecksumMode::None => musefs_core::ChecksumTier::None,
            ChecksumMode::Fingerprint => musefs_core::ChecksumTier::Fingerprint,
            ChecksumMode::Full => musefs_core::ChecksumTier::Full,
        }
    }
}

/// CLI surface for `musefs_core::MatchStrictness`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum MatchMode {
    /// Confirm with a full hash when the matched row has one; otherwise trust
    /// the fingerprint (default).
    Auto,
    /// Trust a fingerprint match; never read the whole file.
    Fast,
    /// Require a full-hash match: a row with no stored hash is not retargeted.
    Strict,
}

impl From<MatchMode> for musefs_core::MatchStrictness {
    fn from(m: MatchMode) -> musefs_core::MatchStrictness {
        match m {
            MatchMode::Auto => musefs_core::MatchStrictness::Auto,
            MatchMode::Fast => musefs_core::MatchStrictness::Fast,
            MatchMode::Strict => musefs_core::MatchStrictness::Strict,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "musefs",
    version,
    propagate_version = true,
    about = "Read-only re-tagging FUSE view of a music library"
)]
#[non_exhaustive]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// Increase log verbosity: `-v` = info, `-vv` = debug, `-vvv` = trace
    /// (default: warn). An explicit `RUST_LOG` takes precedence over this.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,
}

/// Flags for `musefs mount`, grouped so the mount plumbing passes one value
/// instead of ten ordering-fragile positional parameters.
#[derive(clap::Args, Debug)]
#[allow(clippy::struct_excessive_bools)] // independent CLI toggles, not a state machine
#[non_exhaustive]
pub struct MountArgs {
    /// Empty directory to mount at. Not required with `--dry-run`, which only
    /// previews the template and never touches a target (#555).
    #[arg(env = "MUSEFS_MOUNTPOINT", required_unless_present = "dry_run")]
    pub mountpoint: Option<PathBuf>,
    /// Path to the SQLite database (must already exist; unlike `scan`, mount
    /// never creates it).
    #[arg(long, env = "MUSEFS_DB")]
    pub db: PathBuf,
    /// Path template, e.g. "$albumartist/$album/$title". Supports ${a|b}
    /// fallback chains, ${field:02} zero-padding (e.g. track numbers),
    /// ${date:year} for the year of a date, ${field:.1} and ${field:-.4} for
    /// the first or last characters of a value,
    /// [...] conditional sections ($[/$] for literal brackets), and
    /// $!{field} path fields that keep '/' as separators.
    #[arg(
        long,
        env = "MUSEFS_TEMPLATE",
        default_value = "$albumartist/$album/$title"
    )]
    pub template: String,
    /// Fallback value substituted for any missing template field.
    #[arg(long, env = "MUSEFS_DEFAULT_FALLBACK", default_value = "Unknown")]
    pub default_fallback: String,
    /// Per-field fallback `FIELD=VALUE`, overriding `--default-fallback` for
    /// just that field when it is missing. Repeatable, e.g. `--fallback
    /// albumartist="Unknown Artist" --fallback genre=Misc`.
    #[arg(long = "fallback", value_name = "FIELD=VALUE", value_parser = parse_fallback)]
    pub fallbacks: Vec<(String, String)>,
    /// Drop tracks whose path is missing a top-level template field instead of
    /// substituting `--default-fallback` (per-field `--fallback` chains and
    /// `[...]` sections still apply). Useful when an external writer only tags a
    /// subset of tracks, e.g. skipping tracks beets left without a `beets_path`.
    #[arg(long, env = "MUSEFS_SKIP_ON_MISSING", value_parser = clap::builder::BoolishValueParser::new())]
    pub skip_on_missing: bool,
    /// How file contents are served.
    #[arg(long, value_enum, env = "MUSEFS_MODE", default_value_t = CliMode::Synthesis)]
    pub mode: CliMode,
    /// How often (ms) to look for edits in the store, also while the mount is idle. With 0,
    /// metadata requests can look without waiting, and an idle mount looks once a second.
    #[arg(long, env = "MUSEFS_POLL_INTERVAL_MS", default_value_t = 1000)]
    pub poll_interval_ms: u64,
    /// Entry/attr cache TTL (ms) the kernel may trust before re-validating.
    /// Higher cuts lookup/getattr traffic but slows visibility of DB edits.
    #[arg(long, env = "MUSEFS_ATTR_TTL_MS", default_value_t = 1000)]
    pub attr_ttl_ms: u64,
    /// Kernel read-ahead window (KiB). The kernel has a maximum of its own, which
    /// differs between systems, and uses that for anything larger. Seldom makes a
    /// difference: musefs reads ahead by itself (`--read-ahead-budget-mib`).
    #[arg(long, env = "MUSEFS_MAX_READAHEAD_KIB", default_value_t = 512)]
    pub max_readahead_kib: u32,
    /// Global read-ahead RAM budget (MiB) shared across all active streams. 0 disables.
    #[arg(long, env = "MUSEFS_READ_AHEAD_BUDGET_MIB", default_value_t = 64)]
    pub read_ahead_budget_mib: u32,
    /// Enable Phase-2 background prefetch threads (advanced). Off by default;
    /// worth enabling on high-latency network backing, where it adds ~30% to
    /// single-stream throughput over a 200 ms-RTT NFS mount. On local or
    /// low-latency storage it instead reads the stream a second time
    /// speculatively for no gain. See the benchmarks docs: https://sohex.github.io/musefs/benchmarks.html
    // This doc comment is also the `--help` text, where `<…>` around the URL
    // would print verbatim, so the rustdoc lint is silenced rather than obeyed.
    #[allow(rustdoc::bare_urls)]
    #[arg(long, env = "MUSEFS_READ_AHEAD_PREFETCH", value_parser = clap::builder::BoolishValueParser::new())]
    pub read_ahead_prefetch: bool,
    /// Max outstanding background (readahead/async) requests the kernel queues.
    #[arg(long, env = "MUSEFS_MAX_BACKGROUND", default_value_t = 64)]
    pub max_background: u16,
    /// Worker threads for offloaded FUSE ops (reads, metadata synthesis).
    /// 0 = auto: 2× the CPU count, oversized because the work is I/O-bound.
    /// Each worker lazily opens its own read-only SQLite connection, so
    /// steady-state memory also scales with this — lower it on
    /// memory-constrained or many-core hosts (see the tuning guide).
    #[arg(long, env = "MUSEFS_WORKERS", default_value_t = 0)]
    pub workers: usize,
    /// Keep the kernel page cache across opens. On by default, except on FreeBSD: it is
    /// the one measured storage win (~3× faster repeat-open on HDD/NFS, #432). On
    /// FreeBSD the kernel cannot be relied on to drop the pages of a changed file, so
    /// with this on, a file can go on being served as it was before a re-tag; without
    /// it, the kernel caches no file contents there, and every read reaches musefs. A
    /// change
    /// recorded in the store, such as a re-tag, drops the affected files' cached
    /// pages at the mount's next refresh. Not on macOS, where musefs cannot tell
    /// the kernel to drop them, so a file can go on being served as it was before
    /// a re-tag. A backing file rewritten in place
    /// records nothing, so a file already open can keep reading pages cached
    /// before the rewrite; those reads never reach musefs, which fails the reads
    /// and opens it does see. Disable with `--keep-cache false`.
    #[arg(long, env = "MUSEFS_KEEP_CACHE", default_value_t = musefs_fuse::KEEP_CACHE_DEFAULT, num_args = 0..=1, default_missing_value = "true", value_parser = clap::builder::BoolishValueParser::new())]
    pub keep_cache: bool,
    /// Skip the backing re-stat that `getattr` does on a metadata-cache hit,
    /// serving the cached size/mtime instead. Off by default. Worth setting only
    /// on high-latency backing (NFS, SMB, a spun-down array), where that stat is
    /// a round trip paid once per track on every traversal after the first.
    /// `open` and every read that reaches musefs keep validating, so the flag
    /// lets no byte of a changed backing file through musefs; what goes stale is
    /// the size/mtime a `stat` reports for a backing file changed without the
    /// store being updated, until the next `open`. Pages the kernel cached under
    /// `--keep-cache` are a separate matter (see its help).
    #[arg(long, env = "MUSEFS_TRUST_BACKING_MTIME", value_parser = clap::builder::BoolishValueParser::new())]
    pub trust_backing_mtime: bool,
    /// Compare filenames case-insensitively: case-variant directories merge and
    /// case-variant files are disambiguated. Defaults to true on macOS (whose
    /// volumes are usually case-insensitive), false on Linux/FreeBSD. Override
    /// with `--case-insensitive false` (e.g. a case-sensitive APFS volume).
    #[arg(long, env = "MUSEFS_CASE_INSENSITIVE", default_value_t = cfg!(target_os = "macos"), action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new())]
    pub case_insensitive: bool,
    /// Owning user for every entry: a username or numeric uid. Defaults to the
    /// launching process's uid.
    #[arg(long, env = "MUSEFS_OWNER", value_name = "NAME|UID", value_parser = parse_owner)]
    pub owner: Option<u32>,
    /// Owning group for every entry: a group name or numeric gid. Defaults to
    /// the launching process's gid.
    #[arg(long, env = "MUSEFS_GROUP", value_name = "NAME|GID", value_parser = parse_group)]
    pub group: Option<u32>,
    /// Permission bits for regular files, octal (e.g. 444). Defaults to 444.
    /// The mount is read-only, so write bits are advertised but inert.
    #[arg(long, env = "MUSEFS_FILE_MODE", value_name = "OCTAL", value_parser = parse_octal_mode)]
    pub file_mode: Option<u16>,
    /// Permission bits for directories, octal (e.g. 555). Defaults to 555.
    #[arg(long, env = "MUSEFS_DIR_MODE", value_name = "OCTAL", value_parser = parse_octal_mode)]
    pub dir_mode: Option<u16>,
    /// Mount with `allow_other` + `default_permissions` so accounts other than
    /// the mounting user can reach the mount and the presented owner/mode bits
    /// are kernel-enforced. Not on macOS: there the bits cannot reliably restrict
    /// access to particular users or groups, and a mount without this flag is not
    /// reliably private either. Implied by `--owner`/`--group`. On Linux, non-root
    /// mounts also require `user_allow_other` in `/etc/fuse.conf`.
    #[arg(long, env = "MUSEFS_ALLOW_OTHER", value_parser = clap::builder::BoolishValueParser::new())]
    pub allow_other: bool,
    /// Expose a `/proc`-style `.musefs-metrics/metrics` file at the mount root
    /// for live observability (handles, read/dir-handle queues, caches, tree,
    /// allocator). Off by default. Distinct from the compile-time `metrics`
    /// cargo feature, which adds the syscall counters.
    #[arg(long, env = "MUSEFS_EXPOSE_METRICS", value_parser = clap::builder::BoolishValueParser::new())]
    pub expose_metrics: bool,
    /// Validate the template and config and print a sample of the paths the
    /// mount would expose, then exit without mounting. Use this to check a
    /// `--template` before committing to a mount.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

#[derive(Subcommand, Debug)]
#[non_exhaustive]
pub enum Command {
    /// Walk backing files or directories, ingesting supported audio
    /// (FLAC, MP3, M4A/M4B, Ogg, WAV) into the SQLite store.
    Scan {
        /// One or more files or directories to scan (directories recurse).
        #[arg(required = true, num_args = 1..)]
        targets: Vec<PathBuf>,
        /// Path to the SQLite database (created if absent).
        #[arg(long, env = "MUSEFS_DB")]
        db: PathBuf,
        /// Re-ingest files already present in the DB, overwriting curated tags
        /// and art with the file's embedded metadata.
        #[arg(long, env = "MUSEFS_FORCE", value_parser = clap::builder::BoolishValueParser::new())]
        force: bool,
        /// Probe worker threads (0 = available parallelism). 1 = sequential.
        #[arg(long, env = "MUSEFS_JOBS", default_value_t = 0)]
        jobs: usize,
        /// Follow symlinks while walking directories. Off by default: symlinked
        /// files and directories are logged and skipped.
        #[arg(long, env = "MUSEFS_FOLLOW_SYMLINKS", value_parser = clap::builder::BoolishValueParser::new())]
        follow_symlinks: bool,
        /// Leave a folder or file alone: neither read it nor touch what is stored of it. A
        /// name, at any depth, with `*` for any characters and `?` for one, or a path if
        /// there is a slash in it other than at its end: `new/` is a name, and `./new` a path. Can be
        /// repeated.
        #[arg(long, value_name = "NAME|PATH")]
        exclude: Vec<PathBuf>,
        /// Suppress the per-target summary on stdout (failures still surface via
        /// the `log` facade on stderr; raise detail with `RUST_LOG=info`).
        #[arg(long, short, env = "MUSEFS_QUIET", value_parser = clap::builder::BoolishValueParser::new())]
        quiet: bool,
        /// Which content checksums to compute and store (none|fingerprint|full).
        #[arg(long, value_enum, env = "MUSEFS_CHECKSUM", default_value_t = ChecksumMode::Fingerprint)]
        checksum: ChecksumMode,
        /// How a moved file's fingerprint match is confirmed before its row is
        /// retargeted (auto|fast|strict).
        #[arg(long = "match", value_enum, env = "MUSEFS_MATCH", default_value_t = MatchMode::Auto)]
        match_mode: MatchMode,
    },
    /// Refresh tracks already in the store: re-probe files whose backing bytes
    /// changed while preserving curated tags and art. Files not yet in the
    /// store are ignored. Never deletes anything unless `--prune`.
    Revalidate {
        /// One or more files or directories to revalidate (directories recurse).
        #[arg(required = true, num_args = 1..)]
        targets: Vec<PathBuf>,
        /// Path to the SQLite database.
        #[arg(long, env = "MUSEFS_DB")]
        db: PathBuf,
        /// Delete tracks whose backing file is gone from a folder that still has
        /// something in it, or whose file this build refuses as unsupported (such as a
        /// chained Ogg an older musefs stored), with their tags and art links; then GC
        /// orphaned art. See `--recursive` and `--confirm` for the rest.
        #[arg(long, env = "MUSEFS_PRUNE", value_parser = clap::builder::BoolishValueParser::new())]
        prune: bool,
        /// With `--prune`, also delete the tracks whose folder is gone along with the
        /// file. They are kept otherwise, and the folder named.
        #[arg(long, requires = "prune")]
        recursive: bool,
        /// With `--prune`, vouch that the storage is there: also delete tracks where
        /// all that is left is an empty folder, or one with only hidden files, or where no
        /// file under the target is left. They are kept otherwise, since that is what a
        /// drive that is not mounted looks like.
        #[arg(long, requires = "prune")]
        confirm: bool,
        /// With `--prune`, list the tracks it would delete, and why, and write
        /// nothing to the store: no refresh either. Takes about as long.
        #[arg(long, requires = "prune")]
        dry_run: bool,
        /// Probe worker threads (0 = available parallelism). 1 = sequential.
        #[arg(long, env = "MUSEFS_JOBS", default_value_t = 0)]
        jobs: usize,
        /// Follow symlinks while walking directories. Off by default: symlinked
        /// files and directories are logged and skipped.
        #[arg(long, env = "MUSEFS_FOLLOW_SYMLINKS", value_parser = clap::builder::BoolishValueParser::new())]
        follow_symlinks: bool,
        /// Leave a folder or file alone: neither read it nor touch what is stored of it. A
        /// name, at any depth, with `*` for any characters and `?` for one, or a path if
        /// there is a slash in it other than at its end: `new/` is a name, and `./new` a path. Can be
        /// repeated.
        #[arg(long, value_name = "NAME|PATH")]
        exclude: Vec<PathBuf>,
        /// Suppress the per-target summary on stdout (failures still surface via
        /// the `log` facade on stderr; raise detail with `RUST_LOG=info`).
        #[arg(long, short, env = "MUSEFS_QUIET", value_parser = clap::builder::BoolishValueParser::new())]
        quiet: bool,
        /// Which content checksums to compute and store (none|fingerprint|full).
        #[arg(long, value_enum, env = "MUSEFS_CHECKSUM", default_value_t = ChecksumMode::Fingerprint)]
        checksum: ChecksumMode,
    },
    /// Mount a read-only FUSE view of the store.
    Mount(MountArgs),
    /// Compact the SQLite store, reclaiming free pages left by deletions
    /// (prunes, orphan-art GC, the schema migration). Run while unmounted. A
    /// store needing a gated schema upgrade is refused: run `musefs migrate`
    /// first.
    Vacuum {
        /// Path to the SQLite database.
        #[arg(long, env = "MUSEFS_DB")]
        db: PathBuf,
    },
    /// Upgrade the store's schema to the version this build needs.
    ///
    /// Some schema changes are too invasive to apply as a side effect of
    /// opening the store: they rewrite data, transiently need the store's size
    /// again in free disk, and end compatibility with older musefs builds.
    /// Those are refused by `mount`, `scan`, `revalidate` and `vacuum`, and applied here,
    /// after reporting what they will do. Run it while unmounted. A snapshot is
    /// taken first unless `--no-snapshot`, so the upgrade stays reversible.
    Migrate(MigrateArgs),
}

#[derive(clap::Args, Debug)]
#[non_exhaustive]
pub struct MigrateArgs {
    /// Path to the SQLite database.
    #[arg(long, env = "MUSEFS_DB")]
    pub db: PathBuf,
    /// Upgrade without asking. Required when not running on a terminal.
    #[arg(long, short = 'y', env = "MUSEFS_YES", value_parser = clap::builder::BoolishValueParser::new())]
    pub yes: bool,
    /// Where to write the pre-upgrade snapshot. Default: the store's own path
    /// with `.v<version>.bak` appended, alongside it.
    #[arg(long, value_name = "PATH", conflicts_with = "no_snapshot")]
    pub snapshot: Option<PathBuf>,
    /// Delete rows the upgraded schema refuses, instead of stopping to report
    /// them. Nothing is deleted without this. Pictures filed under a wrong digest
    /// or length are corrected.
    ///
    /// Refuses alongside `--no-snapshot`: the rows are deleted for good, and the
    /// snapshot is the only copy they survive in.
    #[arg(long, conflicts_with = "no_snapshot")]
    pub repair: bool,
    /// Upgrade without taking a snapshot first. The upgrade is then not
    /// reversible.
    #[arg(long)]
    pub no_snapshot: bool,
    /// Compact the store afterwards (an upgrade grows it). Omit to be asked.
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_parser = clap::builder::BoolishValueParser::new())]
    pub vacuum: Option<bool>,
    /// Revalidate the library afterwards, recomputing what the upgrade retired.
    /// Omit to be asked. Given on a store already upgraded, it runs while any track
    /// is still owed one.
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_parser = clap::builder::BoolishValueParser::new())]
    pub revalidate: Option<bool>,
    /// Probe worker threads for that revalidate (0 = available parallelism).
    #[arg(long, env = "MUSEFS_JOBS", default_value_t = 0)]
    pub jobs: usize,
    /// Leave a folder or file out of that revalidate, as `revalidate --exclude` does. Can be
    /// repeated.
    #[arg(long, value_name = "NAME|PATH")]
    pub exclude: Vec<PathBuf>,
}

/// What `--exclude` names. Asked before anything else is done, so that a mistake in it
/// leaves neither a new store behind nor an upgrade without its revalidate.
fn exclusions(given: &[PathBuf], targets: &[PathBuf]) -> Result<Exclusions> {
    let exclude = Exclusions::new(given)?;
    // All of them before any is read.
    exclude.check_all(targets)?;
    exclude.warn_of_missing();
    Ok(exclude)
}

/// What a run could not read, for its last line, if there was any: it is why the run exits
/// with 2 where nothing failed.
struct Unread(u64, u64);

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(unread, raced) = self;
        if *unread > 0 {
            write!(f, ", {unread} folder(s) or link(s) not readable")?;
        }
        if *raced > 0 {
            write!(f, ", {raced} changed while being read")?;
        }
        Ok(())
    }
}

/// Open (creating/migrating) the DB at `db_path` once, then scan each target in
/// `targets` (a file or a directory; directories recurse). With `quiet`,
/// suppress the per-target summary on stdout. Fails fast:
/// the first failing target aborts the batch; targets already scanned stay
/// committed (ingest is an idempotent upsert).
///
/// Returns how much it left undone across all targets: files that failed or changed
/// while they were read, and what the walk could not read. Per-file
/// failures (an unparseable/uningestible entry) do not abort the batch — only a
/// hard `Err` does — so the caller inspects the returned count to signal partial
/// or total ingest failure via the process exit code (#554).
#[allow(clippy::too_many_arguments)]
pub fn run_scan(
    db_path: &Path,
    targets: &[PathBuf],
    force: bool,
    jobs: usize,
    follow_symlinks: bool,
    quiet: bool,
    checksum: ChecksumMode,
    match_mode: MatchMode,
    exclude: &[PathBuf],
) -> Result<u64> {
    let exclude = exclusions(exclude, targets)?;
    let db =
        Db::open(db_path).with_context(|| format!("opening database at {}", db_path.display()))?;
    let reporter = ScanReporter::new(quiet);
    let mut opts = musefs_core::ScanOptions::default();
    opts.jobs = jobs;
    opts.follow_symlinks = follow_symlinks;
    opts.exclude = exclude;
    opts.progress = reporter.sink();
    opts.checksum = checksum.into();
    opts.strictness = match_mode.into();
    opts.force = force;
    let mut undone = 0u64;
    for target in targets {
        reporter.start_target();
        let start = Instant::now();
        let stats = musefs_core::scan_directory_with(&db, target, &opts)
            .with_context(|| format!("scanning {}", target.display()))?;
        undone += stats.undone();
        if !quiet {
            // Suspended like a log record: the bar is still ticking between
            // targets, and an un-lifted frame would swallow the summary line.
            progress::suspend(|| {
                // With `--force` a file that is in the store is not left alone.
                let (known, what) = if force {
                    (stats.replaced, "replaced")
                } else {
                    (stats.already_present, "already present")
                };
                println!(
                    "scanned {}: {} added, {} moved, {known} {what}, skipped {}, failed {}{} in {}",
                    target.display(),
                    stats.scanned - stats.moved - stats.replaced,
                    stats.moved,
                    stats.skipped,
                    stats.failed,
                    Unread(stats.unread, stats.raced),
                    HumanDuration(start.elapsed()),
                );
            });
        }
    }
    reporter.finish();
    warn_if_revalidate_owed(&db, db_path)?;
    Ok(undone)
}

/// The warning `mount`, `scan` and `revalidate` print while tracks still await
/// the revalidate an upgrade leaves owed, or `None` when none do (#705).
/// `migrate` reports the number once, but that line scrolls away and the gap
/// does not: until a row is re-probed, a moved file is not recognised and a
/// file replaced in place is caught on fewer fields.
fn revalidate_owed_warning<M>(db: &Db<M>, db_path: &Path) -> Result<Option<String>> {
    let owed = db.count_tracks_awaiting_revalidate()?;
    Ok((owed > 0).then(|| {
        format!(
            "{owed} track(s) have not been re-probed since the store was upgraded, so a moved \
             file is not recognised and a file replaced in place is caught on fewer fields; run \
             `musefs revalidate <library> --db {}` (with --follow-symlinks if the library is \
             reached through symlinks). A file it cannot re-probe stays counted until \
             `revalidate --prune` removes it",
            db_path.display()
        )
    }))
}

fn warn_if_revalidate_owed<M>(db: &Db<M>, db_path: &Path) -> Result<()> {
    if let Some(w) = revalidate_owed_warning(db, db_path)? {
        eprintln!("warning: {w}");
    }
    Ok(())
}

/// A target to make a pass over.
struct Outermost<'a> {
    /// As it was given.
    named: &'a PathBuf,
    /// Where that was found to be, if anywhere.
    path: Option<PathBuf>,
    /// The canonical paths of the targets inside it.
    nested: Vec<PathBuf>,
}

impl Outermost<'_> {
    /// Set `opts` up for this one, and return the path to give along. That is the one that
    /// was compared with the other targets, whatever a link may lead to by now.
    fn prepare(&mut self, opts: &mut musefs_core::ScanOptions) -> &Path {
        opts.nested = std::mem::take(&mut self.nested);
        opts.root_resolved = self.path.is_some();
        self.path.as_ref().unwrap_or(self.named)
    }
}

/// The targets that lie in no other one, each with the canonical paths of those inside it.
///
/// Those are part of its pass. In one of their own they were counted twice, and a prune
/// could refuse one, say that nothing was deleted, and delete it with the next (#854).
/// A target that cannot be resolved stays, for the pass over it to say why. Not for a
/// `prune`: it could be a drive inside another target, whose pass would not know to spare
/// it. Where it would be is not to be guessed either, with links in the way. `looked` is
/// called for each: a plugin gives thousands, which on a slow disk takes a while.
fn outermost(targets: &[PathBuf], prune: bool, looked: impl Fn()) -> Result<Vec<Outermost<'_>>> {
    let resolved = targets
        .iter()
        .map(|target| {
            looked();
            match std::fs::canonicalize(target) {
                Ok(path) => Ok(Some(path)),
                Err(e) if prune => Err(e).with_context(|| {
                    format!(
                        "refusing to prune, and nothing was deleted, because a target cannot be \
                         reached: {}",
                        target.display()
                    )
                }),
                Err(_) => Ok(None),
            }
        })
        .collect::<Result<Vec<Option<PathBuf>>>>()?;
    let mut first: HashMap<&Path, usize> = HashMap::new();
    for (n, path) in resolved.iter().enumerate() {
        if let Some(path) = path {
            first.entry(path).or_insert(n);
        }
    }
    let mut nested = vec![Vec::new(); targets.len()];
    let mut outer = Vec::new();
    for (n, path) in resolved.iter().enumerate() {
        // The shortest of the paths above it that is a target lies in no other one.
        let above = path.iter().flat_map(|path| path.ancestors());
        match above.filter_map(|dir| first.get(dir)).last() {
            Some(&m) if m != n => {
                eprintln!(
                    "musefs: {} is covered by {}",
                    targets[n].display(),
                    targets[m].display()
                );
                if *path != resolved[m] {
                    nested[m].extend(path.clone());
                }
            }
            _ => outer.push(n),
        }
    }
    Ok(outer
        .into_iter()
        .map(|n| Outermost {
            named: &targets[n],
            path: resolved[n].clone(),
            nested: std::mem::take(&mut nested[n]),
        })
        .collect())
}

/// Whether there is no database at `db`. If the check itself fails, for example because
/// permission is denied, this is false, and opening the database then reports the real error.
fn is_missing(db: &Path) -> bool {
    !db.try_exists().unwrap_or(true)
}

/// Refuse to revalidate a store that is not there. To open it would make an empty one at what
/// is a mistyped path, and that has nothing to refresh, so all would seem well.
fn ensure_there_to_revalidate(db_path: &Path) -> Result<()> {
    anyhow::ensure!(
        !is_missing(db_path),
        "database not found: {} (nothing to revalidate; `musefs scan` creates one)",
        db_path.display()
    );
    Ok(())
}

/// Open the DB once and revalidate each target, preserving curated metadata.
/// Returns how much it left undone: files that failed or changed while they were read,
/// what the walk could not read, and tracks that a prune kept because their folder is
/// gone too.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::fn_params_excessive_bools)] // one per CLI toggle
pub fn run_revalidate(
    db_path: &Path,
    targets: &[PathBuf],
    prune: bool,
    recursive: bool,
    confirm: bool,
    jobs: usize,
    follow_symlinks: bool,
    quiet: bool,
    checksum: ChecksumMode,
    exclude: &[PathBuf],
) -> Result<u64> {
    let exclude = exclusions(exclude, targets)?;
    ensure_there_to_revalidate(db_path)?;
    let db = Db::open_existing(db_path)
        .with_context(|| format!("opening database at {}", db_path.display()))?;
    let reporter = ScanReporter::new(quiet);
    let mut opts = musefs_core::ScanOptions::default();
    opts.jobs = jobs;
    opts.follow_symlinks = follow_symlinks;
    opts.exclude = exclude;
    opts.progress = reporter.sink();
    opts.checksum = checksum.into();
    opts.prune = prune;
    opts.prune_recursive = recursive;
    opts.prune_confirmed = confirm;
    let targets = outermost(targets, prune, || reporter.looked())?;
    let count = targets.len();
    let mut undone = 0u64;
    let mut refused = 0usize;
    for mut outermost in targets {
        let path = outermost.prepare(&mut opts).to_path_buf();
        let target = outermost.named;
        reporter.start_target();
        let start = Instant::now();
        let stats = match musefs_core::revalidate_with(&db, &path, &opts) {
            // One unmounted drive says nothing about the targets after it.
            Err(e @ musefs_core::CoreError::LibraryMissing { .. }) if count > 1 => {
                progress::suspend(|| eprintln!("musefs: revalidating {}: {e}", target.display()));
                refused += 1;
                continue;
            }
            stats => stats.with_context(|| format!("revalidating {}", target.display()))?,
        };
        undone += stats.undone();
        if !quiet {
            progress::suspend(|| {
                println!(
                    "revalidated {}: {} updated, {} unchanged, {} missing, {} pruned, \
                     {} failed{} in {}",
                    target.display(),
                    stats.updated,
                    stats.unchanged,
                    stats.missing,
                    stats.pruned,
                    stats.failed,
                    Unread(stats.unread, stats.raced),
                    HumanDuration(start.elapsed()),
                );
            });
        }
    }
    reporter.finish();
    warn_if_revalidate_owed(&db, db_path)?;
    anyhow::ensure!(
        refused == 0,
        "refused to prune {refused} of {count} targets, as reported above"
    );
    Ok(undone)
}

/// List what `run_revalidate` would prune, and write nothing. A `prune` it would
/// refuse is refused here.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::fn_params_excessive_bools)] // one per CLI toggle
pub fn run_prune_preview(
    db_path: &Path,
    targets: &[PathBuf],
    recursive: bool,
    confirm: bool,
    jobs: usize,
    follow_symlinks: bool,
    quiet: bool,
    checksum: ChecksumMode,
    exclude: &[PathBuf],
) -> Result<u64> {
    let exclude = exclusions(exclude, targets)?;
    ensure_there_to_revalidate(db_path)?;
    let db = Db::open_readonly(db_path)
        .with_context(|| format!("opening database at {}", db_path.display()))?;
    let reporter = ScanReporter::new(quiet);
    let mut opts = musefs_core::ScanOptions::default();
    opts.jobs = jobs;
    opts.follow_symlinks = follow_symlinks;
    opts.exclude = exclude;
    opts.progress = reporter.sink();
    opts.checksum = checksum.into();
    opts.prune_recursive = recursive;
    opts.prune_confirmed = confirm;
    let targets = outermost(targets, true, || reporter.looked())?;
    let count = targets.len();
    let mut undone = 0u64;
    let mut refused = 0usize;
    let mut before = musefs_core::Previewed::default();
    for mut outermost in targets {
        let path = outermost.prepare(&mut opts).to_path_buf();
        let target = outermost.named;
        reporter.start_target();
        let start = Instant::now();
        let (stats, tracks) = match musefs_core::preview_prune(&db, &path, &opts, &mut before) {
            Err(e @ musefs_core::CoreError::LibraryMissing { .. }) if count > 1 => {
                progress::suspend(|| eprintln!("musefs: revalidating {}: {e}", target.display()));
                refused += 1;
                continue;
            }
            preview => preview.with_context(|| format!("revalidating {}", target.display()))?,
        };
        undone += stats.undone();
        progress::suspend(|| {
            for track in &tracks {
                println!("would prune {}: {}", track.path.display(), track.reason);
            }
            if !quiet {
                println!(
                    "dry run of {}: {} would be updated, {} unchanged, {} missing, \
                     {} would be pruned, {} failed{} in {}; nothing was written",
                    target.display(),
                    stats.updated,
                    stats.unchanged,
                    stats.missing,
                    stats.pruned,
                    stats.failed,
                    Unread(stats.unread, stats.raced),
                    HumanDuration(start.elapsed()),
                );
            }
        });
    }
    reporter.finish();
    anyhow::ensure!(
        refused == 0,
        "would refuse to prune {refused} of {count} targets, as reported above"
    );
    Ok(undone)
}

/// Environment variables for `scan` flags that 2.0.0 removed, each with what to
/// use instead. clap rejects a removed flag, but it never reads a variable no
/// flag declares, so without this a unit file still setting one would carry on
/// doing something different from what it asks for, and say nothing.
const RETIRED_SCAN_ENV: &[(&str, &str)] = &[
    (
        "MUSEFS_REVALIDATE",
        "run the `revalidate` subcommand instead",
    ),
    ("MUSEFS_FAST", "set `MUSEFS_MATCH=fast` instead"),
    ("MUSEFS_STRICT", "set `MUSEFS_MATCH=strict` instead"),
];

/// Refuse to run while any of `retired` is set. An empty value counts as unset,
/// as it does for every boolean flag's variable (see [`parse`]).
fn refuse_retired_env(retired: &[(&str, &str)]) -> Result<()> {
    for (var, instead) in retired {
        if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
            anyhow::bail!("{var} was removed in musefs 2.0.0; {instead}");
        }
    }
    Ok(())
}

/// Split a `--fallback FIELD=VALUE` argument. The value may contain '=' (only
/// the first one separates); the field name must be non-empty.
fn parse_fallback(s: &str) -> Result<(String, String), String> {
    let (field, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected FIELD=VALUE, got `{s}`"))?;
    if field.is_empty() {
        return Err(format!("empty field name in `{s}`"));
    }
    Ok((field.to_string(), value.to_string()))
}

/// Resolve a `--owner`/`--group` value: an all-numeric string is taken as a raw
/// id (never a name, matching `chown`); otherwise `lookup` resolves it by name,
/// with `noun` naming the entity in the not-found error.
fn parse_id(s: &str, lookup: impl FnOnce(&str) -> Option<u32>, noun: &str) -> Result<u32, String> {
    if let Ok(id) = s.parse::<u32>() {
        return Ok(id);
    }
    lookup(s).ok_or_else(|| format!("no such {noun}: {s}"))
}

/// Resolve `--owner`: a numeric uid is used directly; anything else is looked
/// up as a username. An all-numeric string is always treated as an id (never a
/// name), matching `chown`.
fn parse_owner(s: &str) -> Result<u32, String> {
    parse_id(s, |n| uzers::get_user_by_name(n).map(|u| u.uid()), "user")
}

/// Resolve `--group`: a numeric gid is used directly; anything else is looked
/// up as a group name.
fn parse_group(s: &str) -> Result<u32, String> {
    parse_id(s, |n| uzers::get_group_by_name(n).map(|g| g.gid()), "group")
}

/// Parse a bare octal permission word (e.g. `644`, `0755`) — NOT decimal, and
/// without an `0o` prefix. Range-checked to `0o7777`.
fn parse_octal_mode(s: &str) -> Result<u16, String> {
    let mode = u16::from_str_radix(s, 8).map_err(|_| format!("invalid octal mode: {s}"))?;
    if mode > 0o7777 {
        return Err(format!("octal mode out of range (max 7777): {s}"));
    }
    Ok(mode)
}

/// Warning text when a read-only mount is given a mode with write bits set;
/// the bits are applied as requested, this only informs.
fn write_bit_warning(flag: &str, mode: u16) -> Option<String> {
    (mode & 0o222 != 0).then(|| {
        format!(
            "--{flag} {mode:o} sets write bits, but the mount is read-only; writes will fail with EROFS"
        )
    })
}

/// Effective `allow_other`: the explicit flag, or implied by a presented
/// owner/group (the cross-user use case is unreachable without it). Auto-enable
/// wins over an explicit `--allow-other false` (only reachable via the env var).
fn effective_allow_other(flag: bool, owner: Option<u32>, group: Option<u32>) -> bool {
    flag || owner.is_some() || group.is_some()
}

/// Parse mount CLI flags into `MountConfig` and `FuseConfig`. Pure function —
/// no DB access, no mounting. Exported for unit testing.
pub fn parse_mount_config(args: &MountArgs) -> (MountConfig, musefs_fuse::FuseConfig) {
    let mut config = MountConfig::default();
    config.template.clone_from(&args.template);
    // Field names are case-insensitive everywhere else (the template parser
    // and `tags_to_fields` ASCII-lowercase them), so a fallback keyed under
    // any uppercase letter would never match at render time (#504). Normalize
    // the key the same way; later duplicates win, matching `collect`'s prior
    // last-write semantics.
    config.fallbacks = args
        .fallbacks
        .iter()
        .map(|(field, value)| (field.to_ascii_lowercase(), value.clone()))
        .collect();
    config.default_fallback.clone_from(&args.default_fallback);
    config.mode = args.mode.into();
    config.poll_interval = std::time::Duration::from_millis(args.poll_interval_ms);
    config.case_insensitive = args.case_insensitive;
    config.read_ahead_budget = u64::from(args.read_ahead_budget_mib).saturating_mul(1024 * 1024);
    config.read_ahead_prefetch = args.read_ahead_prefetch;
    config.skip_on_missing = args.skip_on_missing;
    config.trust_backing_mtime = args.trust_backing_mtime;
    // Starts from the defaults, so an unset owner, group or mode keeps its default.
    let mut fuse_config = musefs_fuse::FuseConfig::default();
    fuse_config.ttl = std::time::Duration::from_millis(args.attr_ttl_ms);
    fuse_config.max_readahead = args.max_readahead_kib.saturating_mul(1024);
    fuse_config.max_background = args.max_background;
    fuse_config.keep_cache = args.keep_cache;
    fuse_config.uid = args.owner.unwrap_or(fuse_config.uid);
    fuse_config.gid = args.group.unwrap_or(fuse_config.gid);
    fuse_config.file_mode = args.file_mode.unwrap_or(fuse_config.file_mode);
    fuse_config.dir_mode = args.dir_mode.unwrap_or(fuse_config.dir_mode);
    fuse_config.allow_other = effective_allow_other(args.allow_other, args.owner, args.group);
    fuse_config.expose_metrics = args.expose_metrics;
    fuse_config.workers = args.workers;
    (config, fuse_config)
}

/// Actionable hint appended to a permission-denied mount failure. Covers the
/// common AppArmor case (Ubuntu 25.04 and later restrict unprivileged
/// FUSE mounts to whitelisted prefixes); mirrors `ALLOW_OTHER_HELP`'s role for
/// the `user_allow_other` denial. See `docs/src/guide/mounting.md`.
const MOUNT_DENIED_HELP: &str = "the mount was denied; on Ubuntu 25.04 and later the fusermount3 \
AppArmor profile only permits unprivileged FUSE mounts under whitelisted prefixes ($HOME, /mnt, /media, /tmp, ...). \
Mount under a permitted prefix, or whitelist yours in /etc/apparmor.d/local/fusermount3 (check the kernel audit \
log for an apparmor=\"DENIED\" ... profile=\"fusermount3\" line). See the mounting guide for details.";

const MOUNT_NO_FUSE_HELP: &str = "the FUSE userspace appears to be missing; mounting needs the `fuse3` package \
(fusermount3 on PATH), the `fuse` kernel module loaded, and /dev/fuse present. Install it (e.g. `apt install fuse3` \
/ `apk add fuse3` / `dnf install fuse3`) and ensure /dev/fuse exists. See the installation guide for runtime requirements.";

/// True if `mountpoint` is a directory containing at least one entry. A read
/// failure is treated as "empty" — the warning is advisory, and the mount will
/// surface any real access error itself.
fn mountpoint_is_nonempty(mountpoint: &std::path::Path) -> bool {
    std::fs::read_dir(mountpoint).is_ok_and(|mut entries| entries.next().is_some())
}

/// Build a `Musefs` from the DB at `args.db` and mount it (blocking) at
/// `args.mountpoint`. Unlike `scan`, mount never creates the store: a missing
/// database path is a configuration error (a typo would otherwise silently
/// mount an empty view), so it is rejected before any FUSE setup.
pub fn run_mount(args: &MountArgs) -> Result<()> {
    if is_missing(&args.db) {
        anyhow::bail!("database does not exist: {}", args.db.display());
    }
    // `--dry-run` previews a template and never mounts, so it needs no
    // mountpoint (#555); clap guarantees one for every other invocation.
    if !args.dry_run {
        let mountpoint = args
            .mountpoint
            .as_deref()
            .expect("clap requires a mountpoint unless --dry-run");
        match std::fs::metadata(mountpoint) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => anyhow::bail!("mountpoint is not a directory: {}", mountpoint.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
                "mountpoint does not exist (create it first): {}",
                mountpoint.display()
            ),
            // For example `ENOTCONN`, if an earlier mount there crashed.
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot access mountpoint {}", mountpoint.display()));
            }
        }
        // The mountpoint help says "Empty directory", but FUSE happily mounts over a
        // populated one and shadows its contents for the mount's lifetime. Warn so a
        // typo (or reusing a real music folder) doesn't silently hide files (#508).
        if mountpoint_is_nonempty(mountpoint) {
            eprintln!(
                "warning: mountpoint {} is not empty; its existing contents will be \
                 hidden behind the virtual tree until you unmount",
                mountpoint.display()
            );
        }
    }
    let db = Db::open_existing(&args.db)
        .with_context(|| format!("opening database at {}", args.db.display()))?;
    warn_if_revalidate_owed(&db, &args.db)?;
    let (config, fuse_config) = parse_mount_config(args);
    let template = config.template.clone();
    for (flag, mode) in [("file-mode", args.file_mode), ("dir-mode", args.dir_mode)] {
        if let Some(w) = mode.and_then(|m| write_bit_warning(flag, m)) {
            eprintln!("warning: {w}");
        }
    }
    let core = Musefs::open(db, config).context("building the virtual filesystem")?;
    if args.dry_run {
        return print_dry_run(&core);
    }
    let mountpoint = args
        .mountpoint
        .as_deref()
        .expect("clap requires a mountpoint unless --dry-run");
    signal::install_unmount_on_signal(mountpoint.to_path_buf())
        .context("installing the stop-signal unmount handler")?;
    // The "is it serving the right library?" context, logged before the blocking
    // mount call; `mount_with` emits the success line with the file/dir counts once
    // the session is actually serving (#522).
    log::info!(
        "mounting database {} at {} (template {:?})",
        args.db.display(),
        mountpoint.display(),
        template,
    );
    musefs_fuse::mount_with(core, mountpoint, "musefs", fuse_config)
        .map_err(|e| mount_failed(e, mountpoint))
}

/// The error a mount that failed is reported with, and what to do about it if that is known.
fn mount_failed(e: std::io::Error, mountpoint: &Path) -> anyhow::Error {
    use std::io::ErrorKind;
    let help = match e.kind() {
        // The allow_other preflight produced its own self-contained message, so
        // that two different hints are not stacked (#509).
        ErrorKind::PermissionDenied if e.to_string().contains("/etc/fuse.conf") => None,
        // A bare EACCES from fusermount3 (e.g. an AppArmor-denied prefix) is
        // otherwise opaque.
        ErrorKind::PermissionDenied => Some(MOUNT_DENIED_HELP),
        // A missing FUSE userspace (no fusermount3 on PATH, kernel module not
        // loaded, or /dev/fuse absent) surfaces as NotFound with an opaque
        // message — the most common first-run failure on a fresh host/container.
        ErrorKind::NotFound => Some(MOUNT_NO_FUSE_HELP),
        _ => None,
    };
    let err = anyhow::Error::new(e).context(format!("mounting at {}", mountpoint.display()));
    match help {
        Some(help) => err.context(help),
        None => err,
    }
}

/// Total on-disk footprint of the store: the main `.db` plus its `-wal`/`-shm`
/// sidecars (a missing sidecar counts as 0). Summing the WAL/SHM keeps the
/// reclaimed figure honest — a TRUNCATE checkpoint reclaims WAL bytes too.
fn store_footprint(db: &Path) -> u64 {
    // `.map_or`, not `.map(..).unwrap_or(..)`: the latter trips
    // `clippy::map_unwrap_or` (pedantic), which the `-D warnings` gate rejects.
    let main = std::fs::metadata(db).map_or(0, |m| m.len());
    let side: u64 = ["-wal", "-shm"]
        .iter()
        .map(|suffix| {
            let mut p = db.as_os_str().to_os_string();
            p.push(suffix);
            std::fs::metadata(p).map_or(0, |m| m.len())
        })
        .sum();
    main + side
}

/// One-line summary for a completed vacuum. `after >= before` (VACUUM can grow
/// an already-compact file slightly) reports `(already compact)` rather than a
/// zero or negative delta.
fn vacuum_summary(path: &Path, before: u64, after: u64) -> String {
    let reclaimed = before.saturating_sub(after);
    if reclaimed == 0 {
        format!(
            "vacuumed {}: {} (already compact)",
            path.display(),
            HumanBytes(after)
        )
    } else {
        format!(
            "vacuumed {}: {} → {} (reclaimed {})",
            path.display(),
            HumanBytes(before),
            HumanBytes(after),
            HumanBytes(reclaimed)
        )
    }
}

/// Compact the SQLite store at `db`. A store anything else has open — a mount,
/// even one idle between reads, or a scan — is refused with
/// `DbError::StoreInUse`'s actionable message before anything is rewritten.
pub fn run_vacuum(db: &Path) -> Result<()> {
    if is_missing(db) {
        anyhow::bail!("database not found: {} (nothing to vacuum)", db.display());
    }
    let before = store_footprint(db);
    let store = Db::open_existing(db).with_context(|| format!("opening store {}", db.display()))?;
    store.vacuum()?;
    let after = store_footprint(db);
    println!("{}", vacuum_summary(db, before, after));
    Ok(())
}

/// The free space an upgrade of a `footprint`-byte store needs on each
/// filesystem it writes to, in the order store, snapshot, temporary files.
///
/// The run passes through phases, and each leaves copies of the store on disk
/// at its peak, measured on a library-shaped store (#705):
///
/// 1. the row check copies every row into a temporary database in SQLite's
///    temporary directory — the store once — and deletes it again, and so does the
///    rehearsal, whose own size `run_migrate_on` checks before either;
/// 2. the snapshot writes a compacted copy, at most the store once, which stays;
/// 3. the upgrade rebuilds every table in one transaction under a rollback
///    journal: the file grows by a copy of its tables while the journal holds the
///    original of every page overwritten, twice the store beside it until the
///    commit;
/// 4. a vacuum keeps that grown file while it writes the compacted store to the
///    write-ahead log — twice the store beside it again — and builds the copy in
///    a temporary database first, the store once more in the temporary directory.
///
/// A filesystem needs its largest phase, adding up whatever that phase puts on
/// it; the snapshot phase alone is never the largest, since the upgrade keeps
/// the snapshot and adds to it. Copies of the store's current size are the only
/// estimate available before the work is done, and they are deliberately not
/// padded: the point is to refuse a run that would fail part-way through, not to
/// reserve headroom.
fn space_requirements<D: Clone + PartialEq>(
    footprint: u64,
    store: &D,
    snapshot: Option<&D>,
    temp: &D,
    vacuum: bool,
) -> Vec<(D, u64)> {
    let mut phases: Vec<Vec<(&D, u64)>> = vec![vec![(temp, 1)]];
    let mut upgrade: Vec<(&D, u64)> = snapshot.map(|d| (d, 1)).into_iter().collect();
    upgrade.push((store, 2));
    if vacuum {
        let mut compaction = upgrade.clone();
        compaction.push((temp, 1));
        phases.push(compaction);
    }
    phases.push(upgrade);

    let mut filesystems = vec![store.clone()];
    for fs in snapshot.into_iter().chain([temp]) {
        if !filesystems.contains(fs) {
            filesystems.push(fs.clone());
        }
    }
    filesystems
        .into_iter()
        .map(|fs| {
            let copies = phases
                .iter()
                .map(|phase| {
                    phase
                        .iter()
                        .filter(|(on, _)| **on == fs)
                        .map(|(_, copies)| copies)
                        .sum::<u64>()
                })
                .max()
                .unwrap_or(0);
            (fs, footprint.saturating_mul(copies))
        })
        .collect()
}

/// A filesystem the upgrade writes to: the device holding a directory, or the
/// directory itself where it cannot be stat'd.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Filesystem {
    Device(u64),
    Unknown(PathBuf),
}

/// The filesystem holding `dir`. Decided by device, not by directory: a
/// `--snapshot` elsewhere on the store's disk draws on the same free space.
fn filesystem_of(dir: &Path) -> Filesystem {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).map_or_else(
        |_| Filesystem::Unknown(dir.to_path_buf()),
        |meta| Filesystem::Device(meta.dev()),
    )
}

/// The directory `path` sits in, `.` for a bare file name.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The directory SQLite writes its temporary databases to: the row check's, and
/// a vacuum's working copy.
///
/// SQLite's unix VFS takes the first of `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`,
/// `/usr/tmp` and `/tmp` that is a directory the process can write to and
/// search, and `.` when none is (`unixTempFileDir`). It reads the environment
/// each time it creates one, so this finds the directory it will use.
fn sqlite_temp_dir() -> PathBuf {
    sqlite_temp_dir_from(|var| std::env::var_os(var), can_hold_temp_files)
}

/// Whether `dir` is a directory the process can write to and search.
fn can_hold_temp_files(dir: &Path) -> bool {
    use rustix::fs::{Access, access};
    dir.is_dir() && access(dir, Access::WRITE_OK.union(Access::EXEC_OK)).is_ok()
}

/// [`sqlite_temp_dir`]'s order, over any environment and test of a directory.
fn sqlite_temp_dir_from(
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    usable: impl Fn(&Path) -> bool,
) -> PathBuf {
    ["SQLITE_TMPDIR", "TMPDIR"]
        .into_iter()
        .filter_map(|var| env(var).map(PathBuf::from))
        .chain(["/var/tmp", "/usr/tmp", "/tmp"].map(PathBuf::from))
        .find(|dir| usable(dir))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Free space on the filesystem holding `dir`.
fn free_space_in(dir: &Path) -> Result<u64> {
    fs4::available_space(dir).with_context(|| format!("checking free space on {}", dir.display()))
}

/// What `migrate` asks of the disks it is about to write to: a seam, so a test
/// can stand in a filesystem with less room than the one it runs on.
struct Disks<'a> {
    /// Free space on the filesystem holding a directory.
    available: &'a dyn Fn(&Path) -> Result<u64>,
    /// The directory SQLite writes its temporary databases to.
    temp_dir: &'a dyn Fn() -> PathBuf,
}

/// What a repair report adds for pictures that are kept rather than deleted.
fn also_repaired(plan: &Rejections) -> String {
    let clause = |count: u64, what: &str| match count {
        0 => String::new(),
        _ => format!(", and {count} {what}"),
    };
    clause(
        plan.relinked(),
        "picture link(s) moved onto a correctly filed copy of the same image",
    ) + &clause(
        plan.refiled(),
        "picture(s) given their right digest and length",
    )
}

/// What helps against too little room on a filesystem, by what an upgrade writes to it.
fn ways_out([store, snapshot, temp]: [bool; 3], vacuum: bool) -> Vec<&'static str> {
    let mut ways = vec!["free some space there"];
    if snapshot {
        ways.push("pass --no-snapshot to skip the copy, or --snapshot PATH to put it elsewhere");
    }
    if vacuum && (store || temp) {
        ways.push("pass --vacuum=false to skip the compaction");
    }
    if temp {
        ways.push("point SQLITE_TMPDIR at a filesystem with room");
    }
    ways
}

/// The error an upgrade that failed is reported with: where the store stands
/// now, read back from the store itself, and where the snapshot is.
///
/// The upgrade is one transaction, so a failure inside it leaves the store at
/// the version it started from, with any repair undone. One after the commit —
/// the identity check — does not, and saying "rolled back" then would send the
/// user to the old binary with a store it no longer opens.
fn upgrade_failed(
    err: musefs_db::DbError,
    db: &Path,
    from: i64,
    repaired: bool,
    snapshot: Option<&Path>,
) -> anyhow::Error {
    let state = match PendingMigration::open(db).map(|p| p.current_version()) {
        Ok(now) if now == from => format!(
            "the upgrade was rolled back, and the store is unchanged at schema version \
             {from}{}",
            if repaired {
                ", the rows --repair was to delete included"
            } else {
                ""
            }
        ),
        Ok(now) => format!("the store is now at schema version {now}"),
        Err(_) => "the store could not be reopened to check its state".to_owned(),
    };
    let copy = match snapshot {
        Some(dest) => format!(
            "the snapshot taken before it is at {}. Move it, or delete it if the store is \
             fine, before you run migrate again",
            dest.display()
        ),
        None => "no snapshot was taken (--no-snapshot)".to_owned(),
    };
    anyhow::Error::new(err).context(format!(
        "upgrading {} failed: {state}; {copy}",
        db.display()
    ))
}

/// Where a snapshot goes when the user did not say: the store's own path with
/// the version it is being taken from appended, so two upgrades of one store
/// never collide and the file says what it is.
fn default_snapshot_path(db: &Path, from_version: i64) -> PathBuf {
    let mut p = db.as_os_str().to_os_string();
    p.push(format!(".v{from_version}.bak"));
    PathBuf::from(p)
}

/// The deepest directory containing every stored backing file — the one target
/// a `revalidate` has to walk to reach the whole library.
///
/// `None` when there is no such place worth walking: an empty store, or paths
/// that share nothing above the filesystem root. Revalidating from `/` is never
/// what anyone meant, so the caller prints the command instead of offering to
/// run it.
fn common_library_root(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut dirs = paths.iter().filter_map(|p| p.parent());
    let mut common: Vec<Component<'_>> = dirs.next()?.components().collect();
    for dir in dirs {
        let shared = common
            .iter()
            .zip(dir.components())
            .take_while(|(a, b)| **a == *b)
            .count();
        common.truncate(shared);
        if common.is_empty() {
            return None;
        }
    }
    // A prefix or a bare root separator is not a library.
    common
        .iter()
        .any(|c| matches!(c, Component::Normal(_)))
        .then(|| common.iter().collect())
}

/// The error for an explicit `--revalidate` that cannot run: fail, rather than
/// let a script read the missing revalidate as a clean one. The upgrade itself
/// stands, and the message says so.
fn no_library_root() -> anyhow::Error {
    anyhow::anyhow!(
        "the store is upgraded, but --revalidate was not run: the stored tracks share no \
         directory below the filesystem root to revalidate from; run `musefs revalidate` over \
         each library root"
    )
}

/// Run the revalidate an upgrade leaves owed, over `root`. Returns how many files
/// it left undone: the failures it counted, or the tracks still owed one, if more.
/// A file that is gone is no failure to `revalidate`, but here it may be a whole
/// library that is not mounted.
fn revalidate_upgraded(args: &MigrateArgs, root: &Path) -> Result<u64> {
    let failed = run_revalidate(
        &args.db,
        &[root.to_path_buf()],
        false,
        false,
        false,
        args.jobs,
        false,
        false,
        ChecksumMode::Fingerprint,
        &args.exclude,
    )?;
    let owed = Db::open(&args.db)?.count_tracks_awaiting_revalidate()?;
    if failed > 0 || owed > 0 {
        println!(
            "the store is upgraded, but the revalidate left {failed} file(s) or folder(s) undone and \
             {owed} track(s) not re-probed; this run exits 2. If their files are gone for good, \
             `musefs revalidate {} --db {} --prune` removes them, with --recursive if \
             their folders are gone too, and --confirm if it was all of them.",
            root.display(),
            args.db.display()
        );
    }
    Ok(failed.max(owed))
}

/// Upgrade the store at `args.db` to the schema this build needs.
///
/// The order is the point: everything that can refuse the run does so before
/// anything is written, the user is told what is about to happen and agrees to
/// it, a snapshot makes it reversible, and only then does the store change.
///
/// A store already upgraded still gets the revalidate an explicit
/// `--revalidate` asks for while any track is owed one, so a run cut short after
/// the upgrade can be retried.
///
/// Returns how many files the follow-up revalidate left undone, zero when none
/// ran, so the caller can exit `2` (#750): the store is upgraded either way, but
/// a script chaining on the exit status must be able to tell a partial
/// revalidate from a clean one.
pub fn run_migrate(args: &MigrateArgs) -> Result<u64> {
    Exclusions::new(&args.exclude)?;
    run_migrate_on(
        args,
        &Disks {
            available: &free_space_in,
            temp_dir: &sqlite_temp_dir,
        },
    )
}

/// [`run_migrate`] against `disks`.
fn run_migrate_on(args: &MigrateArgs, disks: &Disks<'_>) -> Result<u64> {
    // The parser refuses these combinations, but this function is public and
    // its arguments are plain fields, so it enforces them itself. The first one
    // guards the only destructive step: `--repair` deletes rows, and the
    // snapshot is the only copy they survive in.
    if args.repair && args.no_snapshot {
        anyhow::bail!("--repair requires a snapshot; it cannot be combined with --no-snapshot");
    }
    if args.snapshot.is_some() && args.no_snapshot {
        anyhow::bail!("--snapshot names a snapshot path; it cannot be combined with --no-snapshot");
    }
    let db = args.db.as_path();
    if is_missing(db) {
        anyhow::bail!(
            "database not found: {} (nothing to migrate; `musefs scan` creates one)",
            db.display()
        );
    }
    // SQLite puts its files beside the store itself, so its size and the free space are
    // looked up there if `db` is a link to it.
    let real_db =
        std::fs::canonicalize(db).with_context(|| format!("cannot access {}", db.display()))?;
    let real_db = real_db.as_path();
    let pending =
        PendingMigration::open(db).with_context(|| format!("opening store {}", db.display()))?;
    let from = pending.current_version();
    let to = pending.target_version();
    if pending.is_current() {
        drop(pending);
        // Its version says nothing about what is in it. Opening it as every other command
        // does checks that first, and then puts it back in the journal mode it is used in, which a
        // run killed right after its commit has not done.
        let store = Db::open(db).with_context(|| format!("opening store {}", db.display()))?;
        println!(
            "{} is already at schema version {to}; nothing to migrate.",
            db.display()
        );
        if args.vacuum == Some(true) {
            println!(
                "  --vacuum was not run; to compact it: musefs vacuum --db {}",
                db.display()
            );
        }
        if args.revalidate != Some(true) {
            return Ok(0);
        }
        if store.count_tracks_awaiting_revalidate()? == 0 {
            return Ok(0);
        }
        let root = common_library_root(&store.list_backing_paths()?);
        drop(store);
        return revalidate_upgraded(args, &root.ok_or_else(no_library_root)?);
    }

    match pending.check_ours() {
        // To drop this would be to lose what the store is for.
        Err(musefs_db::DbError::SchemaMismatch { object })
            if object.starts_with("table ") && object.ends_with(" (altered)") =>
        {
            anyhow::bail!(
                "refusing to upgrade {}: {object} is not defined as musefs defines it, and the \
                 upgrade could then delete rows. Do not drop it, as it holds what is in the store. \
                 Put its definition back, and run `musefs migrate` again. If musefs 0.x made this \
                 store, `musefs scan` your music into a new one. Nothing has been changed",
                db.display()
            )
        }
        Err(musefs_db::DbError::SchemaMismatch { object }) => anyhow::bail!(
            "refusing to upgrade {}: it holds something that is not musefs's, and that the \
             upgrade would lose: {object}. If that is yours, copy what you need of it and \
             drop just that, then run `musefs migrate` again. Nothing has been changed",
            db.display()
        ),
        checked => checked?,
    }
    // There is nothing in one of version 0, or the check would have named it.
    if from == 0 {
        anyhow::bail!(
            "{} is empty: there is nothing to migrate, and `musefs scan` makes a store of it",
            db.display()
        );
    }

    // Refuse a store somebody else is using before reporting anything, so the
    // report is never a description of work that was never on the table.
    pending.claim_exclusive()?;

    println!(
        "store {} is at schema version {from}; this build needs {to}.",
        db.display()
    );
    for step in pending.pending() {
        let mark = if step.gated {
            "  [needs this command]"
        } else {
            ""
        };
        println!(
            "  v{} (musefs {}) — {}{mark}",
            step.version, step.since, step.summary
        );
    }
    println!(
        "This rewrites the store in place. Once it is done, musefs builds older \
         than this one will no longer open it."
    );

    // Checking the rows copies every one of them into a temporary database, so
    // the room for that is checked before the check runs rather than with the
    // rest below.
    let footprint = store_footprint(real_db);
    let temp_dir = (disks.temp_dir)();
    let temp_free = (disks.available)(&temp_dir)?;
    let checking = footprint.max(pending.rehearsal_size()?);
    if temp_free < checking {
        anyhow::bail!(
            "not enough free space for SQLite's temporary files in {}: checking the \
             store's rows needs about {}, have {}. Free some space there, or point \
             SQLITE_TMPDIR at a directory with room. Nothing has been changed",
            temp_dir.display(),
            HumanBytes(checking),
            HumanBytes(temp_free)
        );
    }

    // The rows the new shapes refuse, before anything is copied or written.
    // Ordered here deliberately: a user who is going to be stopped should be
    // stopped before being asked about disk, snapshots or confirmation.
    let refused = pending.inspect_rejections()?;
    if refused.mislabelled() > 0 {
        println!(
            "{} picture(s) in this store are filed under a digest that is not theirs. Another \
             tool wrote them. That does not stop the upgrade, and --repair corrects it.",
            refused.mislabelled()
        );
    }
    if !refused.is_empty() {
        println!(
            "{} rows in this store are not valid under the new schema:",
            refused.total()
        );
        for t in refused.tables() {
            println!("  {}: {} row(s)", t.table, t.rejected);
        }
        for d in refused.duplicates() {
            if d.ambiguous {
                println!(
                    "  {} is stored twice, as tracks {} and {}, and both carry tags or \
                     picture links: --repair will not choose which to keep",
                    d.path.display(),
                    d.kept,
                    d.refused
                );
            } else {
                println!(
                    "  {} is stored twice, as tracks {} and {}: --repair keeps track {} and \
                     deletes track {}",
                    d.path.display(),
                    d.kept,
                    d.refused,
                    d.kept,
                    d.refused
                );
            }
        }
    }
    if refused.needs_repair() {
        if refused.relinked() > 0 {
            println!(
                "  {} picture link(s) point at a wrongly filed art row with a correctly filed copy \
                 of the same image: --repair moves them onto that copy instead of deleting \
                 them",
                refused.relinked()
            );
        }
        if refused.refiled() > 0 {
            println!(
                "  {} art row(s) hold a picture under a digest or length that is not its \
                 own: --repair corrects them",
                refused.refiled()
            );
        }
        println!(
            "In all, --repair deletes {} row(s), corrects {} picture(s) and moves {} picture \
             link(s).",
            refused.deleted(),
            refused.refiled(),
            refused.relinked()
        );
    }
    if !refused.is_empty() {
        println!(
            "The refused rows were written before the constraint that now refuses them, or by a \
             writer with the constraints turned off."
        );
        if !args.repair {
            anyhow::bail!(
                "refusing to upgrade {}: {} row(s) would be rejected. Pass --repair to \
                 delete {}, or fix them yourself first. The upgrade changes nothing \
                 until this is resolved",
                db.display(),
                refused.total(),
                match refused.refiled() {
                    0 => "them".to_owned(),
                    refiled => format!("{} and correct {refiled}", refused.deleted()),
                }
            );
        }
        // Refused here, before the snapshot, rather than by the repair after it:
        // the snapshot's file would otherwise be left behind to block the rerun.
        if let Some(both) = refused.duplicates().iter().find(|d| d.ambiguous) {
            anyhow::bail!(
                "refusing to repair {}: {} is stored twice, as tracks {} and {}, and both \
                 carry tags or picture links, so --repair cannot choose which to keep. \
                 Decide which track you want, delete the other yourself (its tags and \
                 picture links go with it), then run `musefs migrate` again. Nothing has \
                 been changed",
                db.display(),
                both.path.display(),
                both.kept,
                both.refused
            );
        }
    }

    // Nothing else can write to the store, so what the repair will do is settled here.
    // It does it in the upgrade's own transaction.
    let repair = if args.repair && refused.needs_repair() {
        Some(pending.repair()?)
    } else {
        None
    };
    // What the check of the rows cannot see, such as a table that is not musefs's. After
    // the snapshot it would leave that behind, to be in the way of the next run.
    pending.rehearse().with_context(|| {
        format!(
            "refusing to upgrade {}: it would fail, and was tried on a copy first. \
             Nothing has been changed",
            db.display()
        )
    })?;

    let snapshot = if args.no_snapshot {
        None
    } else {
        Some(
            args.snapshot
                .clone()
                .unwrap_or_else(|| default_snapshot_path(db, from)),
        )
    };
    if let Some(dest) = &snapshot {
        // A run killed while writing its snapshot leaves the copy under a temporary name
        // beside it. Only its name says so, and a name can mislead, so it is left.
        let leftovers = pending
            .partial_snapshots(dest)
            .with_context(|| format!("looking beside {}", dest.display()))?;
        for leftover in leftovers {
            println!(
                "{} has the name of a snapshot that an interrupted run did not finish. It is \
                 not used. Before you delete it, make sure that it is one, since migrate has \
                 only the name to go by, and that no other migrate is running.",
                leftover.display()
            );
        }
        if dest.exists() {
            anyhow::bail!(
                "snapshot destination already exists: {} (move it, or pass --snapshot PATH, \
                 or --no-snapshot to skip the snapshot)",
                dest.display()
            );
        }
        pending.check_snapshot_destination(dest).with_context(|| {
            format!(
                "refusing to write a snapshot to {} (pass --snapshot PATH). Nothing has been \
                 changed",
                dest.display()
            )
        })?;
    }

    // Every filesystem the run writes to has to hold its largest phase. An
    // unanswered vacuum offer counts when there is a terminal to put it to,
    // since it may be accepted; off one it declines itself.
    let vacuum = args.vacuum.unwrap_or_else(prompt::interactive);
    let store_dir = parent_dir(real_db);
    let snapshot_dir = snapshot.as_deref().map(parent_dir);
    let store_fs = filesystem_of(store_dir);
    let snapshot_fs = snapshot_dir.map(filesystem_of);
    let temp_fs = filesystem_of(&temp_dir);
    println!(
        "store is {}; the upgrade needs, on each filesystem it writes to:",
        HumanBytes(footprint)
    );
    for (fs, need) in
        space_requirements(footprint, &store_fs, snapshot_fs.as_ref(), &temp_fs, vacuum)
    {
        let (has_store, has_snapshot, has_temp) = (
            store_fs == fs,
            snapshot_fs.as_ref() == Some(&fs),
            temp_fs == fs,
        );
        let (dirs, roles): (Vec<&Path>, Vec<&str>) = [
            (has_store.then_some(store_dir), "the store"),
            (snapshot_dir.filter(|_| has_snapshot), "the snapshot"),
            (
                has_temp.then_some(temp_dir.as_path()),
                "SQLite's temporary files",
            ),
        ]
        .into_iter()
        .filter_map(|(dir, role)| Some((dir?, role)))
        .unzip();
        let dir = dirs[0];
        let roles = roles.join(", ");
        let have = (disks.available)(dir)?;
        println!(
            "  {} ({roles}): about {} free, has {}",
            dir.display(),
            HumanBytes(need),
            HumanBytes(have)
        );
        if have < need {
            let ways = ways_out([has_store, has_snapshot, has_temp], vacuum);
            anyhow::bail!(
                "not enough free space on {} ({roles}): need about {}, have {}. To go \
                 ahead, {}. Nothing has been changed",
                dir.display(),
                HumanBytes(need),
                HumanBytes(have),
                ways.join("; or ")
            );
        }
    }
    match &snapshot {
        Some(dest) => println!("a snapshot will be written to {} first.", dest.display()),
        None => println!("no snapshot will be taken (--no-snapshot): this is not reversible."),
    }

    if !args.yes {
        if !prompt::interactive() {
            anyhow::bail!(
                "refusing to upgrade {} without confirmation; pass --yes to proceed \
                 (there is no terminal here to ask on)",
                db.display()
            );
        }
        if !prompt::confirm(&format!("Upgrade {} now?", db.display()), false)? {
            println!("aborted; the store is unchanged.");
            return Ok(0);
        }
    }

    if let Some(dest) = &snapshot {
        pending
            .snapshot_to(dest)
            .with_context(|| format!("writing the snapshot to {}", dest.display()))?;
        println!("snapshot written to {}", dest.display());
    }

    // The repair comes after the snapshot, so the deleted rows are in the copy the user
    // can go back to, and after the confirmation, so --repair alone never deletes.
    if let Some(plan) = &repair {
        println!(
            "--repair: {} row(s) will be deleted as part of the \
             upgrade{}; if the upgrade fails, they are kept.",
            plan.deleted(),
            also_repaired(plan)
        );
    }

    let started = Instant::now();
    let store = match pending.apply() {
        Ok(store) => store,
        Err(e) => {
            return Err(upgrade_failed(
                e,
                db,
                from,
                repair.is_some(),
                snapshot.as_deref(),
            ));
        }
    };
    println!(
        "migrated {} from schema version {from} to {to} in {}",
        db.display(),
        HumanDuration(started.elapsed())
    );
    if let Some(plan) = &repair {
        println!(
            "repaired: deleted {} row(s){}",
            plan.deleted(),
            also_repaired(plan)
        );
        if plan.deleted() > 0 {
            println!(
                "  they are in the snapshot at {}, if you want them back.",
                snapshot
                    .as_ref()
                    .expect("--repair refuses --no-snapshot, so there is always one")
                    .display()
            );
        }
    }

    let grown = store_footprint(real_db);
    let grew = grown.saturating_sub(footprint) > 0;
    if grew {
        println!(
            "the store grew from {} to {}; a vacuum reclaims the difference.",
            HumanBytes(footprint),
            HumanBytes(grown)
        );
    }
    if prompt::decide(args.vacuum, "Compact the store now?", grew)? {
        store.vacuum()?;
        println!("{}", vacuum_summary(db, grown, store_footprint(real_db)));
    } else if grew {
        println!("  run later: musefs vacuum --db {}", db.display());
    }

    let owed = store.count_tracks_awaiting_revalidate()?;
    let mut undone = 0u64;
    if owed > 0 {
        // Every read of the store has to happen before the handle is dropped, and
        // the handle has to be dropped before a revalidate can open its own: the
        // exclusive claim taken above is held for as long as it lives.
        let root = common_library_root(&store.list_backing_paths()?);
        drop(store);
        println!(
            "{owed} track(s) now carry no fingerprint; a revalidate recomputes them and \
             restores each file's own picture metadata, and until it runs those tracks \
             cannot be recovered by a move."
        );
        let offer = root
            .as_ref()
            .map(|r| format!("Revalidate {} now?", r.display()));
        match (root, offer) {
            (Some(root), Some(question)) if prompt::decide(args.revalidate, &question, false)? => {
                undone = revalidate_upgraded(args, &root)?;
            }
            (Some(root), _) => println!(
                "  run later: musefs revalidate {} --db {}",
                root.display(),
                db.display()
            ),
            (None, _) => {
                println!(
                    "  run later: musefs revalidate <library path> --db {}",
                    db.display()
                );
                if args.revalidate == Some(true) {
                    return Err(no_library_root());
                }
            }
        }
    }
    Ok(undone)
}

/// Print a sample of the paths a `mount --dry-run` would expose, walking the
/// already-built virtual tree so the preview reflects the exact rendering the
/// real mount uses.
fn print_dry_run(core: &Musefs) -> Result<()> {
    // The virtual tree root is inode 1 (the FUSE root id).
    const ROOT_INODE: u64 = 1;
    const SAMPLE: usize = 30;
    let mut sample: Vec<String> = Vec::new();
    let (mut files, mut dirs) = (0u64, 0u64);
    walk_preview(
        core,
        ROOT_INODE,
        "",
        SAMPLE,
        &mut sample,
        &mut files,
        &mut dirs,
    )?;
    if files == 0 {
        println!(
            "dry run: this template produces no files (the store is empty, or every track was dropped by --skip-on-missing)."
        );
        return Ok(());
    }
    println!("dry run: {files} files across {dirs} directories. Sample paths:");
    for path in &sample {
        println!("  {path}");
    }
    if files > sample.len() as u64 {
        println!("  ... and {} more", files - sample.len() as u64);
    }
    Ok(())
}

/// Depth-first walk of the virtual tree. `readdir` returns name-sorted children,
/// so `sample` collects the first `cap` file paths in lexicographic order while
/// `files`/`dirs` accumulate the totals.
fn walk_preview(
    core: &Musefs,
    inode: u64,
    prefix: &str,
    cap: usize,
    sample: &mut Vec<String>,
    files: &mut u64,
    dirs: &mut u64,
) -> Result<()> {
    for (name, child, is_dir) in core.readdir(inode)? {
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            *dirs += 1;
            walk_preview(core, child, &path, cap, sample, files, dirs)?;
        } else {
            *files += 1;
            if sample.len() < cap {
                sample.push(path);
            }
        }
    }
    Ok(())
}

/// Parse the process's command line, as the `musefs` binary does.
///
/// clap hands a flag's environment variable to the flag's parser even when it
/// is set to the empty string, and the boolean parser refuses that. An empty
/// value is how a systemd unit (`Environment=MUSEFS_QUIET=`) or an env file
/// blanks a variable, so for a boolean flag it is read as unset and the flag
/// keeps its default. A value that is not empty is parsed as before: one that is
/// not a boolean is still a usage error. Other flags are left alone, since an
/// empty value can be a real one there, such as `--default-fallback`.
pub fn parse() -> Cli {
    let mut matches = command().get_matches();
    Cli::from_arg_matches_mut(&mut matches)
        .map_err(|e| e.format(&mut command()))
        .unwrap_or_else(|e| e.exit())
}

/// [`Cli`]'s command line as [`parse`] reads it.
fn command() -> clap::Command {
    unset_empty_boolean_env(Cli::command(), &|name| {
        std::env::var_os(name).is_some_and(|value| value.is_empty())
    })
}

/// Drop the environment source of every boolean flag in `cmd` and its
/// subcommands whose variable `is_empty` says is set to the empty string.
fn unset_empty_boolean_env(
    cmd: clap::Command,
    is_empty: &dyn Fn(&std::ffi::OsStr) -> bool,
) -> clap::Command {
    let boolean = clap::builder::ValueParser::bool().type_id();
    let blanked: Vec<String> = cmd
        .get_arguments()
        .filter(|arg| {
            arg.get_value_parser().type_id() == boolean && arg.get_env().is_some_and(is_empty)
        })
        .map(|arg| arg.get_id().as_str().to_owned())
        .collect();
    let mut cmd = blanked.into_iter().fold(cmd, |cmd, id| {
        cmd.mut_arg(id, |arg| arg.env(None::<&'static str>))
    });
    let subcommands: Vec<String> = cmd
        .get_subcommands()
        .map(|sub| sub.get_name().to_owned())
        .collect();
    for name in subcommands {
        cmd = cmd.mut_subcommand(name, |sub| unset_empty_boolean_env(sub, is_empty));
    }
    cmd
}

pub fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Scan {
            targets,
            db,
            force,
            jobs,
            follow_symlinks,
            exclude,
            quiet,
            checksum,
            match_mode,
        } => {
            refuse_retired_env(RETIRED_SCAN_ENV)?;
            let failed = run_scan(
                &db,
                &targets,
                force,
                jobs,
                follow_symlinks,
                quiet,
                checksum,
                match_mode,
                &exclude,
            )?;
            // Per-file ingest failures are not a hard error (they don't abort the
            // batch), but a pipeline like `scan && mount` needs a machine-detectable
            // signal that not everything ingested. Exit 2 marks anything left undone
            // (partial or total); it overlaps clap's usage-error code, but only ever
            // fires after a successful parse + run (#554).
            Ok(if failed > 0 {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Revalidate {
            targets,
            db,
            prune,
            recursive,
            confirm,
            dry_run,
            jobs,
            follow_symlinks,
            exclude,
            quiet,
            checksum,
        } => {
            // Whatever `prune` says: clap takes `MUSEFS_PRUNE=false` for a `--prune`.
            let failed = if dry_run {
                run_prune_preview(
                    &db,
                    &targets,
                    recursive,
                    confirm,
                    jobs,
                    follow_symlinks,
                    quiet,
                    checksum,
                    &exclude,
                )?
            } else {
                run_revalidate(
                    &db,
                    &targets,
                    prune,
                    recursive,
                    confirm,
                    jobs,
                    follow_symlinks,
                    quiet,
                    checksum,
                    &exclude,
                )?
            };
            Ok(if failed > 0 {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Mount(args) => run_mount(&args).map(|()| ExitCode::SUCCESS),
        Command::Vacuum { db } => run_vacuum(&db).map(|()| ExitCode::SUCCESS),
        Command::Migrate(args) => {
            // The store upgrade succeeded if this returns at all; the count
            // comes from the revalidate it ran, and marks the run partial (#750).
            let undone = run_migrate(&args)?;
            Ok(if undone > 0 {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_args;

#[cfg(test)]
mod tests {
    /// What a run left undone makes it exit with 2, so its last line says so too.
    #[test]
    fn the_last_line_says_what_was_not_read() {
        let said = |unread, raced| super::Unread(unread, raced).to_string();
        assert_eq!(said(0, 0), "");
        assert_eq!(said(2, 0), ", 2 folder(s) or link(s) not readable");
        assert_eq!(said(0, 1), ", 1 changed while being read");
        assert_eq!(
            said(1, 3),
            ", 1 folder(s) or link(s) not readable, 3 changed while being read"
        );
    }

    use super::test_args::parse_from;

    use super::*;

    /// Resolving thousands of targets on a slow disk is not to look like being stuck.
    #[test]
    fn a_revalidate_reports_for_each_target_before_the_first_pass() {
        let looked = std::cell::Cell::new(0);
        let targets = ["/not-there/a", "/not-there/b", "/not-there/b"].map(PathBuf::from);
        let outer = outermost(&targets, false, || looked.set(looked.get() + 1)).unwrap();
        assert_eq!(looked.get(), 3);
        assert_eq!(outer.len(), 3);
    }

    /// #705: the warning names the count and the command while any track lacks
    /// both values a probe writes, and says nothing once none does.
    #[test]
    fn the_owed_revalidate_warning_lasts_until_every_track_is_reprobed() {
        let db = Db::open_in_memory().unwrap();
        let store = Path::new("/srv/library.db");
        assert_eq!(revalidate_owed_warning(&db, store).unwrap(), None);

        let mut track = musefs_db::NewTrack {
            backing_path: PathBuf::from("/lib/a.flac"),
            format: musefs_db::Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        };
        db.upsert_track(&track).unwrap();
        let warning = revalidate_owed_warning(&db, store)
            .unwrap()
            .expect("an upgraded row is owed a revalidate");
        assert!(warning.starts_with("1 track(s) "), "{warning}");
        assert!(
            warning.contains("`musefs revalidate <library> --db /srv/library.db`"),
            "{warning}"
        );

        track.backing_ino = Some(7);
        db.upsert_track(&track).unwrap();
        assert_eq!(revalidate_owed_warning(&db, store).unwrap(), None);
    }

    /// #705: each filesystem needs its largest phase, adding up what that phase
    /// puts on it. Everything on one filesystem with a snapshot is three copies
    /// of the store, four with a vacuum — what the measured runs peaked at.
    #[test]
    fn space_requirements_add_up_each_phase_where_it_writes() {
        const F: u64 = 1000;
        let req = |snapshot: Option<&u8>, temp: &u8, vacuum| {
            space_requirements(F, &0u8, snapshot, temp, vacuum)
        };
        assert_eq!(req(Some(&0), &0, false), vec![(0, 3 * F)]);
        assert_eq!(req(Some(&0), &0, true), vec![(0, 4 * F)]);
        // Without a snapshot the rebuild alone outgrows the row check.
        assert_eq!(req(None, &0, false), vec![(0, 2 * F)]);
        assert_eq!(req(None, &0, true), vec![(0, 3 * F)]);
        // A snapshot on its own filesystem is one copy there, none beside the store.
        assert_eq!(req(Some(&1), &0, false), vec![(0, 2 * F), (1, F)]);
        // Temporary files elsewhere: the row check and a vacuum's working copy
        // are each the store once, and never there at the same time.
        assert_eq!(req(Some(&0), &2, true), vec![(0, 3 * F), (2, F)]);
        assert_eq!(req(Some(&1), &2, false), vec![(0, 2 * F), (1, F), (2, F)]);
        // A vacuum's working copy lands on the snapshot's filesystem with it.
        assert_eq!(req(Some(&1), &1, true), vec![(0, 2 * F), (1, 2 * F)]);
        // A nonsense footprint must not wrap the estimate to a small number and
        // wave through a run that cannot fit.
        assert_eq!(
            space_requirements(u64::MAX, &0u8, Some(&0), &0, true),
            vec![(0, u64::MAX)]
        );
    }

    /// The row check and a vacuum write where SQLite puts temporary files, which
    /// is often a RAM-backed `/tmp`. The pre-flight has to find the same
    /// directory SQLite will, in SQLite's order.
    #[test]
    fn sqlite_temp_dir_is_found_the_way_sqlite_finds_it() {
        fn env(
            pairs: &'static [(&'static str, &'static str)],
        ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
            move |var| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == var)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        }
        let any = |_: &Path| true;
        assert_eq!(
            sqlite_temp_dir_from(env(&[("SQLITE_TMPDIR", "/a"), ("TMPDIR", "/b")]), any),
            PathBuf::from("/a")
        );
        assert_eq!(
            sqlite_temp_dir_from(env(&[("TMPDIR", "/b")]), any),
            PathBuf::from("/b")
        );
        assert_eq!(
            sqlite_temp_dir_from(env(&[]), any),
            PathBuf::from("/var/tmp")
        );
        // A directory it cannot use is passed over, in order, down to `.`.
        assert_eq!(
            sqlite_temp_dir_from(env(&[("SQLITE_TMPDIR", "/a")]), |d| {
                d != Path::new("/a") && d != Path::new("/var/tmp")
            }),
            PathBuf::from("/usr/tmp")
        );
        assert_eq!(
            sqlite_temp_dir_from(env(&[("TMPDIR", "/b")]), |_| false),
            PathBuf::from(".")
        );
    }

    /// SQLite passes over a directory that it can write to but not search, and the other way
    /// round, so the pre-flight does too.
    #[test]
    fn a_temp_dir_has_to_be_writable_and_searchable() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("tmp");
        std::fs::create_dir(&dir).unwrap();
        assert!(can_hold_temp_files(&dir));
        let file = parent.path().join("file");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(!can_hold_temp_files(&file));
        // Root may do either whatever the mode says.
        if !rustix::process::geteuid().is_root() {
            for mode in [0o600, 0o500] {
                std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
                assert!(!can_hold_temp_files(&dir), "{mode:o}");
            }
        }
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_failed_mount_says_what_to_do_if_that_is_known() {
        use std::io::{Error, ErrorKind};
        let said = |kind, text: &str| {
            let err = mount_failed(Error::new(kind, text.to_owned()), Path::new("/mnt/music"));
            let said: Vec<String> = err.chain().map(ToString::to_string).collect();
            let known = [MOUNT_DENIED_HELP, MOUNT_NO_FUSE_HELP];
            let (help, rest): (Vec<_>, Vec<_>) =
                said.into_iter().partition(|s| known.contains(&s.as_str()));
            assert_eq!(rest, ["mounting at /mnt/music", text]);
            help
        };
        assert_eq!(said(ErrorKind::PermissionDenied, "no"), [MOUNT_DENIED_HELP]);
        assert_eq!(said(ErrorKind::NotFound, "no"), [MOUNT_NO_FUSE_HELP]);
        let own = "add user_allow_other to /etc/fuse.conf";
        assert!(said(ErrorKind::PermissionDenied, own).is_empty());
        assert!(said(ErrorKind::Other, "no").is_empty());
    }

    /// A vacuum writes to the store's filesystem and to that of the temporary files, and not to
    /// the snapshot's.
    #[test]
    fn only_what_would_help_is_advised_where_room_is_short() {
        let advised = |store, snapshot, temp, vacuum| {
            let ways = ways_out([store, snapshot, temp], vacuum).join("; ");
            ["--no-snapshot", "--vacuum=false", "SQLITE_TMPDIR"].map(|way| ways.contains(way))
        };
        assert_eq!(advised(true, false, false, true), [false, true, false]);
        assert_eq!(advised(true, false, false, false), [false, false, false]);
        assert_eq!(advised(false, true, false, true), [true, false, false]);
        assert_eq!(advised(false, false, true, true), [false, true, true]);
        assert_eq!(advised(false, false, true, false), [false, false, true]);
        assert_eq!(advised(true, true, true, true), [true, true, true]);
    }

    /// The row check needs room for a copy of the store, and no more than that.
    #[test]
    fn the_row_check_runs_with_exactly_the_room_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        musefs_db::seed_store_at_version(&db, musefs_db::LATEST_VERSION - 1).unwrap();
        let temp = dir.path().join("tmp");
        std::fs::create_dir(&temp).unwrap();
        let argv = [
            "musefs",
            "migrate",
            "--yes",
            "--vacuum=false",
            "--revalidate=false",
            "--db",
        ];
        let argv = argv.into_iter().chain([db.to_str().unwrap()]);
        let Command::Migrate(args) = parse_from::<Cli>(argv).unwrap().command else {
            panic!("expected Migrate");
        };
        let run = |room: u64| {
            let available = |d: &Path| Ok(if d == temp { room } else { u64::MAX });
            let disks = Disks {
                available: &available,
                temp_dir: &|| temp.clone(),
            };
            run_migrate_on(&args, &disks)
        };
        let needs = {
            let pending = PendingMigration::open(&db).unwrap();
            store_footprint(&db).max(pending.rehearsal_size().unwrap())
        };
        assert!(run(needs - 1).is_err());
        run(needs).unwrap();
    }

    /// "Rolled back" sends the user to the old binary, which does not open an upgraded store.
    #[test]
    fn a_failed_upgrade_says_where_the_store_stands_now() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        let now = musefs_db::LATEST_VERSION - 1;
        musefs_db::seed_store_at_version(&db, now).unwrap();
        let said = |db: &Path, from, repaired, snapshot| {
            let err = musefs_db::DbError::Sqlite(rusqlite::Error::InvalidQuery);
            format!("{:#}", upgrade_failed(err, db, from, repaired, snapshot))
        };
        let repaired = "the rows --repair was to delete included";
        let same = said(&db, now, false, None);
        assert!(same.contains("rolled back"), "{same}");
        assert!(!same.contains(repaired), "{same}");
        assert!(same.contains("no snapshot was taken"), "{same}");
        let same = said(&db, now, true, Some(Path::new("/srv/copy.bak")));
        assert!(same.contains("rolled back"), "{same}");
        assert!(same.contains(repaired), "{same}");
        assert!(same.contains("/srv/copy.bak"), "{same}");
        let moved = said(&db, now - 1, false, None);
        assert!(!moved.contains("rolled back"), "{moved}");
        let version = format!("the store is now at schema version {now}");
        assert!(moved.contains(&version), "{moved}");
        let gone = said(&dir.path().join("not-there"), now, false, None);
        assert!(gone.contains("could not be reopened"), "{gone}");
    }

    /// #705: a filesystem without the room its largest phase needs is refused
    /// before anything is written — no snapshot, no rewrite — naming the ways
    /// out. The boundary is exact: the same run with that room completes.
    #[test]
    fn migrate_refuses_up_front_when_a_filesystem_is_short() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        musefs_db::seed_store_at_version(&db, musefs_db::LATEST_VERSION - 1).unwrap();
        let version = |path: &Path| -> i64 {
            rusqlite::Connection::open(path)
                .unwrap()
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap()
        };
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let before = std::fs::read(&db).unwrap();
        let untouched = |what: &str| {
            assert_eq!(
                std::fs::read(&db).unwrap(),
                before,
                "{what}: store untouched"
            );
            let names: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert!(
                !names.iter().any(|n| n.contains(".bak")),
                "{what}: no snapshot written: {names:?}"
            );
        };
        let cli = parse_from::<Cli>([
            "musefs",
            "migrate",
            "--db",
            db.to_str().unwrap(),
            "--yes",
            // Said outright, so a terminal is neither asked nor planned for.
            "--vacuum=false",
            "--revalidate=false",
            "--jobs",
            "1",
        ]);
        let Command::Migrate(args) = cli.unwrap().command else {
            panic!("expected Migrate");
        };
        let temp = dir.path().join("tmp");
        std::fs::create_dir(&temp).unwrap();
        let temp_dir = || temp.clone();

        // The row check's temporary database, refused before it is built.
        let err = run_migrate_on(
            &args,
            &Disks {
                available: &|d| {
                    Ok(if d == temp {
                        store_footprint(&db) - 1
                    } else {
                        u64::MAX
                    })
                },
                temp_dir: &temp_dir,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("SQLITE_TMPDIR"), "{err}");
        untouched("short of temporary space");

        // One filesystem for everything, with a snapshot and no vacuum: three
        // copies of the store at the rebuild's peak.
        let err = run_migrate_on(
            &args,
            &Disks {
                available: &|_| Ok(3 * store_footprint(&db) - 1),
                temp_dir: &temp_dir,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not enough free space on"), "{err}");
        assert!(err.contains("--no-snapshot"), "{err}");
        assert_eq!(version(&db), musefs_db::LATEST_VERSION - 1);
        untouched("one byte short");

        run_migrate_on(
            &args,
            &Disks {
                available: &|_| Ok(3 * store_footprint(&db)),
                temp_dir: &temp_dir,
            },
        )
        .unwrap();
        assert_eq!(version(&db), musefs_db::LATEST_VERSION);
    }

    #[test]
    fn default_snapshot_path_names_the_version_it_came_from() {
        assert_eq!(
            default_snapshot_path(Path::new("/srv/library.db"), 3),
            PathBuf::from("/srv/library.db.v3.bak")
        );
        // Two upgrades of one store must not collide on the same backup file.
        assert_ne!(
            default_snapshot_path(Path::new("/srv/library.db"), 3),
            default_snapshot_path(Path::new("/srv/library.db"), 4)
        );
    }

    /// A `--snapshot` in another directory on the store's filesystem draws on
    /// the same free space as the rewrite, so the pre-flight has to count both
    /// against it; one on another filesystem does not.
    #[test]
    fn filesystems_are_told_apart_by_device_not_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("db")).unwrap();
        std::fs::create_dir(dir.path().join("backups")).unwrap();
        assert_eq!(
            filesystem_of(&dir.path().join("backups")),
            filesystem_of(&dir.path().join("db")),
            "different directories on one filesystem"
        );
        #[cfg(target_os = "linux")]
        assert_ne!(
            filesystem_of(Path::new("/proc")),
            filesystem_of(&dir.path().join("db")),
            "procfs is another filesystem"
        );
        // A directory that cannot be stat'd is only ever the same as itself.
        assert_eq!(
            filesystem_of(Path::new("/nonexistent/musefs")),
            Filesystem::Unknown(PathBuf::from("/nonexistent/musefs"))
        );
    }

    #[test]
    fn common_library_root_is_the_deepest_shared_directory() {
        let paths = [
            PathBuf::from("/srv/music/a/one.flac"),
            PathBuf::from("/srv/music/b/two.mp3"),
            PathBuf::from("/srv/music/b/c/three.mp3"),
        ];
        assert_eq!(
            common_library_root(&paths),
            Some(PathBuf::from("/srv/music"))
        );
        // One track's own directory is the whole library.
        assert_eq!(
            common_library_root(&[PathBuf::from("/srv/music/a/one.flac")]),
            Some(PathBuf::from("/srv/music/a"))
        );
    }

    /// Revalidating from the filesystem root is never what anyone meant, so a
    /// library that spans unrelated trees gets the command printed instead of
    /// an offer to walk everything.
    #[test]
    fn common_library_root_declines_to_offer_the_filesystem_root() {
        let split = [
            PathBuf::from("/srv/music/one.flac"),
            PathBuf::from("/home/u/music/two.mp3"),
        ];
        assert_eq!(common_library_root(&split), None);
        assert_eq!(common_library_root(&[PathBuf::from("/one.flac")]), None);
        assert_eq!(common_library_root(&[]), None);
    }

    /// An explicit flag is answered without consulting a terminal, which is
    /// what keeps a script from ever being stuck on a prompt.
    #[test]
    fn an_explicit_answer_is_taken_as_given() {
        for terminal in [false, true] {
            assert!(prompt::decide_on(terminal, Some(true), "unused", false).unwrap());
            assert!(!prompt::decide_on(terminal, Some(false), "unused", true).unwrap());
        }
        // No flag and no terminal: decline, leaving the user something they can
        // still run by hand.
        assert!(!prompt::decide_on(false, None, "unused", true).unwrap());
    }

    #[test]
    fn migrate_command_parses_its_flags() {
        let cli = parse_from::<Cli>([
            "musefs",
            "migrate",
            "--db",
            "/tmp/x.db",
            "--yes",
            "--snapshot",
            "/tmp/backup.db",
            "--vacuum",
            "--revalidate=false",
            "--jobs",
            "4",
        ])
        .unwrap();
        match cli.command {
            Command::Migrate(args) => {
                assert_eq!(args.db, PathBuf::from("/tmp/x.db"));
                assert!(args.yes);
                assert_eq!(args.snapshot, Some(PathBuf::from("/tmp/backup.db")));
                assert!(!args.no_snapshot);
                assert_eq!(args.vacuum, Some(true));
                assert_eq!(args.revalidate, Some(false));
                assert_eq!(args.jobs, 4);
            }
            _ => panic!("expected Migrate"),
        }
    }

    /// Unset is distinct from `false`: it means "ask", and off a terminal it
    /// means "skip and print the command". Collapsing the two would make a
    /// scripted run silently do work nobody asked for.
    #[test]
    fn migrate_offers_default_to_unset_not_false() {
        let cli = parse_from::<Cli>(["musefs", "migrate", "--db", "/tmp/x.db"]).unwrap();
        match cli.command {
            Command::Migrate(args) => {
                assert_eq!(args.vacuum, None);
                assert_eq!(args.revalidate, None);
                assert!(!args.yes);
                assert_eq!(args.snapshot, None);
            }
            _ => panic!("expected Migrate"),
        }
    }

    /// Naming a snapshot and refusing to take one are contradictory, and clap
    /// says so rather than silently honouring one of them.
    /// `--repair` deletes rows for good, and the snapshot is the only copy they
    /// survive in — so asking for one without the other is refused rather than
    /// quietly honoured.
    #[test]
    fn migrate_rejects_repair_alongside_no_snapshot() {
        assert!(
            parse_from::<Cli>([
                "musefs",
                "migrate",
                "--db",
                "/tmp/x.db",
                "--repair",
                "--no-snapshot",
            ])
            .is_err()
        );
        // Either alone is fine.
        for flag in ["--repair", "--no-snapshot"] {
            parse_from::<Cli>(["musefs", "migrate", "--db", "/tmp/x.db", flag])
                .unwrap_or_else(|e| panic!("{flag} alone must parse: {e}"));
        }
    }

    #[test]
    fn migrate_rejects_a_named_snapshot_alongside_no_snapshot() {
        assert!(
            parse_from::<Cli>([
                "musefs",
                "migrate",
                "--db",
                "/tmp/x.db",
                "--snapshot",
                "/tmp/b.db",
                "--no-snapshot",
            ])
            .is_err()
        );
    }

    #[test]
    fn read_ahead_budget_flag_maps_to_mount_config() {
        let cli = parse_from::<Cli>([
            "musefs",
            "mount",
            "/mnt",
            "--db",
            "/tmp/x.db",
            "--read-ahead-budget-mib",
            "128",
        ])
        .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (config, _) = parse_mount_config(&args);
        assert_eq!(config.read_ahead_budget, 128 * 1024 * 1024);
    }

    #[test]
    fn mountpoint_is_nonempty_detects_contents() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !mountpoint_is_nonempty(dir.path()),
            "fresh tempdir is empty"
        );
        std::fs::write(dir.path().join("stray.mp3"), b"x").unwrap();
        assert!(
            mountpoint_is_nonempty(dir.path()),
            "a populated dir is non-empty (#508)"
        );
    }

    #[test]
    fn mountpoint_is_nonempty_is_false_on_unreadable_path() {
        // A nonexistent path can't be read; the advisory check fails safe to
        // "empty" rather than erroring.
        assert!(!mountpoint_is_nonempty(std::path::Path::new(
            "/nonexistent/musefs/mountpoint"
        )));
    }

    #[test]
    fn mount_denied_help_points_at_apparmor_and_the_fix() {
        assert!(MOUNT_DENIED_HELP.contains("AppArmor"));
        assert!(MOUNT_DENIED_HELP.contains("/etc/apparmor.d/local/fusermount3"));
    }

    #[test]
    fn read_ahead_budget_zero_disables() {
        let cli = parse_from::<Cli>([
            "musefs",
            "mount",
            "/mnt",
            "--db",
            "/tmp/x.db",
            "--read-ahead-budget-mib",
            "0",
        ])
        .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (config, _) = parse_mount_config(&args);
        assert_eq!(config.read_ahead_budget, 0);
    }

    #[test]
    fn read_ahead_prefetch_defaults_off_and_opts_in() {
        let base = ["musefs", "mount", "/mnt", "--db", "/tmp/x.db"];
        let off = parse_from::<Cli>(base).unwrap();
        let Command::Mount(args) = off.command else {
            panic!("expected Mount");
        };
        assert!(
            !parse_mount_config(&args).0.read_ahead_prefetch,
            "Phase-2 prefetch must default off"
        );

        let on = parse_from::<Cli>(base.iter().chain(["--read-ahead-prefetch"].iter())).unwrap();
        let Command::Mount(args) = on.command else {
            panic!("expected Mount");
        };
        assert!(
            parse_mount_config(&args).0.read_ahead_prefetch,
            "flag opts in"
        );
    }

    #[test]
    fn trust_backing_mtime_defaults_off_and_opts_in() {
        let base = ["musefs", "mount", "/mnt", "--db", "/tmp/x.db"];
        let off = parse_from::<Cli>(base).unwrap();
        let Command::Mount(args) = off.command else {
            panic!("expected Mount");
        };
        assert!(
            !parse_mount_config(&args).0.trust_backing_mtime,
            "the getattr re-stat must stay the default"
        );

        let on = parse_from::<Cli>(base.iter().chain(["--trust-backing-mtime"].iter())).unwrap();
        let Command::Mount(args) = on.command else {
            panic!("expected Mount");
        };
        assert!(
            parse_mount_config(&args).0.trust_backing_mtime,
            "flag opts in"
        );
    }

    #[test]
    fn skip_on_missing_defaults_off_and_opts_in() {
        let base = ["musefs", "mount", "/mnt", "--db", "/tmp/x.db"];
        let off = parse_from::<Cli>(base).unwrap();
        let Command::Mount(args) = off.command else {
            panic!("expected Mount");
        };
        assert!(
            !parse_mount_config(&args).0.skip_on_missing,
            "skip-on-missing must default off"
        );

        let on = parse_from::<Cli>(base.iter().chain(["--skip-on-missing"].iter())).unwrap();
        let Command::Mount(args) = on.command else {
            panic!("expected Mount");
        };
        assert!(parse_mount_config(&args).0.skip_on_missing, "flag opts in");
    }

    #[test]
    fn scan_command_parses_jobs_flag() {
        let cli = parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/tmp/x.db", "--jobs", "3"])
            .unwrap();
        match cli.command {
            Command::Scan { jobs, targets, .. } => {
                assert_eq!(jobs, 3);
                assert_eq!(targets, vec![PathBuf::from("/m")]);
            }
            Command::Mount(..) => panic!("expected Scan"),
            Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                unreachable!()
            }
        }
    }

    #[test]
    fn scan_command_quiet_flag_defaults_off_and_parses() {
        let cli = parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/tmp/x.db"]).unwrap();
        match cli.command {
            Command::Scan { quiet, .. } => assert!(!quiet),
            Command::Mount(..) => panic!("expected Scan"),
            Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                unreachable!()
            }
        }
        for arg in ["--quiet", "-q"] {
            let cli =
                parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/tmp/x.db", arg]).unwrap();
            match cli.command {
                Command::Scan { quiet, .. } => assert!(quiet),
                Command::Mount(..) => panic!("expected Scan"),
                Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                    unreachable!()
                }
            }
        }
    }

    #[test]
    fn scan_command_parses_follow_symlinks_flag() {
        let cli = parse_from::<Cli>([
            "musefs",
            "scan",
            "/m",
            "--db",
            "/tmp/x.db",
            "--follow-symlinks",
        ])
        .unwrap();
        match cli.command {
            Command::Scan {
                follow_symlinks, ..
            } => assert!(follow_symlinks),
            Command::Mount(..) => panic!("expected scan command"),
            Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                unreachable!()
            }
        }
    }

    #[test]
    fn scan_command_follow_symlinks_defaults_off() {
        let cli = parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/tmp/x.db"]).unwrap();
        match cli.command {
            Command::Scan {
                follow_symlinks, ..
            } => assert!(!follow_symlinks),
            Command::Mount(..) => panic!("expected scan command"),
            Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                unreachable!()
            }
        }
    }

    #[test]
    fn scan_command_parses_multiple_paths() {
        let cli =
            parse_from::<Cli>(["musefs", "scan", "/a", "/b", "/c", "--db", "/tmp/x.db"]).unwrap();
        match cli.command {
            Command::Scan { targets, .. } => {
                assert_eq!(
                    targets,
                    vec![
                        PathBuf::from("/a"),
                        PathBuf::from("/b"),
                        PathBuf::from("/c")
                    ]
                );
            }
            Command::Mount(..) => panic!("expected Scan"),
            Command::Revalidate { .. } | Command::Vacuum { .. } | Command::Migrate(..) => {
                unreachable!()
            }
        }
    }

    #[test]
    fn scan_accepts_force() {
        let cli = parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/d", "--force"]).unwrap();
        let Command::Scan { force, .. } = cli.command else {
            panic!("expected Scan");
        };
        assert!(force);
    }

    #[test]
    fn revalidate_subcommand_parses_with_prune() {
        let cli =
            parse_from::<Cli>(["musefs", "revalidate", "/m", "--db", "/d", "--prune"]).unwrap();
        // One widens what `--prune` deletes and one lists it: neither asks for anything
        // alone.
        for flag in ["--recursive", "--confirm", "--dry-run"] {
            assert!(parse_from::<Cli>(["musefs", "revalidate", "/m", "--db", "/d", flag]).is_err());
        }
        let Command::Revalidate { prune, targets, .. } = cli.command else {
            panic!("expected Revalidate");
        };
        assert!(prune);
        assert_eq!(targets, vec![PathBuf::from("/m")]);
    }

    #[test]
    fn scan_rejects_prune() {
        assert!(parse_from::<Cli>(["musefs", "scan", "/m", "--db", "/d", "--prune"]).is_err());
    }

    #[test]
    fn revalidate_rejects_force() {
        assert!(
            parse_from::<Cli>(["musefs", "revalidate", "/m", "--db", "/d", "--force"]).is_err()
        );
    }

    #[test]
    fn mount_args_parse_into_configs() {
        let cli = parse_from::<Cli>([
            "musefs",
            "mount",
            "/mnt/muse",
            "--db",
            "/tmp/x.db",
            "--poll-interval-ms",
            "250",
            "--attr-ttl-ms",
            "750",
            "--max-readahead-kib",
            "64",
            "--max-background",
            "32",
            "--expose-metrics",
        ])
        .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (config, fuse_config) = parse_mount_config(&args);
        // Defaults survive the move into the struct.
        assert_eq!(config.template, "$albumartist/$album/$title");
        assert_eq!(config.default_fallback, "Unknown");
        assert_eq!(config.mode, musefs_core::Mode::Synthesis);
        // #432: keep-cache defaults on when the flag is absent, except on FreeBSD.
        assert_eq!(fuse_config.keep_cache, !cfg!(target_os = "freebsd"));
        assert_eq!(config.case_insensitive, cfg!(target_os = "macos"));
        // ms → Duration.
        assert_eq!(config.poll_interval, std::time::Duration::from_millis(250));
        assert_eq!(fuse_config.ttl, std::time::Duration::from_millis(750));
        // KiB → bytes.
        assert_eq!(fuse_config.max_readahead, 64 * 1024);
        assert_eq!(fuse_config.max_background, 32);
        assert!(fuse_config.expose_metrics);
    }

    #[test]
    fn workers_flag_maps_through_with_auto_default() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["musefs", "mount", "/mnt/muse", "--db", "/tmp/x.db"];
            argv.extend_from_slice(extra);
            let cli = parse_from::<Cli>(argv).unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("expected Mount");
            };
            parse_mount_config(&args).1.workers
        };
        // Absent → 0, the "auto: 2× CPUs" sentinel resolved in musefs-fuse.
        assert_eq!(parse(&[]), 0);
        assert_eq!(parse(&["--workers", "8"]), 8);
    }

    #[test]
    fn keep_cache_flag_forms() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["musefs", "mount", "/mnt/muse", "--db", "/tmp/x.db"];
            argv.extend_from_slice(extra);
            let cli = parse_from::<Cli>(argv).unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("expected Mount");
            };
            parse_mount_config(&args).1.keep_cache
        };
        // Absent → default on (#432), except on FreeBSD.
        assert_eq!(parse(&[]), !cfg!(target_os = "freebsd"));
        // Bare flag stays a backward-compatible "on".
        assert!(parse(&["--keep-cache"]));
        // Explicit value opts out / in.
        assert!(!parse(&["--keep-cache", "false"]));
        assert!(parse(&["--keep-cache", "true"]));
    }

    #[test]
    fn case_insensitive_defaults_to_os() {
        let cli = parse_from::<Cli>(["musefs", "mount", "/mnt", "--db", "/tmp/x.db"]).unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (config, _) = parse_mount_config(&args);
        assert_eq!(config.case_insensitive, cfg!(target_os = "macos"));
    }

    #[test]
    fn case_insensitive_is_overridable() {
        // The boolish set (1/0, yes/no, on/off, t/f) parses, not just true/false.
        for (val, want) in [
            ("true", true),
            ("false", false),
            ("1", true),
            ("0", false),
            ("yes", true),
            ("no", false),
            ("on", true),
            ("off", false),
        ] {
            let cli = parse_from::<Cli>([
                "musefs",
                "mount",
                "/mnt",
                "--db",
                "/tmp/x.db",
                "--case-insensitive",
                val,
            ])
            .unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("expected Mount");
            };
            assert_eq!(args.case_insensitive, want);
        }
    }

    #[test]
    fn octal_mode_parses_as_octal_not_decimal() {
        assert_eq!(parse_octal_mode("644").unwrap(), 0o644);
        assert_eq!(parse_octal_mode("644").unwrap(), 420);
        assert_eq!(parse_octal_mode("0755").unwrap(), 0o755);
        assert_eq!(parse_octal_mode("7777").unwrap(), 0o7777);
    }

    #[test]
    fn octal_mode_rejects_out_of_range_and_non_octal() {
        assert!(parse_octal_mode("10000").is_err());
        assert!(parse_octal_mode("8").is_err());
        assert!(parse_octal_mode("xyz").is_err());
    }

    #[test]
    fn write_bit_warning_fires_only_for_write_bits() {
        assert!(write_bit_warning("file-mode", 0o444).is_none());
        assert!(write_bit_warning("dir-mode", 0o555).is_none());
        assert!(write_bit_warning("file-mode", 0o664).is_some());
        assert!(write_bit_warning("dir-mode", 0o775).is_some());
    }

    #[test]
    fn owner_and_modes_flow_into_fuse_config() {
        let cli = parse_from::<Cli>([
            "musefs",
            "mount",
            "/mnt",
            "--db",
            "/tmp/x.db",
            "--owner",
            "0",
            "--group",
            "0",
            "--file-mode",
            "640",
            "--dir-mode",
            "750",
        ])
        .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (_config, fuse_config) = parse_mount_config(&args);
        assert_eq!(fuse_config.uid, 0);
        assert_eq!(fuse_config.gid, 0);
        assert_eq!(fuse_config.file_mode, 0o640);
        assert_eq!(fuse_config.dir_mode, 0o750);
    }

    #[test]
    fn owner_flags_default_to_process_identity() {
        let cli = parse_from::<Cli>(["musefs", "mount", "/mnt", "--db", "/tmp/x.db"]).unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (_config, fuse_config) = parse_mount_config(&args);
        let defaults = musefs_fuse::FuseConfig::default();
        assert_eq!(fuse_config.uid, defaults.uid);
        assert_eq!(fuse_config.gid, defaults.gid);
        assert_eq!(fuse_config.file_mode, 0o444);
        assert_eq!(fuse_config.dir_mode, 0o555);
    }

    #[test]
    fn owner_accepts_numeric_and_rejects_unknown_name() {
        assert_eq!(parse_owner("1234").unwrap(), 1234);
        assert!(parse_owner("").is_err());
        assert!(parse_owner("definitely-no-such-user-xyzzy").is_err());
    }

    #[test]
    fn group_accepts_numeric_and_rejects_unknown_name() {
        assert_eq!(parse_group("1234").unwrap(), 1234);
        assert!(parse_group("").is_err());
        assert!(parse_group("definitely-no-such-group-xyzzy").is_err());
    }

    #[test]
    fn owner_or_group_auto_enables_allow_other() {
        for arg in [["--owner", "0"], ["--group", "0"]] {
            let cli = parse_from::<Cli>([
                "musefs",
                "mount",
                "/mnt",
                "--db",
                "/tmp/x.db",
                arg[0],
                arg[1],
            ])
            .unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("expected Mount");
            };
            let (_config, fuse_config) = parse_mount_config(&args);
            assert!(fuse_config.allow_other, "{arg:?} should enable allow_other");
        }
    }

    #[test]
    fn allow_other_defaults_off_without_owner_group() {
        let cli = parse_from::<Cli>(["musefs", "mount", "/mnt", "--db", "/tmp/x.db"]).unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (_config, fuse_config) = parse_mount_config(&args);
        assert!(!fuse_config.allow_other);
    }

    #[test]
    fn expose_metrics_defaults_off() {
        let cli = parse_from::<Cli>(["musefs", "mount", "/mnt", "--db", "/tmp/x.db"]).unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount")
        };
        let (_c, fuse_config) = parse_mount_config(&args);
        assert!(!fuse_config.expose_metrics);
    }

    #[test]
    fn effective_allow_other_combines_flag_and_owner_group() {
        assert!(!effective_allow_other(false, None, None));
        assert!(effective_allow_other(true, None, None));
        // Auto-enable wins even when the flag is explicitly false (env path).
        assert!(effective_allow_other(false, Some(0), None));
        assert!(effective_allow_other(false, None, Some(0)));
    }

    #[test]
    fn explicit_allow_other_flag_enables_it() {
        let cli = parse_from::<Cli>([
            "musefs",
            "mount",
            "/mnt",
            "--db",
            "/tmp/x.db",
            "--allow-other",
        ])
        .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("expected Mount");
        };
        let (_config, fuse_config) = parse_mount_config(&args);
        assert!(fuse_config.allow_other);
    }

    #[test]
    fn vacuum_command_parses_db_path() {
        let cli = parse_from::<Cli>(["musefs", "vacuum", "--db", "/tmp/x.db"]).unwrap();
        let Command::Vacuum { db } = cli.command else {
            panic!("expected Vacuum");
        };
        assert_eq!(db, PathBuf::from("/tmp/x.db"));
    }

    /// An empty variable drops only a boolean flag's environment source, in every
    /// subcommand, and leaves a string flag reading the same variable name alone.
    #[test]
    fn only_boolean_flags_read_an_empty_variable_as_unset() {
        let blank = [
            "MUSEFS_QUIET",
            "MUSEFS_KEEP_CACHE",
            "MUSEFS_YES",
            "MUSEFS_DB",
        ];
        let cmd = unset_empty_boolean_env(Cli::command(), &|name| {
            blank.iter().any(|b| name == std::ffi::OsStr::new(b))
        });
        let env_of = |sub: &str, id: &str| {
            cmd.find_subcommand(sub)
                .and_then(|s| s.get_arguments().find(|a| a.get_id() == id))
                .unwrap_or_else(|| panic!("{sub} --{id}"))
                .get_env()
                .map(std::ffi::OsStr::to_owned)
        };
        assert_eq!(env_of("scan", "quiet"), None);
        assert_eq!(env_of("revalidate", "quiet"), None);
        assert_eq!(env_of("mount", "keep_cache"), None);
        assert_eq!(env_of("migrate", "yes"), None);
        // Not blanked, or not a boolean: untouched.
        assert_eq!(env_of("scan", "force"), Some("MUSEFS_FORCE".into()));
        assert_eq!(env_of("scan", "db"), Some("MUSEFS_DB".into()));
    }

    #[test]
    fn run_vacuum_errors_on_missing_db() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.db");
        assert!(run_vacuum(&missing).is_err());
    }

    #[test]
    fn run_vacuum_compacts_a_bloated_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.db");
        {
            let db = musefs_db::Db::open(&path).unwrap();
            for i in 0..16u8 {
                db.upsert_art(&musefs_db::NewArt {
                    data: vec![i; 256 * 1024],
                })
                .unwrap();
            }
            assert_eq!(db.gc_orphan_art().unwrap(), 16);
        }
        let before = std::fs::metadata(&path).unwrap().len();
        run_vacuum(&path).unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before, "expected shrink: {before} -> {after}");
    }

    #[test]
    fn vacuum_summary_reports_reclaimed_then_compact() {
        let p = Path::new("/x.db");
        assert!(vacuum_summary(p, 1000, 400).contains("reclaimed"));
        // Equal sizes => already compact.
        assert!(vacuum_summary(p, 400, 400).contains("already compact"));
        // VACUUM can grow a tiny file; saturating delta must not go negative.
        assert!(vacuum_summary(p, 400, 410).contains("already compact"));
    }
}
