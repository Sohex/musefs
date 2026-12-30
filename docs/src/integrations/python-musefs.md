# python-musefs

The shared store-contract library behind the [beets](beets.md),
[Picard](picard.md), and [Lidarr](lidarr.md) musefs
plugins. It is the single source of truth for how a plugin writes the musefs
SQLite store: the schema-version check, the `tags` / `art` / `track_art`
writes, sha256 art content-addressing, the `realpath_key` path normalization,
the `musefs scan` shell-out (`run_scan`), and the per-file sync write-loop
(`Record` / `sync_files`).

Field mapping stays in each plugin — beets expands multi-valued
`genres`/`composers` into one tag each, Picard writes every value of a tag as its
own row — so this library deliberately does not own it.

## Writing a plugin

A plugin turns host metadata (a beets item, a Picard track, a Lidarr release)
into musefs store writes. This library owns every store-touching step except the
field mapping: you supply the per-file tag and art values, and it handles the
schema check, the scan shell-out, content-addressing, and the write loop.

### The write flow

The canonical order is **run_scan → connect → check_schema_version → build
`Record`s → sync_files → commit**. The caller owns the
transaction — nothing here commits for you.

```python
from musefs_common import (
    SCAN_TIMEOUT_SECONDS,
    ArtImage,
    Record,
    check_schema_version,
    connect,
    realpath_key,
    run_scan,
    sync_files,
)


def sync(db_path, files, *, musefs_bin="musefs"):
    # `run_scan` creates the DB if absent and fills the structural columns a
    # plugin cannot compute (format, audio offset/length, backing size/mtime).
    # On a brand-new store it must precede `connect`, which has nothing to open
    # until the scan has created the file.
    result = run_scan(musefs_bin, db_path, files, timeout=SCAN_TIMEOUT_SECONDS)
    if result.partial:
        # Exit 2: the batch committed, but some file could not be ingested.
        # Warn and sync the rest — don't abort over one unparseable file.
        print(result.warning())

    conn = connect(db_path)
    try:
        check_schema_version(conn)  # raises SchemaMismatch on a version skew

        records = [
            Record(
                key=realpath_key(path),  # MUST equal the scanned row's backing_path
                pairs=[("artist", artist), ("title", title)],
                art=[ArtImage(data=cover, mime="image/jpeg")] if cover else None,
            )
            for path, artist, title, cover in host_metadata(files)
        ]

        stats = sync_files(conn, records)  # full-replace of plugin text tags
        conn.commit()  # the caller commits
        return stats
    finally:
        conn.close()
```

