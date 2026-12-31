# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> The `contrib/` Python packages have their own decoupled version and changelog:
> see [the contrib changelog](integrations/overview.md#contrib-changelog).

For curated, upgrade-focused notes (highlights and per-version migration steps),
see the [Release notes](release-notes.md).

## [Unreleased]

### Changed

- **`beet musefs` no longer adds files that beets does not know**
  ([#989](https://github.com/Sohex/musefs/issues/989)). Without a query, it scanned all of beets' `directory`, and so added
  albums that were not imported. It now takes the files of beets' items, also those outside `directory` and symlinked ones,
  which it left out. [What was added before stays](release-notes.md#upgrading-from-v200).

- **`beet musefs` makes no store if there is no file to put in it**, and says so.

### Fixed

- **A mount takes up edits while nobody uses it** ([#990](https://github.com/Sohex/musefs/issues/990)). It only looked for them when
  something used it, and that first listing still had the old names. It now looks every `--poll-interval-ms`, or once a second
  if that is `0`. [More in the guide](guide/tuning.md#how-soon-edits-show-up).

- **Warnings about failed refreshes are limited to 10 in 30 seconds** ([#990](https://github.com/Sohex/musefs/issues/990)), apart from
  the limit for failed reads. The rest show with `-vv`.

- **A failed refresh is no longer tried again at once on a case-insensitive mount**
  ([#996](https://github.com/Sohex/musefs/issues/996)), the default on macOS. While the store could not be read, each listing
  or lookup could start another rebuild of the whole tree. Requests now wait up to a second first, as on other mounts. The
  same goes for two rarer failures on any mount. With `--poll-interval-ms 0` there is still no wait.

- **The beets and Picard plugins check for files that have become folders before each step of a sync**, and leave them out.
  Picard did not check at all, and beets only once, at the start. A file that becomes a folder during a step can still be
  missed ([the limit](integrations/beets.md#tags-you-remove)).

- **`beet musefs -n` shows a message and no Python traceback if the store can't be used**, and so does `beet musefs` with
  `autoscan: no`.

- **Closing a file after a crash inside a read of it can no longer end the mount.** musefs catches such a crash, and only
  that read fails. But closing the file then crashed again, where nothing caught it. No bug that would set this off is
  known.

- **`mount`, `vacuum` and `migrate` no longer report a database as missing when they cannot access it**
  ([#894](https://github.com/Sohex/musefs/issues/894)). They now show the real error, such as `Permission denied`.
  `mount` also does this for its mountpoint. If an earlier mount there had crashed, it used to say that the folder does
  not exist. All commands now word this the same way: `cannot access …`.

- **The Picard plugin's "Extra field map" takes several mappings**
  ([#973](https://github.com/Sohex/musefs/issues/973)). It takes one per line, but its field had only one line. Mappings
  that were saved on one line with commas between them [have to be split by hand](release-notes.md#upgrading-from-v200).

- **The beets plugin no longer gives an M4A or M4B a WebP cover**, or any other that is neither JPEG nor PNG. It was
  served as a JPEG, which players could not show. The track keeps the pictures it had, and the sync names the cover. M4As
  that have such a cover already [need one more step](release-notes.md#upgrading-from-v200).

- **`~` works in the beets plugin's `bin`**, as it does in `db` ([#992](https://github.com/Sohex/musefs/issues/992)). The
  program was reported as not found.

- **`~` works in the Picard plugin's "musefs DB path" and "musefs binary"**, and in `MUSEFS_DB` and `MUSEFS_BIN` where it
  reads them ([#992](https://github.com/Sohex/musefs/issues/992)). It was taken as part of the name.

- **`~` works in `MUSEFS_DB` and `MUSEFS_BIN` for `lidarr-musefs`** ([#992](https://github.com/Sohex/musefs/issues/992)),
  also where no shell expands it, as in a systemd unit.

- **The beets and Picard plugins say which covers they leave out, and why**
  ([#991](https://github.com/Sohex/musefs/issues/991)). A cover that is too large, or that beets can't read, was
  only counted. `musefs-lidarr-sync` now gives the album's title when it can't fetch a cover.

- **A file that `revalidate` cannot read no longer costs another track its tags**
  ([#935](https://github.com/Sohex/musefs/issues/935)). After a rename over another song, the file could be unreadable
  for one run, which updated or pruned the track that it had. The next run then accepted it for the other track, whose
  title played the wrong song. Now that track stays as it is if the file has its size, and its modification time or
  inode, unless it also has the size and time of the song that it replaced. An update that is held back counts as failed under `possibly-moved`
  ([more](guide/moving-files.md#if-one-of-them-cannot-be-read)).

- **`revalidate --prune` keeps the track of a missing file if a file without a track may be it**
  ([#987](https://github.com/Sohex/musefs/issues/987)), as when a scan could not read it under its new name, or has not
  come yet. It goes by the same comparison, names both files and says to run `scan`. The other tracks are pruned as before,
  and the exit code is the same ([more](guide/maintenance.md#what-else-keeps-a-track)).

### Documentation

- **The guide names the one case in which a prune should wait for another program**: while M4As that you have scanned
  are being replaced in place ([#910](https://github.com/Sohex/musefs/issues/910),
  [more](guide/maintenance.md#what-else-keeps-a-track)).

- **The guide says which names `--case-insensitive` does not take for the same**: `ß` and `ss`, and accents that are
  stored in different ways ([more](guide/mounting.md#upper-and-lower-case)).

- **The guide explains how `--follow-symlinks` affects hard links**: songs that are hard-linked in two folders show up
  once with it and twice without it, if you scan a folder that contains both ([more](guide/scanning.md#symlinks)). The behavior has not
  changed.

- **The beets guide says how to have `smartplaylist` name the files in a mount**, and which tracks that leaves out
  ([#980](https://github.com/Sohex/musefs/issues/980), [more](integrations/beets.md#playlists)). A test imports, syncs and
  mounts with those settings, and opens each entry of the playlist.

- **The architecture docs explain in one place how musefs handles paths, missing files, symlinks and hard links**
  ([more](architecture/tree-scanning.md#paths-missing-files-and-links)).

### Internal

- **The check of the sign-offs has fewer false alarms and gaps**
  ([#977](https://github.com/Sohex/musefs/issues/977)). It goes by the test that is skipped and not by lines, and only
  lists one that is certainly new. An entry can say that it was found during the work. Old entries move to
  `docs/sign-offs/`, which a workflow proposes in a pull request.

- **Ruff reports a `noqa` that silences nothing** ([#977](https://github.com/Sohex/musefs/issues/977)). There were 47.

- **The list of locks and how each recovers from a crash is complete.** It left out some of `musefs-core`, and all of
  `musefs-fuse`.

- **A lint refuses a transaction that does not say which kind it is**
  ([#922](https://github.com/Sohex/musefs/issues/922)). rusqlite's `transaction()` and
  `unchecked_transaction()` start without the write lock, which was the bug of
  [#855](https://github.com/Sohex/musefs/issues/855). The error says what to use instead.

- **A refresh does not look twice whether a name is taken**
  ([#966](https://github.com/Sohex/musefs/issues/966)). The first of the two checks found nothing that the second does
  not. Without it, a folder is not rebuilt where a new track takes a name that another left in the same change.

- **The mutation tests skip none of the four mutants that were left for after 2.0.0**
  ([#968](https://github.com/Sohex/musefs/issues/968)). What a scan left undone is added up in `ScanStats::undone()`,
  which has a test, and the search for the next Ogg page goes on with `checked_add`.

- **The test with a real Lidarr covers syncs that overlap, a file that musefs refuses, and a switch of link mode**
  ([#924](https://github.com/Sohex/musefs/issues/924)). Only a simulated Lidarr had the first two before, and nothing the
  third. It found no fault in the plugin.

## [2.0.0] - 2026-12-30

### Added

- **musefs can mount on macOS**, with macFUSE 5.5 or newer on macOS 27 or newer. Until now every mount there failed.
  Nobody has tried it yet, and it guarantees less than elsewhere: other accounts may be able to read the mount, and a file
  can stay as it was after an edit. [What to know first](guide/installation.md#macos).

- **`--exclude`** for `scan`, `revalidate` and `migrate`: leaves a folder or file alone, by its
  name at any depth (`lost+found`, `'.Trash-*'`) or by its path. It is not read, and tracks in
  it are neither updated nor pruned, nor moved to another file. [More in the guide](guide/scanning.md#leaving-folders-out).

- **Two gauges**: `musefs_trees`, and `musefs_header_bytes_held`, which counts what open files
  hold as well ([#864](https://github.com/Sohex/musefs/issues/864), [#865](https://github.com/Sohex/musefs/issues/865)).

- **A scan that is not on a terminal shows that it is getting on**
  ([#868](https://github.com/Sohex/musefs/issues/868)): a line every ten seconds, or once the file it is at is done,
  also while it lists folders and looks at files that have not changed. The plugins stop a
  scan that shows none for ten minutes, where they used to stop one that took two.

- **[Review briefs](contributing/review-briefs.md)**, for the reviews before a major release,
  and [conventions for data](contributing/conventions.md#conventions-for-data). Every
  command of the docs is now checked against the command line, timed on a small and a large
  library, and run on a disk that fills up.

- **A page of guarantees**, [what musefs promises](contributing/guarantees.md) with the
  tests that show it, checked in CI by `scripts/check_guarantees.py`
  ([#861](https://github.com/Sohex/musefs/issues/861)). A weekly job runs the cache
  coherence harness on random seeds.

- **`revalidate --prune --dry-run` lists what a prune would delete.** One line for
  each track, with the reason: its file is gone, or is in a form musefs does not
  serve. It writes nothing to the store. A prune printed only a total, and deletes the
  tags edited in the store with the track. `musefs_core::preview_prune` is
  the same pass as `revalidate_with` over a read-only store, with no writer, so the
  two cannot disagree. `-v` logs each track a prune deletes.

- **Zero-padding in path templates**
  ([#799](https://github.com/Sohex/musefs/pull/799)). `${tracknumber:02}` renders
  track `3` as `03`. The spec is `0<width>`, up to 255, after the last `:` in a
  braced field, and pads the leading digits of whichever field of a fallback
  chain wins. A braced key that itself contains a colon now needs one more after
  it; see the
  [upgrade steps](release-notes.md#upgrading-from-v130).

- **The year of a date, and cuts, in path templates**
  ([#938](https://github.com/Sohex/musefs/issues/938)). `${date:year}` takes four digits
  at the start of the value, or else at its end, that are no part of a longer number and
  not `0000`. `${field:.<n>}` and `${field:-.<n>}` keep the first or the last `n`
  characters (Unicode scalar values), up to 255. A value without a year counts as missing:
  the chain goes on, each field's `--fallback` before the next field, and
  `--skip-on-missing` hides the track if none has one.
  [More in the guide](guide/mounting.md#path-templates).

- **Big-endian RIFX WAV files scan and serve**
  ([#770](https://github.com/Sohex/musefs/issues/770)). `riff_wave_start` required
  the literal `RIFF` and every size was decoded little-endian, so a `RIFX` file,
  the big-endian WAVE variant, was refused as not a WAV. A `wav::ByteOrder` is now
  read from the magic, and the chunk walk, the INFO subchunk reader and the
  structural read decode sizes with it. Synthesis writes `RIFX` with every size
  big-endian: the form, `fmt `/`fact`, the INFO subchunks, `id3 ` and `data`, as
  libsndfile writes it; the `fmt `/`fact` payloads are carried untouched. Nothing
  new is stored, because the serve path already re-reads `[0, audio_offset)` and
  the magic is its first four bytes. libsndfile and sox read the served file
  back correctly; FFmpeg decodes RIFX PCM byte-swapped and skips a big-endian
  INFO list, a bug it shows equally on the untouched source file, and still reads
  every tag from the `id3 ` chunk.

- **QuickTime keyed metadata is read from M4A files**
  ([#771](https://github.com/Sohex/musefs/issues/771)). The MP4 reader only knew the
  iTunes `moov/udta/meta/ilst`. QuickTime's own model — a `meta` with the `mdta`
  handler, a `keys` table, and an `ilst` whose items are 1-based indexes into it
  — was never ingested, wherever it occurs: Apple's movie-level `moov/meta`,
  ffmpeg's `-movflags use_metadata_tags` `moov/udta/meta`, and the track-level
  `trak/meta` and `trak/mdia/meta` the QuickTime File Format allows and Apple
  devices write.
  - `read_tags` fills in the keys the iTunes `ilst` does not carry from every
    keyed `meta`, in the order movie, `udta`, track, media. Well-known
    `com.apple.quicktime.*` keys, and ffmpeg's `album_artist`, `track` and
    `disc`, fold onto the canonical vocabulary; any other key keeps its verbatim
    name, as an unknown `----` name does.
  - Precedence is all-or-nothing per key, compared case-insensitively: the
    `ilst` wins, then the first keyed item that yields a value. An item yields
    one value, since its `data` boxes are alternative representations: the
    first default-locale one, else the last, decoded from UTF-8, UTF-16BE, the
    big-endian integer types and finite floats. Other types are dropped.
  - `com.apple.quicktime.artwork` holding a JPEG or PNG becomes the cover when
    no `covr` yields one, under the same size cap.
  - The iTunes `ilst` is read from the first non-`mdta` `meta` in `udta`, so an
    ffmpeg keyed `meta` ahead of it no longer hides it.

  A store scanned earlier gains keyed tags only through `scan --force`, which
  replaces that file's curated tags and art; the
  [M4A format page](formats/m4a.md#quicktime-keyed-metadata) says why nothing
  does it automatically.

- **An owed revalidate is reported until it runs**
  ([#705](https://github.com/Sohex/musefs/issues/705)). `migrate` counts the
  tracks the upgrade left needing a revalidate, but it prints that count once,
  and the line scrolls away while the gap stays. Until those rows are re-probed,
  a moved file is not recognised and a file replaced in place is caught on fewer
  fields.
  - `mount`, `scan` and `revalidate` now each print a warning while any track
    has neither a `fingerprint` nor a recorded inode. The count comes from the
    new `Db::count_tracks_awaiting_revalidate`.
  - A default-tier probe writes at least one of the two, so the count reaches
    zero as a revalidate re-probes each row. That holds where no inode is
    recorded too — FAT and exFAT, SMB, FUSE and overlayfs mounts — because the
    default tier writes the fingerprint. A track scanned there at `--checksum=none` records neither
    and stays counted until a default-tier revalidate.
  - A file the revalidate cannot re-probe, such as a chained Ogg, stays counted
    until `revalidate --prune` removes it, which the warning says.

- **`musefs migrate --repair`, and the row-rejection pre-flight it exists for.**
  The 2.0.0 migration tightens constraints an existing store can already
  violate — an embedded NUL in a tag key or an art mime, a picture dimension
  past `u32`, a value whose storage class is not what the Rust side reads. Such
  a row aborts the migration, atomically, which is safe but a poor way to find
  out: the upgrade can have been copying blobs for a while before it meets one.

  So `migrate` now checks first, before anything is copied or written, and
  reports what would be refused per table. It does **not** repair on its own —
  dropping a row an external writer chose is exactly the class of thing that
  must not happen unasked — so it stops and names `--repair`. With that flag the
  rows are deleted *after* the snapshot is taken, so they are still in the copy
  the user can go back to, and the report says plainly that deleting a track
  takes its tags and art links with it.

  The check does not describe the constraints a second time. It builds the
  target tables using the migration itself — a scratch store migrated to the
  target is by definition the shape this one is about to become — attaches them
  to the store, and offers every row to them with `INSERT OR IGNORE`, which
  skips exactly what a `CHECK`, `NOT NULL` or `UNIQUE` would refuse. What did
  not arrive is the answer. A hand-written copy of the rules would have drifted
  the first time one changed, and there were seven issues' worth of changes to
  drift from.

  Foreign keys are off for the pass, because `INSERT OR IGNORE` cannot help with
  them: conflict resolution does not apply to foreign keys, so a violation
  aborts the statement rather than skipping the row. That leaves one shape the
  row-by-row pass cannot see — a child pointing at a parent that is not there,
  which an external tool can leave behind with enforcement turned off, and which
  fails the refill when the upgrade puts it back. A second pass covers it, and
  covers the same question for a child whose parent this repair is about to
  delete, since to a child those are the same thing.

  So the count is what will actually go, children included, rather than only the
  rows with something wrong of their own. Deletes run in an order the references
  require: `tracks` first so its cascade takes what it owns, and `art` last,
  because `track_art.art_id` references it with no `ON DELETE` clause and
  deleting a refused blob while a link survives fails outright.

  `--repair` refuses alongside `--no-snapshot`. The rows go for good, and the
  snapshot is the only copy they survive in.

- **`musefs migrate`.** The command the gated-migration refusal names: an
  explicit, confirmed store upgrade. It refuses a store anything else has open, reports
  the current version, the target version and what each pending step does, and
  reports the free space the upgrade needs on each filesystem it writes to,
  refusing up front rather than failing part-way through the transaction.
  Before touching anything it writes a compacted copy of the store to
  `<db>.v<version>.bak` with `VACUUM INTO`, which is what turns an irreversible
  upgrade into a reversible one; `--snapshot PATH` moves it and `--no-snapshot`
  skips it, and an existing destination is refused rather than overwritten.

  The space check follows what the run really writes. Measured on a 377 MiB
  store, an early pre-flight asked for twice the store while the run peaked at
  about five times: checking the rows copies the store into SQLite's temporary
  directory, which was not counted and is often a RAM-backed `/tmp`, and the
  rebuild under the write-ahead log held both copies of every table in the log.
  The rebuild now runs under a rollback journal, returning to WAL afterwards and
  after a failure, so the store's filesystem peaks at three times the store
  rather than four, and a vacuum's temporary copy halves. Killed at six points
  during a run, the store rolled its hot journal back to the old version with
  integrity intact, and a rerun completed. The pre-flight sums each phase's
  copies per filesystem, told apart by device, finds the temporary directory as
  SQLite does, checks the row check's own space before it runs, counts a vacuum
  offer when it will be put to a terminal, and names the flags that lower a
  shortfall.

  The snapshot is written to `<dest>.partial-<pid>-<seq>-<nanos>` beside it,
  synced, hard-linked to its final name (which, unlike `rename`, refuses an
  existing file), and the directory synced. A filesystem without hard links gets
  a rename that refuses an existing file in the same step,
  `renameat2(RENAME_NOREPLACE)` on Linux and `renameatx_np(RENAME_EXCL)` on
  macOS; where there is none, as under FreeBSD, `migrate` takes no snapshot,
  leaves nothing under its name, and names `--snapshot PATH` and `--no-snapshot`.
  So a `migrate` killed mid-copy never leaves a torn file under the snapshot's
  name for someone to restore from, a file created under that name meanwhile is
  never replaced, and a rerun names the leftover temporary copy.
  Afterwards it reports that the store grew and offers a vacuum, and reports
  how many tracks lost the fingerprint this upgrade retires and offers a
  `revalidate` over the directory the library shares, which recomputes them.
  Prompts come from `dialoguer`, the console-rs sibling of the `indicatif`
  dependency the scan progress bar already uses, so a question is lifted clear
  of a live progress frame by the same path a log record takes. Off a terminal
  nothing blocks on stdin: the upgrade needs `--yes` or it refuses and names
  the flag, and the two offers decline themselves unless `--vacuum` or
  `--revalidate` asked for them
  ([#705](https://github.com/Sohex/musefs/issues/705)).

- `readdirplus` is implemented, folding the per-entry `lookup` into the
  directory read: a client that stats what it lists — `ls -l`, every media
  scanner — spends one round trip on the directory instead of one more per
  entry. Expect a few tens of percent off a repeat traversal rather than a
  multiple; a cold one is dominated by synthesis, where the round trip is a
  few percent. Directories and the synthetic entries are answered inline, and
  the file entries fan out across the worker pool in rounds, because concurrent
  `lookup`s already spread across that pool and a serially resolved page would
  be slower for a threaded scanner than what it replaces.
  `FUSE_READDIRPLUS_AUTO` is requested too, so the kernel keeps using plain
  `readdir` for a listing nobody stats, where the larger entries would only cost
  reply pages. `musefs_readdirplus_total` reports whether the kernel is sending
  the op at all
  ([#667](https://github.com/Sohex/musefs/issues/667)).

  An entry is never sent with attributes that are not the file's own. The
  kernel hands a dirent's attributes to the inode it already holds under that
  name whatever their timeout, so a size-0 placeholder for an entry whose
  resolution was dropped over the pool's cap, or whose `getattr` failed,
  truncated its page cache, and a process with the file mapped died of `SIGBUS`.
  The reply page now ends before such an entry and the kernel asks again from
  its cookie. A page's first entry runs in place over the cap, so a listing
  always progresses. One that fails again as a page's first is sent with the
  attributes last replied for that inode and a zero timeout, which the kernel
  already holds; an inode with none recorded gets a size past `i64::MAX`, which
  the kernel refuses to link since Linux 5.5 (and 5.4.3, 4.19.89, 4.14.159,
  4.9.207, 4.4.207 and 3.16.85), so the name is listed and nothing is cached.
  Those attributes are recorded only once the kernel negotiates `readdirplus`,
  and a record goes at the kernel's `FORGET`, which Linux sends for every lookup
  count a reply hands it. The record is bounded by the file inodes the kernel
  caches, at about 150 to 300 bytes each. A kernel without `readdirplus`, such as
  FreeBSD's, keeps none, since it can answer a `lookup` it never links and never
  forgets.

- `--trust-backing-mtime` skips the backing re-stat that `getattr` performs on
  a metadata-cache hit, serving the cached size and mtime instead. Off by
  default, and scoped to `getattr` alone. The re-stat exists to catch an
  on-disk change that left `content_version` untouched
  ([#279](https://github.com/Sohex/musefs/issues/279)), which is the right
  default and stays the default; it has no escape hatch for backings where a
  `stat` is not roughly a microsecond. On NFS, SMB, or a spun-down array it is
  a network round trip or a head seek, and a warm cache does not help: a
  scanner walking ten thousand tracks pays ten thousand synchronous stats on
  every pass, and `--attr-ttl-ms` cannot debounce them because each track is
  stated once per traversal and a traversal outlives any TTL worth setting.
  `open` and the read paths validate unconditionally either way, so a replaced
  backing file is still caught before a byte is served, and the cold traversal
  that populates the cache stats regardless — the hit-path stat is the cost of
  every pass *after* the first, not of the first.
  `musefs_trust_backing_mtime` reports the flag state, which is what tells a
  quiet `musefs_backing_stats_total` from a disabled counter
  ([#668](https://github.com/Sohex/musefs/issues/668)).

- Chaptered `.m4b` files are supported. A `moov` may now hold chapter tracks
  (`text`, `sbtl`) alongside its single audio (`soun`) track, and every track's
  `stco`/`co64` chunk offsets are relocated when the `moov` is regenerated, not
  just the first track's. A Nero chapter list (`moov/udta/chpl`) is copied
  verbatim into the rebuilt `udta`. Previously every chaptered file — which is
  to say most of an audiobook library, and chapters are why the `.m4b`
  extension exists — was counted as `unparseable` at scan time
  ([#672](https://github.com/Sohex/musefs/issues/672)).

- `musefs_readahead_prefetch_reads_total` and
  `musefs_readahead_prefetch_bytes_total`
  ([#671](https://github.com/Sohex/musefs/issues/671)) report the positioned
  backing reads issued by the Phase-2 prefetch workers. The serve-path
  `musefs_backing_pread_*` counters never saw those threads, so a prefetcher
  re-reading the stream several times over was invisible to every counter the
  daemon exposes and showed up only as backing I/O nothing accounted for. That
  is exactly the shape of the amplification bug fixed in this release, which is
  why the counters exist.

- `musefs_dir_handle_rejections_total` ([#626](https://github.com/Sohex/musefs/issues/626)), a monotonic counter of
  `opendir` calls that could not be given a cached directory snapshot. The
  existing `musefs_dir_handles` gauge cannot stand in for it: saturation is
  bursty, and a walk that produced 7,525 rejections never showed a gauge sample
  above 593. It is also the signal that the stateless path from
  [#616](https://github.com/Sohex/musefs/issues/616) is in use and directories
  are being rebuilt for each enumeration rather than served from a handle's
  snapshot.

- `musefs_serve_warns_suppressed_total`
  ([#653](https://github.com/Sohex/musefs/issues/653)), a monotonic counter of
  serve-path failure warnings the rate limiter downgraded to `debug`. The count
  previously escaped only as a parenthetical inside the next admitted warning,
  which is both unscrapeable and carried by the admitted lines alone. The
  failure mode matches
  [#626](https://github.com/Sohex/musefs/issues/626)'s: suppression is bursty by
  construction — 10 admitted per 30-second window, the rest dropped — so a
  scrape landing between bursts sees nothing, and "quiet" and "failing faster
  than it can log" look identical. Since the limiter moved into `musefs-core`
  ([#650](https://github.com/Sohex/musefs/issues/650)) the counter covers the
  synthesis warns too, not just the FUSE errno path.

- `--workers` (env `MUSEFS_WORKERS`) sizes the FUSE worker pool explicitly
  ([#631](https://github.com/Sohex/musefs/issues/631)). The default stays auto,
  twice the CPU count, because the work is I/O-bound, but each worker lazily
  opens its own read-only SQLite connection, so steady-state memory scales with
  the pool rather than with the library alone. A many-core host serving few
  concurrent readers can now cap that component instead of paying for
  connections it never uses.

- `musefs_process_resident_bytes` (Linux) reports the whole process's resident
  set, and `musefs_sqlite_memory_bytes` what SQLite holds across all connections
  ([#631](https://github.com/Sohex/musefs/issues/631)). SQLite allocates through
  libc rather than the global allocator, so the jemalloc `musefs_alloc_*` gauges
  never saw it: a full-library walk grew the process by hundreds of megabytes
  while those gauges barely moved, and the metrics surface could not say how
  much memory the daemon was using.

- **How to copy the store before a prune or a `scan --force`**
  ([#909](https://github.com/Sohex/musefs/issues/909)): the guide says it, and `musefs-scan.service`
  has a line to turn on that does it before each run.
  [More in the guide](guide/maintenance.md#copying-the-store-first).

### Changed

- **`scan` says how many files moved, and `revalidate` how many are missing**
  ([#954](https://github.com/Sohex/musefs/issues/954)): `1 added, 11 moved` in place of `12 file(s)`, and `3 missing`. So
  [a file that was moved and not recognised](guide/moving-files.md#if-a-track-was-left-behind) shows before a prune deletes its
  edits. `scan -v` logs each file that moved, with both paths. No exit code changes. In the crates, `ScanStats` has `moved` and `replaced`, both part of `scanned`, and
  `RevalidateStats` has `missing`.

- **The documentation is arranged anew.** Each page has the common case first. Path templates, moved and renamed
  files, upgrading the store, and drives and network storage have [pages of their own](guide/templates.md), and the
  upgrade notes begin with [a short list of steps](release-notes.md#upgrading-from-v130).

- **More tags have a key of their own** ([#886](https://github.com/Sohex/musefs/issues/886)), the one that Picard
  uses: names to sort by, label, catalogue number, original date, release country and status, the
  other MusicBrainz and AcoustID ids, and more. A scan of an MP3, a WAV or an M4A stores the label as
  `label`, where it was `TPUB`. A path template with the old name
  [needs the new one](release-notes.md#names-of-tags-in-path-templates).

- **The systemd timer scans, and no longer prunes**
  ([#889](https://github.com/Sohex/musefs/issues/889)). `musefs-scan.service` ran
  `revalidate --prune`, which takes a file that was renamed for a deleted one, and its edited tags
  with it. It now runs `scan`, which finds such a file, and then `revalidate`. So it also adds new
  files each day, and makes the store if there is none. Pruning is a line to turn on in the unit.
  [More in the guide](integrations/systemd.md#install).

- **MP3, WAV and M4A: the album artist ids and the album type have a key of their own.**
  `MusicBrainz Album Artist Id` and `MusicBrainz Album Type` are scanned as
  `musicbrainz_albumartistid` and `releasetype`, as in a FLAC, and those keys are served
  under the names that players look for. A store that already has the old names serves them
  as before.

- **The published crates no longer ship tests that cannot build outside the
  repository.** Cargo strips path-only dev-dependencies at publish, so the
  integration tests of `musefs-db`, `musefs-core`, `musefs-fuse` and
  `musefs-cli`, and `musefs-core`'s benches, which reach sibling crates or a
  `test-support` feature that way, failed to compile from the published
  tarball, and `musefs-format`'s `fuzzing`-gated property tests compiled to
  nothing. Those crates now exclude `tests/` (and `musefs-core` its `benches/`),
  with the reason in each manifest; `musefs` keeps its tests, which build.

- **The help of `--max-readahead-kib` no longer says that a larger value helps**
  ([#952](https://github.com/Sohex/musefs/issues/952)). No measurement showed it, and the
  kernel uses its own maximum for anything larger. The flag works as before.

- **A scan compiles its SQL statements once**
  ([#957](https://github.com/Sohex/musefs/issues/957)). The savepoint around each file, and the
  statements that write a track, its tags, its art and its structural blocks, were compiled
  again for every file. The tables and checks of the new schema made that dearer, and a first
  scan of 592 songs took 327 ms where 1.3.0 took 211 ms; it now takes 192 ms. A connection that
  writes keeps up to 64 compiled statements, since a scan uses more than the 16 that are kept by
  default. A test has SQLite report what it compiles, and allows nothing once two files are
  written.

- **The serve path no longer zero-fills buffers a read is about to overwrite**
  ([#670](https://github.com/Sohex/musefs/issues/670)). Each backing-audio
  segment and Ogg audio page a read touched was zero-filled and then overwritten
  by the positioned read, and each read-ahead window, whether a read or the
  background prefetch filled it, was allocated zeroed and then filled — about 1.7 µs per 128 KiB segment and 69 µs per 8 MiB window as
  measured in the issue, roughly 18% of a page-cached fill. Those reads now land
  in the buffer's uninitialized spare capacity instead, committed by one audited
  `unsafe` `set_len` covering only the bytes `pread` reports initialized, and a
  read served from a cached window is copied straight into the output. Against
  high-latency backing the I/O dominates and nothing visible changes; against
  page-cached or NVMe reads it is one of the few costs left on the path.
  `musefs-core` now depends on `rustix` directly.

- **The public enums a downstream crate matches on are `#[non_exhaustive]`**
  ([#708](https://github.com/Sohex/musefs/issues/708)). Until now adding a
  variant to any of them was a breaking change, so the next audio format or
  error case would have cost a 3.0.0. A `match` on one of these outside its
  crate now needs a wildcard arm:
  - errors: `DbError`, `CoreError`, `FormatError`, `LayoutError`,
    `TemplateError`;
  - `Format`, so a new audio format is a minor release;
  - scan and mount inputs: `ChecksumTier`, `MatchStrictness`, `Mode`,
    `NodeKind`, and the `ScanProgress` events;
  - `musefs-cli`'s `Command`, `CliMode`, `ChecksumMode` and `MatchMode`.

  Deliberately left exhaustive, because a new variant there should fail to
  compile rather than reach a wildcard: `Segment`, which `read_at` splices audio
  bytes from; `Extent`, a two-state probe protocol; `ogg::Codec` and
  `Mp4ScanError`, which the scanner and reader translate variant by variant; and
  `WarnDecision`, which `serve_warn!` matches inside other crates. Where the
  workspace itself lost an exhaustive check across a crate boundary, it has a
  stand-in: a test fails as soon as `Format` gains a variant, naming the
  synthesis dispatch to add it to, and `musefs-fuse` maps a `CoreError` it has
  not placed to
  `EIO`, the collapse it already documents for structural errors.

- **Public structs that grow are `#[non_exhaustive]` too**
  ([#743](https://github.com/Sohex/musefs/issues/743)). #708 did it for enums,
  but adding a field to a public struct with public fields was just as breaking.
  A non-exhaustive struct cannot be built with a literal outside its crate at
  all — not even with `..Default::default()` — so the split follows who builds
  each one. Outside its crate, build a marked configuration struct with
  `default()` and assign the fields you change.
  - Configuration a caller fills in from defaults: `ScanOptions`, `MountConfig`
    (which gains a `Default` matching a bare `musefs mount`, pinned by a test),
    `FuseConfig`, and `musefs-cli`'s `Cli`, `MountArgs` and `MigrateArgs`.
  - Results no other crate builds: `ScanStats`, `RevalidateStats`,
    `CoreTelemetry`, `ProcessStats`, `metrics::Snapshot` and the tree's `Node`;
    `Track`, `TrackIdentity`, `Tag`, `Art`, `ArtMeta`, `BinaryTagRow`,
    `ChangelogRead` and `PendingStep`; and the format scanners' results —
    `FlacScan`, `FlacMeta`, `Mp3Bounds`, `Mp4Bounds`, `Mp4Scan`, `BoxHeader`,
    `OversizeDrop`, `OggHeader`, `OggScan`, `PageHeader`, `PictureDrop`,
    `B64Window` and `WavBounds`.
  - `DbPool` and `ChecksumWrite`, which other crates build but never match, and
    `TableRejections`, a result; it and `Rejections` are re-exported beside
    `PendingMigration`, since they were reachable through its methods but could
    not be named.

  Deliberately left exhaustive: the structs another crate builds field by field
  in production — the store's write inputs (`NewTrack`, `NewArt`, `TrackArt`,
  `BinaryTag`, `StructuralBlock`), the synthesis inputs (`ArtInput`,
  `BinaryTagInput`, `TagInput`, `MetadataBlock`, `OggArt`), and the telemetry
  `musefs-fuse` and the binary fill in. A new field on one of those is a value
  every producer must supply, and the compile error is what makes each one do
  it — the reason `Segment` stayed exhaustive. So a new store column remains a
  breaking change for Rust code that writes rows. Also left: the value types
  tests build directly (`Attr`, `VirtualMtime`, `BackingStamp`, `ResolvedFile`,
  `WavScan`, `EmbeddedPicture`, `EmbeddedBinaryTag`). And `ogg::Chaining`: the
  scanner decides from it whether a file is refused or served, and now matches it
  exhaustively, so a new verdict fails to compile there rather than being served
  by default. The contributing conventions record the deliberately exhaustive
  list.

- **Rust crate API.** Beyond the `#[non_exhaustive]` marking, the crates'
  public API follows the store and the fixes below: paths are `PathBuf`, picture
  metadata moves from `Art`/`NewArt` to `TrackArt` (and `ArtInput` and
  `EmbeddedPicture` gain `depth` and `colors`), `BackingStamp` gains an inode
  compared through `matches_live`, and `Attr` and `ResolvedFile` report a
  `VirtualMtime`. Checksum writes take a `ChecksumWrite`; `Db::open` refuses a
  gated store with `StoreNeedsMigration`, and `PendingMigration` drives
  `musefs migrate`; `StoreInUse` names its operation; `ArtDigestMismatch`,
  `DerivedStateStale`, `TrackIdentity` (replacing
  `Db::track_version_and_path`), `refresh_embedded_art`/`EmbeddedArt` and
  `count_tracks_awaiting_revalidate` are new, as are
  `Db::upsert_track_with_checksums` and `BulkWriter::upsert_track_with_checksums`,
  `DbError::WrongStorageClass`, `DbError::AmbiguousDuplicatePath`,
  `limits::MAX_ROW_BYTES`, `DuplicatePath` with `Rejections::duplicates` and
  `Rejections::relinked`, `TreeSnapshot::generation`, `musefs_cli::parse`, and
  for MP3 `mp3::read_metadata`/`Mp3Metadata` (every
  ID3v2 tag at either end, merged), `mp3::locate_trailer`/`Mp3Trailer` and
  `Mp3Bounds::id3v2_tags`. `Segment::OggAudio`,
  `FuseTelemetry`, `render_prometheus`, the virtual tree's name types and
  `DbError::FieldTooLarge` change shape too. The
  [release notes](release-notes.md#upgrading-from-v130) list every break.

- **`tracks` is rebuilt by the 2.0.0 store migration.** This is the step that
  makes the upgrade gated: `musefs migrate` runs it, and afterwards the store no
  longer opens with an older musefs. It is one rebuild because SQLite can add
  neither `AUTOINCREMENT` nor a column type nor a changed `CHECK` in place, and
  `tracks` is the only table with children — three tables reference it
  `ON DELETE CASCADE` and thirteen triggers are on it or name it — so it is the
  expensive, once-only event every `tracks` schema change in this release rides.

  The rebuild keeps foreign keys enforced throughout. With enforcement on,
  `DROP TABLE` performs an implicit `DELETE` that cascades into the children and
  fires their delete triggers, so the migration drops all thirteen triggers up
  front, copies the parent and the three children into holding tables, recreates
  `tracks` under its final name (no `ALTER TABLE ... RENAME`, whose schema
  reparse is what V3's `art_ad` dance existed for), refills, and recreates the
  index and the triggers. `content_version` is carried across rather than
  bumped — every cache keys on it, and from this release the served virtual
  mtime derives from it, so an accidental bump would be visible outside musefs
  for a migration that changed no audio.

  What rides it:

  - `tracks.id` becomes `INTEGER PRIMARY KEY AUTOINCREMENT`
    ([#678](https://github.com/Sohex/musefs/issues/678)), which is what forces
    the rebuild. Without it SQLite's default allocator hands a deleted rowid
    back out, and the incremental refresh treats a track id as a persistent
    identity: a pruned track and a freshly ingested replacement collided on the
    reused id, the format *and* the initial `content_version` (a fresh ingest
    bumps a fixed number of times for two files of the same shape), so
    `partition_changelog` classified the whole substitution as unchanged. The
    mount kept listing the pruned track and never showed the new one until it
    was remounted. Reading the ghost returned `EIO` rather than the wrong audio,
    because the backing stamp guard still failed closed.

    An id that is an identity must also not change, and nothing refused
    `UPDATE tracks SET id = …`
    ([#762](https://github.com/Sohex/musefs/issues/762)). Foreign keys stop it
    for a track with children, but a childless track — a file with no tags, art
    or structural blocks — rekeyed freely, including onto an id that had been
    deleted, which is #678's reuse through a different door. And
    `tracks_changelog_au` logged only `NEW.id`, so the refresh classified the
    new id as an addition and never saw the old one leave: the mount listed a
    ghost for the old id beside the rekeyed track. `tracks_reject_rekey` now
    refuses a changed id, in the shape of #717's reparent refusals, and the
    changelog trigger logs `OLD.id` and, only when it differs, `NEW.id` — so
    the refresh is correct on its own terms against a writer that drops the
    refusal, while an ordinary update still spends one ring slot rather than two.
  - `tracks.backing_path` becomes a `BLOB`
    ([#680](https://github.com/Sohex/musefs/issues/680)), and so does the Rust
    model — see the Fixed entry below for the half that stops the mangling. The
    refill casts, which is what preserves identity:
    SQLite never compares a `TEXT` value equal to a `BLOB`, so a refill that
    copied the column unchanged would leave every existing row unreachable to a
    byte-binding reader while the unique index failed to fire, silently giving
    each track a second row. A `typeof` `CHECK` pins the storage class, since
    declaring the column `BLOB` is an affinity and would still accept `TEXT`
    through the same door
    ([#718](https://github.com/Sohex/musefs/issues/718)).

    The column gains an upper bound as well, 64 KiB
    ([#758](https://github.com/Sohex/musefs/issues/758)). It had none, and every
    reader loads the whole path — `get_track` on every resolve, `track_identity`
    on `getattr`, `list_backing_paths` for every row at once during a scan — so
    a crafted but schema-valid store chose the size of that allocation, before
    the OS could refuse a path no one can open. The ceiling is portable rather
    than a platform's `PATH_MAX`, which the store's one shape cannot encode, and
    nothing past the OS limit could be served anyway. Every reader checks
    `length(backing_path)` before reading the value, which is the half that
    protects a store written with its constraints off; a scanned path over the
    cap fails that one file.
  - `tracks.backing_ino` is added
    ([#674](https://github.com/Sohex/musefs/issues/674)). On filesystems that
    truncate sub-second timestamps — ext3, HFS+, some SMB and NFS mounts — a
    same-size in-place rewrite inside the granularity window left all three
    stamp fields identical and the freshness guard passed on changed bytes. The
    inode catches the *replacement* shape, which is what almost every tagger
    actually does (write a temporary file, rename over the original). Zero is
    the sentinel for "not yet known", matching the `backing_ctime_ns`
    precedent, so an upgraded store is not taken dark. The guard arms as
    `musefs revalidate` re-probes each row, and for every row a scan newly
    ingests. It joins `tracks_geometry_au`'s bump set, since a changed
    inode means the backing file was replaced.

    It is recorded only where the filesystem's inode numbers are known to
    survive a remount ([#757](https://github.com/Sohex/musefs/issues/757)). A
    recorded number that changes fails every serve of an untouched file until a
    revalidate rewrites the row, after every remount, while an absent one only
    weakens detection of a same-size replacement inside the timestamp
    granularity; so the decision is an allowlist, and an unknown filesystem, or
    one that cannot be asked, records none. On Linux it is the `statfs` `f_type`
    of ext2/3/4, btrfs, XFS, ZFS, F2FS, bcachefs, JFS, ReiserFS, NTFS, HFS+,
    tmpfs, SquashFS, EROFS, ISO 9660, UDF, NFS and CephFS; on macOS and FreeBSD
    the `f_fstypename` of APFS, HFS+, UFS, ext2fs, tmpfs, ZFS and NFS. Left off:
    FAT and exFAT, which number a file each time it enters the inode cache;
    SMB and CIFS, whose `noserverino` the kernel can fall back to by itself;
    FUSE mounts without `use_ino` (sshfs's default, `exfat-fuse`, many `rclone`
    and `s3fs` mounts); 9p, vboxsf, and overlayfs over any of these — `statfs`
    cannot see those mount options. The question is asked once per filesystem
    per pass, keyed by the `st_dev` of a stat the caller already took, because
    NFS and SMB clients do not cache `statfs` and a query per file was a network
    round trip per file on the mounts where a scan is slowest. `revalidate` asks
    it before re-probing a row with no inode, so a library where none is
    recorded converges. No device number is recorded beside the inode: the
    kernel reassigns device numbers across reboots, which would fail a whole
    library at once. FAT and exFAT are documented as not recommended for backing
    storage.
  - The lower bounds on `backing_mtime_ns` and `backing_ctime_ns` are dropped
    ([#696](https://github.com/Sohex/musefs/issues/696)), so a file dated before
    1970 — an archival rip, a restored backup, anything whose mtime came from
    the original media's metadata — reaches the mount instead of probing
    cleanly and then dying at a `CHECK` as a failed file.
  - Storage-class constraints land on every column
    ([#718](https://github.com/Sohex/musefs/issues/718)). SQLite's declared
    types are affinities, so a row satisfying every `CHECK` could still be a
    Rust conversion failure — which surfaces as a store-wide error rather than
    as the malformed row it is.
  - Both checksum columns ban an embedded NUL
    ([#693](https://github.com/Sohex/musefs/issues/693)). `length()` on `TEXT`
    counts characters only up to the first NUL, so 64 valid hex characters
    followed by NUL and any amount of anything satisfied `length() = 64` while
    storing something that is not a 64-character identity.
  - Every fingerprint is retired
    ([#691](https://github.com/Sohex/musefs/issues/691)), and every
    `content_hash` with it ([#689](https://github.com/Sohex/musefs/issues/689)),
    folded into the refill rather than run as a statement of their own — the
    refill rewrites every row anyway. The fingerprint's input domain changed (it
    now includes sampled audio), so an old value claims something this build no
    longer produces and could not match a new one either. A `content_hash`'s
    meaning did not change, but before #689 a fingerprint-tier rescan of a
    rewritten file kept the old bytes' hash, so no stored value can be trusted
    to describe its file. `musefs migrate` reports how many rows are owed a
    `revalidate` and offers to run one, which recomputes the fingerprints —
    until then those rows cannot be move-recovered — and
    `musefs revalidate --checksum=full` recomputes the hashes.

  The refill nulls both checksum columns for every row rather than aborting on
  one: they are scanner-owned and a revalidate recomputes them, which is the case
  the sanitize-only-under-a-flag policy carves out, and it means no stored value
  can fail their tightened `CHECK`s. Every other tightened column is structural
  or `NOT NULL`, so a row violating one fails the migration. The failure is
  atomic — every step runs in one transaction, so nothing is half-applied and
  the store is exactly as it was.

  **External writers break here.** The path column changes type under every
  query, and because SQLite never compares `TEXT` equal to `BLOB` the failure is
  silent: a lookup binding a string matches nothing instead of erroring. The
  `contrib` helpers gained `path_param`/`path_value` and encode at the boundary;
  third-party writers must do the same.

- **`tags` and `track_art` are rebuilt by the same migration**, for four reasons
  that each needed a `CHECK` or a key SQLite cannot alter in place.

  **The ordinal space splits in two**
  ([#663](https://github.com/Sohex/musefs/issues/663)). `tags`' primary key was
  `(track_id, key, ordinal)`, which did not discriminate on `value_blob`, so a
  track's text rows and its binary rows were numbered in one space per key. The
  scanner is not affected — it writes both classes together — but an external
  writer that rewrites the text rows alone is, and that is exactly what both
  `contrib` helpers do: they scope their `DELETE` to `value_blob IS NULL` so
  scanner-written binary payloads survive a sync. Such a writer could land a text
  row on an ordinal a binary row already held and get
  `UNIQUE constraint failed`. The primary key is replaced by a unique index on
  `(track_id, key, ordinal, (value_blob IS NULL))`: the expression yields 0 or 1
  and never NULL, so uniqueness is per class while one row of each may share a
  triple. The rowid is deliberately untouched: a binary tag payload is addressed
  by it from the served layout.

  One index rather than the two partial ones the issue sketched, because a
  partial index can only serve a query whose `WHERE` implies its predicate.
  Every Rust reader constrains `value_blob`, but `tags_for_track` in the
  `contrib` helpers deliberately does not — it reads both classes at once — and
  against two partial indexes that plans as `SCAN tags` plus a temp B-tree for
  the `ORDER BY`, where the primary key used to serve it. A query-plan test now
  pins every read shape to an index.

  **Row ownership becomes immutable**
  ([#717](https://github.com/Sohex/musefs/issues/717)). `tags_au` and
  `track_art_au` bumped only `NEW.track_id`, so moving a row between tracks left
  the *old* owner serving a stale synthesized header under a `content_version`
  that still matched — and for binary tags, a cached layout still holding a rowid
  that had moved to another track, which is the wrong-row class #502 hardened
  against. Two `BEFORE UPDATE OF track_id` triggers now refuse the reparent, the
  way `art_reject_content_update` already refuses art mutation. No writer needs
  it: both `contrib` helpers replace by delete-then-insert, and moving a tag
  between tracks is not one edit to one thing — two tracks change, and
  delete-then-insert says so. The two `_au` bumps widen to
  `WHERE id IN (OLD.track_id, NEW.track_id)` anyway, so the invalidation is
  correct on its own terms rather than only because something else forbids the
  case it mishandled — which matters against a writer that drops triggers
  through `writable_schema`. Naming `track_id` in a `SET` list without changing
  it is not a reparent and still works.

  **The picture metadata moves to the link**
  ([#716](https://github.com/Sohex/musefs/issues/716)).
  `track_art` gains `mime`, `width`, `height`, `depth` and `colors`, and `art`
  gives the first three up in the same step. `art` is
  deduplicated on `sha256(data)` but owned those columns, which is the wrong
  functional dependency: they describe one file's `PICTURE`/`APIC` block, not the
  bytes every file shares. Since `upsert_art` is `ON CONFLICT(sha256) DO
  NOTHING`, whichever occurrence was ingested first permanently chose them for
  every track referencing the blob — so two files holding byte-identical art
  served whichever one the scan happened to reach first, *including its declared
  MIME type*. A library holding the same cover as FLAC and MP3 hits this
  routinely, because `APIC` carries no dimensions and `PICTURE` does. `depth` and
  `colors` are new storage for values FLAC's parser already reads and discards.

  The backfill copies the shared `art` values to every link, because the true
  per-embedding ones were destroyed at ingest; a `revalidate` restores them for every picture a file embeds itself — the pass `musefs migrate` offers once it finishes. Then
  `art` is rebuilt without them — see the `art` rebuild below, whose ordering
  constraint is what makes the window for that exist. What is left on the row is
  the content and its identity: `id`, `sha256`, `byte_len`, `data`.

  External writers using the `contrib` Python library see one change:
  `upsert_art(conn, data, mime)` is now `upsert_art(conn, data)`. The argument
  was already ignored whenever the image had been seen before — that is what
  `ON CONFLICT(sha256) DO NOTHING` means — and there is no longer a column for
  it to write. `replace_track_art`, which gained the mime in the previous step of
  this same release, is now where it goes.

  **And both tables gain the constraint work**: storage classes pinned
  ([#718](https://github.com/Sohex/musefs/issues/718)) — including upper bounds
  tying the geometry to the Rust model's `Option<u32>` — and an embedded NUL
  banned in the tag key and the art description
  ([#693](https://github.com/Sohex/musefs/issues/693)). #693's ban on the art
  mime arrives with the column at its new home, and there is only the one home.

- **`structural_blocks` is rebuilt as well**
  ([#732](https://github.com/Sohex/musefs/issues/732)) — the fourth and last of
  the rebuilds, and what makes "every core table pins its storage classes" true
  rather than nearly true. It
  was the one table V4 would otherwise have left alone — its shape does not
  change — and so the last place a schema-valid row could still reach the reader
  as a `rusqlite` conversion failure: a non-integral `REAL` `ordinal` or a `TEXT`
  `body` is what affinity will not convert, and each surfaced as a store-wide
  error rather than as the malformed row it is. (`kind` needs no such check: its
  `IN` list is strictly stronger, since no non-`TEXT` value compares equal to
  either name.) The value checks were always there and still are; what was
  missing was the storage class that lets them be the thing that fires.

  "Non-integral" is the whole of it, and worth saying: `INTEGER` affinity
  converts an exactly-integral `REAL` — `1.0` is stored as the integer 1 and is
  not a violation at all. A storage-class `CHECK` earns its keep only on what
  affinity cannot convert, which is precisely the set that reaches Rust as a
  conversion failure rather than as a wrong value.

  Low severity on its own — `structural_blocks` is outside the editable
  contract, so reaching it needs a writer that ignores that. It is here on
  timing: the migration **already** holds this table's rows while `tracks` is
  rebuilt and refills them afterwards, so the empty window and the copy both
  exist and this cost a drop and a create. Left for a future major it would have
  cost a gated migration of its own, for a robustness fix nobody would schedule
  one for.

  **Its rows become immutable too**
  ([#759](https://github.com/Sohex/musefs/issues/759)). The table had insert and
  delete triggers only, on V1's reasoning that the owned writer replaces by
  delete-then-insert and no `UPDATE` path exists. That is true of musefs and not
  of SQL: rewriting a row's `body` changed a served FLAC-header input without
  bumping `content_version`, and changing its `track_id` moved one between
  tracks without bumping either owner, so a cached layout kept serving the old
  header. `structural_blocks_reject_update` now refuses every update — there is
  no legitimate one to let through — the way art content and tag and link
  ownership already are, and a new `structural_blocks_au` bumps both the old and
  the new owner for a writer that drops the refusal. V1's other claim, that the
  over-bump from a byte-identical re-probe is harmless churn, stopped holding
  once the served mtime derived from `content_version`
  ([#725](https://github.com/Sohex/musefs/issues/725)); V1's text is
  frozen, so the correction lives in V4's comments.

- **The `track_changes` ring is recreated with its storage class pinned**
  ([#760](https://github.com/Sohex/musefs/issues/760)). It kept V1's
  `track_id INTEGER NOT NULL` with no `typeof`, the one internal table the
  storage-class work left out, and the refresh reads the column straight into an
  `i64`. A text, real or blob row past a mount's watermark was therefore a
  conversion error, and an error — unlike a gap — advances no watermark: every
  later poll re-read the same window and failed on the same row, so the mount
  stopped picking up external edits until 8192 further changes pruned it or the
  mount restarted. The migration drops and recreates the ring with
  `CHECK (typeof(track_id) = 'integer')` instead of carrying its contents: it is
  derived state, the step is gated so no mount holds a watermark into it, and a
  mount takes its watermark from whatever is there. The reader does not rely on
  the `CHECK` either. `changelog_since` skips such a row and reports it in
  `ChangelogRead::malformed`, and the refresh treats that as a gap and falls back
  to a full rebuild.

- **A stored digest must be lowercase hex**
  ([#761](https://github.com/Sohex/musefs/issues/761)). `art.sha256`,
  `tracks.fingerprint` and `tracks.content_hash` were constrained to 64 NUL-free
  characters, not to the form every musefs writer produces. Dedup matches the
  digest as text, so an external writer filing identical bytes under an
  uppercase digest stored the image a second time: `ON CONFLICT(sha256)` never
  fired, #724's byte comparison never ran, and #746's per-embedding restore
  missed the link. Each `CHECK` gains `NOT GLOB '*[^0-9a-f]*'` — `GLOB` is
  case-sensitive, so one clause refuses uppercase and non-hex alike — beside the
  NUL test it keeps, since `GLOB` stops at an embedded NUL. The two track columns
  cost nothing, as the refill nulls both. An `art` row that fails is not
  let through as it is: it goes through the pre-flight like any other refused row, and
  `--repair` gives it the digest its bytes have.

- **`art` is rebuilt by the same migration** — the third of the four, and the
  one with an ordering constraint the others did not have. `track_art.art_id`
  references `art(id)` with **no** `ON DELETE CASCADE`, so with foreign keys
  enforced `DROP TABLE art` fails outright while any link row exists. The only
  point in the migration where the table can be replaced at all is after
  `track_art` has been recreated and before the children are refilled, which is
  exactly where it sits. It is also the expensive step: every image blob is
  copied twice and the store transiently holds about its own size again, which
  is what `musefs migrate`'s free-space pre-flight checks before starting.

  `art_reject_content_update` comes back with the row's **key** in its guard
  ([#719](https://github.com/Sohex/musefs/issues/719)). `UPDATE art SET id = …`
  changes none of the content columns, so the `WHEN` clause was false and the
  trigger never fired. With foreign keys on, the update fails on its own — but
  this store deliberately defends against writers that turn them off, and under
  that model the id change orphaned every link while nothing bumped
  `content_version`: `art_ad` is `AFTER DELETE` only, so the one trigger that
  fans out to referencing tracks never saw it, and a cached layout kept serving.
  If the old id were later reused by an unrelated row, that layout would point
  at the wrong image.

  The same rebuild is where `art` sheds `mime`, `width` and `height`
  ([#716](https://github.com/Sohex/musefs/issues/716)) — the backfill above has
  already taken their values to the link, and the holding copy of the old table
  is what it reads them from, since the real one has stopped having them by then.

  Storage classes are pinned here too
  ([#718](https://github.com/Sohex/musefs/issues/718)), and `sha256` gains the
  NUL ban ([#693](https://github.com/Sohex/musefs/issues/693)), because a
  64-character prefix followed by NUL and anything satisfied a `length() = 64`
  identity check, which for a content address is the whole meaning of the column.

  The refill is straight rather than sanitizing: `art` carries no scanner-owned
  column a rescan could recompute, so there is nothing the
  sanitize-only-under-a-flag policy would let this step null on its own. A row
  the tightened constraints reject fails the migration, atomically, the way it
  does for the rebuilds above.


- Directory handles on the same directory share one listing instead of copying
  it each. `opendir` took a private snapshot per handle, so the table's memory
  was the directory's width times the handle count: on a template that
  collapses a library into one directory, a client opening the 1,024-handle cap
  on it — which needs no privilege — pinned tens of gigabytes. A listing is now
  keyed by directory and virtual-tree generation, and handles that agree on
  both share it. All but the first also skip the tree walk that builds one,
  which an over-cap `readdir` consults before rebuilding as well.
  `musefs_dir_listings` reports the distinct-listing count behind
  `musefs_dir_handles`
  ([#675](https://github.com/Sohex/musefs/issues/675)).

- An MP4 file skipped for its track layout now reports the handler types found
  (`unsupported MP4 track layout: expected one audio (soun) track, optionally
  with text/sbtl chapter tracks; found [soun, vide]`) instead of a bare "not a
  supported MP4/M4A file", so the skip explains itself
  ([#672](https://github.com/Sohex/musefs/issues/672)).

- `benches/storage_tunables_bench.sh` gains a `prefetch` mode that A/Bs two or
  more musefs binaries (`MUSEFS_PREFETCH_BINS="label=path ..."`) over one
  NFS+netem corpus, and its real-corpus filter now picks up `.opus` files. Its
  NFS modes also disable NFS LOCALIO for the run: on Linux 6.12+ a loopback mount
  negotiates local I/O and bypasses the RPC transport, so `tc netem` on `lo` had
  no effect on the data path and every "NFS" row measured local disk at GB/s
  ([#671](https://github.com/Sohex/musefs/issues/671)).

- **Behavior change.** A scan that hits a DB constraint violation on one file
  now runs to completion instead of stopping there
  ([#662](https://github.com/Sohex/musefs/issues/662)). Three observable
  consequences. It exits **2** — `scan` completed, at least one file failed —
  where it previously exited **1** as a hard error, so a pipeline keying on the
  exit code sees a different value for the same library. The store ends up
  holding every file in the library except the rejected one, rather than only
  the batches that committed before the abort, so a rescan after the fix no
  longer has an unknown amount of the walk left to redo. And the rejected file
  is reported rather than fatal: it is named in the log with the constraint
  text, counted in the new `rejected` bucket of the `failed N: …` summary, and
  missing from the mount while everything else is served. Anything that treated
  a constraint violation as a signal to stop the scan no longer gets one; the
  exit code and that summary are the signals to key on. The engineering is in
  Fixed below. See [Scanning](guide/scanning.md#scan) and
  [Exit codes](guide/troubleshooting.md#exit-codes).

- **Migrations are classified transparent or gated.** Every schema step up to
  1.3.0 was applied as a side effect of opening the store. That is right for a
  step whose cost and consequences nobody notices, and wrong for one that
  rewrites data the user did not ask to have rewritten, transiently needs the
  store's size again in free disk, or ends compatibility with the binary they
  were running yesterday. Each entry in `MIGRATIONS` now declares which it is.
  An open that finds a gated step pending applies nothing — not even the
  transparent steps ahead of it, each of which would already lock the previous
  release out ([#749](https://github.com/Sohex/musefs/issues/749)) — and
  refuses with `DbError::StoreNeedsMigration`, which names the `musefs migrate`
  command. That is the opposite direction from `StoreTooNew` and carries the
  opposite remedy — upgrade the store, not the binary — so the two are separate
  variants with separate messages. Nothing is stored: the binary owns the
  classification, so a user jumping from 1.2 straight to 2.1 is still gated on
  the step that needs it. A store being *created* is exempt, having no data to
  endanger, or `scan` could never build a new library. The consequence for two
  callers is visible: `mount` and `vacuum` stop upgrading an older store
  implicitly, and `vacuum`'s help text, which advertised that it did, no longer
  says so. `MIGRATION_V4` is the first gated step
  ([#706](https://github.com/Sohex/musefs/issues/706)).

  Which release a step came from is recorded alongside it, and the contract
  that follows is enforced by a `const` assertion rather than by review: **a
  gated step may only be introduced by a major release**, so musefs will not
  build if one is added to a minor or a patch. That turns the classification
  into something a user can act on without knowing what a `user_version` is —
  crossing a major boundary may ask for `musefs migrate`, and a minor or patch
  upgrade never will. The converse is not asserted: a major release is free to
  carry only transparent steps, as `MIGRATION_V3` does.

- The `tags.value` cap rises from 256 KiB to 16 MiB − 1, and
  `track_art.description` from 1 KiB to 8 KiB (schema `MIGRATION_V3`). The new
  tag cap is FLAC's 24-bit metadata-block ceiling — the largest tag synthesis
  could ever serve — so the store no longer refuses a tag the format itself can
  carry. The step only widens constraints, so it carries every existing row across
  and needs no rescan. On its own it would apply on any open, but in 2.0.0 it
  sits ahead of the gated migration, so `musefs migrate` applies it with the rest
  ([#749](https://github.com/Sohex/musefs/issues/749)).

- A backing file whose metadata exceeds a store limit now fails **that file**
  instead of being stored with the offending part quietly dropped
  ([#644](https://github.com/Sohex/musefs/issues/644)). Oversize embedded art
  and binary tags were previously omitted from an otherwise-stored track with
  only a `warn` to show for it, which is easy to lose in a scan of ten thousand
  files and leaves a mount silently missing data. Such a file is now logged with
  its path, what was too big, its size and the limit, counted `failed` (under
  `oversize`), and skipped; the rest of the directory scans normally.

- The serve-path warn rate limiter is process-wide instead of FUSE-local
  ([#650](https://github.com/Sohex/musefs/issues/650)). It bounds failure warns
  to a burst of 10 per 30-second window, but it lived in `musefs-fuse` and was
  reachable only from the errno-reply path, so the warns synthesis itself emits
  bypassed it: a dropped Vorbis tag key (once per header-cache miss, and that
  cache is byte-budgeted, so an evicting library re-warns for the same track
  indefinitely), art over the byte cap, and a failed art-blob read — the last
  fires per art *window*, so one bad blob produced many lines for one file. The
  limiter now lives in `musefs-core` next to `telemetry.rs` and both crates
  share one budget, which is the right unit: the operator's concern is total
  serve-path log volume, not per-crate volume. Only the budget is shared, not
  the attribution: the emit side is the `musefs_core::serve_warn!` macro, so
  each record still takes its target from the call site's own module and
  per-crate `RUST_LOG` filtering (`RUST_LOG=warn,musefs_fuse=debug`) reaches
  exactly what it did before.

- Scan failures are now broken down by reason and their per-file warnings capped
  ([#651](https://github.com/Sohex/musefs/issues/651)). A scan that ends
  `failed 37` also logs `failed 37: unparseable=30, io=5, oversize=2` (and
  `walk errors N: …` for directories the walk could not read), so the number
  that drives the exit-2 partial-failure signal explains itself instead of
  having to be reconstructed from N individual lines. The per-file messages
  themselves are capped at ten per reason per scan, the rest dropping to
  `debug` — an unreadable subtree or a share that went away mid-scan no longer
  emits one warning per file. The existing per-extension skip breakdown moves
  from `warn` to `info` (so it now needs `-v` / `RUST_LOG=info`): cover art and
  `.cue` sidecars are the normal contents of a music library, and a warning on
  every healthy scan only teaches operators to tune warnings out. The `skipped`
  count itself is unchanged and still printed in the per-target summary.

- Worker read connections cap their SQLite page cache at 512 KiB rather than
  SQLite's default of about 2 MiB
  ([#631](https://github.com/Sohex/musefs/issues/631)). The serve path opens one
  connection per worker thread, twice the CPU count by default, so the default
  cache multiplied into hundreds of megabytes of steady-state RSS after a
  full-library enumeration. The cap saved about 110 MB on a 200,000-track walk
  with 64 workers, with no measured latency change. The tuning guide now
  documents the post-enumeration steady state as the number to size a host
  against, and the transparent-hugepage inflation some distributions'
  `THP=always` default adds on top.

- An in-place store schema upgrade announces itself
  ([#649](https://github.com/Sohex/musefs/issues/649)). `Db::open` applies a
  transparent migration on every open, so an older store was rewritten
  irreversibly on the first `musefs scan` after a binary upgrade with nothing
  said about it, and the first the user heard of it was `StoreTooNew` when they
  ran the older build again. The announcement is at `warn`, once per store per
  schema bump so it is in the scrollback when it is needed, and names both
  versions; completion is at `info`. Creating a fresh store stays at `info`, and
  opening an already-current store stays silent.

- The virtual tree interns each node name into one shared `Arc<str>` rather than
  storing it separately in `Node.name`, `Node.rendered_name`, the `children` key
  and both `rendered_children` keys
  ([#617](https://github.com/Sohex/musefs/issues/617)). Measured over 200,000
  tracks / 222,001 nodes: ~1713 to ~1284 bytes per track (~84 MiB, -25%), with
  tree build 10-15% faster from the removed allocations. A case-insensitive
  mount saves more, since `folded_children` held a sixth copy. The tuning guide
  gained a "Memory footprint" section. The full rendered paths were still stored
  twice at this point; the next entry shares those as well.

- The inode allocator no longer keeps a path per file, since a file's inode is made from
  its track's id ([#629](https://github.com/Sohex/musefs/issues/629),
  [#836](https://github.com/Sohex/musefs/issues/836)). Measured over 200,000 tracks with
  41-byte paths: 1150 to 973 bytes per track (-15%). The saving grows with path length and
  template depth. Only directories are still interned by path, and `musefs_inode_paths`
  counts those.

- **A file's inode is `2 × track id + 1`**, and stays with the track when it is renamed,
  across refreshes and remounts ([#836](https://github.com/Sohex/musefs/issues/836)).
  Directories have even inodes, interned by path as before.

- **`poll_refresh_notify` reports an `Invalidation`** instead of an inode: `File { inode }`
  for a file whose bytes or attributes changed or that is gone, `Name { parent, name }`
  for a directory entry that is gone or leads elsewhere, and `Folder { inode }` for a
  directory whose entries changed. `TreeSnapshot` gains `lookup`,
  which says whether a name is the listed one, and `lists`. `ResolvedFile` gains
  `checksums`.

- Full tree rebuilds and the head of every scan read projected columns instead
  of materializing a whole `Track` per row
  ([#621](https://github.com/Sohex/musefs/issues/621)) — roughly 40 MB of
  transient allocation on a 200,000-track store, on a path already holding a
  pool connection.

- `readdir`'s unknown-`fh` fallback runs on the worker pool instead of inline on
  the fuser dispatch thread ([#623](https://github.com/Sohex/musefs/issues/623)),
  matching the offload every other blocking operation already used. This matters
  more now that over-cap `opendir` makes that fallback the normal path for large
  directories.

### Removed

- **`scan --revalidate`**, deprecated since 1.2.0 in favour of the `revalidate`
  subcommand, and its `MUSEFS_REVALIDATE` variable
  ([#707](https://github.com/Sohex/musefs/issues/707)). The flag is now a usage
  error. The variable is refused rather than ignored: clap never reads an
  environment variable no flag declares, so a unit file still setting it would
  have gone on running a full scan where it used to revalidate, and said
  nothing. `scan` stops with a message naming the subcommand instead.
  `musefs_cli::run_scan` loses its `revalidate` parameter. The `contrib`
  packages have called the subcommand since their 1.2.0, so only a copy older
  than that is affected.

- **`scan --fast` and `--strict`, replaced by `--match=auto|fast|strict`**, and
  `MUSEFS_FAST`/`MUSEFS_STRICT` by `MUSEFS_MATCH`
  ([#709](https://github.com/Sohex/musefs/issues/709)). Match strictness has
  three states, and two booleans spent a fourth on a combination the CLI had to
  detect and reject; one value has no such combination, and takes the same
  shape as `--checksum` beside it. `auto` is the default and behaves exactly as
  passing neither flag did. The old flags are usage errors, and the old
  variables are refused with the `MUSEFS_MATCH` value to use — ignoring
  `MUSEFS_STRICT=true` would have quietly weakened how a moved file is
  confirmed. `musefs_cli::run_scan` takes a `MatchMode` in place of the two
  booleans.

- `musefs-fuse` no longer exports `MusefsFs`. A session that was made from it by hand lacked
  the notifier that a refresh reports to, which only `mount_with` installed, so everything
  that the kernel had cached stayed as it was. `mount` and `mount_with` are the way to mount.
- **Test scaffolding is no longer published API**
  ([#710](https://github.com/Sohex/musefs/issues/710)).
  `musefs_core::scan_directory_full_oracle`, the `*_for_test` methods on
  `Musefs` and `Db`, and `musefs_format::ogg::page_test_support` were `pub` so
  the crates' own integration tests could reach them — most of them behind
  `#[doc(hidden)]`, which keeps a symbol out of rustdoc but not out of semver,
  and `Musefs::refresh_for_test` not even that. They are compiled for tests
  only now: `musefs-core` and `musefs-db` each gain a `test-support` feature
  their own test builds switch on, `page_test_support` joins `fuzz_check`
  behind `musefs-format`'s `fuzzing`, and the five helpers only a crate's own
  unit tests call are `pub(crate)`. Nothing outside the test suites called any
  of them. `musefs_db::seed_store_at_version`, which builds a store at an old
  schema version, was missed at first and followed under `musefs-db`'s
  `test-support` ([#751](https://github.com/Sohex/musefs/issues/751)).

  A sweep for public items whose only callers are tests gated the rest the same
  way:
  - `musefs-db`, behind `test-support`: `get_art` with `Art`, its only producer,
    `get_art_meta`, `get_track_art`, `tags_grouped`, `read_binary_tag_chunk` and
    `user_version`.
  - `musefs-format`, behind `fuzzing`: `ogg::patch_page_header`, the oracle the
    algebraic patcher is tested against, and `mp4::read_binary_tags`, which the
    scanner reads through `read_binary_tags_reporting`.
  - `musefs-core`, behind `test-support`: `metrics::reset`, `Musefs::read`,
    `Musefs::parent`, `VirtualTree::track_id`, and the default-option shims
    `scan_directory` and `revalidate`, which the CLI no longer uses. The
    backing-read fault seam (`metrics::BackingFault`, `BackingFaultGuard`,
    `set_backing_fault`, `set_fault_pread`) shipped under the published
    `metrics` feature with only tests calling it; a `metrics` build no longer
    carries it or its per-read atomic load.
  - `musefs-fuse` gains a `test-support` feature for `spawn` and `spawn_with`,
    the background-session mount only its e2e tests drive.

  Kept public: what macros expand to, everything `fuzz/` uses, `read_at` and
  `VirtualTree::build`, which the architecture docs name as the mechanism, and
  `musefs_fuse::mount`.

### Fixed

- **NFS clients of a shared mount see retags and new songs** ([#944](https://github.com/Sohex/musefs/issues/944)). A client that had listed a folder
  kept the old names until it mounted again. A folder now gets a new modification time when something in it
  is added, removed or renamed. It used to have the time of the mount for as long as that lasted.
  `Musefs::folder_time` gives it, and `Musefs::mounted_at` the time of the mount.
  A refresh reports the folder as `Invalidation::Folder`, and the kernel drops the old time at once.
  The guide has a section on [sharing the mount](guide/mounting.md#sharing-the-mount-over-the-network),
  with two limits that stay: with Samba 4.22 or later, clients can go on showing old names unless you turn
  off its directory leases, and with NFS 3 a song that is open can fail with "Stale file handle".

- **The guide says why songs that were copied to a NAS over NFS 4.2 can be refused** ([#945](https://github.com/Sohex/musefs/issues/945)): the
  NFS server of Linux can replace their modification time after the scan.
  [How to avoid it, and what helps](guide/installation.md#songs-copied-to-a-nas-over-nfs-42).

- **`--allow-other` lets other accounts in** ([#943](https://github.com/Sohex/musefs/pull/943)). With it, and with
  `--owner` or `--group`, every account but the one that mounted still got "Permission denied", and
  neither NFS nor Samba could share the mount. Root gets in now as well.
  [Who can read what](guide/configuration.md#ownership-and-permissions).

- **Tags that a plugin writes are where players look for them**
  ([#886](https://github.com/Sohex/musefs/issues/886)). About 40 fields went to custom tags in an MP3, a WAV or an M4A,
  such as `artistsort`, `label` and `media`. A total is with its number now, `3/9`.

- **An edited credit replaces the old one in an MP3 or a WAV**
  ([#937](https://github.com/Sohex/musefs/issues/937)): arranger, producer, engineer, mixer, DJ mixer and performers. They
  were kept as whole `TIPL` and `TMCL` frames, and an edit went to a custom tag that players do not read. They
  are text tags now, under the names that Picard has, and path templates can use them. This replaces what is said
  of these two frames under [#817](https://github.com/Sohex/musefs/issues/817) below. Files that are in the store
  already [may need a new scan](release-notes.md#credits-in-mp3-and-wav-files).

- **An M4A keeps its names to sort by** ([#886](https://github.com/Sohex/musefs/issues/886)): `soar`, `soaa`, `soal`,
  `sonm` and `soco`. For a file that is in the store already, that takes a sync that writes them, or a
  `scan --force`, which replaces the tags you edited.

- **The `._` files that macOS writes beside songs no longer fail a scan**
  ([#892](https://github.com/Sohex/musefs/issues/892)). On exFAT and FAT drives and many network
  shares there is a `._01.flac` for each `01.flac`. Every `scan` counted them as failed and exited
  `2`, so `scan && mount` never got to the mount. They are `skipped` now, by their name and their first
  bytes. [More in the guide](guide/scanning.md#files-that-macos-writes-beside-songs).

- **A title no longer plays another song after files took each other's names**
  ([#890](https://github.com/Sohex/musefs/issues/890)). When two files were swapped, or an album
  renumbered, `revalidate` accepted each file under the title of another and said nothing. It now
  leaves such a track as it was, names both files, counts it as failed under `another-track`, and
  exits `2`. The mount does not serve a track whose file is not the one it knows. `--prune` keeps the
  track that shows it. A file that is replaced between the look at it and its update is left for the
  next run. [More in the guide](guide/maintenance.md#files-that-took-each-others-names).

- **An M4A keeps the tags that musefs has no name for**
  ([#932](https://github.com/Sohex/musefs/issues/932)), such as the narrator, the publisher and the
  descriptions of an audiobook. They were dropped. They are kept under the name they have in the
  file, such as `mp4:©nrt`. The names to sort by are still dropped. [What to do about files that are
  in the store already](release-notes.md#upgrading-from-v130). [More in the guide](formats/m4a.md#what-round-trips).

- **Audiobooks are served as `.m4b`, and keep the mark that says what they are**
  ([#929](https://github.com/Sohex/musefs/issues/929)). They were served as `.m4a`, and the media type
  in the file (`stik`) was dropped. It is the tag `itunesmediatype` now. [What to do about files that
  are in the store already](release-notes.md#upgrading-from-v130). [More in the guide](formats/m4a.md#audiobooks).

- **Ogg Vorbis files are served as `.ogg`, and Ogg FLAC files as `.oga`**
  ([#923](https://github.com/Sohex/musefs/issues/923)). They were `.vorbis` and `.oggflac`, which
  programs that go by the extension do not know. Their paths in the mount change, so
  [playlists and media libraries need an update](release-notes.md#upgrading-from-v130). [More in the guide](guide/mounting.md#path-templates).

- **Songs that are hard links where SQLite writes are no longer destroyed.** SQLite keeps
  files called `library.db-wal`, `-shm` and `-journal` beside the store, and goes by their
  names alone. If one was a hard link to a song, any command wrote over the song, `mount`
  included. Now musefs and the plugins do not open a store beside a file with such a name
  that has another name too, or that they can tell is not SQLite's, and say which one it is.
  What they can tell has [limits](contributing/guarantees.md#the-files-of-the-library-stay-as-they-are).
  `migrate` looks again once you have answered its question. If the file is the store's own,
  to which a backup has made a hard link, the message says how to keep what is in it.

- **`revalidate` fails if the store is not there.** With a mistyped `--db` it made an empty
  store at that path, said that nothing had changed and exited with `0`. It now exits with
  `1`, as `mount`, `vacuum` and a `--dry-run` do, and makes none.
  An empty file is no store either, for any of the four: only `scan` makes one of it.

- **`scan` refuses a target that lies in what another one leaves out**, as `revalidate` does:
  `scan library favorites --exclude incoming`, where `favorites` leads into
  `library/incoming`. It scanned that after all, and with `--force` replaced the tags there.

- **musefs no longer crashes on FreeBSD when it starts a thread**
  ([#914](https://github.com/Sohex/musefs/issues/914)). It brought an allocator of its own,
  jemalloc, which got in the way of the system's, also jemalloc. Any command could end with a
  segmentation fault. It now uses the system's, so `.musefs-metrics` has no `musefs_alloc_*`
  values there.

- **`migrate` says so if the store is an empty file**, where it stopped with
  `no such table: main.art`.

- **`migrate` refuses a store whose tables someone has altered**, as with a foreign key of
  their own. It rebuilt them as musefs has them, which could delete rows of other tables.

- **`--db` and `--snapshot` are always paths.** SQLite took `file:library.db` for a URI and
  wrote to `library.db`, and with `--db :memory:` a scan stored nothing and exited with `0`.
  Both are now files of just that name.

- **A `scan` or `revalidate` that could not read all of the library exits with `2`.** With a
  folder that it may not read, a followed link that leads nowhere, or a file that changed
  while it was read, it exited with `0`. The last line says how many there were. A cron job
  or a unit that stops on that code now does so for a folder such as `lost+found` too, if
  the user that musefs runs as may not read it. `--exclude` leaves it out.

- **Many tracks with one name no longer take ages to mount** ([#884](https://github.com/Sohex/musefs/issues/884)). Each
  of them tried ` (2)`, ` (3)` and so on from the start, until one was free, so the time took
  the square of their number: 40 seconds for 20,000 untagged files, in the first mount and in
  every refresh that changed them. It is less than one second now, and the names are the
  same. A refresh also looked through all of a folder whose name ends in a number in
  brackets, such as `Album (2019)`, once for each of its tracks that changed. It does so once.
  Names that differ only in case, with `--case-insensitive`, or only near the end of a very
  long name took the same ages, and no longer do.

- **A slow disk no longer holds up the whole mount.** While a folder on one was listed, a file
  on another could wait seconds for its next read ([#862](https://github.com/Sohex/musefs/issues/862)): reads now
  go before other work. Closing a file on one held up everything
  ([#863](https://github.com/Sohex/musefs/issues/863)).

- **A scan reads a moved file before it locks the store, not after**
  ([#876](https://github.com/Sohex/musefs/issues/876)). Other programs that write to the store had to wait for as
  long as that took. And a file that changes while the scan goes on no longer gets the track, and the
  edited tags, of the one that moved.

- **The header of a long M4A is kept in memory on machines with many CPUs**
  ([#865](https://github.com/Sohex/musefs/issues/865)). With 32 of them it was built again for every open. And if
  several programs open a file at once, it is built once.

- **A folder that stays open no longer keeps a copy of the whole library's tree** for each
  refresh ([#864](https://github.com/Sohex/musefs/issues/864)).

- **What a deleted track leaves in the caches goes too**
  ([#867](https://github.com/Sohex/musefs/issues/867)). A `getattr` or an `open` that was under way during the
  refresh put an entry back that nothing removed. A prefetch that ended after its file was
  closed could stay counted in the read-ahead budget. The record of attributes sent to the
  kernel gives its room back, and `mount_with` waits up to five seconds for a refresh that is
  still running at the unmount.

- **Audio that looks like an ID3v1 tag is no longer cut off** the end of an MP3 or a FLAC
  ([#857](https://github.com/Sohex/musefs/issues/857)). musefs now checks whether audio
  frames run through it, however short they are and whatever pads the last one.

- **`scan` refuses files whose audio it could not place, instead of serving part of it.**
  These are an M4A whose sample tables point outside its `mdat` box, contradict themselves or are
  there twice, or whose PCM or ADPCM is longer than that box, whatever number of samples it states ([#859](https://github.com/Sohex/musefs/issues/859)),
  an Ogg FLAC with a wrong header-packet count ([#858](https://github.com/Sohex/musefs/issues/858)), and a WAV with two
  `data` chunks, the second inside or outside the size in its header, or an empty one with audio
  behind it ([#860](https://github.com/Sohex/musefs/issues/860)). They count
  as `unparseable`, and the log says `damaged file` and why.

- **The scan's read counters** (`musefs_scan_bytes_total` and the number of reads) counted nothing
  for an M4A. They count every read now, of refused files too.

- **A disk error while scanning an M4A** is reported as one, as for the other formats, and no
  longer as an `unparseable` file. And an MP3 or Ogg file that is cut short while a scan reads
  it counts as changed while it was read, not as a disk error. The next scan reads it.

- **Tags behind the audio of a WAV over 64 MiB are read.** A scan now seeks past the audio
  of a WAV of any size. Before, it read up to 64 MiB of each.

- **An M4A whose last `moov` box, or an `ftyp` at the end of the file, leaves its size open is
  served whole.** Such a box runs to the end, and took in what musefs writes after it.

- **`scan` refuses a file that the mount could not open**
  ([#870](https://github.com/Sohex/musefs/issues/870)): one with over 4,096 tags, binary
  tags or pictures, with FLAC tags that only just do not fit, or, for an MP3 or a WAV,
  with more than fits in one ID3 tag. It was stored without a word, and every open of it
  failed. The limits are
  [listed](architecture/store.md#what-one-track-can-hold).

- **A file whose other hard link is removed keeps serving**
  ([#830](https://github.com/Sohex/musefs/issues/830)). ctime is part of the
  freshness stamp, and removing a link or a `chmod` moves it without touching the
  bytes, so every `getattr`, `open` and read failed with `EIO` until a
  `revalidate`: a hard-linked library lost each file as its download was deleted.
  Where size, mtime and inode still agree, a resolve now probes the file once and
  serves it if its fingerprint is the stored one, the proof `revalidate` already
  keeps `content_version` by. A held handle recovers the same way. The stamp it
  vouched for is kept in the cached layout (`ResolvedFile::stamp`, beside the new
  `row_stamp`); the store is not written. A row with no fingerprint is still
  refused.

- **`scan` no longer stores the Lidarr plugin's ownership marker**
  ([#829](https://github.com/Sohex/musefs/issues/829)). The plugin deletes rows by
  its `musefs_lidarr_managed` tag, which is served like any other. A file copied
  out of a mount carried it, so scanning the copy made its row look like the
  plugin's, and a Lidarr album delete removed it.

- **Scans and prunes keep what another program has just written**
  ([#841](https://github.com/Sohex/musefs/issues/841),
  [#842](https://github.com/Sohex/musefs/issues/842)). What to do was decided
  from a read made earlier, in places minutes earlier, and not looked at again.
  - A plain `scan` read the known paths once, at the start. A track added since then
    was overwritten with the file's own tags. Its batches now run under
    `WritePolicy::Add`, which leaves a row that is there alone and counts it as
    already present. Its progress event is the new `ScanProgress::Left`.
  - `revalidate` could insert the row of a track deleted while its file was read. It
    now updates rows and never inserts one.
  - Move recovery gave a row to the file at the new path even if the old file had come
    back during the full hash. It looks at the old path again after the hash.
  - A prune deleted by id. `Db::delete_track_if` replaces `delete_track`: under the
    write lock it asks for the reason again, and deletes the row only as it was
    read, `content_version` and inode included. That is as it was when the pass
    began, before any file was probed.
  - `revalidate` and `scan --force` could put the size and offsets of an older file
    back, if another scan stored a newer one while they waited to write. The mount then
    refused the file. A scan could also give the track and tags of a moved file to
    another that had just taken its place, and `scan --force` could write the tags of a
    file that was no longer there over edited ones. All look at the file again with the
    lock held, store nothing of one that was replaced, and count it as changed while it
    was read.

- **`--follow-symlinks` updates every track of a file with several names.** The walk
  yields a file once by its inode, also where two hard links each have a track from a
  scan without the flag. `revalidate` and `scan --force` left the others with the old
  size and offsets. The walk still adds one track for a new file. It adds none for
  another name of a file that has a track, which it did if the folder listed that name
  first.

- **A scan no longer aborts with `database is locked`** when something else writes at
  the wrong moment ([#855](https://github.com/Sohex/musefs/issues/855)). Its
  batches began with a read in a deferred transaction, which SQLite refuses its first
  write if another connection has committed since (`SQLITE_BUSY_SNAPSHOT`), without
  the busy timeout. All transactions of `musefs-db` that write now begin with
  `BEGIN IMMEDIATE`.

- **`revalidate --prune --follow-symlinks` deletes nothing outside its target**
  ([#840](https://github.com/Sohex/musefs/issues/840)). The tracks of
  missing files were held to the target, those of files musefs does not serve were not.

- **`revalidate` takes a target inside another one as covered by it**
  ([#854](https://github.com/Sohex/musefs/issues/854)), and says so. Taken in
  turn, the inner one could be refused with "Nothing was deleted" and its tracks
  deleted with the outer one. The dry run counted its updates twice. The outer target's
  pass gets the inner ones as `ScanOptions::nested`, and walks those it does not get to
  by itself, behind a folder that cannot be listed. If an inner folder has none of its
  stored files left, its tracks are kept and reported unless `--confirm` is given.
  `preview_prune` takes a `Previewed` in place of a set of paths to leave out, so that
  a dry run over roots that links connect counts each update once.

- **`revalidate --prune` does nothing while one of its targets is missing.** It did those
  named before it. If the missing one was a drive inside one of them, its tracks were
  deleted with `--recursive`. A target that is a link is resolved once
  (`ScanOptions::root_resolved`), and no longer again when its turn comes.

- **A FIFO in place of a backing file hangs neither a scan nor a mount.** One that took the
  file's place between the look at it and the open was waited for, in a scan with the
  store locked. All backing files are opened by `open_backing` now, which does not wait.

- **A prune does not take a file that it cannot look at for a sign that a drive is
  there**, nor a folder or a link in its place. A file missing below a folder that has
  become a link takes `--confirm`, also if that happens during the prune, and a dead link in
  place of a file keeps its track. With one file gone and all others out of reach, as in a folder without
  permissions, `revalidate --prune` deleted the track of the first. It is refused now,
  as when all are gone. `prune_missing` raises `LibraryMissing`.

- **`revalidate --prune` does not take hidden files for a sign that a drive is there.** A
  `.DS_Store` left in a drive's folder was enough for its tracks to be deleted. A name
  that begins with a dot still counts if a stored file is there, as in
  `...And Justice for All`.

- **`revalidate --prune` of single files no longer reads the whole store for each one**,
  as `beet musefs --revalidate` with a query gives them. It looks for unused pictures
  after such a target only if it deleted something.

- **`scan` and `revalidate` of single files no longer read the whole store for
  each one.** Every target loaded each stored path (`scan`) or each full row and
  the set of tracks with structural blocks (`revalidate`), so a run cost targets
  times tracks. The Picard and Lidarr plugins pass each file they sync as its own
  target and give up after 120 seconds. A file target now reads its one row with
  `get_track_by_path`, and the new `Db::has_structural_blocks` answers the
  backfill question for it. `--prune` still reads the store once per target.

- **A FLAC or Ogg file over 64 MiB is no longer stored with its audio cut
  short.** The bounded probe widened at most eight times, each to exactly what
  the format asked for, then fell back to probing the whole buffer up to the
  64 MiB ceiling. FLAC asks for the end of the next block header or body, so
  each large block past the first window cost two widenings, and four or five
  cover images exhausted them. `flac::locate_audio` and `ogg::locate_audio` take
  the audio end from the buffer's length, so a file over the ceiling was stored
  with its audio ending there, and the resolve check still passed: a 100 MiB
  FLAC with five 100 KiB pictures stored an audio length of 66,596,802 bytes
  instead of 104,345,538, and the mount served it truncated. The same fallback
  ran the chained-Ogg check ([#722](https://github.com/Sohex/musefs/issues/722))
  on the buffer's tail rather than the file's final page, and refused a chain
  as unparseable rather than unsupported, which `revalidate --prune` cannot act
  on.

  Each widening now reads what the format asks for but at least double the
  window, and only the bytes the window lacks, up to the ceiling. That bounds
  the loop, so the dispatch always runs over every byte up to the ceiling
  against the real file length, and the fallback is gone: over the same prefix
  it could only agree, or mistake the prefix's end for the file's.

  Nothing else about a row stored that way asks for a re-probe, so `revalidate`
  now re-probes a FLAC or Ogg row for a file over the ceiling whose stored audio
  stops more than 128 bytes short of the file. No correct probe of those
  formats leaves out more than an ID3v1 trailer, so a correct row never matches,
  and a re-probed one stops matching. The re-probe refreshes the bounds and
  leaves curated tags and art alone. MP3 is left out, since its bounds may
  legitimately exclude more.

- **After a refresh, the mount serves nothing old.** Found by reviews of the finished
  branch and by a new harness, `musefs-fuse/tests/coherence.rs`, which edits a mounted
  library at random and compares every read with a second musefs.
  - **An inode belonged to a path, not a track**
    ([#836](https://github.com/Sohex/musefs/issues/836),
    [#778](https://github.com/Sohex/musefs/issues/778)). When a refresh changed which
    track wins a name collision, or two tracks traded names, the inode went with the name.
    A file held open then read the other track under the same inode, with the kernel's
    pages of both, and `stat` could report the previous size until the attribute timeout.
    Files now have the inode of their track, and the refresh has the kernel drop the
    names that changed hands with `inval_entry`. The incremental refresh looks only at the
    tracks it re-inserted, a full rebuild at all of them.
  - **A read during a refresh could make old pages permanent**
    ([#838](https://github.com/Sohex/musefs/issues/838)). Open handles re-resolve when a
    generation counter moves, and it moved after the kernel had been told to drop its
    pages. A page read again in between came from the old layout, and nothing dropped it a
    second time. Handles now go by a counter of their own that moves first.
    `musefs_refresh_generation` still moves when the refresh is over.
  - **Without `--keep-cache`, nothing was invalidated at all**
    ([#839](https://github.com/Sohex/musefs/issues/839)). That was right for files opened
    afterwards and not for those that stayed open, whose pages the kernel keeps.
  - **A held directory could bring an old name back**
    ([#866](https://github.com/Sohex/musefs/issues/866)). `readdirplus` over a listing
    from before a refresh sent its entries with the full lifetime. An entry that the
    current tree does not have is now sent with none.
  - **On FreeBSD, `--keep-cache` is off by default**, and the kernel then caches no file
    contents. It ignores `inval_inode` once the entry's lifetime has passed, a second by
    default, so a retag of the same length could go on being served with the old header.
    Folders are listed without a handle there, because a process that has a folder open got
    its old listing when it opened it again.
  - A name that is gone is dropped by the refresh, and no longer lingers until its lifetime
    ends. On a case-insensitive mount, a name looked up in another case than the listed one
    is never cached, because no notification would name it.
  - A file that is open when `--skip-on-missing` hides its track stays readable. Its size
    could no longer be asked for, so reads failed with `ENOENT` as soon as the kernel had
    dropped what it knew. The refresh also reports it when it changes or is deleted.
  - Two reads of one handle during a refresh could leave the old layout in place under the
    new generation, to be served until the next refresh. The two are now one value.
  - A rebuild after a refresh that was cut short by a panic reports every track, since the
    one before it may have recorded changes without reporting them. And a refresh that was
    cut short while it reported is finished by the next one. The tree was changed by then,
    so comparing again found nothing, and names that were gone stayed in the kernel's cache.
  - A handle kept the file it had opened when the row was given another. Where inodes are
    recorded its reads fail until it is closed, as they should. Where they are not, a file
    that replaced another with the same size and times was taken for it, and the old one's
    audio was served behind the new header. The handle now compares the file it has open
    with the one that the row names, and fails if they are two.
  - The incremental refresh could leave a wrong name in the tree, in two ways, until a full
    rebuild. A track that was listed as `X (2)` for a collision and retagged to be called
    that was taken not to have moved. And a rank that two new tracks got for colliding with
    each other could be what a later track was called, which has to make way for it.
  - A track with an id outside of the range that inodes are made from, which no store hands
    out by itself, lost its inode when `--skip-on-missing` hid it.
  - A change log that was emptied from outside is a gap whatever the watermark is. After
    one full rebuild over an empty log the watermark was 0, and a second emptying was
    taken for no change.

- **A scan that finds changed bytes always says so**
  ([#837](https://github.com/Sohex/musefs/issues/837)). Weaker evidence outranked
  stronger in three places:
  - `tracks_geometry_au` left `content_version` alone when either checksum was unchanged,
    so an equal fingerprint, which samples the audio, outranked a different full hash. It
    now bumps for any checksum that differs from the stored one of its kind, and a changed
    ctime is excused only by the best checksum the row had. A fingerprint does not excuse
    it when the same scan computes the row's first full hash: that was left out, and a
    rewrite between the samples went on being served from the kernel's cache.
  - `records_same_bytes` kept a full hash when the stamp agreed, even beside a new
    fingerprint that did not. A later `--checksum full` pass then skipped the row as
    complete.
  - An open handle dropped its read-ahead only when the stamp changed. It now goes by the
    checksums as well.

  The fingerprint also takes in what a served header copies from the file's own: what
  stands before the audio of a WAV or an Ogg, and an M4A's `ftyp` and `moov`. A WAV whose
  sample rate changed kept its fingerprint.

- **A change in how tags are read no longer changes the fingerprint of a file**
  ([#949](https://github.com/Sohex/musefs/issues/949)). It was a hash of the tags and
  pictures as musefs read them. A later version that reads some tag in another way would not
  have recognised such a file after a move, nor served it after a `chmod`. It is now a hash of
  the bytes they are in ([what exactly](architecture/store.md#the-external-writer-contract)). No release had the
  problem, and this upgrade clears the fingerprints as it is. A FLAC, an MP3 or a WAV that
  is moved and also rewritten with the same tags in other bytes is no longer recognised,
  even if its audio stays in its place. For Ogg and M4A that has been so since #837.

- **A served M4A no longer carries the file's QuickTime keyed metadata beside
  the store's tags** ([#771](https://github.com/Sohex/musefs/issues/771)). Synthesis
  rebuilt `moov/udta` from the store but copied every other `moov` child
  verbatim, so a `meta` with the `mdta` handler at the movie level, or inside a
  kept `trak` or its `mdia`, survived beside the regenerated iTunes tags. After
  an `artist` edit the served file carried the store's `©ART` and the original
  keyed `artist` at once, and which one a player showed depended on the player.
  `synthesize_layout` now drops those three, the places the QuickTime File
  Format allows and the scan reads; a `meta` under any other handler, or nested
  deeper, passes through. The walk is the reader's own lenient one, so what is
  dropped is exactly what was ingested. The shrunk `mdia`, `trak` and `moov` are
  re-emitted in the header width they were written with before the new `moov`
  size is summed, so the chunk-offset delta comes from the final layout.
  `fuzz_check::assert_mp4_single_metadata_system` checks it from the mp4 fuzz
  target and a property test.

- **An empty boolean environment variable reads as unset.**
  `MUSEFS_QUIET= musefs scan …` exited `2`: clap hands a flag's variable to its
  parser even when it is set to the empty string, and the boolean parser refuses
  it. The same held for `MUSEFS_SKIP_ON_MISSING`, `MUSEFS_READ_AHEAD_PREFETCH`,
  `MUSEFS_KEEP_CACHE`, `MUSEFS_TRUST_BACKING_MTIME`, `MUSEFS_CASE_INSENSITIVE`,
  `MUSEFS_ALLOW_OTHER`, `MUSEFS_EXPOSE_METRICS`, `MUSEFS_FORCE`,
  `MUSEFS_FOLLOW_SYMLINKS`, `MUSEFS_PRUNE` and `MUSEFS_YES`. An empty value is
  how a systemd unit or an env file blanks a variable, and the retired-variable
  check already read it as unset. The new `musefs_cli::parse`, which the binary
  calls in place of `Cli::parse`, drops the environment source of every boolean
  flag whose variable is set but empty, so the flag keeps its default. A
  non-empty value that is not a boolean is still a usage error, and string flags
  are left alone, since an empty value can be a real one there.

- **A WAV whose waveform is a `LIST('wavl')` is refused by name**
  ([#769](https://github.com/Sohex/musefs/issues/769)). RIFF also lets a WAVE
  store its waveform as a `LIST('wavl')` of `data` and `slnt` chunks instead of
  one top-level `data`, and the scan skipped such a file as unparseable. No
  mainstream decoder plays that layout (FFmpeg, libsndfile, GStreamer and sox all
  fail on it for want of a top-level `data` chunk), so serving it is not
  worthwhile: it is now counted as `unsupported`, with the reason "WAVE waveform
  stored as LIST('wavl')", on both the bounded and the over-ceiling probe paths,
  and a stored row for a WAV later rewritten that way is removable by
  `revalidate --prune`, like a chained Ogg. The WAV format page now states the
  supported surface: RIFF and RIFX, `wavl` refused, RF64/BW64 out of scope.

- **Upgrading a 1.0.0 store no longer drops long tags.** The schema step that
  made `tags.value`'s cap count bytes (version 2, shipped in 1.1.0) rebuilt the
  table at 256 KiB and filtered its refill to match, deleting every tag past it.
  1.0.0's character-counted cap had admitted such a tag, and its read guard
  counted characters too, so it was stored and served: a multibyte lyrics tag of
  a few hundred kilobytes, for one. `musefs migrate` applies versions 2 to 4
  together and its pre-flight checks rows only against version 4, which would
  have kept the row, so the loss went unreported and survived only in the
  snapshot. Since no step applies while a gated one is pending
  ([#749](https://github.com/Sohex/musefs/issues/749)), version 2 now only ever
  runs inside `migrate` beside version 3's widening, so it rebuilds at that
  widened 16 MiB − 1 cap and a store still at version 1 keeps every tag. Stores
  already past version 2 are unaffected.

- **`musefs vacuum` no longer holds the store after being refused.** Claiming the
  store sets exclusive locking mode before it tries the lock; when another
  connection had the store open the claim failed, `vacuum` returned early, and
  the connection stayed exclusive, so its next statement locked everything else
  out ([#721](https://github.com/Sohex/musefs/issues/721)). The previous mode is
  restored on the refused path too.

- **A track deleted before the upgrade keeps its id retired.** The version 4
  rebuild left `sqlite_sequence` at the highest id still standing, so a track
  deleted from the top of the range before `musefs migrate` could have its id
  handed out again while the old `track_changes` ring still named it
  ([#678](https://github.com/Sohex/musefs/issues/678)). The sequence is now raised
  to the highest integer id that ring holds, including when every track was
  deleted. The identity check ignores `sqlite_%` tables, so a migrated store
  still compares equal to a fresh one. A ring row naming id 9223372036854775807,
  which the old ring accepted, is skipped rather than seeding the sequence at its
  maximum, where the upgraded store could not have added another track.

- **A rewrite that changes only a file's ctime invalidates its synthesized
  file.** `tracks_geometry_au` bumped `content_version` on a change of format,
  bounds, size, mtime or inode, but not ctime, so a same-size rewrite that put the
  old mtime back left the served mtime unmoved, and under `--keep-cache` the
  kernel kept serving pages from before it. A ctime change now bumps too, unless
  the content hash that was already stored, or the fingerprint if there was none, is
  written again unchanged in the same statement: that proves the bytes, so a chmod or a
  link change does not bring back the churn #757 removed. A first fingerprint proves
  nothing and does not stop the bump. `Db::upsert_track_with_checksums` writes the
  stamp and both checksums in one statement so the trigger can see both, and the
  scanner's ingest and re-probe write through it, so a `revalidate` of such a
  file bumps too.

- **Reading a hostile store row is bounded where the value is loaded**
  ([#693](https://github.com/Sohex/musefs/issues/693),
  [#758](https://github.com/Sohex/musefs/issues/758)). The reader guards decided
  from projected lengths, but `sqlite3_step` materializes every selected column
  before any guard sees the row, so a crafted 200 MB value was loaded in full
  (and a TEXT path with an early NUL passed `length()` while being loaded). Every
  `Db` connection now sets `SQLITE_LIMIT_LENGTH` to `limits::MAX_ROW_BYTES`
  (16 MiB + 1117 bytes, the widest record a schema-valid row makes), so SQLite
  refuses a value past it with `SQLITE_TOOBIG` as the row is stepped. A store
  still behind a gated upgrade gets no limit until `apply` has run, so the
  pre-flight can report an oversized legacy row. The `backing_path` projections
  check `typeof` before `length()`, so a path over its cap or not stored as a
  BLOB is refused (`DbError::WrongStorageClass`) without being loaded; measured,
  a path read now stays under 3 MiB of SQLite memory against a 12 MiB hostile
  path.

- **`musefs migrate --repair` is less destructive and all-or-nothing**
  ([#705](https://github.com/Sohex/musefs/issues/705),
  [#761](https://github.com/Sohex/musefs/issues/761)). A picture link to an art row
  with a non-canonical digest now moves onto a correctly filed row holding
  byte-identical data (`Rejections::relinked`) instead of being deleted with it.
  The same path stored as both TEXT and BLOB, which the rebuild's cast makes
  collide, is reported as a duplicate with both ids (`Rejections::duplicates`);
  `--repair` keeps the row carrying tags or picture links (the older one when
  neither does) and refuses with `DbError::AmbiguousDuplicatePath` when both do,
  where it used to keep whichever the probe inserted first. And `repair` now only
  plans: `apply` carries the deletes out inside the migration's own transaction,
  so an upgrade that fails, on a full disk say, rolls them back too.

  `migrate`'s output follows. Before the upgrade it says how many rows the
  upgrade will delete, and only once the upgrade has succeeded does it report
  them deleted, with the picture links moved onto identical art. The pre-flight
  names each path stored twice, with both track ids and the one `--repair`
  keeps, and refuses one with tags or picture links on both rows before the
  snapshot is taken, where the refusal used to come after it and the snapshot's
  file then blocked the rerun; `DuplicatePath` and
  `DbError::AmbiguousDuplicatePath` carry the path for that. A failed upgrade
  says where the snapshot is, and whether the store was rolled back.

- **`musefs migrate` leaves a store or a snapshot that opens, whatever it finds**
  ([#849](https://github.com/Sohex/musefs/issues/849),
  [#850](https://github.com/Sohex/musefs/issues/850),
  [#851](https://github.com/Sohex/musefs/issues/851),
  [#852](https://github.com/Sohex/musefs/issues/852),
  [#853](https://github.com/Sohex/musefs/issues/853),
  [#872](https://github.com/Sohex/musefs/issues/872)).
  - Nothing is deleted by name. `PendingMigration::partial_snapshots` lists what looks
    like an interrupted snapshot, and replaces `clear_partial_snapshots`, which deleted
    it: with the right `--snapshot`, the store itself or a snapshot still being written.
  - `PendingMigration::check_snapshot_destination` refuses a name that ends as SQLite's
    side files do, since SQLite deletes those of any database by name, and a name that has side files of another store
    beside it, which SQLite would replay into the snapshot.
  - `PendingMigration::rehearse` runs the real steps, and the repair, on a temporary copy
    without the image bytes, before the snapshot. What the row check could not name used
    to fail after it, and the snapshot then blocked the rerun.
  - The identity check is part of the upgrade's transaction. It ran after the commit, so
    a store with a foreign table ended up at a version that neither this build nor 1.3.0
    opens. A second `migrate` said "nothing to migrate" about it; now it opens the store.
  - What is not musefs's is refused under the write lock before the repair and the first
    step, and by `PendingMigration::check_ours` before anything is reported: any object it
    does not make, a trigger or an index that is not as it makes it, or a column more. The
    rebuild dropped an index, a trigger or a column without a word, and a trigger could
    delete the links of a picture that a repair corrected. The text of a table is not
    compared, since the released version 2 has another cap on a tag.
  - The identity check left out names `LIKE 'sqlite_%'`, where `_` stands for any
    character. A table named `sqliteMetadata` with a cascade from `tracks` passed, and was
    emptied. It is a `GLOB` now.
  - `Db::open` checks the version, the schema and the foreign keys before it sets the journal
    mode, which stays with the file. A database that it refused was left in WAL mode, and so
    was one whose upgrade failed.
  - `Db::open_existing` makes no store, and refuses an empty database with
    `DbError::EmptyStore`, as `Db::open_readonly` does.
  - A repair corrects a picture's digest and length (`Rejections::refiled`), also where the
    new schema would take the row, since it cannot tell that the digest is of other bytes
    (`Rejections::mislabelled`). So none is deleted for its digest. A link that moves to
    another row keeps its own type and dimensions, as it moves after V4 has put those on
    the link. `Rejections::deleted` counts what goes, and the report before the question
    says how many rows are deleted, corrected and moved.
  - `PendingMigration::repair` claims the store, since its plan names rows by number.
  - The space beside the store is looked up beside the file itself when `--db` is a link.
  - `art_reject_replace` compares the bytes as well as the digest.

- **An MP3 that begins with more than one ID3v2 tag scans**
  ([#767](https://github.com/Sohex/musefs/issues/767)). `mp3::locate_audio` and
  its bounded twin called `id3v2::total_len` once, so `[ID3][ID3][MPEG…]` stepped
  over the first tag and demanded a frame sync at the start of the second,
  refusing the file as `NotMp3`, although `id3v2::leading_tags_len` already walked
  such a run for FLAC. Both locators now step over the whole leading run; the
  bounded one waits for the bytes that show the run has ended, so a window cut
  inside a second tag's `ID3` widens instead of refusing.

- **An appended ID3v2 tag is no longer served as audio, and is ingested**
  ([#768](https://github.com/Sohex/musefs/issues/768)). ID3v2.4 lets a tag follow
  the audio, requires it to carry a `3DI` footer, and lets a file carry tags at
  both ends. musefs stepped over only a leading tag and a trailing ID3v1, so an
  appended tag was stored as audio and served as audio, and its metadata never
  reached the store; a file tagged at both ends served fresh metadata at the
  front and the stale original at the end, where a v2.4 reader is told to look.
  `mp3::locate_trailer` now walks back from the end of the file: a tag counts only
  when its footer validates (`3DI`, version 4, the footer flag, a synchsafe size)
  and matches the header its size points back to, up to 64 appended tags, with
  one ID3v1 trailer allowed on either side of them and only tags after the frame
  sync counted. The scan reads exactly the declared extents from the tail, within
  the 64 MiB probe ceiling, and never the MPEG payload. Every tag at either end is
  parsed within its own extent and merged in file order as ID3v2.4 §5 and §3.2
  specify: a later tag replaces what came before unless its extended header sets
  the update flag, in which case only the frames the ID3v2.4 frames document
  calls unique override (text, `TXXX`, `COMM` and `USLT` by store key; `POPM` by
  rating and play count together; `APIC` by description; binary frames by their
  own rules). A tag that cannot be read whole contributes what can be and
  discards nothing.
  ID3v2.3 has no update flag, but its §4.19 makes every later tag an update of
  the one before, so a later v2.2 or v2.3 tag now overrides only the frames it
  carries and keeps everything else, where the scan used to read only the first
  tag. `SEEK` frames are not
  followed, and APEv2 tags remain out of scope.

- **Every format was audited against its specification**, and what differed is fixed.
  - **ID3v2.3 dates** ([#814](https://github.com/Sohex/musefs/issues/814)). `TYER`, `TDAT` and `TIME` were stored under their own
    ids, so `$date` was empty for a v2.3 file and an edit to `date` was served as a
    `TDRC` beside the old `TYER`. A tag's v2.3 dates are now merged into the `TDRC` they
    amount to before it is stored (`mp3/legacy.rs`), and `TORY` into `TDOR`. Rows an
    earlier scan stored are converted the same way when served, unless the track has a
    `date`. `TRDA` and `TSIZ` are dropped.
  - **ID3 tags musefs passed over whole** ([#815](https://github.com/Sohex/musefs/issues/815)). The allocation guard refused a tag
    for unsynchronisation, a v2.3 extended header, any frame flag, or a `CHAP`, `CTOC`
    or malformed frame, and the `id3` crate gave up a tag at the first frame it could
    not decode. musefs now walks the frames itself (`mp3/walk.rs`), undoes what the
    flags did, and gives the crate one frame at a time. A frame that is encrypted,
    compressed or undecodable is left out alone. v2.4 frame sizes written as plain
    numbers, as iTunes did, are read. Chapters are kept, with the frames inside them
    rewritten for v2.4 and their byte offsets marked as not given.
  - **One bad comment or picture** ([#816](https://github.com/Sohex/musefs/issues/816)). A comment that was not UTF-8 emptied a
    FLAC's or Ogg's whole tag list, and one malformed `PICTURE` block lost every
    picture. Each is now skipped by itself. A scan logs one line for a file it read
    only in part, saying what is missing, and counts them in a `stored with problems`
    summary; it is not a failure.
  - **Frames that do not belong in the served ID3 tag** ([#817](https://github.com/Sohex/musefs/issues/817)). `ASPI`, `SEEK` and
    `RBUF`, which count bytes in the original file, and `RVAD` and `EQUA`, which v2.4
    does not define, were copied into it. They are dropped, from existing stores too.
    `IPLS` is served as `TIPL`, and `TIPL`/`TMCL` are kept as they are instead of being
    split into text values that lost which role went with which name.
  - **Genre references** ([#824](https://github.com/Sohex/musefs/issues/824)): `(17)`, `17`, `(4)Eurodisco`, `RX` and `CR` are
    stored as names, from a table of our own of all 192.
  - **MPEG headers** ([#826](https://github.com/Sohex/musefs/issues/826)). Any two bytes of sync passed for MP3 audio, so an ADTS
    file named `.mp3` was served behind an ID3 tag. The first header may now hold no
    reserved value, and ADTS is refused as `unsupported`.
  - **WAV** ([#818](https://github.com/Sohex/musefs/issues/818), [#820](https://github.com/Sohex/musefs/issues/820)). A `fmt ` chunk after `data` scanned and then failed
    every read, and is refused by the scan. `INFO` text that is not UTF-8 is decoded as
    Windows-1252, unless a `CSET` chunk names another code page, in which case it is
    left out and logged; it ends at its first NUL. `ICOP` is read and written, and
    `IPRT` read where there is no `ITRK`. RF64 and BW64 are refused by name.
  - **Ogg** ([#819](https://github.com/Sohex/musefs/issues/819)). A file whose audio begins on the page that ends its headers lost
    that audio, and is refused as `unsupported`. In Ogg FLAC the comment packet follows
    the mapping packet, a page on which no `OpusTags` packet ends has the granule
    position −1, and data after the comments of an `OpusTags` packet is kept when it
    is marked so.
  - **M4A metadata** ([#821](https://github.com/Sohex/musefs/issues/821)). The `ilst` was looked for in the first `udta` only.
    Every one is searched, and `gnre`, `cprt`, classic QuickTime text atoms and the ISO
    `cprt` box are read. `copyright` is written as the `cprt` atom rather than a
    freeform that players do not show. `ilst` text typed as UTF-16 was read as UTF-8,
    which gave letters with NULs between them. Text and covers that cannot be read are
    logged.
  - **M4A offsets** ([#822](https://github.com/Sohex/musefs/issues/822), [#823](https://github.com/Sohex/musefs/issues/823)). Synthesis moved only the chunk offsets. A
    `saio` box's are moved too, and a file with an `iloc` box that places items by file
    offset, or with a track whose samples are in another file or an `imda` box, is
    refused. Refusals for fragments, several `mdat` boxes and a missing `ftyp` say so.
    These, and a track layout musefs does not serve, count as `unsupported` rather
    than `unparseable`.
  - **FLAC keys** ([#825](https://github.com/Sohex/musefs/issues/825)). FLAC allows `~` in a field name where Vorbis does not; a
    key with one was dropped from FLAC files.

- **A FLAC's leading-ID3 fallback reads every tag in front of the `fLaC` marker**
  ([#773](https://github.com/Sohex/musefs/issues/773)). Text and pictures that
  only the second or a later tag carried were missed. The run is now merged as an
  MP3's is, and an ID3 comment or lyrics frame with a language but no descriptor
  becomes the FLAC's `comment` or `lyrics`: it was stored as `id3:COMM:eng:`,
  beside any `COMMENT` the FLAC had of its own.

- **A WAV's INFO tags are read wherever they stand**
  ([#775](https://github.com/Sohex/musefs/issues/775)). A `LIST` of another type
  before the INFO one, such as cue labels, hid it, and only the first of several
  INFO lists was read. They are now merged, a later list replacing the keys it
  carries.

- **A tag value its built-in field cannot hold is no longer dropped**
  ([#774](https://github.com/Sohex/musefs/issues/774),
  [#776](https://github.com/Sohex/musefs/issues/776)). It is served as a custom tag
  of the same name (`TXXX` in MP3 and WAV, `----` in M4A): a second `rating` or one
  that is not 0–255, a `playcount` with no rating, a second MusicBrainz track id,
  a `bpm` of `119.98`, a `tracknumber` of `A3`. A `bpm` over 65535 was cut down to
  its low bytes. Keys in the store are unchanged. Keys differing only in case,
  such as `TITLE` beside `title`, now share one field instead of making two.

- **An MP3 or WAV with several values in one custom tag or comment can be read**.
  Picard writes a track with two artists so (`MusicBrainz Artist Id`). The scan
  stored them as one value with a NUL inside, and every read of the file then
  failed with an I/O error. Each is now its own row, and a store that already
  holds such a value serves it correctly without a rescan. Several values of one
  custom key are written as one frame: they were one frame each, of which readers
  keep only one.

- **A custom tag with no name in an MP3 or WAV is kept**, under the key
  `id3:TXXX:`. It was silently dropped.

- **A crafted MP3, FLAC or WAV can no longer stall a scan** with a very large
  number of tag entries: under 1 MiB of ID3 frames took 17 seconds, and the time
  grew with the square of the size. An ID3 tag of more than 4,096 frames is
  skipped.

- **A file with several ID3 tags loses no values it should keep.** A later tag that
  does not decode no longer erases the one before it, and a later custom tag
  (`TXXX`) no longer removes the rating, play count, title or MusicBrainz track id
  held by a built-in frame of the same name. A blank frame in a later tag now
  clears the earlier value, as ID3 says it should; so does a blank in a later WAV
  INFO list, as in ffmpeg.

- **`migrate --revalidate` no longer reports a revalidate it did not finish as
  done.** It exits `2` when tracks are left not re-probed, as when the library is
  not mounted; it exited `0`. Run again on the upgraded store, it does the
  revalidate still owed; it did nothing.

- **A track's id cannot be changed through `rowid`**, the other name SQLite gives
  it. The refusal covered only `id`.

- **Two keys for one ID3 frame no longer lose a value.** `title` beside `TIT2`, or
  `comment` beside `id3:COMM:XXX:`, were written as two frames, of which readers
  keep one. They now share it.

- **`revalidate --prune` keeps what an unmounted drive would have taken.** The prune
  deleted the tracks, and the edited tags, of every file it did not find. It now
  deletes a track only when its file is gone from a folder that still has something
  in it, and otherwise keeps it, says so and exits `2`. `--recursive` also deletes the
  tracks of folders that are gone, and `--confirm` those where only an empty folder is
  left, or one that cannot be listed. A track takes both when its folder is gone and
  the one above is empty. When every track under a target is gone it deletes nothing and exits `1`,
  unless `--confirm` is given. `musefs_common.prune_missing` does the same over a whole
  store, with `recursive` and `confirm`, and raises `LibraryMissing`.

- **Ogg and Opus files with bytes in no page can be read.** A truncated file, one
  with an ID3v1 or APE tag appended, or one damaged between two pages scanned, then
  failed with `EIO`. Those bytes are now served as they are. An M4A whose
  chunk-offset table is missing or overruns its box is refused at scan instead of
  at each open, and `revalidate --prune` removes one already stored.

- **A tag whose name has a control character is kept**, with a space in its place.
  It was dropped without a word. `scan --force` picks it up, replacing the tags in
  the store with the files' own.

- **A row put back under a track id used before is served afresh.** Its
  `content_version` started again from 0, and could match what a mount had cached.

- **A track replaced with `INSERT OR REPLACE` leaves a running mount.** The mount
  kept listing the old row beside the new one. The same statement can no longer
  put other bytes under an existing art id.

- **Comments and lyrics with a NUL language are scanned.** Some taggers write one,
  and the frame was dropped. Rescan with `scan --force` to pick them up, which
  replaces the tags in the store with the files' own.

- **A built-in tag names the path ahead of a custom one of the same name.** With a
  `TXXX` named `TITLE` beside the real title, `$title` took the custom value. WAV's
  `INFO` chunk took it too.

- **The published crates carry their license.** None of the six `.crate` files
  included the MIT `LICENSE`, whose notice has to travel with the code; each
  crate now ships it, through a `LICENSE` symlink to the workspace root's, which
  cargo packages as the file's contents. `musefs-db`, `musefs-format`,
  `musefs-core`, `musefs-fuse` and `musefs-cli` gained a `readme`, the four
  library crates keywords and categories, and `musefs-db`, `musefs-format` and
  `musefs-core` crate-level docs, so their crates.io and docs.rs pages are no
  longer blank.

- **A release can pass its gate after a re-run.** The release workflow's gate
  discards check-runs that started before the release run did, so a green run
  from the earlier push to `main` cannot stand in for the tag's own legs. It
  took that cutoff from the run's `run_started_at`, which GitHub documents as
  resetting on every re-run attempt: re-running CI's failed jobs and then the
  release moved the cutoff past the check-runs that re-run had just produced,
  and the gate timed out after 45 minutes. It now uses the run's `created_at`,
  which stays at the tag push; the retry procedure in
  [Releasing](contributing/releasing.md) says to re-run CI first.

- **`fuser` 0.23, jemalloc 5.4** and a refresh of every other dependency, which
  also drops the unmaintained `paste` (RUSTSEC-2024-0436). An unmount no longer
  risks detaching an unrelated filesystem mounted at the same path afterwards.
  From 0.23 on, Linux may send the parts of one large direct read (`O_DIRECT`) at once
  (`FUSE_ASYNC_DIO`). `musefs-latencyfs` moves with it. `macos-no-mount` is gone, and macFUSE is
  told to ignore case when musefs does (`--case-insensitive`).

- **The bundled SQLite is now 3.55.0.** `rusqlite` 0.44 brings in the fix for
  RUSTSEC-2026-0459 (CVE-2026-119375), where opening a crafted store beside a
  crafted `-wal` file could return stale process memory. `rustix` 1.1.7 clears
  RUSTSEC-2026-0486, in functions musefs does not call.

- **The `bitmaps` advisories are cleared.** `imbl` 7.0.2 depends on
  `imbl-sized-chunks` 0.2.0, which no longer uses `bitmaps`, so
  RUSTSEC-2026-0247 (unmaintained) and RUSTSEC-2025-0167 (unsound, and
  unreachable from musefs) no longer apply; their ignores are removed from
  `deny.toml` and `.cargo/audit.toml`, where a leftover would have failed
  `cargo deny`'s `advisory-not-detected` check. Both lockfiles changed only
  those three crates.

- **An open file no longer serves read-ahead cached before a backing rewrite**
  once the row is restamped. A handle's read-ahead windows are keyed by backing
  offset alone, and a read's post-read check validates the held descriptor
  against the stamp its layout names. After an in-place rewrite of the backing
  file (same inode), reads correctly failed with `BackingChanged`; but once
  `musefs revalidate` or `scan --force` restamped the row, the handle re-resolved,
  its descriptor matched the new stamp, and a read landing in a window cached
  before the rewrite served those old bytes behind the new header — a file that
  matched neither version, and with `--keep-cache` the `content_version` bump sent
  the kernel straight to it. A handle publishing a layout resolved against a
  different stamp now bumps its epoch (refusing a prefetch dispatched before the
  rewrite), drops and uncharges its cached windows, and resets its prefetch
  watermark, in that order, before the new layout is served. A re-tag, which
  keeps the stamp, keeps the windows. The bug predates 2.0.0. The rule #682
  settled, that a detected backing change outranks the read's own error, is now
  pinned on both read paths too.

- **`--follow-symlinks` judges a link by the file it points at**
  ([#766](https://github.com/Sohex/musefs/issues/766)). The walk checked the
  extension of the link's own name, but the worker canonicalized the path and
  the probe dispatched on the target's: two namespaces for one decision. A
  recursive scan therefore skipped `track -> song.flac` and
  `notes.txt -> song.flac`, while the same link passed as the scan root was
  ingested because the root is canonicalized before its extension is checked;
  `song.flac -> notes` passed discovery only to fail at probe. The walk now
  resolves each link it follows once, to its canonical path, and carries that
  path onward: the target decides eligibility and the skip bucket, a followed
  directory is descended by its resolved path, and dedup, the already-present
  check, `revalidate` and the probe all use the resolved path, which is what is
  stored. Nothing downstream resolves it again, so #684's single resolution
  still holds. A link that cannot be resolved (dangling, looping, or retargeted
  away mid-walk) counts as a `symlink` walk error.

- **Re-probing an unchanged file no longer moves its served mtime**
  ([#757](https://github.com/Sohex/musefs/issues/757)). A synthesized file's
  modification time follows two values a re-probe wrote whether or not anything
  had changed. Its whole second follows the row's `updated_at`, which every
  re-probe stamped with the current time. Its nanoseconds follow
  `content_version` ([#725](https://github.com/Sohex/musefs/issues/725)), which
  every FLAC re-probe bumped by deleting and
  re-inserting the track's `STREAMINFO`/`SEEKTABLE` rows. A revalidate over
  unchanged files, to raise the checksum tier say, made every file look modified
  to rsync, Syncthing and backup tools. `updated_at` is now moved only by the triggers
  that bump `content_version`, never by the re-probe itself, and a byte-identical block
  set is left alone. So a chmod or a move of the backing file, which rewrite the row and
  change nothing that is served, leave the served mtime alone too. Any real difference,
  down to one byte or a swapped ordinal, still records a change.

- **A revalidate no longer keeps a `content_hash` its row cannot vouch for.**
  Deciding whether an uncomputed checksum may be kept compared the stored stamp
  with the live file the way serving does, where an unrecorded inode matches
  any. That is too weak to prove the bytes are unchanged. Every row an upgraded
  store starts with has no inode, and a hash a pre-#689 rescan left stale would
  have survived the first revalidate and been treated as current from then on.
  Such a row's uncomputed checksums are now cleared rather than kept
  ([#689](https://github.com/Sohex/musefs/issues/689)).

  The stronger proof asks only what the probe itself could record: the stored
  and live stamps must agree on whether an inode is recorded, then on the rest.
  Requiring a recorded inode everywhere would have meant that where musefs
  records none, which no row there ever gets, a `scan --force` below the full
  tier cleared the `content_hash` a `--checksum full` pass computed, and
  `--checksum none` cleared the fingerprint too, disabling move recovery and
  re-arming the owed-revalidate warning. An upgraded row on a filesystem that
  keeps inodes still clears; an unchanged file where none is recorded keeps both
  checksums. The upgrade cleared every checksum an older musefs wrote, so the
  weaker proof there vouches for nothing stale.

- **`musefs migrate` exits `2` when the revalidate it ran counted failures**
  ([#750](https://github.com/Sohex/musefs/issues/750)). It discarded the count
  and exited `0`, so `musefs migrate --yes --revalidate && …` treated a partial
  revalidate as a clean one, while `musefs revalidate` run on its own exits `2`
  for the same result. The store upgrade has succeeded either way, and the run
  says so before exiting. `musefs_cli::run_migrate` returns the failure count.
  An explicit `--revalidate` that cannot run, because the stored tracks share
  no directory below `/`, now fails the command after the upgrade instead of
  exiting `0`. `run_migrate` also refuses `--repair` with `--no-snapshot` itself,
  rather than relying on the parser: called directly with both, it used to
  delete the refused rows without a snapshot and then panic.

- **A chained Ogg file stored by 1.3.0 no longer fails every revalidate for
  good.** 2.0.0 refuses chained Ogg at scan time, which left the rows an older
  binary stored with no way out: `revalidate` re-probed each one, was refused,
  wrote nothing, and counted it in `failed` — exiting `2` — on every run, while
  neither `scan --force` nor `--prune` (which only removed rows whose file was
  gone) could remove it. `revalidate --prune` now also deletes a row whose
  file is present but refused as unsupported, only for that refusal and only
  while the file is unchanged since; without `--prune` the run says how many
  there are. The failure breakdown gains an `unsupported` reason
  ([#747](https://github.com/Sohex/musefs/issues/747)).

- **A revalidate restores each file's own picture metadata.** The schema v4
  migration can only copy one blob's MIME type and dimensions onto every link
  to it, with FLAC's depth and colour count at 0, and said the real values
  came back on a rescan — but the revalidate `musefs migrate` offers never
  touched art, so only `scan --force`, which replaces curated tags and art,
  restored them. A revalidate now restores the MIME type, dimensions, depth
  and colours of every link whose image, picture type and description are one
  the file embeds, and leaves every other link alone
  ([#746](https://github.com/Sohex/musefs/issues/746)).

- **Metadata work can no longer grow the worker-pool queue without bound.**
  Reads were capped; `lookup`, `getattr`, `open`, `opendir` and directory
  listings queued without limit. They now pass an admission gate of 4096 jobs,
  and over it run on the submitting thread, which throttles the kernel instead
  of refusing the call; a `readdirplus` reply page ends before an entry whose
  attributes were not resolved, and the kernel asks again from there. Store
  refreshes moved to a thread of their own. The new
  `musefs_pool_over_cap_total` counter shows when the cap is met.
  ([#694](https://github.com/Sohex/musefs/issues/694))

- **A directory listed without a handle can no longer repeat or skip entries
  when the library changes mid-listing**
  ([#695](https://github.com/Sohex/musefs/issues/695)). Past the 1,024
  directory-handle cap, which a parallel walker over a large mount routinely
  reaches, each `readdir` page was rebuilt from whatever tree was current and
  resumed at a plain index. A store change landing between two pages shifted
  the entries under that index, so one enumeration could return an entry twice
  or miss one. The first page of such an enumeration now pins its listing and
  tags the cookies it returns with that generation, so every later page reads
  the same listing. Up to 64 listings stay pinned. One evicted before its
  enumeration finishes is rebuilt and resumed if the tree has not changed since.
  If a refresh has replaced its generation, that `readdir` fails with `ESTALE`
  rather than paging the new listing at the old position, and a new enumeration
  of the directory succeeds.

  A tag only ever moves forward. It was re-minted whenever a request's tree was
  not the one the tag stood for, compared by address, which says whether two
  trees are the same but not which is newer. A worker that loaded its tree just
  before a refresh another enumeration had already tagged re-tagged the listing
  back to the old generation, and once that enumeration's listing was evicted its
  next page failed with `ESTALE` although nothing it was paging had changed. The
  published tree now carries its place in publication order,
  `TreeSnapshot::generation`; an older generation cannot replace the tag, and a
  worker behind the current tag reloads before serving the page.

- **A crafted `art` row can no longer hand one image's bytes to a file embedding
  another** ([#724](https://github.com/Sohex/musefs/issues/724)). `art` is
  deduplicated by `sha256`, and on a conflict the writers returned the row
  already filed under the digest without looking at its bytes. Nothing in the
  schema can tie the digest to the data, so a store holding a row whose `sha256`
  names bytes it does not hold linked that row to every file embedding the real
  image. Both writers now compare a conflicting row's bytes with the incoming
  image before using it. `musefs scan` fails only the file that would link it,
  counted under `rejected`, and compares each distinct row at most once per
  scan, so a cover shared across an album costs one comparison; the `contrib`
  helper `upsert_art` raises `ArtDigestMismatch`, which `sync_one` skips like a
  constraint violation. A poisoned row nothing dedups onto is not detected, and
  the readers still serve what a link points at.

- **A backing file rewritten mid-read fails that read, not the next one**
  ([#682](https://github.com/Sohex/musefs/issues/682)). Both read paths checked
  the backing file against its stored stamp *before* reading from it, so an
  in-place rewrite landing between the check and the positioned read returned
  bytes from the new file spliced into the layout synthesized for the old one;
  only the following read noticed. The check now runs after the bytes are
  acquired, replacing the earlier one rather than adding a second stat, and a
  detected change takes precedence over whatever the read itself reported,
  since a rewrite can surface as a short read first. Bytes served from the
  read-ahead window were acquired by an earlier read whose own check covered
  them.

- **A symlink retargeted during a `--follow-symlinks` scan can no longer store
  one file's geometry against another file's path**
  ([#684](https://github.com/Sohex/musefs/issues/684)). The scan probed the
  walked name and then canonicalized it — two lookups of the same symlink — so a
  retarget between them ingested a row whose stamp and bounds described one file
  and whose path named another. It failed closed (every read refused it with
  `BackingChanged`), but the track was permanently unreadable while the file
  looked fine. The path is now resolved once and the probe reads what was
  resolved. A probe failure under `--follow-symlinks` therefore names the
  resolved target rather than the link.

- **The backing-freshness guarantee is documented for the reads it actually
  covers** ([#683](https://github.com/Sohex/musefs/issues/683)). The docs said
  the held descriptor is re-stated on every read, and that re-tags keep cached
  bytes from going stale. Both are true of what reaches musefs; with
  `--keep-cache`, on by default, a read the kernel serves from its page cache
  never does. So an in-place rewrite of a backing file behind a file that is
  already open and cached is caught at the next open — which fails with `EIO` —
  rather than on those cached reads, provided the rewrite moved the file's size,
  mtime, ctime or inode; a same-size rewrite in place on a filesystem with
  coarse timestamps can move none of them, and then no open catches it. The behaviour is unchanged and deliberate;
  the architecture page and the tuning table now say so, and so do the
  `--keep-cache` and `--trust-backing-mtime` help, which had claimed no stale
  byte is ever served.

- **`musefs vacuum` refuses a store a mount has open, as it always said it did**
  ([#721](https://github.com/Sohex/musefs/issues/721)). It relied on `VACUUM`
  failing on a busy lock, and in WAL mode a mount idle between reads holds none,
  so it compacted the store underneath a live mount. It now claims the store the
  way `musefs migrate` does — a claim that needs SQLite's shared-memory index to
  itself, so an idle mount and a read-only connection both count — and holds it
  until it is done. The one case it cannot see in advance is a process that has
  opened the store but not yet read from it; that process is kept out from the
  moment it tries.

- **A crafted `structural_blocks.kind` is refused before it is read**
  ([#715](https://github.com/Sohex/musefs/issues/715)). The reader checked the
  value against its two-name allowlist only after materializing it, and a store
  written under `PRAGMA ignore_check_constraints` can hold any length there, so a
  hostile row cost its full size twice — once read, once more debug-escaped into
  the error — before being rejected. The column is now bounded from its
  character and byte lengths first, like every other text column the readers
  guard, at a cap pinned by a test to the longest allowlisted kind.

- **A synthesized file's mtime now moves whenever its bytes do, and a pre-epoch
  backing file is stored and served.** Two fixes in the same type, because both are
  about what the mount reports as a timestamp
  ([#696](https://github.com/Sohex/musefs/issues/696),
  [#725](https://github.com/Sohex/musefs/issues/725)).

  The reported second is the later of the backing file's and the row's
  `updated_at`, which triggers stamp in whole seconds. So two metadata edits
  inside one wall-clock second left the same second behind, and a same-length
  tag rewrite looked untouched to anything comparing size and mtime — rsync
  without `--checksum`, Syncthing, media scanners. A backing mtime in the future
  was worse: `max` meant it masked *every* metadata edit for as long as the skew
  lasted. musefs itself was never wrong, because its caches key on
  `content_version`; the contract presented outward was. The mount now reports
  that same counter as the timestamp's nanoseconds, so a store change that
  changes the synthesized bytes always moves the mtime. Nothing in the store
  holds nanoseconds — the precision is derived where the timestamp is built, and
  only in synthesis mode: `--mode structure-only` serves the backing file
  verbatim, where a tag edit changes nothing and must not claim to.

  Separately, `Attr`'s `mtime_secs` was a bare `i64` in which zero meant both
  "synthetic directory" and "the Unix epoch", and the mount substituted the
  mount time for anything at or below zero. A file whose mtime really was the
  epoch therefore reported the wrong time, and every pre-epoch file would have
  once v4 stopped refusing one. The field is an `Option` now, so the fallback
  fires for the synthetic case and nothing else. A pre-epoch second is what
  `--mode structure-only` reports; synthesis mode reports the later of it and
  the row's `updated_at`, which is never before 1970.

  What the virtual mtime promises is written down for the first time, in
  [the serving model](architecture/serving.md).

- Two audio files whose names differ only in bytes that are not valid UTF-8 are
  no longer silently merged into one track
  ([#680](https://github.com/Sohex/musefs/issues/680)). A filename on Unix is an
  arbitrary byte string, and the scanner stored `to_string_lossy()` as the row's
  identity — every invalid sequence became `U+FFFD`.

  Two things followed, and the second is the serious one. The stored path did
  not exist on disk, so the track could never be served: every resolve failed
  its `metadata` call. And two distinct byte paths converged on the same
  `U+FFFD`-bearing string, where `ON CONFLICT(backing_path) DO UPDATE` merged
  them into a single row carrying one file's identity and the other's tags. The
  scan reported success — nothing in the `skipped` or `failed` counts, no
  warning, one track simply gone.

  The extension filter offered no protection: `is_supported_audio` looks only at
  the extension, so `bad\x80name.flac` probed fine and reached the insert with
  its identity already mangled.

  The models, the scanner's in-flight identity, the already-present set, the
  retarget writer, the backing-path listing and the error variants that name a
  file are all byte-typed now (`PathBuf`, which *is* bytes on Unix). Lossy
  conversion survives only where a path is genuinely rendered for a person to
  read: log lines, the progress bar's label, error messages.

  One knock-on worth naming: `CoreError::BackingChanged` had been carrying a
  `String` that was sometimes a path and sometimes a sentence. The sentences
  moved to a new `CoreError::DerivedStateStale`, which travels with it
  everywhere it matters — same errno, same retry, same attr-cache drop — but
  says what it actually means.

- The freshness guard no longer passes on changed bytes when the backing
  filesystem has no sub-second timestamps
  ([#674](https://github.com/Sohex/musefs/issues/674)). The column landed in
  the 2.0.0 migration above; this is the half that writes and reads it.

  `BackingStamp` was `(size, mtime_ns, ctime_ns)`. #276 had already strengthened
  it past size plus whole-second mtime, with `ctime` as the adversarial backstop
  a writer cannot set backward. The residual hole was filesystems that store no
  sub-second times at all — ext3, HFS+, some SMB and NFS mounts truncating the
  nanosecond fields — where a same-size replacement inside the granularity
  window leaves all three fields identical to what was scanned. The guard
  passed, and the reader was served a mix of new audio bytes and a metadata
  region synthesized for the old content.

  The inode closes the *replacement* shape: a new file moved over the old one
  gets a fresh one. It does not close a true in-place rewrite, which is a POSIX
  timestamp limitation rather than something musefs can fix — but the
  replacement shape is what almost every tagger actually does, writing a
  temporary file and renaming over the original. It does not help where musefs
  records no inode either, because the filesystem's numbers can change across a
  remount: FAT and exFAT, whose stamp stays size plus a coarse mtime, and SMB,
  FUSE and overlayfs mounts ([#757](https://github.com/Sohex/musefs/issues/757)).

  **A stored inode of zero means "not recorded", not "inode zero"** — the state
  every row in an upgraded store starts in — and such a row is compared on the
  other three fields alone. Failing closed on a field the store has nothing to
  say about would take an entire library offline on the first serve after an
  upgrade. `musefs revalidate` re-probes exactly the rows still holding
  the sentinel and fills it in, which makes it the complete repopulation path
  for an upgraded store alongside the structural-block and checksum backfills it
  already covered.

  The column stores the inode's **two's-complement bit pattern**, so a file
  whose inode is above `i64::MAX` records a negative value. SQLite has no
  unsigned 64-bit integer and `st_ino` is a full `u64`, so an encoding is
  forced — and the alternative is not a lost guard but a failed scan: rusqlite
  refuses the bind, and a bind failure is not a constraint violation, so the
  scanner classifies it as fatal and the whole run aborts. That range is not
  theoretical; FUSE and network filesystems synthesize inode numbers freely,
  and several pooling and cloud-mount filesystems hash to produce them. The
  encoding is a bijection and the column is only ever compared for equality, so
  it costs nothing it is used for. The v4 `CHECK` therefore pins the storage
  class without a lower bound.

  The comparison is a named, asymmetric method rather than `==`: one side is
  stored and may know nothing, the other is live and always knows, and the
  sentinel rule is not transitive — a stamp with no recorded inode matches two
  live files that do not match each other. Spelling that as equality would hand
  the next reader an `==` that breaks the `Eq` contract.

- Chained Ogg is now detected and skipped at scan time, and refused at serve
  time ([#722](https://github.com/Sohex/musefs/issues/722)). A chain is complete
  logical bitstreams concatenated end to end, which RFC 3533 allows and the docs
  claimed musefs rejected. It did not: `validate_single_bitstream` walks pages
  only up to `audio_offset`, which proves the *header* region carries one serial
  and one beginning-of-stream page, and a chain's second stream necessarily
  begins after the first stream's audio does. Everything from `audio_offset` to
  EOF was taken as one audio region, and the serve path applied one constant
  sequence delta across all of it with no serial check. That delta is zero only
  while the synthesized header happens to occupy as many pages as the original,
  so a tag edit that changed the page count shifted every page of the second
  stream — whose own numbering restarts at zero by spec — with the first
  stream's delta, recomputing each CRC to match. The output was corrupt in a way
  that passed a page-level integrity check.

  Detection is the file's final page: a chain's last page belongs to its last
  stream, so a serial other than the header's proves chaining for the whole
  well-formed-chain class. The scanner reads one page-sized window
  (`ogg::MAX_PAGE_BYTES`) from the end of the file and classifies it
  (`ogg::classify_tail`) — one bounded read per Ogg file, rather than the walk
  over the whole audio region that a page-by-page check would cost. A file whose
  final page does not end on its last byte, which is what truncation looks like,
  is reported as indeterminate and still scans and serves as before.

  Independently, `serve_ogg_window` now refuses a page whose serial is not the
  resolved file's, so a row written by an older binary — or by an external
  writer — fails closed instead of serving renumbered nonsense. The audio
  segment carries the serial for that purpose. A chain whose streams all share
  one serial (concatenated `ffmpeg -fflags +bitexact` output: out of spec per
  RFC 7845, but real) passes both checks, so the serve path also refuses a page
  with the beginning-of-stream flag set, which a single logical bitstream carries
  only on its first page. It reads that header already, so the check costs no
  I/O and no CRC budget; the scanner does not look, since that would take a walk
  over the whole audio region. Existing rows keep their too-wide
  bounds. No rescan fixes one, since the scanner now refuses the file;
  `revalidate --prune` removes it ([#747](https://github.com/Sohex/musefs/issues/747)).

- FLAC-in-Ogg files whose mapping header declares a header-packet count of zero
  now ingest their tags and art, and synthesize correctly
  ([#723](https://github.com/Sohex/musefs/issues/723)). The 16-bit count in
  packet 0 is the number of metadata packets that follow, but both RFC 9639 and
  Xiph's mapping define zero as *unknown* — one or more metadata packets still
  follow. Reading it as "none" ended the header run at packet 0, so the real
  `VORBIS_COMMENT`, and any `PICTURE`, `SEEKTABLE` or `CUESHEET`, landed inside
  what the store then recorded as audio. They were never ingested, so the mount
  served the file with no tags and no art — and worse, synthesis emitted a
  mapping packet plus one terminal `VORBIS_COMMENT` followed immediately by
  those same original metadata packets, replayed verbatim as audio and
  renumbered, so a decoder met metadata blocks where audio frames must be.

  An unknown count is now resolved by the rule the format itself defines:
  metadata blocks run until one sets the last-block flag, and a `STREAMINFO`
  flagged last ends the run at packet 0. A run that reaches the audio packet
  without ever flagging its last block has no discoverable end and is malformed.
  A *nonzero* count is still taken at its word: the mapping requires a count it
  gives to be the true number of following packets, and reserves zero for the
  unknown case, so a compliant encoder writing zero is exactly the input this
  fixes rather than an exception to it. Synthesis additionally
  clears `STREAMINFO`'s last-block flag, since the regenerated comment block
  always follows it. An existing row keeps its wrong `audio_offset` until a
  revalidate re-probes it, and the tags and art 1.3.0 never read from such a
  file arrive only through `scan --force`. Until then it serves as 1.3.0 served
  it: the serve path re-parses the stored header region, which for such a row
  ends after the mapping packet, and reading a stored region lets the run end
  at its last byte, so a `--checksum=none` revalidate that never re-probes the
  row does not leave it returning `EIO`.

- Both checksums are now derived inside the probe's stability transaction, from
  the descriptor it already holds, instead of reopening the pathname afterwards.
  The stamp was always captured first, so the skew was one-directional: a row
  could record one generation's stamp, geometry and tags alongside a hash of the
  next generation, or of a torn mid-write state. Serving failed closed on the
  stamp later, but the value stored as the authoritative content identity was
  garbage, and the retarget confirm — which decides an identity question and has
  no such backstop — could compare a torn hash against a stored one. A file that
  changes during hashing is now discarded as raced like any other, and the
  retarget confirm refuses to answer unless the file still matches the stamp the
  probe committed to. Separately, a `--checksum=full` run that cannot hash a
  file now **fails** that file — counted in `failed` under a `checksum-failed`
  bucket, and so reaching the exit-`2` signal — rather than committing a row one
  tier below what the flag promised behind a warning nothing counted
  ([#690](https://github.com/Sohex/musefs/issues/690)).

- A row no longer claims a `content_hash` its bytes do not have. The checksum
  write read a `None` argument as "leave the stored value alone", which is
  right for a pass that computed nothing and wrong for a pass that watched the
  file change, so a file rewritten in place and then re-probed at the
  `fingerprint` tier kept the *previous* bytes' hash beside its new stamp,
  geometry and tags. That broke the documented forensic identity and poisoned
  move recovery: a later move of the rewritten file was refused on a hash
  comparison it could never satisfy, orphaning the curated row. Each checksum
  write now carries an explicit intent — keep, set, or clear — and a pass below
  the `full` tier clears the column whenever it observes that the recorded bytes
  changed, while still keeping a higher tier's value for a file that has not
  changed. A `--match=fast` retarget, which confirms nothing by design, likewise no
  longer inherits the departed file's hash
  ([#689](https://github.com/Sohex/musefs/issues/689)).

- A move no longer risks retargeting a curated row onto the wrong file. The
  cheap `fingerprint` — the default tier — hashed only the probe's *parsed*
  output, and structural blocks are FLAC-only, so for MP3, M4A, Ogg and WAV it
  contained no audio bytes at all: two different files with the same tags, the
  same art and an equal audio-region length shared one fingerprint. The default
  strictness accepts a fingerprint-only candidate, so scanning such a file
  where an orphaned row was the unique match moved that row's tags and art onto
  audio they were never written for, silently. The fingerprint now folds in
  three bounded windows of audio, sampled at the start, midpoint and end of the
  audio region — at most 24 KiB of positioned reads per file against a
  descriptor the probe already holds, so the tier still rides the probe rather
  than becoming a whole-file pass
  ([#691](https://github.com/Sohex/musefs/issues/691)).

- A track that renders to `.musefs-metrics` or `.metadata_never_index` at the
  mount root no longer collides with the synthetic entry the FUSE layer injects
  there ([#681](https://github.com/Sohex/musefs/issues/681)). `readdir` appended
  the synthetic name to the root listing while `lookup` intercepted it before
  consulting the tree, so the name appeared twice with different inodes, `ls`
  reported the synthetic inode for both rows, and the user's own subtree was
  unreachable anywhere under the mount. Both names are now reserved in the
  virtual-tree namespace (`musefs_core::RESERVED_ROOT_NAMES`): a rendered root
  component that lands on one is pushed to its ` (2)` rank, exactly as a
  colliding rendered name already is, so the synthetic entry keeps the base name
  and the user's data keeps a reachable one. The reservation is applied once,
  when the tree is built, and does not depend on `--expose-metrics` or on the
  platform — the same library therefore mounts to the same paths and inodes
  whichever way the flag is set and wherever it runs.

- A directory that had been ranked away from its base name by a collision is no
  longer re-created once per track. Which directory a path component belongs to
  is now decided by the rendered name rather than the stored one, so a library
  where a *file* renders to the same name as a *directory* — say a track that
  renders to `Live` next to an album directory `Live` — serves that directory's
  tracks from one `Live (2)` instead of scattering them across `Live (2)`,
  `Live (3)`, `Live (4)`, one directory per track. By the same correction, a
  directory whose rendered name is literally another's rank keeps its own
  contents instead of absorbing them: `Live` (ranked to `Live (2)`) and a real
  `Live (2)` are two directories again. Surfaced while reserving the injected
  root names, which reach the same collision path
  ([#681](https://github.com/Sohex/musefs/issues/681)).

- Moving a backing file no longer wedges its track for the life of the mount
  ([#679](https://github.com/Sohex/musefs/issues/679)). A scan that retargets a
  row to a relocated file rewrites the path and the freshness stamp and
  correctly leaves `content_version` alone — the served bytes did not change —
  but the `getattr` size cache, the layout cache and every open file handle
  accepted their cached entry on `content_version` alone while holding the
  pre-move path and stamp. Each then validated the live file against the old
  stamp and failed, permanently: the file listed as `-????????? ?` and every
  read returned `EIO` until a remount. Both caches now compare the row's
  backing-source identity as well as its content identity, and a poll whose
  changelog names any track advances the refresh generation, so open handles
  re-resolve too. A move is not the only way in: any in-place re-stamp that
  leaves the content unchanged reached the same wedge.

- One unparseable `METADATA_BLOCK_PICTURE` no longer discards every other
  embedded picture in the same Ogg file, and the drop is logged instead of
  being swallowed by the scan path. Base64 decoding also tolerates ASCII
  whitespace, so a value wrapped in the older 76-column MIME style decodes
  rather than failing at the first line break
  ([#673](https://github.com/Sohex/musefs/issues/673)).

- A panicking worker-pool task permanently leaked a SQLite read connection and
  up to three file descriptors ([#669](https://github.com/Sohex/musefs/issues/669)).
  `threadpool` retires a worker that unwinds and spawns a replacement, and the
  replacement gets a fresh `ThreadId` — the key `DbPool::PerThread` stores
  connections under, and never evicts. The dead worker's connection therefore
  stayed in the map for the life of the mount while `musefs_pool_workers` kept
  reading healthy. `read`, `lookup`, `getattr` and `open` already ran their
  synthesis inside a `catch_unwind`, but `opendir`, the `readdir` stateless
  fallback and both `poll_refresh` tasks did not. Every pool submission now goes
  through one outer panic boundary, so no task can unwind out of a worker, and
  the two directory paths additionally guard their listing build so a panic
  there is answered with `EIO` instead of dropping the reply and hanging the
  syscall. Per-worker connection counts are now genuinely bounded by
  `--workers`.

- Phase-2 read-ahead prefetch (`--read-ahead-prefetch`) amplified reads instead
  of merely adding overhead ([#671](https://github.com/Sohex/musefs/issues/671)).
  `ReadAhead::insert_window` trimmed the ring to the first window lying fully
  behind the read frontier and fell back to index 0 when it found none. Windows
  are sorted by start, so index 0 is the lowest offset — the window the reader is
  currently inside. The frontier (`next_expected`) is the end of the last served
  *read*, not the end of the window that served it, so a 512 KiB window feeding
  128 KiB reads is never "fully behind" until the reader has consumed all of it,
  and under ring pressure the fallback dropped exactly that window. Driving the
  real `ReadAhead` with the real `plan_prefetch`/`prefetch_depth` logic over 400
  sequential 128 KiB reads: 398 of 400 reads missed and refilled synchronously,
  3159 MiB of foreground backing reads for 50 MiB asked. The window keeps
  doubling across those refills because `off == next_expected` still holds, so it
  is pure amplification rather than seek thrash. The eviction order now prefers a
  window already fully consumed, then the furthest-future window the reader is
  not inside, and `read_into` advances the frontier before inserting so the trim
  sees where the reader actually is.

  Fixing that exposed a second defect it had been masking. A prefetch dispatch
  stops at the first window boundary at or past the horizon, so `prefetched_upto`
  legitimately ends up *beyond* the horizon; `plan_prefetch` read that overshoot
  as a backward seek and re-dispatched the whole horizon from the reader's
  position on the very next read, once the adaptive window outgrew the FUSE read
  size. With the eviction fix alone, a real 866 MiB FLAC read through a real
  kernel mount cost 8.5 GiB of backing reads (9.9x). `plan_prefetch` now tolerates
  an overshoot of up to one window before treating the watermark as a seek, and
  the same read costs 1.01x the file.

  With both fixed, the Phase-2 story changes on high-latency backends. On a real
  loopback NFS mount at 200 ms RTT (`tc netem`, LOCALIO disabled) prefetch is now
  a ~30% single-stream win, 6.3 → 8.2 MB/s, and a ~5% win on four concurrent
  streams; before the fix it was a regression on both, which is what the earlier
  "~10% overhead" finding was actually measuring. It stays opt-in: on local disk
  and over `musefs-latencyfs` it still reads the stream a second time
  speculatively (≈2x the backing bytes) for wall time within noise of
  amplification alone, so the win is one backend and one run. Measurements and
  method are in [Benchmarks](benchmarks.md).

- A DB constraint violation raised while ingesting one file no longer aborts the
  whole scan ([#662](https://github.com/Sohex/musefs/issues/662)). This changes
  observable behavior — the exit code and what the store holds afterwards — and
  Changed above states that part; what follows is why and how. Cap
  violations were pre-checked in `check_storable`
  ([#644](https://github.com/Sohex/musefs/issues/644)), but that covers only the
  caps the scanner knows to look for; every other constraint the schema enforces
  — the `CHECK`s and the `UNIQUE`/primary-key constraints — was discovered by
  SQLite inside the ingest transaction, where the per-file context is gone, and
  propagated out as fatal. The reported case
  ([#659](https://github.com/Sohex/musefs/issues/659)) killed a scan 41% into an
  891k-file library, about an hour in, leaving whatever the earlier batches had
  committed and no record of where the walk stopped. Pre-checking each newly
  discovered constraint does not converge, so the error is now classified at the
  ingest boundary instead: a constraint violation (`SQLITE_CONSTRAINT`, any
  extended code) is attributable to the rows one file wrote, and becomes one
  `failed` file in a new `rejected` bucket, named in the log with the constraint
  text and reported in the end-of-scan breakdown. Errors that say the run itself
  cannot proceed — `SQLITE_CORRUPT`, `SQLITE_FULL`, `SQLITE_IOERR`,
  `SQLITE_READONLY`, `SQLITE_NOTADB`, and any code this build does not recognise
  — still abort with the message they always did; `SQLITE_BUSY` is neither and
  stays with the writer's locking policy. Because the production path commits
  through `BulkWriter`, whose transaction holds a whole batch, each file is now
  ingested inside a `SAVEPOINT` (`BulkWriter::item`): a statement-level `ABORT`
  undoes only the statement that hit the constraint, so without one the batch
  would commit a half-ingested track — a `tracks` row whose tags never landed.
  The savepoint rolls the rejected file back whole and leaves the rest of the
  batch committable.
- A scan no longer aborts on a backing file that carries the same tag key as
  both a text value and a binary payload
  ([#659](https://github.com/Sohex/musefs/issues/659)). `tags`' primary key was
  `(track_id, key, ordinal)`; it did not discriminate on `value_blob`, so a
  track's text rows and binary rows occupied one ordinal space per key. (The
  2.0.0 migration replaces that key with a unique index that folds the class in,
  so the two spaces are now independent —
  [#663](https://github.com/Sohex/musefs/issues/663).) `ingest`
  numbered them independently — text rows from a per-key counter, binary rows
  from a single running index across the track — so a key present in both
  classes produced two rows at ordinal 0 and the ingest transaction failed with
  `UNIQUE constraint failed: tags.track_id, tags.key, tags.ordinal`. Unlike a
  cap violation ([#644](https://github.com/Sohex/musefs/issues/644)) this was
  not routed to a per-file failure, so it killed the whole scan — the reported
  case died 41% into a 891k-file library after an hour. Generalising that
  containment to any constraint violation is tracked separately in
  [#662](https://github.com/Sohex/musefs/issues/662). The two classes now
  draw from one shared per-key counter, text first, which also makes binary
  ordinals per-key rather than track-wide. Reachable shapes: a FLAC `CUESHEET`
  Vorbis comment beside a CUESHEET metadata block, an MP3 `TXXX` frame whose
  description names a binary frame the same tag carries (`PRIV`, `GEOB`,
  `MCDI`, a non-MusicBrainz `UFID`), and an MP4 freeform atom written with both
  a text and a binary `data` box.

- Scan log records and the progress bar no longer clobber each other on an
  interactive terminal ([#648](https://github.com/Sohex/musefs/issues/648)).
  `ScanReporter` renders an `indicatif` bar on stderr and the `log` facade
  writes to the same stderr, with nothing coordinating the two: a record was
  emitted at whatever column the last bar frame left the cursor on, and the
  next 120 ms tick issued a clear-line that ate part of it. Both the warning
  and the bar came out mangled. This was reachable on essentially the first
  interactive scan of any real library, because the end-of-walk skip tally
  ([#341](https://github.com/Sohex/musefs/issues/341)) warns about `cover.jpg`
  / `.cue` / `.log` / `.nfo` sidecars, and every unparseable file warns from
  inside the pipeline. The CLI now owns a single process-wide stderr draw
  target: the scan bar draws through it, and the binary's `env_logger` is
  installed wrapped in a sink that emits each record while that target is
  suspended — bar cleared, record written, bar redrawn below it. The per-target
  summary line (`scanned N: …`, on stdout) is suspended the same way; it used
  to be glued onto a bar frame whenever no log record happened to precede it.
  Off a terminal the draw target is hidden and suspending is a no-op, so this
  change left the `--quiet` and piped milestone paths byte-for-byte alone, as it
  did the verbosity policy (`-v`/`-vv`/`-vvv`, `RUST_LOG` taking precedence),
  which stays in the binary. (The milestone line is renamed by the progress-bar
  convergence fix below, in this same release.)
- The scan progress indicator now reaches 100% when files fail
  ([#655](https://github.com/Sohex/musefs/issues/655)). The bar's length is the
  walked file count, but its position only advanced on a committed file, so any
  failure left it permanently short — a run with 12 unparseable files out of 42
  finished at `30/42 (71%)` and was then cleared, which reads as an aborted scan
  rather than a completed one about to report `failed 12`. On the piped path the
  final `100%` milestone was simply never printed, so a log-scraping consumer
  waited for a line that could not arrive. A dispatched file that fails or races
  now advances the same progress sequence as a committed one; the two together
  always account for the walked total, and a debug assertion pins that. The
  piped milestone line is renamed `ingested N/M (P%)` → `processed N/M (P%)`,
  because it now counts every file the pipeline finished with rather than only
  the successes — scripts matching the old prefix need updating.
- A tag larger than the store's cap no longer aborts the entire scan
  ([#644](https://github.com/Sohex/musefs/issues/644)). The scanner had no
  length check on text tags, so an over-cap value reached the DB `CHECK` inside
  a batch commit and failed the whole run with
  `CHECK constraint failed: length(CAST(value AS BLOB)) <= 262144` — naming
  neither the offending file nor what the number meant. Every cap the scanner
  can trip is now checked in one place before anything is written, and a
  violation fails only that file, with a message naming it. The same applies to
  the `tags.key`, `track_art.mime` and `track_art.description` caps, which had
  the identical unattributed-abort failure mode. Should a store write still fail
  fatally, the error now names the file it died on.
- A FLAC whose tags outgrow what a `VORBIS_COMMENT` block can hold is rejected
  at scan time rather than stored and then served `EIO` on every read. This is
  reachable by merging a leading ID3v2 tag's fields into a FLAC's own comments
  ([#602](https://github.com/Sohex/musefs/issues/602)): ID3v2's tag size is
  synchsafe 28-bit (256 MiB) while a FLAC metadata block is 24-bit.
- A leading ID3v2 tag on an MP3 (or a FLAC) is stepped over by its declared size
  even when its major version is not one musefs can parse the frames of, instead
  of the whole file being rejected. The ID3v2 header has the same shape in every
  version, so its size is enough to step over the tag, and the spec's rule for a
  version a reader does not understand is to ignore it. Such a tag's frames are
  still not read.
- Over-cap `opendir` degrades to a stateless directory handle instead of
  replying `ENFILE` ([#616](https://github.com/Sohex/musefs/issues/616)). The 1024-handle cap was assumed to sit
  well above any real client, but `bfs` — an ordinary parallel `find`, and the
  default `find` in several distributions — exceeded it immediately: 7,525
  rejections over a 200,000-track mount, 17,910 files never enumerated. The
  rejection surfaced to the operator as "Too many open files in system", which
  points at the kernel rather than the mount, and an indexer that logs and
  continues would simply present an incomplete library. Serving over-cap
  directories through the existing stateless fallback keeps listings complete
  and preserves the memory bound the cap was added for, at the cost of an O(N)
  rebuild once per enumeration: since
  [#695](https://github.com/Sohex/musefs/issues/695) the first page pins the
  listing the later pages read.
- Unmount helpers are resolved against `/usr/bin`, `/bin` and `/usr/local/bin`
  before falling back to a bare-name `PATH` lookup ([#620](https://github.com/Sohex/musefs/issues/620)). The
  mounting guide steers operators toward running as root for kernel passthrough
  in `StructureOnly` mode, and nothing sanitizes `PATH` there, so a writable
  `PATH` entry meant attacker-chosen code executed as root on `SIGTERM`.
- A failed batch commit during a scan winds the pipeline down before the error
  propagates ([#618](https://github.com/Sohex/musefs/issues/618)). `ByteBudget` gained a `close()` that wakes
  waiters, so a worker parked in `acquire` on a condvar only `flush` ever
  signalled is no longer stranded. This was benign for the CLI, where process
  exit reaps everything, but `scan_directory_with` / `revalidate_with` are
  public API and an embedder that caught the error accumulated leaked threads
  and their in-flight art bytes. The two state-mutex `unwrap()`s adopted the
  daemon's `lock_recover` policy at the same time, retiring the open note in
  `lock.rs`.
- Seeking in an Ogg file whose audio looks like Ogg pages works, and stays cheap
  ([#619](https://github.com/Sohex/musefs/issues/619),
  [#812](https://github.com/Sohex/musefs/issues/812)). `find_page_start` paid a
  full-page CRC, with its own positioned reads, for every candidate that passed the
  header pre-filter: up to ~65,000 for one seeking read into a file deliberately
  packed with `OggS\x00\x00`. It now reads the stretch its candidates are in once and
  takes the CRC of any of them from one pass over that (`ogg::PageCrcs`), as do the
  forward search past damage and the scan's final-page check.

  The CRC alone does not make a page, either. Uncompressed audio may hold a whole
  valid one, and 1.3.0 took it for a page of the file: a seek that landed behind it
  served its sequence number and checksum rewritten, where a read from the start
  served the audio. A page inside another valid page is now audio to every search,
  the scan's final-page check included.
- `access` is implemented and replies `ok` ([#624](https://github.com/Sohex/musefs/issues/624)), so fuser's default
  no longer logs `[Not Implemented]` per mount. The mount carries `RO` and, with
  `allow_other`, `DefaultPermissions`, so the kernel already enforces the
  presented mode bits.
- A hostile store row can no longer smuggle an unbounded payload past a
  character cap by hiding it behind an embedded NUL
  ([#693](https://github.com/Sohex/musefs/issues/693)). SQLite permits U+0000 in
  a `TEXT` value and stops counting characters at it, so the character-capped
  `tags.key`, picture MIME type and `track_art.description` measured 1 for a
  value of `"X\0"` followed by a hundred megabytes, and the reader guard that
  exists to reject an over-cap field *before* it is materialized measured 1 too.
  Every reader of those fields now also bounds the value's byte length against
  the ceiling its character cap implies — four bytes per character, which UTF-8
  already guarantees, so no legitimate value is narrowed — and a row already in
  the store is rejected before the allocation rather than after. `get_art`, the
  one reader that materializes a whole `art` row rather than streaming its blob,
  bounds `sha256` the same way, since its `length(sha256) = 64` constraint a NUL
  likewise satisfied, and bounds the image blob itself. Forbidding NUL in the
  constraints themselves rides the 2.0.0 store migration (see Changed).

### Internal

- **The command line is tested by mutation too.** An audit of what the mutation tests skipped found questions
  that `migrate` asks, reports that it prints and steps of an unmount that no test checked. They have tests now, as have
  the caps and the metrics of a mount. `musefs-cli`, the mount code of `musefs-fuse` and some thirty mutants of the other crates are no longer skipped, the weekly run takes
  every file, and CI
  downloads cargo-mutants instead of compiling it. `scripts/mutants.sh` limits each process to 4 GB, as some mutants take all the memory there is. The audit also found that the buffer of a read of more than 2 MiB kept its
  memory; it gives it back now.

- **ThreadSanitizer has to pass, and macOS holds nothing up**
  ([#961](https://github.com/Sohex/musefs/pull/961)). The `tsan` job failed on about one run in five over a
  false positive in SQLite's WAL-index header. It leaves out the two functions concerned
  (`scripts/tsan-suppressions.txt`), and `ci-ok` waits for it. `ci-ok` does not wait for the `macos` job any more.

- **Libraries on FAT, exFAT, NFS and SMB are tested** ([#921](https://github.com/Sohex/musefs/issues/921)),
  each mounted by the kernel, over remounts and changes. The tests only ran on the disk of the
  CI machine before.

- **Validators check how the served files are built** ([#920](https://github.com/Sohex/musefs/issues/920)):
  `ogginfo`, `opusinfo`, `mp3val`, MediaInfo and ExifTool may not complain of a served file if
  they do not of its source. They found no fault.

- **TagLib reads the served files too** ([#919](https://github.com/Sohex/musefs/issues/919)),
  and its tags and pictures are compared with what the store has. Only mutagen did before, and
  many players use TagLib. It found no fault.

- **The test with a real Lidarr covers renames, deletes and an upgrade from MP3 to FLAC**
  ([#918](https://github.com/Sohex/musefs/issues/918)), in both link modes. Only an import
  and an upgrade of the same name were tested with the real one before.

- The Rust tests are built with `opt-level = 1`, so that they run faster
  ([#915](https://github.com/Sohex/musefs/issues/915)). Overflow checks and debug assertions stay on.

- CI gained three checks it never ran. The `check` job builds the docs with
  rustdoc warnings denied, after 21 broken or private intra-doc links, an
  unescaped `Option<Instant>` and a bare URL had accumulated unseen. A new
  `msrv` job, required by `ci-ok`, runs `cargo check --workspace --all-targets`
  on exactly the `rust-version` `Cargo.toml` declares; the comment there now
  states the real floors (let-chains need 1.88 in the libraries, the tests 1.91)
  instead of blaming a dependency that no longer forces it. And the `e2e` job
  runs the kernel passthrough read test as root, with `MUSEFS_REQUIRE_PASSTHROUGH`
  turning its skips into failures, so `structure_only_reads_are_kernel_passthrough`
  is no longer a test that only ever skipped. No job installs `libfuse3-dev` or
  `pkg-config` any more: fuser mounts in pure Rust and SQLite is bundled.
- The `ogg_page` fuzz target round-trips the page machinery the serve path
  actually depends on — `verify_page_crc` and `patch_page_header_algebraic` —
  instead of only decoding a header ([#625](https://github.com/Sohex/musefs/issues/625)). Coverage against the
  committed seed rose from 51 edges / 69 features to 129 / 267.
- The read-ahead budget invariant restored by #536 now has a concurrent
  regression test that the ASan and TSan CI legs actually reach
  ([#628](https://github.com/Sohex/musefs/issues/628)). The sanitizer legs previously ran a test that builds
  `ReadAheadPool::new(0)`, leaving the pool disabled throughout. No live bug was
  found; this closes the coverage gap.
- `musefs-core/tests/tree_footprint.rs` gates the virtual tree's per-track
  resident cost ([#629](https://github.com/Sohex/musefs/issues/629)), turning #617's throwaway probe into a
  committed ceiling. It samples `VmRSS` either side of `VirtualTree::build_with`
  with the rendered paths materialized beforehand, so the delta is the tree's
  own marginal cost. The ceiling is deliberately loose — a gate that catches
  only a large regression is worth more than one that reddens on a loaded
  runner — and a floor assertion keeps a broken measurement from passing
  vacuously.
- `deny.toml`'s allow and ignore lists can no longer rot ([#622](https://github.com/Sohex/musefs/issues/622)). A
  stale `RUSTSEC-2025-0167` ignore and an unmatched `ISC` license allowance both
  warned and exited 0, so neither surfaced on a PR — which is how an entry ends
  up silently pre-exempting the next real advisory for the same crate. Both were
  dropped, and `advisory-not-detected` / `license-not-encountered` are now
  errors in the `deny` job. The promotion is scoped to the root graph, which is
  what the lists are authored against; the fuzz-lockfile scan in `audit.yml`
  allows the advisory diagnostic explicitly, since off that graph it is noise.
- The v2.0.0 audit closed the test gaps it found where a regression would
  otherwise pass. `musefs-cli`, excluded from mutation testing, gained
  process-level tests for the owed-revalidate warning, `migrate --vacuum`, the
  gated-store refusal leaving the store byte-identical, a retired variable set
  to `false`, and `migrate`'s revalidate failures mapping to exit `2`. The FUSE
  layer pins the [#694](https://github.com/Sohex/musefs/issues/694) pool routing
  of every op through a route trace, the [#695](https://github.com/Sohex/musefs/issues/695)
  `ESTALE` reply through a real mount, and the [#708](https://github.com/Sohex/musefs/issues/708)
  errno map against every `CoreError` variant with no wildcard, so an unplaced
  variant is visible rather than falling into `EIO`. A checksum read that fails
  after the parse is driven through the probe to the scan's failure count
  ([#690](https://github.com/Sohex/musefs/issues/690)), and the M4A keyed-metadata
  path through the whole-file and bounded probes, synthesis and the interop
  suite. Each was checked by breaking the code it pins.
- Issue, pull-request and `CODEOWNERS` templates ([#627](https://github.com/Sohex/musefs/issues/627)). The PR
  checklist covers the steps that are easy to forget and silently break
  something: the pre-commit hook, `cargo +nightly fuzz build` after a
  format-layer API change, regenerating the Python schema mirror after a
  `musefs-db` change, and a changelog entry.

## [1.3.0] - 2026-08-19

### Added

- FLAC files carrying one or more ID3v2 tags in front of the `fLaC` marker are
  now scanned instead of being skipped with "no parseable audio metadata"
  ([#602](https://github.com/Sohex/musefs/issues/602)). The tag run is stepped over to reach the FLAC stream, and its text
  frames and `APIC` pictures are ingested as a fallback beneath the file's own
  `VORBIS_COMMENT` / `PICTURE` blocks — so a FLAC whose tags live only in the
  ID3 header lands in the store with its tags. A trailing 128-byte ID3v1 tag is
  trimmed from the audio length (checked only for files with a leading ID3v2
  tag, so a stock FLAC pays no extra read). Neither tag survives into the
  synthesized file, which is a stock FLAC starting at `fLaC`.

### Changed

- `musefs-core` now builds its persistent virtual-tree collections on
  [`imbl`](https://crates.io/crates/imbl) 7 instead of the archived `im` 15.
  Clears RUSTSEC-2026-0248 / RUSTSEC-2023-0126 (`im`) and
  RUSTSEC-2026-0251 / RUSTSEC-2026-0255 (`sized-chunks`).
- `VirtualTree::children` now yields an opaque
  `impl ExactSizeIterator<Item = (&str, u64)>` instead of borrowing the backing
  `OrdMap`, taking the persistent-collection crate out of `musefs-core`'s
  public API so swapping it stays an internal detail. In-tree the only caller
  is `readdir`, which iterates; name lookups have always had
  `VirtualTree::lookup`.

### Fixed

- Bumped `crossbeam-epoch` 0.9.18 -> 0.9.20 (RUSTSEC-2026-0204, invalid
  pointer dereference in the `fmt::Pointer` impls) and `num-bigint`
  0.4.7 -> 0.4.8 (0.4.7 was yanked). Both are dev-dependency-only paths
  (criterion -> rayon, mp4 -> num-rational).

## [1.2.0] - 2026-06-18

### Changed

- Bare `scan` is now additive: it skips rows already in the DB instead of
  re-seeding them from disk. Use `scan --force` when you want the old
  full-reimport behavior.
- `revalidate` is now its own subcommand and no longer prunes by default. It
  refreshes changed rows' structural data while preserving curated tags/art;
  use `revalidate --prune` to drop rows whose backing file is gone and
  garbage-collect orphaned art.

### Deprecated

- `scan --revalidate` is a deprecated, warned alias for `revalidate` and will
  be removed next release. It does not prune; use `revalidate --prune` when you
  need deletion.

### Fixed

- Revalidating a changed file no longer clobbers curated tags, art, or binary
  tags in the DB.

## [1.1.0] - 2026-06-17

### Added

- **`-v`/`--verbose` flag:** a global verbosity flag (`-v` = info, `-vv` =
  debug, `-vvv` = trace; default `warn`) on `scan` and `mount`, so diagnosing a
  run no longer requires knowing the `RUST_LOG` env var. An explicit `RUST_LOG`
  still takes precedence.
- **`mount --dry-run`:** validate the `--template` and configuration and print a
  sample of the paths the mount would expose (with total file and directory
  counts), then exit without mounting — a way to check a template before
  committing to a mount.
- **Runtime telemetry (`.musefs-metrics`):** an opt-in `--expose-metrics` flag
  (env `MUSEFS_EXPOSE_METRICS`) surfaces a synthetic `.musefs-metrics` file at
  the mount root rendering Prometheus-format counters — getattr/read/open
  activity, backing read-ahead behavior, and (when built with jemalloc)
  allocator stats. Off by default; the file is absent unless enabled. See the
  README [Metrics](guide/tuning.md#metrics) section (#394).
- **Scan progress indicator:** `scan` and `scan --revalidate` render a live
  progress bar (indicatif) with an elapsed-time summary on an interactive
  terminal, falling back to periodic `ingested N/M (P%)` log lines when output
  is non-interactive. A new `--quiet`/`-q` flag suppresses it (#406).
- **`--skip-on-missing` template flag:** an opt-in `--skip-on-missing` (env
  `MUSEFS_SKIP_ON_MISSING`) drops a track from the mount when a top-level
  template field stays unresolved, instead of substituting `--default-fallback`.
  Per-field `--fallback` chains and `[...]` optional sections are unaffected (a
  field resolved via its fallback counts as present). The motivating case is
  `--template '$!{beets_path}' --skip-on-missing`, which hides tracks beets left
  without a `beets_path` rather than collapsing them into an `Unknown` bucket
  (#408).
- **`--read-ahead-prefetch` flag:** opt-in background prefetch threads layered on
  top of read amplification, default off — benchmarks found amplification alone
  delivers the entire read-ahead win, while the threads add ~10% overhead with no
  measured benefit. Enable only when profiling a backend where a single large
  read does not self-pipeline (#255).
- **riscv64 release platform:** prebuilt `riscv64gc-unknown-linux-{gnu,musl}`
  binaries and `linux/riscv64` Docker images now ship with each tagged release.
  Container bases bumped to current stable: glibc Debian bookworm → trixie
  (bookworm has no riscv64 image), musl Alpine 3.20 → 3.23 (3.20 is end-of-life).
- **`statfs` reply:** the mount now reports a non-zero synthetic capacity with
  ample free space instead of fuser's all-zero default, so `df` no longer shows a
  0-byte filesystem and capacity-checking importers (Lidarr et al.) don't balk
  (#368).
- **Per-extension skip breakdown:** at end of scan, a summary line breaks the
  `skipped` count down by lowercased extension (e.g. `skipped 42: jpg=20,
  cue=10, log=8, <none>=4`), logged at `warn` so it shows by default, so a large
  skip count is diagnosable — expected sidecars versus genuinely unexpected
  files. Log-only; the `ScanStats` struct and CLI summary are unchanged (#341).
- **`musefs vacuum` command:** compact the SQLite store, reclaiming free pages
  left by prunes, orphan-art GC, and the schema migration. Runs `VACUUM` + a WAL
  checkpoint and reports the space reclaimed; run it while unmounted (#566).

### Changed

- **Declared MSRV (`rust-version = "1.95"`):** the workspace now states a
  minimum supported Rust version so a too-old toolchain fails with a clear cargo
  message instead of mid-compile. It is best-effort and tracks recent stable
  (the bundled-SQLite dependency requires it); not CI-gated.
- **Supply-chain license gate:** a `deny.toml` + `cargo deny` CI job enforces a
  permissive-license allow-list (and bans/sources), closing the gap left by the
  advisory-only `cargo audit` check.
- **Strict template validation:** an unclosed `[ … ]` section or an unterminated
  `${` / `$!{` field is now rejected at mount time with an error naming the
  problem, instead of silently folding the rest of the template into the open
  construct — which turned a typo'd bracket into a surprising directory tree.

### Fixed

- **Art/serve rowid-reuse consistency:** the read fast path's WAL-snapshot +
  `content_version` guard, previously gated only on binary-tag layouts, now
  covers all DB-rowid segments (art `ArtImage`/`OggArtSlice` too) via
  `RegionLayout::streams_db_rowid`, and the stateless no-fh read fallback now
  applies the same snapshot/recheck and re-validates its freshly opened backing
  fd against the resolved stamp. A concurrent external retag + `gc_orphan_art` +
  reinsert can no longer splice a wrong image or stale tag bytes mid-read (the
  audio-bytes invariant was never affected) (#502, #503).
- **Per-field `--fallback` case-insensitivity:** fallback keys are now ASCII
  lowercased to match template field names, so `--fallback AlbumArtist=…` (any
  uppercase) is honored instead of silently never matching (#504).
- **Tag value byte cap:** both the schema `CHECK` (rebuilt in the `MIGRATION_V2`
  upgrade) and the read-time `tags.value` guard now count bytes, not UTF-8
  characters, so the 256 KiB materialized-memory bound is exact rather than up to
  ~4x looser for multibyte text. The upgrade drops any pre-existing over-cap rows
  (already unreadable under the byte-counting reader guard) (#505).
- **Embedded NUL in ID3 metadata:** synthesized ID3 frames now reject a
  DB-sourced tag key, tag value, art mime, or art description containing an
  embedded NUL instead of emitting a frame a downstream parser would misread
  (#506).
- **Orphan-art GC NULL safety:** `gc_orphan_art` uses `NOT EXISTS` rather than
  `NOT IN (subquery)`, so a NULL `art_id` could not silently turn the GC into a
  no-op (#507).
- **Mount usability:** `mount` now warns when the mountpoint is non-empty (its
  contents are shadowed for the mount's lifetime), and a permission-denied mount
  (e.g. an AppArmor-restricted prefix) prints actionable guidance instead of a
  bare "Permission denied" (#508, #509).
- **Silent mp4 oversize drops:** oversized embedded `covr` cover art and binary
  freeform (`----`) values in `.m4a`/`.m4b` files are skipped in the format layer
  before materialization (to avoid building a large image out of a large `moov`),
  which previously dropped them with nothing in the logs. The scan now emits a
  `warn` line for each, matching the logging the other formats already had (#343,
  follow-up to #284).
- **xattr log noise:** `getxattr`/`listxattr`/`setxattr`/`removexattr` now reply
  `ENOTSUP` explicitly (read-only filesystem, no extended attributes) instead of
  falling through to fuser's default, which logged a `[Not Implemented]` warn on
  every xattr probe (`ls -l`, indexers, backup tools). The caller-visible result
  is unchanged (#364).
- **MP4 path-to-`ilst` leniency:** the walk to `moov/udta/meta/ilst` now uses the
  same lenient box scan as the metadata extractors, so a single malformed or
  truncated sibling box anywhere on the path no longer suppresses an otherwise
  well-formed `ilst` and silently drops every tag and cover. The audio/structure
  path stays strict (#542).
- **QuickTime bare `meta` atoms:** the `meta` parser only consumes the 4-byte
  FullBox version/flags prefix when it is actually present (a zero word), so a
  QuickTime-style bare `meta` — which has no such prefix — is read instead of
  landing mid-header and dropping all tags and art (#543).
- **`scan` exit code on ingest failure:** `scan`/`scan --revalidate` now exit `2`
  when any file fails to parse/ingest (`failed > 0`), instead of always exiting
  `0`. A pipeline such as `musefs scan … && musefs mount …` can now detect a
  partial or total ingest failure; a clean scan still exits `0` and a hard error
  still exits `1` (#554).
- **Release smoke audio-bytes check:** `scripts/smoke-binary.sh` (the per-arch
  release gate) now compares the served file's encoded audio stream against the
  untouched backing file, asserting the cardinal byte-identical-audio invariant
  rather than only checking the `fLaC` magic — so a target-specific positioned-read
  or offset regression in a cross-compiled binary is caught (#547).

## [1.0.0] - 2026-06-12

First stable release.

### Added

- **Lidarr integration:** a new `contrib/lidarr/` package that drives
  symlink-based placeholder imports and syncs Lidarr metadata into the musefs
  SQLite store.
- **FUSE mount-access controls:** new `--allow-other`, `--owner`, and `--group`
  flags mount with `allow_other` + `default_permissions` so accounts other than
  the mounting user can reach the view and the presented owner/group/mode bits
  are enforced; `--owner`/`--group` imply `--allow-other`. A non-root
  `allow_other` mount is pre-flight checked against `/etc/fuse.conf`
  `user_allow_other` and fails early with guidance if it is missing. See the
  README [Ownership and permissions](guide/configuration.md#ownership-and-permissions)
  section (#293, #294).
- **Hardened deployment assets:** the container image runs as a dedicated
  unprivileged user with a build-arg-configurable UID/GID, and the
  `musefs-scan.service` systemd unit ships a strong sandbox (the FUSE-mounting
  `musefs.service` deliberately cannot be sandboxed). See
  [the systemd hardening notes](integrations/systemd.md#hardening)
  (#317, #318, #319).
- **crates.io distribution:** the `musefs` binary is published to crates.io as of
  this release and installable with `cargo install musefs`. A new thin `musefs` wrapper crate
  owns the binary (`musefs-cli` is now a library crate), and a tag-triggered
  release workflow publishes all crates in dependency order.
- **Fuzzing & property tests:** coverage-guided `cargo-fuzz` targets for every
  format parser (FLAC, MP3, MP4, Ogg, WAV), the byte-level primitives (Ogg
  page parsing, base64 windowing, VorbisComment), and the serve path — the
  latter drives the full synthesis pipeline over hostile DB rows and binary tags
  via a fuzzing-gated `Db::with_raw_conn`. Plus `proptest` invariants —
  panic-freedom, the byte-identical audio guarantee, and tag round-trip — an
  end-to-end read-fidelity property, and a `mutagen` interop test asserting an
  independent reader sees the tags we synthesize.

### Changed

- **`mount --db` now requires an existing store.** Mounting against a missing
  database path is rejected before any FUSE setup instead of silently creating
  and migrating an empty store, so a mistyped `--db` fails loudly rather than
  mounting an empty view. `scan --db` still creates the store if absent (#309).

### Fixed

- **Scanner no longer drops files and embedded art silently:** embedded cover
  art over `MAX_ART_BYTES` (and binary tags over `MAX_BINARY_TAG_BYTES`) were
  filtered out at ingest with no log line, so a track whose art exceeded the cap
  appeared to simply have none — indistinguishable from a scan bug. The drop is
  now logged (`RUST_LOG=warn`). Likewise, a supported-extension file that fails
  to parse or errors mid-probe was counted `failed` with the underlying error
  discarded; the reason is now logged. Note: oversized art in `.m4a`/`.m4b`
  files is dropped earlier, inside the format layer, and is not yet logged
  (#284, #343).
- **Lidarr custom-script env var casing:** Lidarr stores custom-script
  environment variables in a .NET `StringDictionary`, which lowercases every key,
  so a Linux script actually receives `lidarr_sourcepath` / `lidarr_eventtype`
  rather than the PascalCase names Lidarr's docs list. The integration read the
  PascalCase names, so with a real Lidarr every import failed and every event
  parsed as unsupported. Lidarr env vars are now resolved case-insensitively.
  Found by the issue #141 real-instance smoke run.
- **VorbisComment parse OOM (DoS):** a crafted comment block declaring a huge
  entry count made `Vec::with_capacity` attempt a multi-gigabyte allocation; the
  pre-allocation is now bounded by the readable byte count. Found by the new
  `vorbiscomment` fuzz target.
- **MP4 box-bounds integer overflow:** an untrusted 64-bit extended box size made
  the box-bounds check (`pos + total`) overflow `usize` — a panic in debug and a
  silent wrap in release that accepted a bogus box length. The addition is now
  checked. Found by the `mp4` fuzz target.
- **ID3v2 parsing unbounded allocation (DoS):** the `id3` crate eagerly allocates
  a frame's declared size (ID3v2.3 frame sizes are plain 32-bit, up to 4 GiB), so
  a crafted tag could exhaust memory at scan time — via an MP3 or a WAV embedded
  `id3 ` chunk. Parsing is now gated on validated ID3v2 frame bounds and an
  ID3v2 tag at offset 0 (the `id3` reader scans forward). Found by the `mp3` and
  `wav` fuzz targets.
- **Scan counters now match their documented contract:** `musefs scan` reports
  every non-audio file (any unsupported or missing extension — `.jpg`, `.cue`,
  `.log`, `.nfo`, cover art, etc.) as `skipped`, and supported-extension files
  that fail to parse (e.g. a corrupt `.flac`) as `failed`. Previously malformed
  files were miscounted as `skipped` and unsupported files were not counted at
  all, so expect `skipped` to be larger than before on a real library (#301).
- **Symlink scans no longer double-count:** with `--follow-symlinks`, a file
  reached via both its real path and a symlink is ingested and counted once
  instead of inflating `scanned`; multiple hardlinks to the same inode are
  likewise collapsed to a single track (#302).
- **Stable inodes on case-insensitive mounts:** the inode allocator is now keyed
  on the case-folded path in case-insensitive mode, so an unrelated deletion that
  flips a merged directory's display casing no longer reassigns a survivor's
  inode (#305).
- **Lidarr autoscan now honors the scan timeout:** an import/release-triggered
  autoscan applies the shared 120s scan timeout, matching the beets and Picard
  integrations, so a wedged `musefs scan` fails with a controlled timeout instead
  of blocking the custom-script process indefinitely (#312).

## [0.2.0] - 2026-05-27

First public release.

### Added

- **Formats:** synthesis for M4A/M4B (MP4), Ogg (Opus, Vorbis, FLAC-in-Ogg), and
  WAV, alongside the existing FLAC and MP3 — metadata generated on the fly from
  the SQLite store and spliced in front of byte-identical backing audio.
- **Arbitrary tag support:** a single canonical tag vocabulary maps common fields
  to each format's native slot (ID3 frame / MP4 atom / Vorbis field); any other
  tag round-trips through the format's extension slot (ID3 `TXXX`, MP4 `----`
  freeform, raw Vorbis field). User-defined key casing is preserved.
- **beets plugin** (`contrib/beets/`): syncs beets' canonical tags and cover art
  into the store keyed by each file's real path, with no remount and no audio
  rewrite.
- **Performance, concurrency & caching pass:** worker-pool offload of blocking
  reads, lock-free virtual-tree swap, per-handle I/O, a bounded LRU header-layout
  cache, debounced single-flighted refresh with stable inodes, kernel/mount
  tuning flags, bounded-memory MP4 resolves, and opt-in `--keep-cache` with
  auto-invalidation.

### Notes

- Read-only mount; tag edits happen out-of-band against the SQLite store and are
  picked up automatically (`PRAGMA data_version` polling). See the README
  [Supported formats](formats/overview.md#supported-formats) section and the per-format
  docs for round-trip limitations.

## [0.1.0]

- Initial MVP (FLAC and MP3 synthesis, virtual tree with beets-style templates,
  `synthesis` / `structure-only` mount modes, auto-refresh, `scan` /
  `scan --revalidate`). Never published publicly; superseded by 0.2.0.

[Unreleased]: https://github.com/Sohex/musefs/compare/v2.0.0...HEAD
[2.0.0]: https://github.com/Sohex/musefs/releases/tag/v2.0.0
[1.3.0]: https://github.com/Sohex/musefs/releases/tag/v1.3.0
[1.2.0]: https://github.com/Sohex/musefs/releases/tag/v1.2.0
[1.1.0]: https://github.com/Sohex/musefs/releases/tag/v1.1.0
[1.0.0]: https://github.com/Sohex/musefs/releases/tag/v1.0.0
[0.2.0]: https://github.com/Sohex/musefs/releases/tag/v0.2.0
[0.1.0]: https://github.com/Sohex/musefs/releases/tag/v0.1.0
