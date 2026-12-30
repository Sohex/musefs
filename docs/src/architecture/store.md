# The store & external-writer contract

The store is one SQLite file. It has the tags and pictures that musefs serves, and where each original
is, but no audio: that comes from the originals. And it is the **interface that other tools write
to**: the beets, Picard and Lidarr plugins put their tags and pictures there, and yours can too.

- **Writing a tool?** Read [the contract](#the-external-writer-contract). In Python, use
  [`musefs_common`](../integrations/python-musefs.md), which keeps to it for you.
- **Working on musefs?** The rest of the page is about [the schema](#the-sqlite-store),
  [checksums](#fingerprints-and-hashes), [what musefs defends against](#what-musefs-defends-against) and
  [migrations](#transparent-and-gated-migrations).

## The SQLite store

### Tables

| Table | A row is | Written by |
| ----- | -------- | ---------- |
| `tracks` | One file of the library: its path, format, where its audio is, its size, times and inode, checksums, and `content_version` | musefs |
| `tags` | One value of one tag of a track. Several values of a tag are in the order of `ordinal`. Binary tags are in `value_blob`. | musefs and other tools |
| `art` | One picture, stored once however many tracks use it | musefs and other tools |
| `track_art` | A track's use of a picture: its type, order, MIME type, dimensions and description. One for each `(track_id, ordinal)`. | musefs and other tools |
| `structural_blocks` | A FLAC's `STREAMINFO` or `SEEKTABLE`, from the file | musefs |
| `track_changes` | The last 8192 changes (`CHANGELOG_CAP`), for the mount to follow | triggers |

Deleting a track deletes its tags, picture links and structural blocks with it.

### How an edit reaches the mount

Triggers do it, so a tool has nothing to call. An edit of `tags` or `track_art` raises the track's
`content_version` and `updated_at`, and that is noted in `track_changes`. The mount reads there which tracks to build
anew ([Freshness](tree-scanning.md#freshness-two-version-counters)).

This relies on SQLite's nested triggers, which are on by default. A row in `track_changes` without an integer
`track_id` counts as a gap, and the mount then reads everything.

`content_version` rises for every input to the served bytes that the database can see:

| Trigger | Raises it for |
| ------- | ------------- |
| those on `tags` and `track_art` | any edit |
| `tracks_geometry_au` | another place of the audio, size, time or inode, and [checksums that differ](#when-a-checksum-differs) |
| `structural_blocks_ai`, `_ad`, `_au` | another structural block |
| `art_ad` | a picture that was deleted while in use, so that opening the file fails cleanly |

Others refuse what they could not follow: `art_reject_content_update`, `art_reject_replace`, `tags_reject_reparent`,
`track_art_reject_reparent`, `tracks_reject_rekey` and `structural_blocks_reject_update`. The
[contract](#rows-are-replaced-not-changed) says what that means for a tool.

### Versions

`user_version` has the version of the schema, which is 4. `musefs-db/src/schema.rs` has the steps to it, in
`MIGRATIONS`:

| Version | Since | What it brought |
| ------- | ----- | --------------- |
| 1 | 1.0.0 | The tables |
| 2 | 1.1.0 | `fingerprint` and `content_hash` |
| 3 | 2.0.0 | Longer `tags.value` and `track_art.description` |
| 4 | 2.0.0 | Every table made anew, as below |

Version 4 has:

- ids of tracks that are never used again (`AUTOINCREMENT`), and cannot be changed;
- paths as bytes, and the inode;
- checks on the type of every value;
- text tags and binary tags numbered apart;
- the MIME type and dimensions of a picture on the link and not on the picture, with depth and number of colours;
- rows that cannot move to another track;
- no stored fingerprint or hash from before. A fingerprint now includes samples of the audio, and an old hash may not
  be of the file beside it. `musefs revalidate` computes the fingerprints again, and `revalidate --checksum=full` the
  hashes.

### Connections

Connections are mode-typed (`Db<ReadWrite>` / `Db<ReadOnly>`), opened in WAL
mode with a busy timeout. The serve path uses a `DbPool` whose per-thread
variant hands each reader thread its own connection — WAL reads never contend.

## The external-writer contract

In short:

1. **Write only `tags`, `art` and `track_art`.** Everything else comes from the file, and `musefs scan` writes it.
2. **Bind paths as bytes**, not as text. A lookup with text finds nothing, and no error says so.
3. **Insert and delete rows.** Do not move them to another track, and do not change a picture in place.
4. **File a picture under the SHA-256 of its bytes**, in lowercase hexadecimal.
5. **Keep to what [one track can hold](#what-one-track-can-hold).** The store cannot check that for you.
6. **Leave binary tags alone** when you replace text tags: `value_blob IS NULL` in the `DELETE`.
7. **Start with `BEGIN IMMEDIATE`** if you read before you write.
8. **Leave constraints and foreign keys on.** A tool that turns them off is outside of the contract.

### Who owns what

External tools get full read/write on `tags`, `art`, and
`track_art`. The scanner owns the structural columns of `tracks` (`id`,
`backing_path`, `format`, `audio_offset`, `audio_length`, `backing_size`,
`backing_mtime_ns`, `backing_ctime_ns`, `backing_ino`, `content_version`,
`updated_at`) and all of `structural_blocks`: those are derived from probing
the file, and external tools must run `musefs scan` rather than compute them.

`tracks.fingerprint` and `tracks.content_hash` are also scanner-owned,
read-only-derived columns — like `structural_blocks`, they are never part of
the editable tag contract and external tools never write them.

### Paths are bytes

**`backing_path` is bytes, not text.** From schema v4 it is a `BLOB` and the
Rust model is a `PathBuf`, because a filesystem path is a byte string and the
lossy text round-trip collapsed two distinct files onto one row. This matters to
a *reader* as much as a writer:
SQLite never compares a `TEXT` value equal to a `BLOB`, so a lookup that binds a
string matches nothing at all rather than failing, and a `CHECK` pins the
storage class so the two spellings cannot become two rows for one file. The
`contrib` helpers encode and decode at the boundary (`path_param` and
`path_value` in `musefs_common`); a third-party writer must do the same.

### Tags

**Names.** musefs renders tags outside its native VOCAB
(`musefs-format/src/tagmap.rs`) by passthrough (Vorbis uppercased, mp3
`TXXX`, mp4 freeform), so such tags appear but are not guaranteed
byte-identical to a given tagger's own per-format encoding, and a player may not look for
them under that name. For what is in VOCAB, use its keys, which are those that Picard has in a
FLAC: `label`, `releasecountry`, `originaldate`. That goes for the
[credits](../formats/mp3.md#credits) as well, in lower case: `arranger`, `producer`, `engineer`, `mixer`,
`djmixer`, and `performer` as `Name (Role)`. A value a native
field cannot hold (a `rating` outside 0–255 on an MP3, a fractional `bpm` on an
M4A) takes the same passthrough under its key instead of being dropped; the
[MP3](../formats/mp3.md#what-round-trips) and
[M4A](../formats/m4a.md#what-round-trips) pages list them.

**Merge or replace.** An external writer may **merge** rather than fully
replace text tags — overwriting only the keys it manages and leaving the rest
of the scan-seeded set in place — provided it tracks its own managed-key set
out of band (the beets plugin uses a beets flexattr; the store is not the
place for plugin state).
A merge matches
the keys it manages **case-insensitively**, so a writer's canonical
(lowercase) key replaces a scan-seeded row stored under the backing file's
native case (e.g. Vorbis `LABEL`) instead of coexisting with it — Vorbis keys
render case-insensitively, so two such rows would otherwise duplicate.

**Upper and lower case.** The unique
index on `tags` compares `key` byte-exactly under the default `BINARY`
collation, and text and binary rows are numbered in independent ordinal spaces
(see below), so a
writer rewriting one class never has to reason about the other's ordinals.
`merge_tags` clears by `lower(key) = lower(?)`, so a lowercase `cuesheet`
removes the scan-seeded `CUESHEET` *text* row
([#407](https://github.com/Sohex/musefs/issues/407) — Vorbis keys render
case-insensitively, and an exact-case delete would leave the scan row behind as
a visible duplicate). The binary row is untouched, being scoped out by
`value_blob IS NULL`, and keeps its ordinal. A writer reasoning about these keys
should expect the case-insensitive match when clearing text rows and the
byte-exact one when the index is checked.

**Text and binary tag rows have independent ordinal spaces.** `tags` has no
primary key; a unique index on `(track_id, key, ordinal, (value_blob IS NULL))`
enforces uniqueness *within* each class. A writer that rewrites one class alone
— as both `contrib` helpers do, scoping their `DELETE` to `value_blob IS NULL`
so scanner-written binary payloads survive a sync — can therefore reuse an
ordinal the other class holds under the same key, which a single shared key
space rejected.

The class is a column of one index rather than the predicate of two partial
ones, because a partial index only serves a query whose `WHERE` implies its
predicate. A reader that wants *both* classes at once — `tags_for_track` in the
`contrib` helpers — implies neither, and against two partial indexes it plans as
a full table scan plus a sort. With `track_id` leading a single index, every
read shape stays on it.

### Art

**`art` holds bytes; `track_art` describes the embedding.** The MIME type,
dimensions, colour depth and indexed-colour count live on the link, because they
describe one file's picture block rather than the image every file shares. While
`art` owned them, two files holding byte-identical art served whichever one the
scan reached first — including its declared MIME type. An `art` row is now the
content and its identity and nothing else: `id`, `sha256`, `byte_len`, `data`.
A writer that supplies no `mime` on the link produces a picture block declaring
the empty string, which is the writer's to get right.

**Art is immutable once written.** `art` rows are content-addressed by
`sha256`; a trigger rejects any in-place `UPDATE` of an art row's **key or**
content columns (`id`, `data`, `sha256`, `byte_len`)
with `RAISE(ABORT)` — a multi-row `UPDATE art` touching any of them aborts the
whole statement. `id` is in that list because changing it changes no content
column: the guard's `WHEN` was false, so the one write that orphans every link
to the row was the one write it did not stop. To change a track's art, insert a new content-addressed row
and relink it via `track_art` (which bumps `content_version`); do not mutate an
existing row. Deleting an `art` row still referenced by `track_art` (possible
only with `foreign_keys` OFF) bumps every referencing track so the mount serves
a clean `EIO` on the now-orphaned reference instead of stale bytes.

#### A digest has to name its bytes

Nothing in the schema can tie `art.sha256`
to `art.data` — SQLite has no hash a `CHECK` could call — so a writer can file a
row under the digest of an image it does not hold. The writers do not trust
such a row when they meet one: when an image dedups onto an existing row, that
row's bytes are compared with the image's before the id is returned, and a
mismatch is refused rather than linked
([#724](https://github.com/Sohex/musefs/issues/724)). The scanner fails the one
file that would have linked it, as it does for a constraint the store refuses,
and compares each distinct row at most once per scan; the `contrib` helper
`upsert_art` raises instead of returning the id. A fresh insert needs no check,
since it just stored those bytes.

What this does not do is audit the table: a poisoned row nothing ever dedups
onto is never compared, and the readers serve whatever a link points at. Filing
every row under the digest of its own bytes remains the external writer's job.

The digest also has one spelling: **lowercase hex**, 64 characters, which is
what `upsert_art` in `musefs_common` produces and the reference for any
third-party writer. It matters because dedup matches the digest as text —
`ON CONFLICT(sha256)` — so the same bytes filed under `ABCD…` and under `abcd…`
are two rows: the image is stored twice, and the byte comparison above never
runs, since nothing matched for it to check. From schema v4 a `CHECK` refuses
any other spelling ([#761](https://github.com/Sohex/musefs/issues/761)), so a
writer that honours the schema cannot produce one. A writer that turns
constraint enforcement off is outside the contract, as it is for every other
constraint here.

### Rows are replaced, not changed

**A row stays with its track.** A `tags` or `track_art` row may not move
between tracks: `tags_reject_reparent` and `track_art_reject_reparent` abort a
`track_id` change with the same shape of message. Replace by delete-then-insert,
which is what both `contrib` helpers already do. The reason is the same one that
makes `art` immutable — an invalidation trigger that has to *enumerate*
everything needing a bump fails silently by serving stale bytes when it gets
that wrong, while a refusal fails loudly at the write. (The `UPDATE` triggers
bump both the old and the new owner regardless, so the accounting is correct on
its own terms rather than only because the refusal forbids the case.) Naming
`track_id` in a `SET` list without changing its value is not a reparent and is
allowed.

**A track keeps its id.** `tracks.id` is the identity the incremental refresh
keys on — the reason it is `AUTOINCREMENT` and never handed back out
([#678](https://github.com/Sohex/musefs/issues/678)) — and `tracks_reject_rekey`
aborts any `UPDATE` that changes it
([#762](https://github.com/Sohex/musefs/issues/762)). Foreign keys alone did not
stop a rekey: a childless track has nothing referencing its old id. The
changelog trigger records the old id as well as a changed new one regardless,
so a writer that drops the refusal still leaves the mount's refresh able to see
the old id go. The upgrade to v4 starts the id sequence past the highest id the
old changelog ring still names, so a track deleted from the top of the range
before the upgrade does not have its id handed out after it.

**A structural block is replaced, never updated.** `structural_blocks` is
scanner-owned, so no external writer should touch it at all, but SQL permits an
`UPDATE` whatever the contract says, and an in-place rewrite of `body` or
`track_id` changed what a FLAC header is synthesized from without invalidating
either track ([#759](https://github.com/Sohex/musefs/issues/759)).
`structural_blocks_reject_update` aborts every `UPDATE` on the table; the
scanner already replaces a track's blocks by delete-then-insert. The update
trigger bumps both the old and the new owner regardless.

**Prefer `ON CONFLICT` to `OR REPLACE`.** `INSERT OR REPLACE` deletes the row in
its way and inserts another. SQLite fires the delete triggers for that row only with
`PRAGMA recursive_triggers` on, which is off by default and in musefs. On
`tracks` that gives the file a new id and drops the old row's tags and art with
it; `tracks_changelog_bi` and `tracks_changelog_bu` log the old id, so a mount
lets go of it. A row put back under an id used before starts its `content_version`
past any the id has had (`tracks_reused_id_ai`), so nothing cached for the old row
matches it. On `art`, `art_reject_replace` aborts one that would put other
bytes, or another digest, under an existing id. With foreign keys off, one that gives the same image a
new id leaves the links to the old id dangling.

### Transactions

A transaction that reads before it writes should start with `BEGIN IMMEDIATE`, as those
of `musefs-db` do. One that starts with a read is refused its first write at once
(`SQLITE_BUSY_SNAPSHOT`) if anything else has committed in between. The busy timeout does
not apply to that. The helpers in `musefs_common` that write take the lock before they
read, unless your transaction has already read something.

### Removing tracks

External writers prune in one of two ways depending on how they own files.
For in-place writers (e.g. the beets plugin), existence-based pruning — dropping
the row of a removed backing file — is a deliberate act owned by `musefs
revalidate --prune`; the plugin never prunes on its own (it exposes the
revalidate pass via `beet musefs --revalidate`). The `prune_missing` helper in
`musefs_common` implements the same by-existence delete for writers that prefer
to own pruning themselves; like `revalidate --prune` it deletes only on a
confirmed "not found", keeps any row whose path it merely failed to stat, and
needs telling before it deletes the rows of a folder that is gone or empty, or of
[a whole library](../guide/maintenance.md#what-a-prune-keeps). Both look at the file
again with the write lock held, and delete a row only as they read it: its path, stamp,
inode and `content_version`. One table of cases,
`musefs-core/tests/data/prune_cases.json`, is run against both. Link-tree writers (e.g. the Lidarr integration) never
delete the backing files they point at, so they prune by identity instead: a
source-reported album/artist deletion removes the rows that the plugin itself wrote and
that carry the matching MusicBrainz id. How it tells whether another writer has changed one
since is under
[Together with beets or another tool](../integrations/lidarr.md#together-with-beets-or-another-tool).

### What the store enforces

SQLite `CHECK` constraints reject the
malformed *shapes* at write time — the offending statement aborts — so an
external writer cannot persist them:

- an unknown `format` string, or a negative length/offset/size/version or
  `updated_at`;
- an `audio_offset + audio_length` running past the stored `backing_size`;
- a binary tag row whose `value` is non-empty;
- an `art.byte_len` that disagrees with its blob, or an `art.sha256` that is not
  64 lowercase hexadecimal characters — the form every musefs writer produces,
  and the only one dedup can match ([below](#a-digest-has-to-name-its-bytes)). `tracks.fingerprint` and `tracks.content_hash` follow the same
  grammar;
- a `picture_type` outside `0..=20`;
- a `tags.key` over 256 chars or `tags.value` over 16 MiB − 1 bytes (FLAC's
  24-bit metadata-block ceiling — the largest tag synthesis could serve, so the
  store never refuses a tag the format could carry);
- `tags.key` must be non-empty and contain neither NUL nor an ASCII control
  character in `0x01`–`0x1F`; DEL (`0x7F`) is accepted
  (a DB `CHECK` enforces this, rejecting violating writes; the NUL test is an
  explicit `instr(key, char(0)) = 0` from schema v4, because an embedded NUL
  terminates SQLite's `length()`/`GLOB` and a key like `a\0b` slipped the older
  `CHECK` — see [The NUL blind spot](#the-nul-blind-spot)). Additionally, only keys within the Vorbis
  field-name grammar (ASCII `0x20`–`0x7D`, excluding `=`; FLAC, in Ogg too, also
  allows `~`) survive FLAC/Ogg synthesis — others are dropped and logged. MP3/M4A custom keys may use the
  wider set (e.g. `=`, `:`, spaces, non-ASCII).
- a `value_blob` over `MAX_BINARY_TAG_BYTES`;
- an `art.byte_len` that is negative or over `MAX_ART_BYTES`;
- a `track_art.mime` over 255 chars or `description` over 8192 chars, or either one,
  or an `art.sha256`, containing NUL;
- a `backing_path` that is not a non-empty `BLOB`, that contains a NUL byte, or
  that is over 64 KiB (`MAX_BACKING_PATH_BYTES`,
  [#758](https://github.com/Sohex/musefs/issues/758)) — a portable ceiling past
  any platform's `PATH_MAX`, so it refuses no path that could be opened. Every
  reader of the column also projects its storage class first, so a path over the
  cap, or a value that is not a `BLOB` at all, comes back NULL and is refused
  without being loaded, for a store written with its constraints off;
- from schema v4, a value of the wrong storage class. Every integer column of
  `tracks`, `tags`, `track_art`, `art` and `structural_blocks` must hold an
  integer; `tags.key` and `value`, `track_art.mime` and `description`,
  `art.sha256` and the two checksum columns must hold text; and `backing_path`,
  `tags.value_blob`, `art.data` and `structural_blocks.body` must hold a blob
  (the nullable columns only when set). Column affinity converts what it can
  first — numeric text such as `'3'` and an integral real such as `3.0` are
  stored as the integer 3 and pass — so what is refused is what it cannot
  convert: non-numeric text, a fractional real or a blob where an integer
  belongs, a blob where text belongs, and anything but a blob where a blob
  belongs. The enumerated `tracks.format` and `structural_blocks.kind` carry no
  storage-class check; their `IN` lists already admit only those text values;
- a `track_art.width` or `height` (both nullable), `depth` or `colors` outside
  `0..=4294967295`, the range of the Rust model's `u32`, or a negative
  `tags.ordinal` or `track_art.ordinal`;
- a `structural_blocks` row with an unknown `kind`, negative `ordinal`, or `body`
  over the FLAC 24-bit block limit.

### What one track can hold

A `CHECK` sees one row, so nothing in the store refuses these. A track over one of them is
stored, and then every open of it fails. A writer has to check for itself; the scanner
does, and refuses the file, and so do `musefs_common`'s functions.

| Limit | Applies to |
| ----- | ---------- |
| 4,096 text tags (`MAX_TAGS_PER_TRACK`) | Every format |
| 4,096 binary tags (`MAX_TAGS_PER_TRACK`) | Every format |
| 4,096 pictures (`MAX_ART_ROWS_PER_TRACK`) | Every format |
| 16 MiB − 1 bytes of text tags together (`MAX_FLAC_COMMENT_BYTES`) | FLAC, in Ogg too |
| 256 MiB − 1 bytes of tags and pictures together (`MAX_ID3_TAG_BYTES`) | MP3, WAV |

For FLAC, count 14 bytes, and 5 for each tag besides its key and value. Leave out a key
that FLAC cannot have. For MP3 and WAV, leave room for the frames' headers:
`musefs_common` allows 2 KiB for each tag and picture, so it can refuse a track that is
just under the limit. The numbers are in `musefs_common.constants`, generated from the
Rust ones.

Two limits are checked only when the file is opened. A WAV can be 4 GiB as a whole, and so
can the tags and pictures of an M4A. For an M4A that has the place of its audio in 32
bits, as most do, the audio counts towards that too.

### Working out paths yourself

External tools can also offload path layout
entirely: a plugin evaluates its own (arbitrarily complex) path logic, writes
the resulting relative path into a custom text tag — e.g. `INSERT INTO tags
(track_id, key, value, ordinal) VALUES (?, 'beets_path', 'Pink
Floyd/Animals/01 Pigs', 0)` — and the user mounts with `--template
'$!{beets_path}'`. Because the field map is just the (lowercased) tag keys,
any number of such tags (`beets_path`, `lidarr_path`, …) can back different
concurrent mounts. The path field keeps embedded `/` as directory separators
but sanitizes each segment and drops empty/`.`/`..` segments, so a
misbehaving writer cannot inject traversal or empty components into the tree.

### The shared Python library

`contrib/python-musefs/` encodes this contract
for plugin authors, including a generated copy of the schema
(`musefs_common/schema.py`, regenerated from `schema.rs` by a drift-guarded
test — see [Python plugins](../contributing/plugins.md)). Its tag/art replace operations
each wrap their `DELETE`+`INSERT` in a SQLite savepoint, so they are
individually atomic and the "caller owns the transaction" guarantee holds even
on an autocommit connection. The [Lidarr integration](../integrations/lidarr.md)
uses the same shared library from a Custom Script workflow. Its Lidarr
destination tree is only a tracking aid, made of symlinks by default; musefs
remains the consumer-facing filesystem.

CI proves this contract end to end in the `contract` job (see
[Test tiers](../contributing/testing.md#external-writer-contract-round-trip)): a Python writer's tags/art, layered on a
scanned track, are synthesized by the Rust serve path and read back by an
independent reader.

## Fingerprints and hashes

A scan can store two checksums of a file. The **fingerprint** is cheap and covers samples of the audio. The
**content hash** covers the whole file, and is only there if you scan with `--checksum=full`. musefs uses them to
[recognise files that moved](../guide/moving-files.md), and to tell whether a file's bytes changed.

### The fingerprint

`fingerprint` is a SHA-256 of bytes of the file, and not of the tags that are read from
them. So a version of musefs that reads some tag in another way still finds the
fingerprint that a file had ([#949](https://github.com/Sohex/musefs/issues/949)). Each
field is hashed after its length, and every number is 8 bytes, little-endian:

1. `musefs-fingerprint-v3`;
2. the format, as in `tracks.format`;
3. where the audio starts, and 4. how long it is;
5. the SHA-256 of the parts outside the audio, each after its length;
6. the audio, if it is no longer than 24 KiB, or else 8 KiB each from its start, middle
   and end.

The parts outside the audio are:

| Format | Parts |
| ------ | ----- |
| FLAC, Ogg | all that comes before the audio |
| MP3 | all that comes before the audio; each ID3v2 tag after it |
| WAV | all that comes before the audio; each `id3 `, `ID3 `, `CSET` and `LIST`/`INFO` chunk after it, with its header and without the byte that pads an odd length |
| M4A | `ftyp`; `moov` |

What musefs makes nothing of is not covered, such as an ID3v1 tag that it takes off the
end, a `free` box or a `bext` chunk after the audio. The parts also hold what a served
header copies from the file's own, such as a WAV's sample rate
([#837](https://github.com/Sohex/musefs/issues/837)).

`musefs-core/tests/fingerprints.rs` has the fingerprints of some files written down,
which a script computed that shares no code with musefs. Nothing computes a stored
fingerprint again while its file does not change, so once a release has a definition,
another one takes a migration that clears them. A version that finds the audio of some
files at another place gives those files another fingerprint too.

A file that is written anew with the same tags in other bytes has another fingerprint,
even if its audio stays in its place.

The fingerprint is deterministic per file and excludes every filesystem stamp such
as `mtime`/`ctime`. The audio windows are what make it content-discriminating
outside FLAC: without them it had no audio bytes for MP3, M4A, Ogg
or WAV, so two different files with the same tags, the same art and an equal
audio length used to share one fingerprint, and a move could retarget the wrong
one. Sampling adds at most 24 KiB of positioned reads per file, against the
descriptor the probe already holds. It samples the audio rather than hashing all
of it, so the fingerprint stays a heuristic: two files agreeing on every sampled
window and differing only between them still collide, which is what
`content_hash` arbitrates.

### The content hash

`content_hash` is a full-file SHA-256 of the *current* backing file, stored as
64 lowercase hex characters. It is computed only at the `full` checksum tier
(`--checksum=full`), which requires an eager whole-file read.

Two rules keep "of the current backing file" true. Both checksums are derived
inside the probe's `fstat` sandwich, from its own descriptor rather than by
reopening the pathname, so a file that changes mid-probe is discarded as raced
instead of committing a row whose stamp, geometry and tags describe one
generation and whose hash describes another. And a pass that computes no full
hash never leaves a stale one behind: every checksum write carries an explicit
intent — keep the stored value, set a new one, or clear it — and a pass below
the `full` tier clears the column whenever it observes that the recorded bytes
changed. A pass over a file that has not changed keeps what is stored, so a
cheap pass never undoes an expensive one. "Has not changed" is the stamp and the
parsed geometry agreeing, and no checksum that the pass did compute differing from the
stored one of its kind. A stored row with no inode, beside a live file whose
filesystem records one, does not count as agreeing: that is the row an upgraded
store holds, and it cannot vouch for a hash an older musefs may have left stale.
Where the filesystem's inode numbers are not recorded at all, neither side has
one, and size, mtime, ctime and the geometry decide.

### When a checksum differs

From v4, `tracks_geometry_au` bumps `content_version` when an
update replaces a `fingerprint` or a `content_hash` with a different one, whatever else it
changes ([#837](https://github.com/Sohex/musefs/issues/837)). Two checksums of one kind
that differ belong to different bytes. The stamp can miss that, where timestamps are
coarse and inode numbers are not kept, and the fingerprint can miss it between its
samples. A checksum that is written where none was stored, or cleared, is no sign of a
change.

### When only the ctime changed

From v4, `tracks_geometry_au` also bumps `content_version`
when an update changes `backing_ctime_ns` and no checksum proves the bytes
unchanged. The proof is the best one the row had, stored again unchanged by the same
statement: its `content_hash`, or its `fingerprint` if it had no hash. So a row with a
full hash that is only fingerprinted after its ctime moved is bumped, once, and loses the
hash. A row that gets its first full hash after its ctime moved is bumped, once, too: the
whole file was read to be sure, and the fingerprint only speaks for the samples. A same-size rewrite that puts
its old mtime back (`touch -r`) changes ctime and nothing else a stamp records,
and without the bump the served mtime held still while a kernel page cache kept
the old pages. A `chmod` moves ctime too, which is why ctime alone does not
bump: a re-probe that computes the fingerprint it already had leaves
`content_version`, and the served mtime, alone. A first fingerprint, written
where none was stored, compares with nothing and proves nothing. A statement
that does not write the checksums is taken to keep them, which is what the
`Keep` intent claims, so a writer re-probing a file writes its stamp and its
checksums in one statement (`Db::upsert_track_with_checksums`): a trigger sees
only the statement that fired it.

### Recognising a moved file

Neither column is `UNIQUE` by design — duplicate-content tracks legitimately
share both values. On a normal `scan`, when a probed file's path is not yet in
the store and its fingerprint matches exactly one orphaned row (a row whose
`backing_path` no longer exists on disk), and the match is
[confirmed as `--match` asks](../guide/moving-files.md#--match-how-a-match-is-confirmed), the scanner retargets that row to
the new path in place, preserving its `id`, tags, and art rather than
orphaning them. This is how musefs recovers from a backing-library move or
reorganization: run `musefs scan` after moving files, and the rows of files
that it recognises follow them to the new locations.

## The inode

`backing_ino` is a bit pattern, not a magnitude. From schema v4 `tracks`
records the backing file's inode as part of the freshness stamp, stored as the
inode's two's-complement `i64` bit pattern — so a file whose inode is above
`i64::MAX` has a *negative* value in the column. SQLite has no unsigned 64-bit
integer and `st_ino` is a full `u64`, so some encoding is forced; this one is a
bijection, and the column is only ever compared for equality (the invalidation
trigger, and the Rust freshness stamp), never ordered or summed. Zero is the
sentinel for "not recorded", which every row in a store upgraded to v4 carries
until `musefs revalidate` (or a `scan --force` of the file) fills it in; a plain
`scan` leaves tracked rows alone. A row for a file on a filesystem whose inode
numbers musefs does not record carries zero permanently: FAT and exFAT, SMB and
CIFS, FUSE mounts, overlayfs, and any filesystem musefs does not recognise as
keeping its numbers across a remount (see
[Freshness](tree-scanning.md#freshness-two-version-counters) for the list and
the trade-off). A reader decoding this column must cast the bit pattern back
rather than treat a negative value as invalid.

## What musefs defends against

### Rows that do not match the file

CHECKs cannot catch a scanner-owned
field mutated to a *well-formed* value that no longer matches the real file
on disk: `backing_size`, `backing_mtime_ns`/`backing_ctime_ns` or
`backing_ino` that drift from the actual file's stat, or audio bounds that fit the stored
`backing_size` but overrun the file once it has shrunk. musefs re-stats the
backing file on every resolve and treats such rows as untrusted input,
degrading to a controlled
`BackingChanged`/layout error, never undefined behavior. The store's
`CHECK` rejects art over `MAX_ART_BYTES` (16 MiB − 64 KiB) at write time;
resolve also re-checks it (`ArtTooLarge`, all formats) to backstop a writer
that disables check enforcement, and the scanner refuses to ingest a file
carrying such art at all (#644).
Referential gaps are treated the same way: a `track_art` row whose `art_id`
has no matching `art` row (an orphan an external writer can produce with FK
enforcement disabled) fails the serve with `EIO` rather than silently dropping
the art.

### A store that something else altered

On open, musefs also validates schema identity: a
`sqlite_master` comparison against a freshly-migrated reference plus `PRAGMA
foreign_key_check`, before it changes anything in the file, its journal mode
included, rejecting anything that is not the canonical latest schema
with a message saying the store was altered by something other than musefs:
restore it from a `musefs migrate` snapshot, or move it aside and let
`musefs scan` build a new store, whose curated tags and art do not carry over
from the old one. A store whose
`user_version` is *newer* than this binary's latest migration (a future or
third-party tool bumped the schema) is refused up front with a distinct
"store is newer than this binary" error rather than silently treated as
already-migrated — an older binary must not risk misreading a newer contract.
Only the schemas of releases are upgraded: a store that a development build of 2.0.0 made or
upgraded can have a version 4 that differs, and is refused. Scan anew, or upgrade the
snapshot from before it again.

### The NUL blind spot

SQLite permits an embedded U+0000 in a TEXT value and
`length()` counts characters only up to the first one, so every `CHECK` above
that caps a TEXT column in *characters* — `tags.key`, `track_art.mime`,
`track_art.description` — measures 1 for a value of `"X\0"` followed by a
hundred megabytes ([#693](https://github.com/Sohex/musefs/issues/693)). Blob
columns are unaffected: `length()` on a BLOB counts bytes, which is why
`tags.value` is capped as `length(CAST(value AS BLOB))`.

The readers do not rely on those caps. Every reader that materializes one of
these fields first projects *both* `length(col)` and `length(CAST(col AS
BLOB))`, and rejects the row if either is over — the character cap the schema
states, or the byte ceiling that cap implies, which is four bytes per character
because that is UTF-8's widest scalar value. The byte bound is the one that
matters against a hostile row: `Row::get::<String>` allocates the column's full
byte length, so without it a NUL-prefixed field is an unbounded allocation on
the serve path. Rejection is decided from the two lengths alone, never from the
value, so the guard never copies an over-cap field into Rust to reject it.

That bounds Rust's copy, not SQLite's. `sqlite3_step` materializes every column
a statement selects as it lands on a row, before any guard sees it, and
`length()` on TEXT walks the value to count it. What bounds that is the length
limit every connection carries: `SQLITE_LIMIT_LENGTH`, set to `MAX_ROW_BYTES`,
the widest row the schema admits (a tag value at its cap beside a key at its
byte ceiling, just over 16 MiB). SQLite refuses a string or blob past it with
`SQLITE_TOOBIG` rather than loading it, so reading a hostile row costs no more
than a legitimate one already can. The `backing_path` readers go further, since
a path is read on every `getattr` and its cap is far below that limit: they
project the column storage class first, as above. The one connection without
the limit is `musefs migrate`'s, until the upgrade has run: the pre-v4 schema
bounds no row, and the pre-flight has to report such a row rather than fail on
it.

The ceiling does not narrow what a field may hold: a `tags.key` of 256
four-byte characters sits exactly on both bounds and reads back intact. Nor is
it a ban on NUL — a short NUL-bearing value still reads. Schema v4 forbids NUL
outright in these `CHECK`s ([#693](https://github.com/Sohex/musefs/issues/693)),
so a store that passed `musefs migrate` holds no such row; the readers keep the
guard for a store written with its constraints turned off.

`get_art` is the one reader that materializes a whole `art` row, image blob
included, rather than streaming it. It is test scaffolding, compiled only under
`test-support`; the serve path streams the blob. It therefore guards both of its unbounded
columns from lengths first — `sha256` as above, and `length(data)` against the
`art.byte_len` cap, which a crafted store can have been written without since
both that cap and `byte_len = length(data)` are `CHECK`s. `art.sha256` is the
identity case the character cap never really guaranteed: `length(sha256) = 64`
is satisfied by 64 hex characters, a NUL, and any amount of suffix. The mime is
guarded the same way where it now lives, by the `track_art` readers.

## Transparent and gated migrations

Each entry in `MIGRATIONS` declares itself **transparent** or **gated**. A transparent step is
applied as a side effect of opening the store, which is how every migration up
to 1.3.0 behaved: nobody running `mount` or `scan` learns it happened, and for a
step whose cost and consequences they would not notice that is right. A gated
step is one that rewrites data nobody asked to have rewritten, transiently needs
the store's size again in free disk, or ends compatibility with the binary they
were running yesterday. Opening a store that needs one refuses with
`DbError::StoreNeedsMigration`, naming
[`musefs migrate`](../guide/upgrading.md).
That command drives `PendingMigration`, the one door that applies a gated step:
it opens the store *without* migrating or validating it — the schema is by
definition not the one this build expects — exposes the versions, the step
list, an exclusive claim, a rehearsal of the upgrade on a throwaway copy, and a
`VACUUM INTO` snapshot for the command's pre-flight, and hands back an ordinary `Db`
once the migration has run. The identity check below is part of the upgrade's
transaction, so a store with something in it that is not musefs's is not upgraded to one
that no version opens.

**A gated step ships only in a major release.** This is the contract, and the
compiler enforces it: each entry records the release that introduced it, and a
`const` assertion rejects the build if a `Gated` step names anything but an
`x.0.0`. What a user needs to know is then not which `user_version` they are on
but whether the release they are moving to crossed a major boundary — crossing
one may ask for `musefs migrate`, a minor or a patch never will. The converse is
deliberately not asserted: a major is free to carry only transparent steps, as
`MIGRATION_V3` is, or none at all.

**A version is final once a release has it.** The migrations of a release are never edited
afterwards; a change to the schema is a new one. Until then the newest version is still
being written, and changes in place: version 4 does until 2.0.0 is out. A store that was
made or upgraded by a build of a development branch can thus say it is at version 4 and
have other triggers than the released one, and be refused as altered. There is no upgrade
for it. Go back to the snapshot that `musefs migrate` took, or scan anew. This never
concerns a store that only releases have written.

Nothing about the classification is stored: the binary owns it, so a user
jumping from 1.2 straight to 2.1 is still gated on the step that needs it. Two
further rules follow from what the runner already knows. A store being *created*
is exempt — it has no data to endanger, and gating it would stop `scan` from
ever building a new library. And while a gated step is pending, an open applies
nothing at all, not even the transparent steps ahead of it. Every step bumps
`user_version`, which the previous release refuses, so a transparent step
applied on the way to a refusal would lock that release out of the store with no
snapshot taken. It waits for `musefs migrate` instead
([#749](https://github.com/Sohex/musefs/issues/749)).

`DbError::StoreNeedsMigration` is the opposite direction from
`DbError::StoreTooNew`, and carries the opposite remedy: upgrade the store, not
the binary.

### In the log

The opposite direction — an open that finds
an *older* store and upgrades it in place — is irreversible (the store stops
opening with the previous musefs build), so it is logged at `warn`, the default
filter level: the store path, the version found and the version reached,
followed by a completion line at `info`. Creating a store from scratch is not a
one-way step for existing data and logs at `info` only, and the common case — a
store already at the latest version — stays silent, since that path runs on
every open and every mount.
