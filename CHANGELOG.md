# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> The `contrib/` Python packages have their own decoupled version and changelog:
> see [contrib/CHANGELOG.md](contrib/CHANGELOG.md).

> The full, detailed changelog (including internal changes) lives in the
> documentation site: <https://sohex.github.io/musefs/changelog.html>.

## [Unreleased]

### Fixed

- **A mount takes up edits while nobody uses it** ([#990](https://github.com/Sohex/musefs/issues/990)). It only looked for them when
  something used it, and that first listing still had the old names. It now looks every `--poll-interval-ms`, or once a second
  if that is `0`. [More in the guide](https://sohex.github.io/musefs/guide/tuning.html#how-soon-edits-show-up).

- **Warnings about failed refreshes are limited to 10 in 30 seconds** ([#990](https://github.com/Sohex/musefs/issues/990)), apart from
  the limit for failed reads. The rest show with `-vv`.

- **A failed refresh is no longer tried again at once on a case-insensitive mount**
  ([#996](https://github.com/Sohex/musefs/issues/996)), the default on macOS. While the store could not be read, each listing
  or lookup could start another rebuild of the whole tree. Requests now wait up to a second first, as on other mounts. The
  same goes for two rarer failures on any mount. With `--poll-interval-ms 0` there is still no wait.

- **Closing a file after a crash inside a read of it can no longer end the mount.** No bug that
  would set this off is known.

- **`mount`, `vacuum` and `migrate` no longer report a database as missing when they cannot access it**
  ([#894](https://github.com/Sohex/musefs/issues/894)). They now show the real error, such as `Permission denied`.
  `mount` also does this for its mountpoint. If an earlier mount there had crashed, it used to say that the folder does
  not exist. All commands now word this the same way: `cannot access …`.

- **A file that `revalidate` cannot read no longer costs another track its tags**
  ([#935](https://github.com/Sohex/musefs/issues/935)). If it may be what that track had, going by its size and times, the
  track stays as it is until the file can be read. Before, a title could end up playing another song.

- **`revalidate --prune` keeps the track of a missing file if a file without a track may be it**
  ([#987](https://github.com/Sohex/musefs/issues/987)), as when a scan could not read it under its new name. It says to run
  `scan`. The other tracks are pruned as before, and the exit code is the same.

### Documentation

- **The guide says which names `--case-insensitive` does not take for the same**: `ß` and `ss`, and accents that are
  stored in different ways ([more](https://sohex.github.io/musefs/guide/mounting.html#upper-and-lower-case)).

- **The guide explains how `--follow-symlinks` affects hard links**: songs that are hard-linked in two folders show up
  once with it and twice without it, if you scan a folder that contains both ([more](docs/src/guide/scanning.md#symlinks)). The behavior has not
  changed.

## [2.0.0] - 2026-12-30

### Added

- **musefs can mount on macOS**, with macFUSE 5.5 or newer on macOS 27 or newer. Until now every mount there failed.
  Nobody has tried it yet, and it guarantees less than elsewhere: other accounts may be able to read the mount, and a file
  can stay as it was after an edit. [What to know first](docs/src/guide/installation.md#macos).

- **`--exclude`** for `scan`, `revalidate` and `migrate`: leaves a folder or file alone, by its
  name at any depth (`lost+found`, `'.Trash-*'`) or by its path. It is not read, and tracks in
  it are neither updated nor pruned, nor moved to another file. [More in the guide](docs/src/guide/scanning.md#leaving-folders-out).

- **Two gauges**: `musefs_trees`, and `musefs_header_bytes_held`, which counts what open files
  hold as well ([#864](https://github.com/Sohex/musefs/issues/864), [#865](https://github.com/Sohex/musefs/issues/865)).

- **A scan that is not on a terminal shows that it is getting on**
  ([#868](https://github.com/Sohex/musefs/issues/868)): a line every ten seconds, or once the file it is at is done,
  also while it lists folders and looks at files that have not changed. The plugins stop a
  scan that shows none for ten minutes, where they used to stop one that took two.

- **`revalidate --prune --dry-run` lists what a prune would delete.** One line for
  each track, with the reason: its file is gone, or is in a form musefs does not
  serve. It writes nothing to the store. A prune printed only a total, and deletes the
  tags edited in the store with the track.

- Path templates take an optional zero-pad spec: `${tracknumber:02}` renders
  track `3` as `03`, so a folder sorts in track order. The spec is `0<width>`
  (up to 255) after the last `:` in a braced field; it pads the leading digits
  of the value and never truncates, so an `N/M` track number becomes `03_12`.
  It applies to whichever field of a `${a|b:02}` fallback chain wins. Existing
  templates are unaffected unless a braced field already contains a `:` — a
  tag key with a colon takes one more after it, an empty spec: `${my:key:}`.
  A malformed spec, or a spec on a `$!{…}` path field or on an earlier field of a
  chain, is rejected when the template is parsed.

- **Path templates can take the year out of a date, and cut a value**
  ([#938](https://github.com/Sohex/musefs/issues/938)): `${date:year}` is `1999` for
  `1999-04-05`, `${albumartist:.1}` the first letter, for alphabetical folders, and
  `${catalognumber:-.4}` the last four characters. A date without a year that can be
  read counts as missing. [More in the guide](docs/src/guide/mounting.md#path-templates).

- **Big-endian RIFX WAV files scan and serve**
  ([#770](https://github.com/Sohex/musefs/issues/770)). A `RIFX` file was refused
  as not a WAV. It is now read with big-endian sizes and served as RIFX, with
  every chunk musefs writes (`LIST`/`INFO`, `id3 `, `data`) sized big-endian, as
  libsndfile writes it. Nothing new is stored: the byte order is read from the
  backing file's own header at serve time.

- **QuickTime keyed metadata is read from M4A files**
  ([#771](https://github.com/Sohex/musefs/issues/771)). A `meta` with the `mdta` handler —
  Apple's `com.apple.quicktime.*` keys, or ffmpeg's `-movflags use_metadata_tags`
  — was never ingested. The scan now reads it at the movie, `udta`, track and
  media levels, maps the well-known keys onto the canonical names and keeps any
  other key verbatim, and takes `com.apple.quicktime.artwork` as the cover when
  no `covr` yields one. The iTunes `ilst` still wins every key it carries. A
  store scanned earlier gains these tags only through `scan --force`, which
  replaces that file's curated tags and art.

- **An owed revalidate is reported until it runs.** `migrate` reports how many
  tracks the upgrade left needing a revalidate, but only once, and that line
  scrolls away. Now `mount`, `scan` and `revalidate` each print a warning with
  the number of tracks that have neither a fingerprint nor a recorded inode, for
  as long as any remain ([#705](https://github.com/Sohex/musefs/issues/705)).

- **`musefs migrate --repair`.** Before copying or writing anything, `migrate`
  now checks that every row in the store survives the schema it is about to
  become, reports what would be refused per table, and stops. A row gets there
  by being written before the constraint that now refuses it, or by a tool with
  the constraints turned off. `--repair` deletes those rows — after the snapshot,
  so they are still in the copy you can go back to — and nothing deletes them
  without it: dropping a row an external writer chose is exactly the class of
  thing that must not happen unasked
  ([#705](https://github.com/Sohex/musefs/issues/705)). The check asks the
  migration's own schema rather than a second description of it, so it reports
  what the upgrade would really do.

- **`musefs migrate`.** An explicit, confirmed store upgrade — the command the
  gated-migration refusal names. It refuses a store anything else has open,
  reports what will change and the free space it needs on each filesystem it
  writes to, snapshots the store to `<db>.v<version>.bak` first so the upgrade
  stays reversible, and then offers to vacuum and to revalidate what the upgrade
  retired. Off a terminal it never blocks on a prompt: `--yes` confirms the
  upgrade, `--no-snapshot`, `--snapshot PATH`, `--vacuum` and `--revalidate`
  answer the rest ([#705](https://github.com/Sohex/musefs/issues/705)). With
  everything on one filesystem the upgrade needs three times the store's size,
  or four with a vacuum, SQLite's temporary directory included; the rebuild runs
  under a rollback journal rather than the write-ahead log, which would have
  held a second copy of every table. The snapshot is written under a temporary
  name and moved into place, so its name only ever holds a complete copy.

- `readdirplus` is implemented, folding the per-entry `lookup` into the
  directory read: a client that stats what it lists — `ls -l`, every media
  scanner — spends one round trip on the directory instead of one more per
  entry. Expect a few tens of percent off a repeat traversal rather than a
  multiple; a cold one is dominated by synthesis, where the round trip is a
  few percent. Directories and the synthetic entries are answered inline, and
  the file entries fan out across the worker pool in rounds, because concurrent
  `lookup`s already spread across that pool and a serially resolved page would
  be slower for a threaded scanner than what it replaces. An entry whose
  attributes cannot be resolved ends the reply page, and the kernel asks again
  from it, rather than being sent with placeholder attributes the kernel would
  apply to a file it already holds.
  `FUSE_READDIRPLUS_AUTO` is requested too, so the kernel keeps using plain
  `readdir` for a listing nobody stats, where the larger entries would only cost
  reply pages. `musefs_readdirplus_total` reports whether the kernel is sending
  the op at all
  ([#667](https://github.com/Sohex/musefs/issues/667)).

- `--trust-backing-mtime` skips the backing re-stat that `getattr` performs on
  a metadata-cache hit, serving the cached size and mtime instead. Off by
  default. It is for backings where a `stat` is a network round trip or a head
  seek rather than a microsecond: the hit path otherwise pays one per track on
  every traversal after the first, and the kernel attr TTL cannot debounce
  across a traversal. `open` and the read paths validate unconditionally either
  way, so a replaced backing file is still caught before any byte is served;
  what the flag trades away is the freshness of the size and mtime a `stat`
  reports between such a change and the next `open`.
  `musefs_trust_backing_mtime` reports the flag state alongside
  `musefs_backing_stats_total`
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
  `musefs_readahead_prefetch_bytes_total` count the backing reads the Phase-2
  prefetch workers issue. The serve-path `musefs_backing_pread_*` counters never
  saw those threads, so a runaway prefetcher was invisible to the daemon's own
  telemetry ([#671](https://github.com/Sohex/musefs/issues/671)).

- `musefs_dir_handle_rejections_total` counts `opendir` calls that could not be
  given a cached directory snapshot, so directory-handle pressure stays visible
  after a burst rather than only as a gauge that reads healthy between samples
  ([#626](https://github.com/Sohex/musefs/issues/626)).
- `musefs_serve_warns_suppressed_total` counts the serve-path failure warnings
  the rate limiter downgraded to `debug`, so log throttling is visible to
  anything scraping metrics. Without it the count escaped only as prose inside
  the next warning that was admitted, and an operator could not tell a quiet
  serve path from one failing faster than it logs
  ([#653](https://github.com/Sohex/musefs/issues/653)).
- `--workers` (env `MUSEFS_WORKERS`) sizes the FUSE worker pool explicitly.
  The default stays auto (2× the CPU count, oversized for I/O-bound work), but
  each worker lazily opens its own read-only SQLite connection, so steady-state
  memory scales with the pool — many-core hosts serving few concurrent readers
  can now cap that component
  ([#631](https://github.com/Sohex/musefs/issues/631)).
- `musefs_process_resident_bytes` (Linux) reports the whole-process RSS, and
  `musefs_sqlite_memory_bytes` reports what SQLite holds across all connections.
  SQLite allocates through libc, so the jemalloc `musefs_alloc_*` gauges never
  saw it — a full-library walk grew the process by hundreds of MB while the
  allocator gauges barely moved
  ([#631](https://github.com/Sohex/musefs/issues/631)). The metrics surface now answers "how
  much memory is this using" honestly.

- **How to copy the store before a prune or a `scan --force`**
  ([#909](https://github.com/Sohex/musefs/issues/909)): the guide says it, and `musefs-scan.service`
  has a line to turn on that does it before each run.
  [More in the guide](https://sohex.github.io/musefs/guide/maintenance.html#copying-the-store-first).

### Changed

- **`scan` says how many files moved, and `revalidate` how many are missing**
  ([#954](https://github.com/Sohex/musefs/issues/954)): `1 added, 11 moved` in place of `12 file(s)`, and `3 missing`. So
  [a file that was moved and not recognised](docs/src/guide/moving-files.md#if-a-track-was-left-behind) shows before a prune deletes its
  edits.

- **The documentation is arranged anew.** Each page has the common case first. Path templates, moved and renamed
  files, upgrading the store, and drives and network storage have [pages of their own](docs/src/guide/templates.md), and the
  upgrade notes begin with [a short list of steps](docs/src/release-notes.md#upgrading-from-v130).

- **More tags have a key of their own** ([#886](https://github.com/Sohex/musefs/issues/886)), such as names to sort by and the label.
  A path template with an old name
  [needs the new one](docs/src/release-notes.md#names-of-tags-in-path-templates).

- **The systemd timer scans, and no longer prunes**
  ([#889](https://github.com/Sohex/musefs/issues/889)). `musefs-scan.service` ran
  `revalidate --prune`, which takes a file that was renamed for a deleted one, and its edited tags
  with it. It now runs `scan`, which finds such a file, and then `revalidate`. So it also adds new
  files each day, and makes the store if there is none. Pruning is a line to turn on in the unit.
  [More in the guide](https://sohex.github.io/musefs/integrations/systemd.html#install).

- **MP3, WAV and M4A: the album artist ids and the album type have a key of their own.**
  `MusicBrainz Album Artist Id` and `MusicBrainz Album Type` are scanned as
  `musicbrainz_albumartistid` and `releasetype`, as in a FLAC, and those keys are served
  under the names that players look for. A store that already has the old names serves them
  as before.

- The published crates no longer include integration tests and benches that
  cannot build outside the repository: they reach sibling crates or a
  `test-support` feature through path-only dev-dependencies, which cargo strips
  at publish. `musefs` keeps its tests, which build.

- **The store's `tracks` table is rebuilt** by the 2.0.0 migration, which is
  what makes the upgrade gated: `musefs migrate` runs it, and the store then no
  longer opens with an older musefs. One rebuild carries every `tracks` schema
  change this release wanted, because SQLite cannot add `AUTOINCREMENT`, change
  a column's type or alter a `CHECK` in place:

  - `tracks.id` is `INTEGER PRIMARY KEY AUTOINCREMENT`, so a deleted id is never
    handed out again ([#678](https://github.com/Sohex/musefs/issues/678)). The
    incremental refresh reads an id as a persistent identity, and the default
    allocator let a pruned track and a freshly ingested replacement collide on
    id, format *and* `content_version` — a substitution the refresh then blessed
    as a no-op, leaving the mount listing a track that was gone and hiding one
    that was there until it was remounted. The id is also immutable now
    ([#762](https://github.com/Sohex/musefs/issues/762)): `UPDATE tracks SET id`
    is refused. A track with no tags, art or structural blocks could otherwise
    be rekeyed — onto a deleted id included — and the mount kept listing it
    under the old id as well; the changelog now records both ids regardless.
  - `tracks.backing_path` is a `BLOB`
    ([#680](https://github.com/Sohex/musefs/issues/680)). A filesystem path is
    bytes; the lossy text round-trip could collapse two distinct files onto one
    row. **This breaks external writers**, including the `contrib` plugins:
    SQLite never compares a `TEXT` value equal to a `BLOB`, so a lookup binding
    a string now matches nothing rather than failing. The plugins encode and
    decode at the boundary (`path_param`/`path_value`); third-party writers must
    do the same. The column is also capped at 64 KiB
    ([#758](https://github.com/Sohex/musefs/issues/758)), a portable ceiling
    past any platform's path limit, and every reader checks the length before
    loading the path, so a crafted store can no longer choose how much the mount
    allocates for it.
  - `tracks.backing_ino` is added
    ([#674](https://github.com/Sohex/musefs/issues/674)), for backing
    filesystems that store no sub-second timestamps and where a same-size
    replacement could otherwise pass the freshness guard. Zero means *not yet
    known*, so an upgraded store is not taken dark; the guard arms as
    `musefs revalidate` re-probes each row, and for every row a scan newly
    ingests. An inode is recorded only on filesystems known to keep their
    numbers across a remount, ext4, btrfs, XFS, ZFS, APFS and NFS among them
    ([#757](https://github.com/Sohex/musefs/issues/757)). FAT and exFAT renumber
    files on every mount, and SMB, FUSE and overlayfs mounts can, so they record
    none; FAT and exFAT are not recommended as backing storage.
  - A backing file dated before 1970 is no longer refused
    ([#696](https://github.com/Sohex/musefs/issues/696)). The lower bounds on
    `backing_mtime_ns` and `backing_ctime_ns` are gone, so an archival rip
    reaches the mount instead of being counted as a failed file.
  - Constraints now pin storage classes rather than declaring affinities
    ([#718](https://github.com/Sohex/musefs/issues/718)), and the checksum
    columns ban an embedded NUL
    ([#693](https://github.com/Sohex/musefs/issues/693)) — `length()` on `TEXT`
    stops at the first one, so 64 valid characters followed by NUL and anything
    at all satisfied a `length() = 64` identity check.

  Every row, id and child row is carried across the rebuild, and
  `content_version` is preserved rather than bumped: it is what every cache
  keys on, so a bump would invalidate every layout in the store for a migration
  that changed no audio. Fingerprints are retired in the same pass
  ([#691](https://github.com/Sohex/musefs/issues/691)), which `musefs migrate`
  already reports and offers a `revalidate` for. Every `content_hash` is cleared
  with them, since a pre-2.0.0 rescan could leave one describing bytes its file
  no longer holds; `musefs revalidate --checksum=full` recomputes them
  ([#689](https://github.com/Sohex/musefs/issues/689)).

- **`tags` and `track_art` are rebuilt by the same migration.**

  - A track's text tags and its binary tags no longer share one ordinal space
    per key ([#663](https://github.com/Sohex/musefs/issues/663)). `tags`' primary
    key becomes a unique index that folds the class in as a fourth column, so a
    writer that rewrites one class alone — as the beets and Picard plugins do,
    scoping their delete so scanner-written binary payloads survive a sync —
    can no longer collide with an ordinal the other class holds.
  - Tag and art-link ownership is immutable
    ([#717](https://github.com/Sohex/musefs/issues/717)). Moving a row between
    tracks with `UPDATE ... SET track_id` is refused; replace by
    delete-then-insert, which both plugins already do. Reparenting used to leave
    the *old* track serving a stale layout under a `content_version` that still
    matched, because the update triggers bumped only the new owner — those now
    bump both regardless.
  - `track_art` gains `mime`, `width`, `height`, `depth` and `colors`, and `art`
    gives up `mime`, `width` and `height`
    ([#716](https://github.com/Sohex/musefs/issues/716)). Those describe one
    file's embedded picture, not the image bytes every file shares, so owning
    them on the deduplicated `art` row meant whichever copy was scanned first
    chose them for every track using that image — including its declared MIME
    type. An `art` row is now the content and its identity and nothing else:
    `id`, `sha256`, `byte_len`, `data`. **The migration cannot restore what
    ingest already discarded:** it copies the shared values to every link
    before dropping them. A `revalidate`, which `musefs migrate` offers,
    restores the true per-embedding values for every picture a file embeds
    itself ([#746](https://github.com/Sohex/musefs/issues/746)).
  - Both tables gain storage-class constraints
    ([#718](https://github.com/Sohex/musefs/issues/718)), and the tag key and
    art description ban an embedded NUL
    ([#693](https://github.com/Sohex/musefs/issues/693)).

- **`structural_blocks` is rebuilt too**, so every core table now pins its
  storage classes ([#732](https://github.com/Sohex/musefs/issues/732)). It was
  the one table the migration would otherwise have left alone, which is what
  made it the last one where a schema-valid row could still reach the Rust side
  as a conversion failure. The migration already held its rows while `tracks`
  was rebuilt, so this cost a drop and a create rather than another copy. Its
  rows now refuse `UPDATE` too
  ([#759](https://github.com/Sohex/musefs/issues/759)): the scanner replaces
  them by delete-then-insert, and an in-place rewrite changed what a FLAC header
  is built from without invalidating the cached layout.

- **`art` is rebuilt by the same migration.**

  - `art_reject_content_update` now covers the row's **key**
    ([#719](https://github.com/Sohex/musefs/issues/719)). Changing `art.id`
    changes none of the content columns, so the guard's condition was false and
    the one write that orphans every link to a row was the one it did not stop.
    That is only reachable by a writer running with foreign keys off — which is
    a writer this store already builds defences against.
  - Storage-class constraints and the NUL ban land here too
    ([#718](https://github.com/Sohex/musefs/issues/718),
    [#693](https://github.com/Sohex/musefs/issues/693)), including an upper
    bound on the geometry that the range check never had.
  - An `art.sha256` must be 64 lowercase hex characters
    ([#761](https://github.com/Sohex/musefs/issues/761)), and `fingerprint` and
    `content_hash` follow the same rule. Deduplication matches the digest as
    text, so the same image filed under an uppercase digest was stored twice.
    musefs and the plugins have always written lowercase, so only a store
    another tool wrote is affected — and there `musefs migrate` refuses such
    a row, and `--repair` gives it the digest its image has.

- **The public enums a downstream crate matches on are `#[non_exhaustive]`**
  ([#708](https://github.com/Sohex/musefs/issues/708)): the error enums,
  `Format`, the scan and mount option enums, `ScanProgress`, and `musefs-cli`'s
  `Command` and value enums. A `match` on one outside its crate needs a wildcard
  arm; in exchange, a new audio format or error case is no longer a breaking
  change. `Segment`, `Extent`, `ogg::Codec`, `Mp4ScanError` and `WarnDecision`
  stay exhaustive on purpose.

- **Public structs that grow are `#[non_exhaustive]` too**
  ([#743](https://github.com/Sohex/musefs/issues/743)):
  configuration a caller builds from defaults (`ScanOptions`, `MountConfig` —
  which gains a `Default` — `FuseConfig`, and `musefs-cli`'s argument structs)
  and results no other crate builds, as are `DbPool`, `ChecksumWrite` and
  `TableRejections`. Outside its crate, start from `default()` and assign the
  fields you change. `ogg::Chaining` stays exhaustive, so a new verdict fails to
  compile in the scanner rather than being served by default. The store's write inputs and the synthesis
  inputs stay exhaustive, so a new store column is still a breaking change for
  Rust code that writes rows.

- **Rust crate API.** Beyond the `#[non_exhaustive]` marking, the crates'
  public API follows the store: paths are `PathBuf`, picture metadata moves from
  `Art`/`NewArt` to `TrackArt` (and `ArtInput`/`EmbeddedPicture` gain `depth`
  and `colors`), `BackingStamp` gains an inode compared through `matches_live`,
  and `Attr`/`ResolvedFile` report a `VirtualMtime`. Checksum writes take a
  `ChecksumWrite`; `Db::open` refuses a gated store with `StoreNeedsMigration`,
  and `PendingMigration` drives `musefs migrate`; `StoreInUse` names its
  operation, and `ArtDigestMismatch`, `DerivedStateStale`, `TrackIdentity`,
  `refresh_embedded_art`/`EmbeddedArt` and `count_tracks_awaiting_revalidate`
  are new, as are `Db::upsert_track_with_checksums` (and its `BulkWriter` twin),
  `DbError::WrongStorageClass`, `DbError::AmbiguousDuplicatePath`,
  `limits::MAX_ROW_BYTES`, `DuplicatePath` (re-exported with `Rejections` and
  `TableRejections`) and `Rejections::{duplicates, relinked}`,
  `TreeSnapshot::generation`, `musefs_cli::parse`, and for MP3 `mp3::read_metadata`/`Mp3Metadata`,
  `mp3::locate_trailer`/`Mp3Trailer` and `Mp3Bounds::id3v2_tags`.
  `Segment::OggAudio`, `FuseTelemetry`, `render_prometheus`, the
  virtual tree's name types and `DbError::FieldTooLarge` change shape too. The
  [release notes](https://sohex.github.io/musefs/release-notes.html#upgrading-from-v130)
  list every break.

- **The help of `--max-readahead-kib` no longer says that a larger value helps**
  ([#952](https://github.com/Sohex/musefs/issues/952)). No measurement showed it, and the
  kernel uses its own maximum for anything larger. The flag works as before.

- A first scan is about 9% faster than in 1.3.0
  ([#957](https://github.com/Sohex/musefs/issues/957)): it compiles its SQL
  statements once, and not again for each file.

- The serve path no longer zero-fills buffers a read is about to overwrite
  ([#670](https://github.com/Sohex/musefs/issues/670)). Backing-audio segments,
  Ogg audio pages and read-ahead windows, whether a read or the background
  prefetch filled them, were zero-filled and then overwritten
  by the positioned read; the bytes now land in the buffer's uninitialized
  capacity, committed only as far as `pread` reports. Against high-latency
  backing nothing visible changes; against page-cached or NVMe reads it is one
  of the few costs left on the path.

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
  ([#662](https://github.com/Sohex/musefs/issues/662)). It exits **2** (`scan`
  completed, at least one file failed) where it previously exited **1** (hard
  error), and the store ends up holding every other file in the library rather
  than only the batches committed before the abort. Scripts that treated a
  constraint violation as a stop signal no longer get one: check the exit code
  and the `failed N: … rejected=N` summary. See
  [Scanning](https://sohex.github.io/musefs/guide/scanning.html#scan).
- The `tags.value` cap rises from 256 KiB to 16 MiB − 1, and
  `track_art.description` from 1 KiB to 8 KiB (schema `MIGRATION_V3`). The new
  tag cap is FLAC's 24-bit metadata-block ceiling — the largest tag synthesis
  could ever serve — so the store no longer refuses a tag the format itself can
  carry. The step only widens constraints, so it carries every existing row
  across and needs no rescan. It would apply on any open by itself, but in 2.0.0
  it sits ahead of the gated migration, so `musefs migrate` applies it with the
  rest ([#749](https://github.com/Sohex/musefs/issues/749)).
- A backing file whose metadata exceeds a store limit now fails **that file**
  instead of being stored with the offending part quietly dropped. Oversize
  embedded art and binary tags were previously omitted from an otherwise-stored
  track with only a `warn` to show for it, which is easy to lose in a scan of
  ten thousand files and leaves a mount silently missing data. Such a file is
  now logged with its path, what was too big, its size and the limit, counted
  `failed`, and skipped; the rest of the directory scans normally.
- Serve-path failure warnings are rate-limited: a burst of 10 per 30-second
  window logs at warn, the rest drop to debug, and the first warn of each new
  window carries the suppressed count. A library walk over missing backing
  files previously warned once per file — 200,000 lines (tens of MB of log)
  for a single enumeration. The read load-shed (`EAGAIN`) warning shares the
  same limiter, since a saturated client retries in a tight loop. The limiter is
  now process-wide rather than FUSE-local, so the warns emitted from inside
  synthesis — a dropped Vorbis tag key, over-cap art, a failed art-blob read —
  are bounded by the same budget instead of bypassing it
  ([#650](https://github.com/Sohex/musefs/issues/650)). Log targets are
  unchanged: each warning is still attributed to the module that raised it, so
  per-crate `RUST_LOG` filters keep working.
- Scan failures are broken down by reason, and the per-file warnings capped
  ([#651](https://github.com/Sohex/musefs/issues/651)). A scan ending `failed 37`
  now also logs `failed 37: unparseable=30, io=5, oversize=2` — the four reasons
  partition the count exactly — plus `walk errors N: unreadable=…, symlink=…`
  for entries the walk never queued. Previously `failed N` had no explanation
  and the only way to get one was to read N individual warnings out of the
  scrollback. Per-file skip warnings are capped at ten per reason per scan;
  past that, one line says the rest are going to `debug`, and they do.
  **The per-extension skip breakdown moves from `warn` to `info`**, so it now
  needs `-v` or `RUST_LOG=info`: cover art and `.cue`/`.log` sidecars are the
  normal contents of a library, so that line fired on every healthy scan, and a
  warning that always fires teaches operators to filter warnings out — which
  would now also cost them the failure summary that matters. The `skipped N`
  count itself is unchanged and still prints at any log level.
- Worker read connections now cap their SQLite page cache at 512 KiB (the
  default is ~2 MiB). The serve path opens one connection per worker thread
  (2× CPUs), so the default multiplied into hundreds of MB of steady-state RSS
  after a full-library enumeration; the cap saved ~110 MB on a 200,000-track
  walk with 64 workers and no measured latency change
  ([#631](https://github.com/Sohex/musefs/issues/631)). The tuning guide
  now documents the post-enumeration steady state as the number to size a host
  against, and the transparent-hugepage inflation some distros' `THP=always`
  default adds on top.

- **Migrations are classified transparent or gated.** A schema step used to be
  applied as a side effect of opening the store, whatever it did. A gated step —
  one that rewrites data, needs the store's size again in free disk, or ends
  compatibility with older musefs builds — is now refused on open, with an error
  naming the `musefs migrate` command that applies it deliberately. Transparent
  steps still just happen, and a store being created is never gated. `mount` and
  `vacuum` therefore no longer upgrade an older store implicitly
  ([#706](https://github.com/Sohex/musefs/issues/706)). While a gated step is
  pending an open applies nothing at all, not even the transparent steps ahead
  of it, so the previous release still opens the store until `musefs migrate`
  has run ([#749](https://github.com/Sohex/musefs/issues/749)).

  A gated step may only be introduced by a **major** release, which a `const`
  assertion enforces at build time: crossing a major version may ask for
  `musefs migrate`, and a minor or patch upgrade never will.

- An in-place store schema upgrade now announces itself
  ([#649](https://github.com/Sohex/musefs/issues/649)). `Db::open` applies a
  transparent migration on every open, so an older store was rewritten
  irreversibly on the first `musefs scan` after a binary upgrade with nothing
  said about it — and the
  first the user heard of it was `StoreTooNew` when they tried to run the older
  build again. The announcement is at `warn` (once per store per schema bump,
  so it is in the scrollback when it is needed) and names both versions;
  completion is at `info`. Creating a fresh store stays at `info`, and opening
  an already-current store stays silent.
- The virtual tree stores each node name in one shared allocation instead of
  five copies, cutting about a quarter of its resident cost (~1.7 KB to ~1.3 KB
  per track, measured over 200,000 tracks). The tuning guide now documents the
  footprint and how to size a host against it
  ([#617](https://github.com/Sohex/musefs/issues/617)).
- The mount no longer keeps a second copy of every file's rendered path to find its
  inode by, taking a further ~15% off the tree's resident cost. The saving tracks path
  length, so a deeper `--template` gains proportionally more
  ([#629](https://github.com/Sohex/musefs/issues/629),
  [#836](https://github.com/Sohex/musefs/issues/836)).
- **A file's inode number belongs to its track** and stays the same when the file is
  renamed, across refreshes and remounts. It used to belong to the path
  ([#836](https://github.com/Sohex/musefs/issues/836)).
- Full tree rebuilds and the head of every scan read only the columns they use
  instead of materializing whole track rows
  ([#621](https://github.com/Sohex/musefs/issues/621)).
- `readdir`'s fallback for an unknown directory handle runs on the worker pool
  instead of on the FUSE dispatch thread
  ([#623](https://github.com/Sohex/musefs/issues/623)), like every other
  blocking operation. That matters now that an over-cap `opendir` makes it the
  normal path for large directories.

### Removed

- **`scan --revalidate`** and its `MUSEFS_REVALIDATE` variable
  ([#707](https://github.com/Sohex/musefs/issues/707)).
  Deprecated since 1.2.0 in favour of the `revalidate` subcommand, the flag is
  now a usage error, and `scan` refuses to start while the variable is set
  rather than silently running a full scan in its place. `musefs_cli::run_scan`
  loses its `revalidate` parameter.

- **`scan --fast` and `--strict`**, replaced by `--match=auto|fast|strict`, and
  `MUSEFS_FAST`/`MUSEFS_STRICT` by `MUSEFS_MATCH`
  ([#709](https://github.com/Sohex/musefs/issues/709)). `auto` is the
  default and behaves as passing neither flag did. The old flags are usage
  errors, and the old variables are refused with the value to use instead.
  `musefs_cli::run_scan` takes a `MatchMode` in their place.

- `musefs-fuse` no longer exports `MusefsFs`. A session made from it by hand had no way to
  tell the kernel of a refresh. Mount with `mount` or `mount_with`.
- **Test scaffolding is no longer published API**
  ([#710](https://github.com/Sohex/musefs/issues/710),
  [#751](https://github.com/Sohex/musefs/issues/751)), and neither is anything only
  a test called. These are compiled for tests only:
  - `musefs-core`: `scan_directory_full_oracle`, the `*_for_test` methods on
    `Musefs`, `Musefs::read` and `Musefs::parent`, `VirtualTree::track_id`,
    `metrics::reset`, the default-option shims `scan_directory` and
    `revalidate`, and the backing-read fault seam (`metrics::BackingFault`,
    `BackingFaultGuard`, `set_backing_fault` and `set_fault_pread`), which the
    published `metrics` feature no longer carries;
  - `musefs-db`: the `*_for_test` methods on `Db`, `seed_store_at_version`,
    `get_art` and its `Art`, `get_art_meta`, `get_track_art`, `tags_grouped`,
    `read_binary_tag_chunk` and `user_version`;
  - `musefs-format`: `ogg::page_test_support`, `ogg::patch_page_header` and
    `mp4::read_binary_tags`;
  - `musefs-fuse`: `spawn` and `spawn_with`.

  Nothing outside the test suites called them.

### Fixed

- **NFS clients of a shared mount see retags and new songs** ([#944](https://github.com/Sohex/musefs/issues/944)). A client that had listed a folder
  kept the old names until it mounted again. A folder now gets a new modification time when something in it
  is added, removed or renamed. It used to have the time of the mount for as long as that lasted.
  The guide has a section on [sharing the mount](docs/src/guide/mounting.md#sharing-the-mount-over-the-network),
  with two limits that stay: with Samba 4.22 or later, clients can go on showing old names unless you turn
  off its directory leases, and with NFS 3 a song that is open can fail with "Stale file handle".

- **The guide says why songs that were copied to a NAS over NFS 4.2 can be refused** ([#945](https://github.com/Sohex/musefs/issues/945)): the
  NFS server of Linux can replace their modification time after the scan.
  [How to avoid it, and what helps](docs/src/guide/installation.md#songs-copied-to-a-nas-over-nfs-42).

- **`--allow-other` lets other accounts in** ([#943](https://github.com/Sohex/musefs/pull/943)). With it, and with
  `--owner` or `--group`, every account but the one that mounted still got "Permission denied". With the
  default modes, [every account on the machine can now read such a mount](docs/src/release-notes.md#upgrading-from-v130),
  and root can whatever the modes are. [More in the guide](docs/src/guide/configuration.md#ownership-and-permissions).

- **Tags that a plugin writes are where players look for them**, and an M4A keeps its names to sort
  by ([#886](https://github.com/Sohex/musefs/issues/886)).

- **An edited credit replaces the old one in an MP3 or a WAV**
  ([#937](https://github.com/Sohex/musefs/issues/937)), such as the arranger, the producer or a performer. Files that are in
  the store already [may need a new scan](docs/src/release-notes.md#credits-in-mp3-and-wav-files).

- **A title no longer plays another song after files took each other's names**
  ([#890](https://github.com/Sohex/musefs/issues/890)). `revalidate` now leaves such a track as it was, names both files and exits
  `2`. [More in the guide](docs/src/guide/maintenance.md#files-that-took-each-others-names).

- **The `._` files that macOS writes beside songs no longer fail a scan**
  ([#892](https://github.com/Sohex/musefs/issues/892)). On exFAT and FAT drives and many network
  shares there is a `._01.flac` for each `01.flac`. Every `scan` counted them as failed and exited
  `2`, so `scan && mount` never got to the mount. They are `skipped` now, by their name and their first
  bytes. [More in the guide](docs/src/guide/scanning.md#files-that-macos-writes-beside-songs).

- **An M4A keeps the tags that musefs has no name for**
  ([#932](https://github.com/Sohex/musefs/issues/932)), such as the narrator, the publisher and the
  descriptions of an audiobook. They were dropped. They are kept under the name they have in the
  file, such as `mp4:©nrt`. The names to sort by are still dropped. [What to do about files that are
  in the store already](docs/src/release-notes.md#upgrading-from-v130). [More in the guide](docs/src/formats/m4a.md#what-round-trips).

- **Audiobooks are served as `.m4b`, and keep the mark that says what they are**
  ([#929](https://github.com/Sohex/musefs/issues/929)). They were served as `.m4a`, and the media type
  in the file (`stik`) was dropped. It is the tag `itunesmediatype` now. [What to do about files that
  are in the store already](docs/src/release-notes.md#upgrading-from-v130). [More in the guide](docs/src/formats/m4a.md#audiobooks).

- **Ogg Vorbis files are served as `.ogg`, and Ogg FLAC files as `.oga`**
  ([#923](https://github.com/Sohex/musefs/issues/923)). They were `.vorbis` and `.oggflac`, which
  programs that go by the extension do not know. Their paths in the mount change, so
  [playlists and media libraries need an update](docs/src/release-notes.md#upgrading-from-v130). [More in the guide](docs/src/guide/mounting.md#path-templates).

- **Songs that are hard links where SQLite writes are no longer destroyed.** SQLite keeps
  files called `library.db-wal`, `-shm` and `-journal` beside the store, and goes by their
  names alone. If one was a hard link to a song, any command wrote over the song, `mount`
  included. Now musefs and the plugins do not open a store beside a file with such a name
  that has another name too, or that they can tell is not SQLite's, and say which one it is.
  What they can tell has [limits](docs/src/contributing/guarantees.md#the-files-of-the-library-stay-as-they-are).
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

- **Many tracks with one name no longer take ages to mount** ([#884](https://github.com/Sohex/musefs/issues/884)). With a
  template that untagged files all render the same with, 20,000 of them took 40 seconds, and
  take less than one now. Refreshes had the same fault, and so had names that differ only in
  case, with `--case-insensitive`, or only near the end of a very long name.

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

- **`scan` refuses a file that the mount could not open**
  ([#870](https://github.com/Sohex/musefs/issues/870)): one with over 4,096 tags, binary
  tags or pictures, with FLAC tags that only just do not fit, or, for an MP3 or a WAV,
  with more than fits in one ID3 tag. It was stored without a word, and every open of it
  failed. The limits are
  [listed](https://sohex.github.io/musefs/architecture/store.html#what-one-track-can-hold).

- **A file whose other hard link is removed keeps serving** (#830). That moves the
  file's ctime, and the mount refused it until a `revalidate`. When ctime is all
  that changed, the mount now checks the file's fingerprint and serves it if it
  matches.

- **`scan` no longer stores the Lidarr plugin's ownership marker** from a file
  copied out of a mount, which let the plugin delete that file's row (#829).

- **Scans and prunes keep what another program has just written**
  ([#841](https://github.com/Sohex/musefs/issues/841),
  [#842](https://github.com/Sohex/musefs/issues/842)). Each decided what to do and
  wrote later. A plain `scan` could put a file's own tags over the ones a plugin had
  written meanwhile, `revalidate` could bring back a deleted track, and a prune could
  delete a track that had just been moved or tagged, or whose drive had just come
  back. That goes for the tracks of files musefs does not serve too. `revalidate` could
  also store the sizes of a file that had been replaced since, and a scan could move a
  track and its tags to a file that had just taken the place of the moved one. Each now decides again with
  the store locked.

- **A scan no longer aborts with `database is locked`** when a plugin writes at the
  wrong moment ([#855](https://github.com/Sohex/musefs/issues/855)). It waits its turn.

- **`revalidate --prune --follow-symlinks` deletes nothing outside its target**
  ([#840](https://github.com/Sohex/musefs/issues/840)). It deleted the tracks of files
  musefs does not serve wherever a link led to them.

- **`revalidate` takes a target inside another one as covered by it**
  ([#854](https://github.com/Sohex/musefs/issues/854)). It could refuse to prune the
  inner one, say that nothing was deleted, and delete its tracks with the outer one. A
  dry run counted its files twice. Both are now done in one pass. If none of the inner
  one's files is there, its tracks are kept unless you add `--confirm`.

- **`revalidate --prune` does nothing while one of its targets is missing.** It did those
  named before it, and could delete the tracks of a missing drive that was inside one.

- **A FIFO in place of a music file hangs neither a scan nor a mount.**

- **`revalidate --prune` does not take a file that it cannot look at for a sign that a
  drive is there.** One file in a folder without permissions was enough.

- **`revalidate --prune` does not take hidden files for a sign that a drive is there.** A
  `.DS_Store` left in a drive's folder was enough for its tracks to be deleted.

- **`revalidate --prune` of single files no longer reads the whole store for each one**,
  as `beet musefs --revalidate` with a query gives them.

- **`--follow-symlinks` updates every track of a file with several names.** Where two
  hard links each had a track, `revalidate` and `scan --force` updated only one of
  them, and the other was not served once the file had changed. A new name for a file
  that has a track no longer gets a second one.

- **`scan` and `revalidate` of single files no longer read the whole store for
  each one.** A file named as a target now reads its own row, so a plugin syncing
  hundreds of files into a large store does not run into its time limit.

- **A FLAC or Ogg file over 64 MiB is no longer stored with its audio cut
  short.** A file whose metadata ran the bounded probe out of retries — large
  blocks past the first window, several cover images — was probed again over
  only its first 64 MiB, and its audio end was taken from that buffer's length
  rather than the file's. A 100 MiB FLAC with five pictures stored 63.5 MiB of
  audio, and the mount served it truncated. Each widening now at least doubles
  the window, so the probe always reaches every byte up to the ceiling and
  measures against the real file. `revalidate` re-probes a row cut short this
  way, once, correcting its bounds and keeping its tags and art. The same path
  read a chained Ogg's final page from the buffer rather than the file, and
  refused the file as unparseable where `revalidate --prune` could not act on
  it.

- **After a refresh, the mount serves nothing old.** Several ways are closed in which a
  read could get a file's previous bytes, or another track's:
  - Two tracks that traded names, or a name that passed to another track, changed what an
    open file was reading, and `stat` and `--keep-cache` reads could go on giving the
    previous track's size and bytes. An open file now stays the track it was opened as,
    whatever it is called ([#836](https://github.com/Sohex/musefs/issues/836),
    [#778](https://github.com/Sohex/musefs/issues/778)).
  - A read at the moment of a refresh could put a file's old bytes back in the kernel's
    cache for good ([#838](https://github.com/Sohex/musefs/issues/838)).
  - With `--keep-cache false`, a file that stayed open kept its old pages
    ([#839](https://github.com/Sohex/musefs/issues/839)).
  - Listing a folder that was opened before a refresh could bring back a name that was
    gone or had passed to another track
    ([#866](https://github.com/Sohex/musefs/issues/866)).
  - On FreeBSD, `--keep-cache` is now off by default, because its kernel can go on serving
    a changed file's old bytes. Reads there all reach musefs, which is slower for repeated
    and small ones. A folder that a program had open already is no longer listed as it was
    ([details](docs/src/guide/installation.md#freebsd)).
  - A name that is gone disappears with the refresh, not when its cache time runs out.
  - A file that is open when `--skip-on-missing` hides its track can be read to its end,
    and no longer fails with "No such file".
  - On a filesystem without lasting inodes, a file that was open while its original was
    replaced could go on giving the old audio behind the new tags. Reading it now fails
    until it is opened again, as it does elsewhere.
  - A file could keep a wrong name until the next full rebuild, if a track was retagged to a
    name such as `X (2)` that the mount had already given out to tell two tracks apart.
  - If the change log was emptied from outside twice in a row, the second change was
    missed.
- **A scan that finds changed bytes always says so**
  ([#837](https://github.com/Sohex/musefs/issues/837)). `revalidate --checksum full` could
  find that a file no longer matched its full hash and leave the mount serving the old
  bytes, because the fingerprint, which samples the audio, still agreed, and so could the
  first one a file got. A different
  fingerprint beside an unchanged size, mtime and ctime was not acted on either, and left
  the old file's full hash in place. And a WAV, Ogg or M4A whose own header changed, a
  WAV's sample rate for one, kept its fingerprint.

- **A change in how tags are read no longer changes the fingerprint of a file**
  ([#949](https://github.com/Sohex/musefs/issues/949)), so later versions still recognise a file
  that was moved. It is a hash of the bytes that the tags are in, and not of what is
  read from them. A FLAC, an MP3 or a WAV that is moved and also rewritten with the same tags
  in other bytes is no longer recognised.

- **A served M4A no longer carries the file's QuickTime keyed metadata beside
  the store's tags** ([#771](https://github.com/Sohex/musefs/issues/771)).
  Synthesis rebuilt the iTunes tags from the store but copied a keyed `meta` at
  the movie, track or media level through verbatim, so after an `artist` edit
  the file carried both artists, and which one a player showed depended on the
  player. Those boxes are now dropped, and the chunk offsets follow the smaller
  `moov`.

- **An empty boolean environment variable reads as unset.** `MUSEFS_QUIET=`,
  which is how a systemd unit or an env file blanks a variable, made the command
  exit `2` with a usage error, and so did every boolean flag's variable. The flag
  now keeps its default. A non-empty value that is not a boolean is still
  refused.

- **A WAV whose waveform is a `LIST('wavl')` is refused by name**
  ([#769](https://github.com/Sohex/musefs/issues/769)). It was skipped as
  unparseable. No mainstream decoder plays that layout, so it is now counted as
  `unsupported` with the reason "waveform stored as LIST('wavl')", and a
  stored row for a WAV later rewritten that way is removable by
  `revalidate --prune`. The WAV format page now states the supported surface:
  RIFF and RIFX, and what is refused.

- **Upgrading a 1.0.0 store no longer drops long tags.** The 1.1.0 step that made
  `tags.value`'s cap count bytes rebuilt the table at 256 KiB and deleted every
  tag past it, which 1.0.0's character-counted cap had admitted and served (a
  multibyte lyrics tag, for one). `musefs migrate` reported nothing, since the
  step after it would have kept the row. That step now rebuilds at the widened
  16 MiB − 1 cap, so a store still at schema version 1 keeps every tag.

- **`musefs vacuum` no longer holds the store after being refused.** When another
  connection had the store open, the refused claim left the vacuuming connection
  in exclusive locking mode, so its next statement locked everything else out
  ([#721](https://github.com/Sohex/musefs/issues/721)).

- **A track deleted before the upgrade keeps its id retired.** The rebuild set
  the id sequence to the highest id still standing, so a track deleted from the
  top of the range before `musefs migrate` could have its id handed out again,
  while the changelog still named it for the old track
  ([#678](https://github.com/Sohex/musefs/issues/678)). A changelog row naming id
  9223372036854775807, which the old ring accepted, is skipped rather than
  seeding the sequence at its maximum, where the upgraded store could not have
  added another track.

- **A rewrite that changes only a file's ctime invalidates its synthesized
  file**, unless the best checksum the track had is written again with the new stamp and
  so proves the bytes unchanged. A same-size rewrite that restored its mtime left
  `content_version` and the served mtime untouched, so a kernel page cache kept
  serving the old bytes; a chmod still does not bump.

- **Reading a hostile store row is bounded where the value is loaded.** Every
  connection limits a string, blob or row to the widest the schema admits
  (16 MiB + 1117 bytes), so SQLite refuses anything larger instead of loading it
  before musefs's own length guards run; and the `backing_path` readers refuse a
  path over its cap, or not stored as bytes, without loading it
  ([#693](https://github.com/Sohex/musefs/issues/693),
  [#758](https://github.com/Sohex/musefs/issues/758)).

- **`musefs migrate --repair` is less destructive and all-or-nothing**
  ([#705](https://github.com/Sohex/musefs/issues/705),
  [#761](https://github.com/Sohex/musefs/issues/761),
  [#852](https://github.com/Sohex/musefs/issues/852)). A picture under a wrong digest or
  length is corrected instead of deleted, or its links move to the row that already holds
  the same image, each with its own type and dimensions; that is so for a digest that is
  another picture's too, which `migrate` now names, and which does not stop an upgrade
  without `--repair`; a path stored twice (as text and as bytes)
  keeps the row carrying tags or picture links, and is refused for you to
  resolve when both do; and the deletes run inside the upgrade's transaction, so
  an upgrade that fails leaves the store unchanged. `migrate` reports the rows as
  deleted only once the upgrade has succeeded, and refuses a path with data on
  both rows before taking the snapshot, whose file would otherwise have blocked
  the rerun.

- **`musefs migrate` deletes no file it did not just write, and tries the upgrade first**
  ([#849](https://github.com/Sohex/musefs/issues/849),
  [#850](https://github.com/Sohex/musefs/issues/850),
  [#851](https://github.com/Sohex/musefs/issues/851),
  [#853](https://github.com/Sohex/musefs/issues/853)). It removed files beside the
  snapshot by the look of their names, which could be the store itself; now it names them
  and leaves them. A snapshot name that SQLite uses for the files of a database is refused.
  The whole upgrade is tried on a throwaway copy before the snapshot is written. A store
  with a table, view, index, trigger or column that is not musefs's is refused and left as
  it was, where it used to lose that, or be upgraded to a store that nothing opened.

- **A database that musefs refuses to open is not changed.** Opening one that is not a
  musefs store, or is of another version, switched it to write-ahead logging first.

- **An MP3 that begins with more than one ID3v2 tag scans**
  ([#767](https://github.com/Sohex/musefs/issues/767)). Both audio locators
  stepped over only the first tag and refused the file as not MP3. They now step
  over the whole run, and the tags' contents are merged as below.

- **An appended ID3v2 tag is no longer served as audio, and is ingested**
  ([#768](https://github.com/Sohex/musefs/issues/768)). A tag after the audio,
  found by its `3DI` footer at the end of the file or beside an ID3v1 trailer,
  stayed inside the audio region: its metadata never reached the store, and a
  file tagged at both ends served fresh metadata at the front and the stale tag
  at the end. Every ID3v2 tag at either end is now excluded from the audio, and
  their contents are merged in file order as ID3v2.4 §5 specifies: a later tag
  replaces the earlier one unless it sets the update flag, in which case only its
  unique frames override. The scan reads each appended tag's declared extent from
  the end of the file, within the probe ceiling, never the audio.

- **Files with a tag or padding where their format has no place for one are no longer
  refused.** Each scans, and none of the stray bytes is served:
  - an M4A with ID3v2, APE or ID3v1 tags appended, which are not read
    ([#807](https://github.com/Sohex/musefs/issues/807));
  - an MP3 with an APE tag, which is not read, or NUL padding before the audio
    ([#808](https://github.com/Sohex/musefs/issues/808));
  - an Ogg, Opus or WAV file with ID3v2 tags in front, which fill in what the file's
    own tags lack, as for FLAC ([#809](https://github.com/Sohex/musefs/issues/809)).
- **Metadata the formats' own specifications allow, and musefs did not read.** An audit
  of every supported format against its specification found these. Files already in the
  store keep the tags they have; the
  [release notes](https://sohex.github.io/musefs/release-notes.html) say how to update them.
  - ID3v2.3 dates (`TYER`, `TDAT`, `TIME`) are stored as `date`, and served as v2.4's
    `TDRC` rather than beside it ([#814](https://github.com/Sohex/musefs/issues/814)).
  - ID3 tags with unsynchronisation, an extended header, chapters or frame flags are
    read. One frame that cannot be read no longer costs the whole tag ([#815](https://github.com/Sohex/musefs/issues/815)).
  - One comment that is not UTF-8, or one malformed picture, no longer costs a FLAC or
    Ogg file all its tags or pictures ([#816](https://github.com/Sohex/musefs/issues/816)). Whatever a scan leaves out of a file,
    here or in an ID3 tag, it logs.
  - ID3 genre references such as `(17)` are stored as the genre's name ([#824](https://github.com/Sohex/musefs/issues/824)).
  - WAV `INFO` text that is not UTF-8 is read as Windows-1252 instead of being mangled,
    and `ICOP` and `IPRT` are read ([#820](https://github.com/Sohex/musefs/issues/820)).
  - An M4A's tags are found in any `udta` box, and classic QuickTime text, `gnre` and
    `cprt` are read. UTF-16 text is decoded as such. `copyright` is written as `cprt` ([#821](https://github.com/Sohex/musefs/issues/821)).
- **Files that were served wrong, or accepted and then unreadable, are refused by name.**
  They count as `unsupported`, and `revalidate --prune` removes a row stored for one:
  AAC (ADTS) named `.mp3` ([#826](https://github.com/Sohex/musefs/issues/826)); an Ogg whose audio begins on the last header page,
  which lost that audio ([#819](https://github.com/Sohex/musefs/issues/819)); a WAV with `fmt ` after `data`, which scanned and
  then failed every read ([#818](https://github.com/Sohex/musefs/issues/818)); and an M4A that locates data outside its `mdat`
  ([#822](https://github.com/Sohex/musefs/issues/822)). M4A files refused before, for being fragmented and the like, now say why
  ([#823](https://github.com/Sohex/musefs/issues/823)), as do RF64 and BW64 WAVs.
- **An M4A whose last `moov` box leaves its size open is served whole.** Such a box
  runs to the end of `moov`, and took in the tags musefs writes after it. So did an
  `ftyp` box at the end of the file that leaves its size open. One whose
  boxes run past the box they are in is no longer accepted: moving its audio could
  damage it.
- **Served files follow their specifications where they did not.** ID3 frames that
  counted bytes in the original file, or that v2.4 does not have, are no longer copied
  into the served tag, and `TIPL`/`TMCL` credits keep who did what ([#817](https://github.com/Sohex/musefs/issues/817)). Ogg FLAC
  has its comment packet first, and long Opus headers mark their unfinished pages
  ([#819](https://github.com/Sohex/musefs/issues/819)). FLAC keeps a tag key with `~` in it ([#825](https://github.com/Sohex/musefs/issues/825)).
- **A FLAC with an ID3v2 tag in front no longer risks losing the last 128 bytes of its
  audio** ([#602](https://github.com/Sohex/musefs/issues/602)). Audio that happened to
  hold `TAG` just where an ID3v1 tag would start was taken for one. A frame now has to
  end there first.
- **A run of exactly 64 ID3v2 tags in front of a file is accepted**, as documented; the
  limit stopped at 63.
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
  failed with `EIO`. Those bytes are now served as they are. A seek to where only
  damaged pages are in reach still fails, as nothing shows where one starts; playing
  on through them does not. An M4A whose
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
  included the MIT `LICENSE`, which has to travel with the code; each crate now
  ships it, and the crates that lacked them gained a README, keywords,
  categories and crate-level documentation for crates.io and docs.rs.

- **A release can pass its gate after a re-run.** The release workflow ignored
  check-runs that started before its own `run_started_at`, which GitHub resets
  on every re-run attempt, so re-running CI's failed jobs and then the release
  timed out waiting for runs that had already happened. It now uses the run's
  `created_at`, which stays at the tag push.

- **`fuser` 0.23, jemalloc 5.4** and a refresh of every other dependency, which
  also drops the unmaintained `paste` (RUSTSEC-2024-0436). An unmount no longer
  risks detaching an unrelated filesystem mounted at the same path afterwards.

- **The bundled SQLite is now 3.55.0.** `rusqlite` 0.44 brings in the fix for
  RUSTSEC-2026-0459 (CVE-2026-119375), where opening a crafted store beside a
  crafted `-wal` file could return stale process memory. `rustix` 1.1.7 clears
  RUSTSEC-2026-0486, in functions musefs does not call.

- **The `bitmaps` advisories are cleared.** `imbl` 7.0.2 no longer depends on
  `bitmaps`, which removes RUSTSEC-2026-0247 (unmaintained) and
  RUSTSEC-2025-0167 (unsound, and unreachable from musefs); their audit and
  deny ignores are gone with it.

- **An open file no longer serves read-ahead cached before a backing rewrite**
  once the row is restamped. A handle's read-ahead windows are keyed by backing
  offset alone. After an in-place rewrite of the backing file, reads correctly
  failed with `BackingChanged`; but once `musefs revalidate` or `scan --force`
  restamped the row, the held descriptor matched the new stamp again, and a read
  landing in a window cached before the rewrite served those old bytes behind the
  new header, a file matching neither version. A handle that re-resolves onto a
  new stamp now drops its cached windows and refuses in-flight prefetches first.
  The bug predates 2.0.0.

- **`--follow-symlinks` judges a link by the file it points at**
  ([#766](https://github.com/Sohex/musefs/issues/766)). The walk checked the
  extension of the link's own name but probed its target, so a recursive scan
  skipped `track -> song.flac` and `notes.txt -> song.flac` (though the same
  link passed as the scan root was ingested), and accepted `song.flac -> notes`
  only to fail it at probe. The walk now resolves each link it follows once and
  uses that path throughout: the target decides eligibility and the skip bucket,
  and the resolved path is what dedup, the already-present check, `revalidate`
  and the probe use, and what is stored. A link that cannot be resolved counts
  as a `symlink` walk error.

- **Re-probing an unchanged file no longer moves its served mtime**
  ([#757](https://github.com/Sohex/musefs/issues/757)). Every re-probe stamped
  the row's `updated_at`, which a synthesized file's whole second follows, and
  every FLAC re-probe rewrote its structural blocks, bumping the
  `content_version` its nanoseconds follow. A revalidate over unchanged files
  made every file look modified to rsync, Syncthing and backup tools. The served mtime now
  moves only when something that is served does, so a `chmod` or a move of the backing
  file leaves it alone too.

- **A revalidate no longer keeps a `content_hash` its row cannot vouch for.**
  Deciding whether an uncomputed checksum may be kept compared the stored stamp
  with the live file the way serving does, where an unrecorded inode matches
  any. That is too weak to prove the bytes are unchanged. Every row an upgraded
  store starts with has no inode, and a hash a pre-#689 rescan left stale would
  have survived the first revalidate and been treated as current from then on.
  Such a row's uncomputed checksums are now cleared rather than kept
  ([#689](https://github.com/Sohex/musefs/issues/689)) wherever musefs records
  inodes. Where it records none, no row ever has one, and an unchanged file there
  keeps both checksums: the upgrade cleared every checksum an older musefs wrote,
  so none of those is left to vouch for.

- **`musefs migrate` exits `2` when the revalidate it ran counted failures**
  ([#750](https://github.com/Sohex/musefs/issues/750)), as `musefs revalidate`
  itself does; it used to exit `0`. The store upgrade has succeeded either way,
  and the run says so. `musefs_cli::run_migrate` returns the failure count.
  An explicit `--revalidate` that cannot run, because the stored tracks share
  no directory below `/`, now fails the command after the upgrade instead of
  exiting `0`. `run_migrate` also refuses `--repair` with `--no-snapshot` itself,
  rather than relying on the parser: called directly with both, it used to
  delete the refused rows without a snapshot and then panic.

- **A chained Ogg file stored by 1.3.0 no longer fails every revalidate for
  good** ([#747](https://github.com/Sohex/musefs/issues/747)). 2.0.0 refuses
  chained Ogg, so such a row could be neither refreshed nor removed, and counted
  as `failed` on every run. `revalidate --prune` now also deletes a row whose
  file is present but refused as unsupported — only for that refusal, and only
  while the file is unchanged — and a run without `--prune` says how many there
  are. The failure breakdown gains an `unsupported` reason.

- **A revalidate restores each file's own picture metadata**
  ([#746](https://github.com/Sohex/musefs/issues/746)). The
  migration can only copy one image's MIME type and dimensions onto every link
  to it, with FLAC's depth and colour count at 0. A revalidate now restores all
  of them on every link whose image, picture type and description match a
  picture the file embeds, and leaves other links alone.

- **Metadata work can no longer grow the worker-pool queue without bound**
  ([#694](https://github.com/Sohex/musefs/issues/694)). `lookup`, `getattr`,
  `open`, `opendir` and directory listings pass an admission gate of 4096 jobs,
  and over it run on the submitting thread, which throttles the kernel rather
  than refusing the call; a `readdirplus` reply page ends before an entry whose
  attributes were not resolved, and the kernel asks again from there. Store
  refreshes run on a thread of their own, and
  `musefs_pool_over_cap_total` counts the jobs that met the cap.

- **A directory listed without a handle no longer repeats or skips entries when
  the library changes mid-listing**
  ([#695](https://github.com/Sohex/musefs/issues/695)). Past the 1,024-handle
  cap each page was rebuilt from the current tree and resumed at a plain index;
  the first page of an enumeration now pins its listing and tags its cookies
  with that generation. If that listing is evicted and the tree has changed
  since, the next page fails with `ESTALE` instead of resuming on another
  generation; a new enumeration succeeds. A tag only ever moves to a newer
  generation, so a worker still holding an older tree cannot fail another
  enumeration's next page.

- **A crafted `art` row can no longer hand one image's bytes to a file embedding
  another** ([#724](https://github.com/Sohex/musefs/issues/724)). On a
  deduplication hit both writers now compare the stored bytes with the incoming
  image: `musefs scan` fails only the file that would link a mismatched row,
  counted under `rejected`, and the `contrib` helper `upsert_art` raises
  `ArtDigestMismatch`.

- **A malformed changelog row no longer stalls the mount's refresh**
  ([#760](https://github.com/Sohex/musefs/issues/760)). A `track_changes` row
  whose track id was not an integer made every poll fail on the same row, so
  external edits stopped appearing until the row aged out or the mount
  restarted. The migration recreates the ring with the column's type enforced,
  and a row like that from a store written with constraints off now forces a
  full rebuild instead: `changelog_since` skips it and reports it in the new
  `ChangelogRead::malformed`.

- **A backing file rewritten mid-read fails that read, not the next one**
  ([#682](https://github.com/Sohex/musefs/issues/682)). The stamp check now runs
  after the bytes are acquired, and a detected change takes precedence over
  whatever the read itself reported.

- **A symlink retargeted during a `--follow-symlinks` scan can no longer store
  one file's geometry against another file's path**
  ([#684](https://github.com/Sohex/musefs/issues/684)). The path is
  resolved once and the probe reads what was resolved.

- **`musefs vacuum` refuses a store a mount has open, even an idle one**
  ([#721](https://github.com/Sohex/musefs/issues/721)). It now takes the same
  exclusive claim `musefs migrate` does, so a `vacuum` scheduled against a
  mounted library will fail with *the store is in use*.

- **A crafted `structural_blocks.kind` is refused before it is read**
  ([#715](https://github.com/Sohex/musefs/issues/715)), bounded by its character
  and byte lengths like every other guarded text column.

- **Checksums are derived inside the probe's stability window**
  ([#690](https://github.com/Sohex/musefs/issues/690)). A row
  can no longer pair one generation's stamp and tags with a hash of another, and
  a `--checksum=full` run that cannot hash a file now fails it, counted under
  `checksum-failed`, rather than storing it one tier below what was asked.

- **A row no longer claims a `content_hash` its bytes do not have**
  ([#689](https://github.com/Sohex/musefs/issues/689)). A
  re-probe below the `full` tier that sees the file changed clears the stored
  hash instead of keeping the old bytes' one, which also stops that stale hash
  from refusing a later move of the file.

- **A move no longer risks retargeting a curated row onto the wrong file**
  ([#691](https://github.com/Sohex/musefs/issues/691)). Outside FLAC the default
  `fingerprint` held no audio bytes, so two different files with the same tags,
  art and audio length shared one; it now folds in three bounded windows of
  audio, at most 24 KiB of reads per file.

- The freshness guarantee's documentation now covers only the reads that reach
  musefs ([#683](https://github.com/Sohex/musefs/issues/683)). With
  `--keep-cache`, a page-cache hit never does, so an in-place backing rewrite
  behind an open, cached file is caught at the next open, and only if the
  rewrite changed the file's size, mtime, ctime or inode. The `--keep-cache`
  and `--trust-backing-mtime` help now say the same instead of claiming no stale
  byte is ever served.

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
  the serving-model documentation.

- Two audio files whose names differ only in bytes that are not valid UTF-8 are
  no longer silently merged into one track
  ([#680](https://github.com/Sohex/musefs/issues/680)). A filename on Unix is an
  arbitrary byte string, and the scanner stored a lossy text conversion as the
  row's identity, so two distinct paths could collapse onto one `U+FFFD`-bearing
  string and `ON CONFLICT` merged them — one file's identity carrying the
  other's tags, with nothing in the `skipped` or `failed` counts to say so. The
  surviving row named a path that did not exist, so it could not be served
  either. Paths are bytes end to end now; the lossy conversion remains only
  where a path is rendered for a person to read.

- The freshness guard no longer passes on changed bytes when the backing
  filesystem has no sub-second timestamps
  ([#674](https://github.com/Sohex/musefs/issues/674)). `tracks.backing_ino`
  gained a column in the 2.0.0 migration; the scanner now writes it and every
  serve compares it. On ext3, HFS+ and some SMB and NFS mounts a
  same-size *replacement* inside the timestamp granularity left size, mtime and
  ctime all identical to what was scanned, and the reader was served new bytes
  against a header synthesized for the old ones. A true in-place rewrite is
  still a POSIX timestamp limit rather than something musefs can fix; the
  replacement shape is what almost every tagger produces, writing a temporary
  file and renaming over the original.

  The column stores the inode's two's-complement bit pattern, so an inode above
  `i64::MAX` reads back negative: SQLite has no unsigned 64-bit integer and
  `st_ino` is a full `u64`. It is compared only for equality, never ordered, so
  the encoding costs nothing it is used for.

  A row with no recorded inode — every row in a store upgraded to 2.0.0 —
  is compared on the other three fields alone rather than failing closed on a
  field the store has nothing to say about, so an upgrade does not take a
  library dark. `musefs revalidate` re-probes exactly those rows and fills the
  inode in, except on filesystems whose inode numbers can change across a
  remount, where none is recorded
  ([#757](https://github.com/Sohex/musefs/issues/757)).

- Two files holding byte-identical cover art no longer serve each other's
  picture metadata ([#716](https://github.com/Sohex/musefs/issues/716)). `art`
  is deduplicated on the image bytes but owned the MIME type and dimensions, so
  whichever copy was scanned first chose them for every track using that image
  — a file whose own block said JPEG could be served one declaring PNG. Those
  now live on the `track_art` link, where they describe the embedding rather
  than the bytes, and `art` no longer has them to serve. FLAC's colour depth and
  indexed-colour count are stored and round-tripped for the first time; the
  parser had always read them and thrown them away, and synthesis wrote zeroes.

  External writers using the `contrib` Python library see one change:
  `upsert_art(conn, data, mime)` is now `upsert_art(conn, data)`. The argument
  was already being ignored whenever the image had been seen before — the stored
  row won the conflict — and there is no longer a column for it to write.
  `replace_track_art`, which gained the mime earlier in this same release, is now
  where it goes.

  **An upgraded store starts with the shared values**, because the migration
  can only copy what survived ingest. A `revalidate`, which `musefs migrate`
  offers, restores each file's own
  ([#746](https://github.com/Sohex/musefs/issues/746)).

- Chained Ogg — complete logical bitstreams concatenated end to end, which
  RFC 3533 allows — is now detected and skipped at scan time, and refused at
  serve time ([#722](https://github.com/Sohex/musefs/issues/722)). The old
  single-bitstream check only walked the header region, which cannot see a
  chain: the second stream begins after the first one's audio does. Everything
  past that point was taken as one audio region, so a tag edit that changed the
  header's page count renumbered the second stream's pages by the first
  stream's delta, CRCs recomputed to match — deterministic corruption that
  passed a page-level integrity check. Detection is the file's final page,
  whose serial gives a chain away, read in one bounded window from the end of
  the file; the serve path refuses any page carrying a foreign serial, which
  fails closed for rows an older binary already wrote. A truncated file, whose
  final page ends short, is unaffected and still serves. A chain whose streams
  share one serial number, which some encoders produce against the spec, is
  refused at serve time by its second stream's beginning-of-stream page.

- FLAC-in-Ogg files whose mapping header declares a header-packet count of zero
  now ingest their tags and art ([#723](https://github.com/Sohex/musefs/issues/723)).
  The mapping defines zero as *unknown*, not *none*, and metadata packets still
  follow; taking it literally put the real `VORBIS_COMMENT` — and any `PICTURE`,
  `SEEKTABLE` or `CUESHEET` — inside what the store then called audio, where it
  was never ingested and was replayed verbatim inside the synthesized stream,
  after a header run the synthesis had already terminated. An unknown count is
  now resolved by the rule the format defines: metadata blocks run until one
  sets the last-block flag. A nonzero count is still taken at its word, which
  the mapping requires to be accurate when one is given.

  Both fixes correct what a *scan* records. An existing Ogg FLAC row serves
  as 1.3.0 served it until the next `revalidate` corrects it, though the tags and art 1.3.0 never read
  from it arrive only through `scan --force`. An existing chained-Ogg row cannot
  be refreshed, since the scanner now refuses the file; `revalidate --prune`
  removes it ([#747](https://github.com/Sohex/musefs/issues/747)).

- The mtime `getattr` reports for a backing file dated before 1970 is no longer
  rounded up by a second ([#696](https://github.com/Sohex/musefs/issues/696)).
  The stamp is a signed nanosecond offset from the epoch, and the conversion to
  whole seconds truncated toward zero, so a pre-epoch file advertised the second
  *after* the one its backing file reports. It now floors, matching `st_mtime`.
  Such a file now also reaches the mount, since the 2.0.0 migration drops the
  store's non-negative constraint on the stamp (see Changed).

- A track that renders to `.musefs-metrics` or `.metadata_never_index` at the
  mount root no longer collides with the synthetic entry the FUSE layer injects
  there ([#681](https://github.com/Sohex/musefs/issues/681)). `readdir` appended
  the synthetic name to the root listing while `lookup` intercepted it before
  consulting the tree, so the name appeared twice with different inodes, `ls`
  reported the synthetic inode for both rows, and the user's own subtree was
  unreachable anywhere under the mount. Both names are now reserved in the
  virtual-tree namespace: a rendered root component that lands on one is pushed
  to its ` (2)` rank, exactly as a colliding rendered name already is, so the
  synthetic entry keeps the base name and the user's data keeps a reachable one.
  The reservation is applied once, when the tree is built, and does not depend on
  `--expose-metrics` or on the platform — the same library therefore mounts to
  the same paths and inodes whichever way the flag is set and wherever it runs.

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

- A panicking worker-pool task leaked a SQLite read connection and up to three
  file descriptors for the life of the mount
  ([#669](https://github.com/Sohex/musefs/issues/669)). The pool retires a
  worker that unwinds and spawns a replacement, and the replacement opens a
  connection of its own while the dead worker's is never reclaimed —
  `musefs_pool_workers` reads healthy throughout. `read`, `lookup`, `getattr`
  and `open` already guarded their synthesis; `opendir`, the `readdir` fallback
  and the background refresh tasks did not. Every pool task now runs behind a
  panic boundary, and a panic while building a directory listing is answered
  with `EIO` instead of leaving the syscall hung. Per-worker connection counts
  are now genuinely bounded by `--workers`.

- `--read-ahead-prefetch` turned read-ahead into read *amplification* instead of
  merely costing overhead ([#671](https://github.com/Sohex/musefs/issues/671)).
  Two defects, both reachable only with Phase-2 prefetch enabled (the default
  keeps a single window, where neither can occur). First, the eviction ring
  dropped the window the reader was **inside**: it looked for a window lying
  fully behind the read frontier and otherwise fell back to the lowest-start
  window, which is the one serving the reader, because the frontier is the end
  of the last served *read* rather than of the window it came from. Every
  completed prefetch evicted the window in use, so a sequential stream missed on
  essentially every read and refilled synchronously at the still-doubling window
  size — 3159 MiB read for 50 MiB asked over a 400-read drive loop. Second,
  `plan_prefetch` read a legitimate watermark overshoot as a backward seek and
  re-dispatched the whole horizon from the reader's position on the next read.
  The second was masked by the first, so fixing the eviction order alone made a
  real kernel mount read 9.9x the file; both are fixed together, and a real
  866 MiB track now costs 1.01x its size in backing reads with prefetch on.
  Phase 2 remains off by default, but the reason has changed: on a real NFS mount
  at 200 ms RTT it is now a ~30% single-stream win (6.3 → 8.2 MB/s) where it used
  to be a regression, while on local-disk and injected-latency harnesses it still
  does redundant work (≈2x the backing bytes, wall time within noise). Worth
  enabling on a high-latency network backend.

- A constraint violation on one file now fails that file instead of aborting the
  scan ([#662](https://github.com/Sohex/musefs/issues/662)) — a behavior change,
  see Changed above for the exit code and the scripts it affects. Cap violations
  were
  already pre-checked, but every other constraint the schema enforces was
  discovered by SQLite inside the ingest transaction and killed the run — #659
  died 41% into an 891k-file library after an hour. The outcome is now
  classified where the write happens: a constraint violation is attributed to
  the file whose rows were being written, which is named in the log with the
  constraint text and counted in a new `rejected` bucket of `failed`, and the
  remaining files still scan. A corrupt, full, read-only or I/O-failing store
  still aborts. Each file ingests inside a savepoint, so a rejected file leaves
  no rows behind rather than a track missing its tags.
- A scan no longer aborts on a file that carries one tag key as both text and a
  binary payload ([#659](https://github.com/Sohex/musefs/issues/659)). The
  `tags` primary key was `(track_id, key, ordinal)` and did not discriminate on
  `value_blob` (the 2.0.0 migration replaces it with a per-class unique index,
  [#663](https://github.com/Sohex/musefs/issues/663)), but the two row classes
  were numbered from 0 independently, so
  such a file wrote two rows at the same key and ordinal and failed its ingest
  transaction with `UNIQUE constraint failed: tags.track_id, tags.key,
  tags.ordinal` — fatal to the whole scan, hours in. Text and binary rows now
  share one per-key counter. Real shapes that hit this: a FLAC `CUESHEET`
  Vorbis comment beside a CUESHEET metadata block, an MP3 `TXXX` frame whose
  description names a binary frame (`PRIV`, `GEOB`, `MCDI`) the same tag
  carries, and an MP4 freeform atom written as both.
- Scan log records no longer shred the progress bar (and vice versa) on an
  interactive terminal ([#648](https://github.com/Sohex/musefs/issues/648)).
  The bar and the `log` sink both write to stderr with nothing between them, so
  a warning landed mid-frame and the next tick erased part of it — which is the
  common case, not an edge one: the end-of-scan skip tally warns about the
  `cover.jpg`/`.cue`/`.log` sidecars essentially every library contains.
  Records are now emitted with the bar lifted out of the way and redrawn
  beneath them, as is the per-target summary line. This change left piped
  (non-interactive) output byte-for-byte alone.
- The scan progress indicator now reaches 100% when files fail
  ([#655](https://github.com/Sohex/musefs/issues/655)). The bar's length is the
  walked file count, but its position advanced only on a committed file, so any
  failure left it permanently short: 12 unparseable files out of 42 finished at
  `30/42 (71%)` and were then cleared, which reads as an aborted scan rather
  than a completed one about to report `failed 12`. Piped output never printed
  its final `100%` milestone at all. A dispatched file that fails or races now
  advances the same progress sequence as a committed one. **The piped milestone
  line is renamed `ingested N/M (P%)` → `processed N/M (P%)`**, since it counts
  every file the pipeline finished with rather than only the successes; scripts
  matching the old prefix need updating.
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
- A parallel directory walk over a large mount no longer loses entries
  ([#616](https://github.com/Sohex/musefs/issues/616)). Once
  1024 directory handles were open, further `opendir` calls were rejected with
  `ENFILE` — `bfs` over a 200,000-track mount silently lost about 9% of the
  tree. Over-cap directories are now served without a cached snapshot instead,
  so listings stay complete.
- Unmount helpers (`fusermount3`, `fusermount`, `umount`) are resolved to an
  absolute path before being spawned, so a daemon running as root can no longer
  be made to execute an attacker-supplied binary from a writable `PATH` entry
  when it receives `SIGTERM`
  ([#620](https://github.com/Sohex/musefs/issues/620)).
- A scan whose batch commit fails no longer leaves worker threads parked on the
  byte budget forever. They are woken and joined before the error propagates, so
  an embedder that catches the error and keeps running no longer leaks a thread
  and its in-flight art bytes per failed scan
  ([#618](https://github.com/Sohex/musefs/issues/618)).
- Seeking in an Ogg file whose audio looks like Ogg pages works, and stays cheap. A
  seek validated every candidate page with reads of its own, so a file packed with
  false `OggS` markers could turn one read into thousands
  ([#619](https://github.com/Sohex/musefs/issues/619)). All of them are now judged
  from one read. Where the audio held a whole valid page, a seek could also take that
  for a page of the file and serve its sequence number and checksum changed
  ([#812](https://github.com/Sohex/musefs/issues/812)).
- `access` is implemented, so a mount no longer logs a `[Not Implemented]`
  warning from fuser ([#624](https://github.com/Sohex/musefs/issues/624)).

- A hostile store row can no longer smuggle an unbounded payload past a
  character cap by hiding it behind an embedded NUL
  ([#693](https://github.com/Sohex/musefs/issues/693)). SQLite permits U+0000 in
  a TEXT value and stops counting characters at it, so `tags.key`, the picture
  MIME type and `track_art.description` — all capped in characters — measured 1
  for a value of `"X\0"` followed by a hundred megabytes, and the reader guard that
  exists to reject an over-cap field *before* it is materialized measured 1 too.
  Every reader of those fields now also bounds the value's byte length against
  the ceiling its character cap implies, so a row already in the store is
  rejected before the allocation rather than after. The ceiling is four bytes
  per character, which is what UTF-8 already guarantees, so no legitimate value
  is narrowed. Forbidding NUL outright in the constraints themselves is a schema
  change and rides the 2.0.0 store migration. `get_art`, the one reader that
  materializes a whole `art` row rather than streaming its blob, gained the same
  treatment for `sha256` — whose `length(sha256) = 64` constraint a
  NUL likewise satisfies, so it never guaranteed a 64-character stored identity
  — and for the image blob itself.

## [1.3.0] - 2026-08-19

### Added

- FLAC files with a leading ID3 tag are now scanned rather than skipped with
  "no parseable audio metadata". Any tags and cover art in the ID3 header are
  ingested as a fallback for what the FLAC itself does not carry, and the
  served file is a stock FLAC with no ID3 tag.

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
  [Metrics](https://sohex.github.io/musefs/guide/tuning.html#metrics) section (#394).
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

- **Clearer mount errors:** a missing or non-directory mountpoint is reported
  with an actionable message before FUSE setup (previously a bare `os error 2`,
  or a misleading "Permission denied" when the path was a regular file), and
  I/O errors no longer print their OS string twice.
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
  [Ownership and permissions](https://sohex.github.io/musefs/guide/configuration.html#ownership-and-permissions)
  section (#293, #294).
- **Hardened deployment assets:** the container image runs as a dedicated
  unprivileged user with a build-arg-configurable UID/GID, and the
  `musefs-scan.service` systemd unit ships a strong sandbox (the FUSE-mounting
  `musefs.service` deliberately cannot be sandboxed). See
  [systemd hardening](https://sohex.github.io/musefs/integrations/systemd.html#hardening)
  (#317, #318, #319).
- **crates.io distribution:** the `musefs` binary is published to crates.io as of
  this release and installable with `cargo install musefs`. A new thin `musefs` wrapper crate
  owns the binary (`musefs-cli` is now a library crate), and a tag-triggered
  release workflow publishes all crates in dependency order.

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
  picked up automatically (`PRAGMA data_version` polling). See the
  [Supported formats](https://sohex.github.io/musefs/formats/overview.html) docs
  for round-trip limitations.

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