The rest of this section is what to know about each step. On a first read, you can skip to
[the `Record` shape](#the-record-shape).

#### Scanning

The scan adds rows for files the store does not have and leaves the others alone.
To re-probe the files that changed on disk, follow the scan with a second call
passing `revalidate=True`, as our own integrations do. It keeps every tag and picture
in the store. `force=True` re-seeds the files instead, which replaces all of those,
other tools' too: pass it only when the user asked for the files' own tags, and only
for the files they asked about. The mount refuses a changed file until one or the
other has run.

`run_scan` reads the scanner's three-state exit code and returns a `ScanResult`:
`0` is a clean run, and `2` is a **partial success** — the batch completed and
committed, but at least one file could not be ingested (see
[Scanning](../guide/scanning.md)). A partial run is not a failure, so it sets
`result.partial` rather than raising; `result.warning()` renders the one-line,
non-fatal message an adapter should surface before going on to sync the files
that *did* land. Any other exit code is a hard failure and raises `ScanError`
(`kind` ∈ `{"not_found", "timeout", "failed"}`), as do a missing binary and a
scan that seems stuck; a host adapter formats its own user-facing message from the
`ScanError` attributes (see the beets plugin's `_scan_user_error`).
`check_schema_version` raises `SchemaMismatch`, whose message already names
which side is behind and the fix, so the beets and Picard adapters surface it
verbatim.

You can give `run_scan` any number of files. More than fit on one command line go to
several, one after the other, and the result is of them all. `timeout` is not how long the
scan may take, but how long it may show no sign of life: `musefs` prints a line every ten
seconds while it gets on, or, with a file that takes longer, once that is done, so a large library is not cut
off.

A user can set `MUSEFS_FORCE` or `MUSEFS_PRUNE` for their own runs. `run_scan` does not
pass those two on: only its arguments decide whether a scan overwrites or deletes.
Nor does it pass on `MUSEFS_QUIET`, since it goes by what `musefs` prints. Every other
`MUSEFS_*` variable is passed on.

#### Dry runs

For a dry run, pass `dry_run=True` to `sync_files` and `conn.rollback()` instead
of committing — `SyncStats` still reports what *would* change. Each record is
written and undone, so one the store would reject is reported as rejected. The
connection holds the write lock until that rollback.

#### Pruning

Pruning is not part of a sync. Deleting the rows of files that are gone takes
their tags and art along, and storage that is briefly missing looks the same, so
leave it to a deliberate act: `musefs revalidate --prune`, or `prune_missing` in
a command the user runs for it.

### The `Record` shape

One `Record` per file is your primary output. Its fields:

| field | type | meaning |
| ----- | ---- | ------- |
| `key` | `str` | The file's identity in the store. **Must** be `realpath_key(path)` — the canonicalized absolute path the scanner stored as `backing_path`. A `key` that matches no scanned row is silently counted in `SyncStats.skipped`, not written. |
| `pairs` | `list[tuple[str, str]]` | Ordered `(tag_key, value)` text tags. Duplicate keys are allowed and get contiguous ordinals (multi-valued tags). |
| `art` | `list[ArtImage] \| None` | Embedded pictures, already resolved to bytes. `None`/`[]` leaves existing art untouched. |
| `delete_keys` | `list[str] \| None` | Merge mode only: keys to clear without rewriting (see below). Ignored in replace mode. |

`ArtImage(data, mime, picture_type=3, description="")` is one picture: `data` is
raw bytes, `picture_type` is the ID3/FLAC type (3 = front cover). Images larger
than `MAX_ART_BYTES` are dropped and counted in `SyncStats.skipped_art`.

If every record lands in `skipped`, the `key`s and the scan target disagree —
both must canonicalize the same way, so scan the *real* files (not a symlink
farm) and build keys with `realpath_key`.

### What the mount could not open

`sync_files` skips a record that the store refuses, and one that would leave its track
with more than the mount can open: too many tags or pictures, or more than its format has
room for ([the limits](../architecture/store.md#what-one-track-can-hold)). Both are
counted in `SyncStats.skipped_invalid`, and the track stays as it was. What counts is all
that the track would hold, with the tags that a merge leaves in place.

`replace_tags`, `merge_tags` and `replace_track_art` raise `TrackTooLarge` for it, which
is a `sqlite3.IntegrityError`, and write nothing.

### Merge vs. replace, and sticky deletes

`sync_files(..., merge=False)` (the default) **replaces** every plugin-owned
text tag on each track: it clears all `value_blob IS NULL` rows and rewrites
them from `record.pairs`. Scanner-written binary tags always survive.

`sync_files(..., merge=True)` **merges**: only the keys named in `record.pairs`
and `record.delete_keys` are touched; other scan-seeded text tags stay. Use
merge when your plugin owns a *subset* of the tags and must not clobber the
rest. The store does not remember which keys you manage — **you** track your
managed-key set out of band (the contract is explicit that the store is not the
place for plugin state).

Merge-mode key matching is **case-insensitive** (`lower(key) = lower(?)`): Vorbis
keys render case-insensitively, so a scan that seeds a tag in the file's native
case (e.g. `LABEL`) is correctly replaced when your plugin canonicalizes to
lowercase (`label`), rather than leaving the original row behind as a duplicate.
Two names of the same thing are one field if the file has one place for them, and each then
also replaces the other: `label` the `TPUB` that a scan before 2.0.0 stored for an MP3, and
beets' `initialkey` Picard's `key` in an MP3, a WAV or an M4A. Where the file has a place for each,
as FLAC has for `KEY` and `INITIALKEY`, they are two fields, and leave each other alone. The name
of an ID3 frame counts only in capitals: `tpub` is a custom tag. The one
exception is `ORIGINAL YEAR` in an M4A, which `originaldate` replaces, since beets writes the date
to both and reads that one first.

When the user removes a tag in the host, merge mode needs to delete the
now-orphaned store row. The beets plugin solves this with an **accumulating
managed-key set** (the `musefs_managed_keys` pattern), worth copying:

- Persist, per file, the set of keys you have *ever* written (beets uses a
  flexattr; any per-file host metadata works).
- On each sync, `delete_keys = previous_managed − keys_written_now`, and the new
  persisted set is `previous_managed ∪ keys_written_now`.
- Store the set in a form that any key can be in, such as JSON. A key can have a comma or
  a space in it, and half of one can be the name of a tag that is not yours.
- Compare the two without regard to letter case, as the store does, or a key that only
  changed its case is deleted.
- A key you stop writing becomes a tombstone: it keeps getting deleted on every
  sync until you write it again. Persist the managed set **only after** the store
  commit succeeds, so a failed sync doesn't lose the record of what you owe.

See `contrib/beets/beetsplug/_core.py` (`build_records` / `persist_managed`) for
the reference implementation.

### Store invariants you must respect

The full external-writer contract is in
[the external-writer contract](../architecture/store.md#the-external-writer-contract). The rules
that bite plugin authors:

- **Write only `tags`, `art`, and `track_art`.** The scanner owns the structural
  columns of `tracks` and all of `structural_blocks`; never compute them — run
  `musefs scan` (i.e. `run_scan`). `CHECK` constraints reject malformed
  structural shapes at commit, so you cannot persist them anyway.
- **Binary tags survive a sync.** `merge_tags` / `replace_tags` scope their
  deletes to text rows (`value_blob IS NULL`), so the write loop never wipes
  scanner-written binary tags. You may write binary tags yourself too — a binary
  row carries its payload in `value_blob`, a `BLOB` of at most 16,711,680 bytes
  (16 MiB − 64 KiB, the same cap as `MAX_ART_BYTES`), and must leave `value`
  empty (the `value_blob IS NULL OR value = ''` `CHECK`).
- **Content-address art** through `upsert_art` (sha256 de-dup) rather than
  inserting `art` rows by hand; `sync_files` does this for you.
- **Art rows are immutable.** A trigger rejects in-place updates of an
  `art` row's key or content columns (`id`, `data`, `sha256`, `byte_len`). To
  change a track's art, insert a new content-addressed row via `upsert_art` and
  relink it via `replace_track_art`. From schema v4 the row is the content and
  nothing else: everything describing one file's embedding of it — the mime, the
  dimensions, the colour depth and the indexed-colour count — lives on the
  `track_art` link.
- **You supply the mime; the library reads the dimensions it can.**
  `replace_track_art` takes a mime per row because that is the value musefs
  writes into the synthesized picture block, and a link stored without one
  produces art whose declared type is the empty string. A row may also state the
  link's `width` and `height`, and `sync_files` fills them from each image's own
  header with `image_dimensions` — PNG's `IHDR`, a JPEG's start-of-frame —
  reading a few header bytes rather than decoding the image (musefs #737). A
  WebP or any header it cannot read leaves them `NULL`. It never writes `depth`
  or `colors`, which would take a decoder, so those stay 0; `NULL` and 0 are how
  both the FLAC picture block and musefs spell "not stated". A scan of a file
  that declares them fills all four in from the file's own picture block.
- **Path layout is just a tag.** To drive a reorganized mount, write your
  computed relative path into a custom tag (e.g. `beets_path`) and mount with
  `--template '$!{beets_path}'`. musefs sanitizes each path segment, so a writer
  cannot inject traversal.

## API reference

Everything in `__all__`, imported from the top-level `musefs_common` package.

**Connection & schema**

- `connect(db_path)` → `sqlite3.Connection` — open with a 5s busy timeout and
  `foreign_keys = ON`.
- `check_schema_version(conn)` — raise `SchemaMismatch` unless the store's
  `user_version` equals `EXPECTED_USER_VERSION`.

**Scanning**

- `run_scan(binary, db_path, target, *, revalidate=False, force=False,
  prune=False, timeout=None)` → `ScanResult` — shell out to `musefs scan`, or to
  `musefs revalidate` with `revalidate=True`; `force` adds `--force` to a scan
  and `prune` adds `--prune` to a revalidate. `target` is one path or an
  iterable. More than fit on one command line go to several processes, one after
  the other. Creates the DB if absent. Raises
  `ValueError` for an empty target list, `force` with `revalidate`, or `prune`
  without it, and `ScanError` on a hard failure.
- `ScanResult(binary, target, verb, returncode, partial, stderr)` — a completed
  run. `partial` marks the exit-2 partial success (the batch committed; some
  file failed to ingest, or some folder could not be read) and `warning()` renders its non-fatal message.

**Building records**

- `Record(key, pairs=[], art=None, delete_keys=None)` — one file's sync inputs
  (see *The `Record` shape*).
- `ArtImage(data, mime, picture_type=3, description="")` — one embedded picture.
- `realpath_key(path)` — canonical path matching the scanner's `backing_path`;
  accepts `str`/`bytes`, returns `str`. The resolution runs on bytes and is
  decoded with `os.fsdecode`, so `os.fsencode` turns the key back into the exact
  path on disk — which is what the store holds from schema v4 (#680). Two files
  differing only in undecodable bytes therefore give two different keys. How
  such a byte is *spelled* in the `str` is the filesystem encoding's business
  (a surrogate under UTF-8 or ASCII, an ordinary character under a total codec
  like Latin-1); what holds either way is the round trip.

**Writing**

- `sync_files(conn, records, *, dry_run=False, stats=None, merge=False)` →
  `SyncStats` — the write loop; caller owns the transaction. Pass `stats` to
  accumulate into a caller-seeded instance.
- `sync_one(conn, record, stats, *, dry_run=False, merge=False)` — sync a single
  record into a caller-supplied `SyncStats`.
- `SyncStats` — `synced` / `skipped` / `art_linked` / `skipped_art` /
  `skipped_invalid` counters, plus `.summary()`. A record whose tags or art
  violate a store CHECK constraint, or whose art raises `ArtDigestMismatch`, is
  rolled back and skipped (not raised),
  bumping `skipped_invalid` and appending `(record.key, message)` to the
  `invalid` list — one malformed record never aborts the batch.

**Lower-level store helpers** (called for you by `sync_files`; use directly only
for a custom write loop)

- `track_id_for_path(conn, key)` → track id or `None`.
- `path_param(key)` → `bytes` — encode a `backing_path` key for binding, with
  `os.fsencode`. The column is a `BLOB` from schema v4, and SQLite never
  compares `TEXT` equal to a `BLOB`, so a `str` bound as-is matches no row
  rather than failing. Use it in any query of your own that matches on a path.
- `path_value(raw)` → `str` — decode a `backing_path` read back out, with
  `os.fsdecode`; the inverse of `path_param`, so the round trip is lossless.
- `merge_tags(conn, track_id, managed_pairs, delete_keys)` — per-key replace of
  plugin-managed text tags, leaving unmanaged text rows intact.
- `replace_tags(conn, track_id, pairs)` — replace all plugin-owned text tags.
- `upsert_art(conn, data)` → art id — content-address `data` by sha256,
  inserting only if new. Raises `ArtDigestMismatch` when the row already filed
  under that digest holds different bytes.
- `replace_track_art(conn, track_id, arts)` — replace a track's `track_art`
  rows; each entry of `arts` is `(art_id, picture_type, description, mime)` or
  `(art_id, picture_type, description, mime, width, height)`, and the four-field
  form leaves the dimensions unset. A row of any other length raises
  `ValueError`.
- `sniff_mime(data, path)` — image mime from magic bytes, falling back to file
  extension.
- `image_dimensions(data)` → `(width, height)` or `None` — read from a PNG
  `IHDR` or JPEG start-of-frame header without decoding; `None` for anything
  else, including a malformed header or a zero dimension.
- `prune_missing(conn, track_ids=None, *, unreadable=None, recursive=False,
  confirm=False)` → count — delete tracks whose file is *confirmed* gone
  ([more below](#prune_missing)).
- `delete_tracks(conn, track_ids)` → count — unconditionally delete the given
  track rows (intent-based, unlike `prune_missing`'s on-disk existence check);
  their `tags` and `track_art` rows cascade away.

#### `prune_missing`

It goes over every track, or only those in `track_ids`.

- **Gone** means that `os.lstat` raised `FileNotFoundError`. A path that cannot be looked at for another reason, such as
  the permissions of a folder or a network mount that does not answer, keeps its row, because deleting that takes its
  tags and art along.
- **`unreadable`**: pass a list, and it gets `(track_id, backing_path, message)` for every row that was kept. So you can
  tell a pass that had nothing to prune from one that could not look.
- **`recursive` and `confirm`** do what
  [`--recursive` and `--confirm`](../guide/maintenance.md#what-a-prune-keeps) do. Over every track, a file whose folder
  is gone as well is kept unless `recursive=True`. One is kept unless `confirm=True` if its folder is empty, has only
  hidden files, cannot be listed, or has a link in its place. If its folder is gone and the one above is empty, it takes
  both.
- **If some are gone and none is there**, it raises `LibraryMissing` and deletes nothing, without `confirm=True`.
- **Tracks named in `track_ids`** are yours to judge, and are not held to these.
- **Each file is looked at again** with the write lock held. A row that a scan or a tagger has changed since it was read is
  kept for the next prune. Inside a transaction of yours, it takes the write lock first and holds it while it looks.

**Reading**

- `track_ids_for_paths(conn, keys)` → `{key: id}` — bulk `backing_path` → track
  id; keys with no matching row are omitted. Chunked under SQLite's parameter
  cap, so arbitrarily large lookups are safe (the bulk `track_id_for_path`).
- `track_ids_by_tag(conn, key, value)` → `[id, …]` — track ids whose plugin-owned
  text tag `(key, value)` matches (scanner-written binary tags never match);
  maps a source's "I deleted this album/artist" signal back to the rows it tagged.
- `tags_for_track(conn, track_id)` → `[TagRow, …]` ordered by key then ordinal,
  covering both plugin-owned text tags and scanner-written binary tags.
- `TagRow(key, value, value_blob)` — one read-back tag row. Text tags have
  `value_blob is None`; binary tags have `value == ""` and `value_blob` bytes.

**Constants**

- `EXPECTED_USER_VERSION` — schema `user_version` this library targets.
- `MAX_ART_BYTES` — per-image art cap; larger images are skipped.
- `MAX_TAG_VALUE_LEN` — the store's cap on a `tags.value`, in bytes (the `CHECK`
  counts `length(CAST(value AS BLOB))`), generated from the Rust constant into
  the schema mirror. Check a value against it rather than taking an
  `IntegrityError` from the `CHECK`.
- `SCAN_TIMEOUT_SECONDS` — how long (600 s) our plugins let a scan show no sign of life.

**Exceptions**

- `ForeignSideFile(path)` — from `connect`: SQLite would destroy the file at `path`, for
  it has the name of one that SQLite keeps beside the DB, but is something else, a link, or
  has another name too. If it is the DB's own, to which a backup can have made a hard link,
  do not move it away, as the latest changes can be in it: put a copy in its place, while
  nothing uses the DB. A `sqlite3.OperationalError`.
- `SchemaMismatch(found)` — schema-version skew; `.found` is the DB's version.
  The message names which side is behind and the fix: a store newer than the
  plugin means upgrading the plugin, an older one means upgrading musefs and running
  `musefs migrate` against the store.
- `ScanError(kind, *, binary, target, …)` — a `musefs scan` failure; `.kind` ∈
  `{"not_found", "timeout", "failed"}`, with context attributes for messaging.
- `LibraryMissing(tracks)` — raised by a `prune_missing` over every track that
  finds none of the `.tracks` files; nothing was deleted.
- `ArtDigestMismatch(art_id, sha256)` — raised by `upsert_art` when the `art`
  row filed under `.sha256` (id `.art_id`) holds bytes that do not hash to it,
  which only a crafted or corrupt store can contain. It subclasses
  `sqlite3.IntegrityError`, so `sync_one` skips the one record and counts it in
  `skipped_invalid` rather than aborting the sync.

## Consumers

- **beets** depends on this package via pip (`contrib/beets/pyproject.toml`).
- **Picard** cannot pip-install plugin dependencies, so the package is
  **vendored** into `contrib/picard/musefs/_common/` by
  `vendor_to_picard.py`. After any change here, re-run:

  ```bash
  python contrib/python-musefs/vendor_to_picard.py
  ```

  The Picard test `tests/test_vendor_sync.py` fails if the committed copy drifts.
- **Lidarr** depends on this package via pip (`contrib/lidarr/pyproject.toml`).

## Schema coupling

`musefs_common/schema.py` (`SCHEMA_SQL`, `USER_VERSION`) is **generated** from
the Rust migrations in `musefs-db/src/schema.rs` — do not edit it by hand.
`EXPECTED_USER_VERSION` (in `constants.py`) derives from it. When the Rust
schema bumps, regenerate and re-vendor:

```bash
MUSEFS_REGEN_SCHEMA_PY=1 cargo test -p musefs-db schema_py
python contrib/python-musefs/vendor_to_picard.py
```

A `musefs-db` unit test fails if the generated file drifts. This is all
independent of the package's own `__version__` (its release SemVer).

## Tests

```bash
cd contrib/python-musefs
python -m venv .venv && source .venv/bin/activate
pip install -e ".[test]"
python -m pytest -v
ruff check . && ruff format --check .
```
