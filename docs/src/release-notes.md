# Release notes

Curated, upgrade-focused notes for each release. For the exhaustive,
per-change list see the [Changelog](changelog.md); for the external-writer
`contrib/` packages (which version independently) see the
[contrib changelog](integrations/overview.md#contrib-changelog).

## v2.0.0

The first major release. At its centre is the store: one schema migration, to
version 4, that makes a track's identity, its backing path and its picture
metadata mean what they say. It is applied by an explicit `musefs migrate`
rather than silently on open. Around it ride the breaking cleanups a major
version allows, and everything merged since v1.3.0. There is no 1.4.0: the
features built during 1.x ship here, so the highlights below include them. Read
[Upgrading from v1.3.0](#upgrading-from-v130) before installing it, because the
store upgrade is one-way without the snapshot `migrate` takes.

### Highlights

- **`musefs migrate`** ([#705], [#706], [#749]). A store change too invasive to
  apply on open — one that rewrites data, needs the store's size again in free
  disk, or locks older builds out — now happens only when you ask. `migrate`
  reports what it will do, checks every row against the new schema, snapshots
  the store, then upgrades it. Until it has run, every other command refuses
  the store without changing its data or schema version, so the previous
  release still opens it.
- **A store that means what it says** ([#674], [#678], [#680], [#693], [#716],
  [#717], [#718]):
  - track ids are never reused, so a deleted track's id cannot bless another;
  - backing paths are the filesystem's bytes, so two non-UTF-8 names no longer
    collapse into one track;
  - the freshness stamp carries the inode, wherever the filesystem keeps one;
  - picture metadata belongs to each file rather than the shared image;
  - tag and art rows cannot move between tracks;
  - every column's storage class is enforced.
- **Modification times that move with the bytes** ([#725], [#696]). A tag edit
  is visible to anything comparing size and mtime, and a pre-1970 backing file
  is stored instead of refused.
- **`readdirplus`** ([#667]). A client that stats what it lists — `ls -l`, every
  media scanner — spends one round trip on the directory instead of one per
  entry.
- **Chaptered `.m4b` audiobooks scan** ([#672]) instead of counting as
  unparseable.
- **`--trust-backing-mtime`** ([#668]) skips the backing `stat` on a metadata
  cache hit, for network or spun-down backings.
- **A scan survives a rejected file** ([#662]). A row the store refuses fails
  that one file, and the scan runs to completion and exits `2`.
- **Hardening across the serve path and the store**:
  - backing changes are validated after the read, not before ([#682]), and an
    open file drops the read-ahead it cached before a backing rewrite once the
    row is restamped to match;
  - an over-cap directory listing stays stable across a refresh ([#695]);
  - metadata work on the worker pool is admission-controlled ([#694]);
  - a slow disk no longer holds up files on other disks, or programs that write to the store
    during a scan ([what is promised](contributing/guarantees.md#a-slow-disk-does-not-hold-up-the-rest-of-the-mount));
  - thousands of tracks that render to one name, as untagged ones do, mount in a second
    where 20,000 took 40 ([#884]);
  - a song that is a hard link with the name of one of SQLite's files beside the store,
    such as `library.db-shm`, is no longer overwritten: the store is not opened;
  - content-addressed art is verified ([#724]);
  - under `--follow-symlinks`, a link is scanned by its target's format, not
    its own name, whether the walk reaches it or it is the scan root ([#766]);
  - a FLAC or Ogg file over 64 MiB is no longer stored with its audio cut
    short, and a row stored that way is corrected by a revalidate;
  - after a refresh nothing old is left: a file that is open stays the track it was
    opened as, even if two tracks trade names, and what the kernel had cached of the old
    version is dropped with and without `--keep-cache` ([#778], [#836], [#838], [#839],
    [#866]);
  - a file that is open while its original is replaced never gives the old audio behind the
    new tags: reading it fails until it is opened again, now on every filesystem;
  - on FreeBSD, `--keep-cache` is off by default, because the kernel there can go on
    serving a changed file's old bytes. That makes repeated and small reads slower
    ([FreeBSD](guide/installation.md#freebsd));
  - a scan that finds changed bytes always makes the mount drop the old ones ([#837]);
  - an inode is recorded only where the filesystem keeps its numbers across a
    remount, so a library on an SMB share or a FUSE mount does not go dark
    after one ([#757]);
  - chained Ogg is refused, and an old row for one is removable ([#722],
    [#747]);
  - a seek in an Ogg file whose audio holds a whole Ogg page serves that page
    unchanged ([#812]).
- **Directory handles share one listing** ([#675]). Handles open on the same
  directory at the same tree generation share a listing instead of each copying
  it, so a client holding many handles on a wide directory no longer pins memory
  in proportion to the handle count. `musefs_dir_listings` reports how many
  distinct listings are held.
- **Wider tag and description caps.** A `tags.value` may hold up to
  16 MiB − 1 bytes (was 256 KiB) and a `track_art.description` up to 8,192
  characters (was 1,024). This is schema version 3, which only widens
  constraints and carries every row across; `musefs migrate` applies it together
  with version 4.
- **Big-endian RIFX WAVs** ([#770]) scan and are served as RIFX; a
  `LIST('wavl')` WAV is refused as unsupported rather than unparseable ([#769]).
- **QuickTime keyed metadata** ([#771]) in M4A files is ingested, and no longer
  served beside the store's tags.
- **MP3s with several values in one custom tag can be read**: Picard writes a
  track with two artists so, and every read of one failed with an I/O error. No
  rescan is needed.
- **No tag value is dropped for not fitting its built-in field** ([#774], [#776]).
  A second rating, or an M4A `bpm` of `119.98`, is served as a custom tag of the
  same name.
- **Every format checked against its specification.** Dates in ID3v2.3 tags fill
  `$date` ([#814]), numbered genres get their names ([#824]), ID3 tags that were passed
  over whole are read ([#815]), and one bad tag or picture no longer costs a file the
  rest ([#816]). A scan logs what it could not read, and refuses by name the files it
  does not serve. [What to do about files already scanned](#upgrading-from-v130) is
  below.
- **The Picard plugin works, on Picard 3 as well** ([#833]). No earlier release of it
  loaded in Picard at all. Picard 2 is deprecated.
  [Installing it](integrations/picard.md#install).

See the [Changelog](changelog.md#200---2026-09-14) for the full list.

### Upgrading from v1.3.0

The store's schema changes in this release, and part of that change is one
musefs will not make without being asked. Steps 1 to 4 are that upgrade and
what follows it. Do them in order, and before anything else below.

**1. Run `musefs migrate`** ([#705],
[#706]). `mount`, `scan`, `revalidate` and `vacuum` refuse a 1.3.0 store and
name the command:

```bash
musefs migrate --db library.db
```

Stop the old mount and any scheduled scan first. The commands that refuse the
store change neither its data nor its schema version, so 1.3.0 still opens it
until `migrate` has run ([#749]). Its file bytes can still change: closing the
store checkpoints any write-ahead-log frames left pending into the database.

`migrate` refuses a store anything else has open — a mount, even an idle one, a
running scan, another `migrate`. In a script it needs `--yes`, since there is no
terminal to confirm on, and its two follow-up offers (step 4) decline unless
`--vacuum` / `--revalidate` ask for them. Once the store is upgraded, musefs
1.1.0 to 1.3.0 refuse to open it. 1.0.x has no such check and does not refuse a
newer store, so never run a 1.0.x binary against an upgraded one. The
[maintenance guide](guide/maintenance.md#upgrading-the-store-musefs-migrate) has
the full walkthrough and flag table.

**Containers.** The floating `:latest` and `:musl` image tags move to 2.0.0
with this release. A container that pulls them automatically refuses its 1.x
store, and will not start until `musefs migrate` has run against the store
volume. Pin `:1.3.0` (or `:1.3.0-musl`) until you are ready to upgrade.
[Running in containers](guide/containers.md) shows how to run `migrate` from
the image.

**2. Disk space, and the way back** ([#705]). Before asking anything, `migrate`
checks for free space on each filesystem the upgrade writes to, and refuses up
front rather than failing part-way. With the store, the snapshot and SQLite's
temporary directory on one filesystem, it needs three times the store's on-disk
size (the database with its `-wal` and `-shm`), or four with a vacuum;
`--no-snapshot` takes one copy away, and declining the vacuum another. SQLite's
temporary directory is the first of `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`,
`/usr/tmp` and `/tmp` it can write to. Where that is a RAM-backed `/tmp`,
checking the rows and vacuuming each hold a copy of the store in memory, so
point `SQLITE_TMPDIR` at a disk with room. The
[maintenance guide](guide/maintenance.md#disk-space) breaks the peak down by
phase.

The snapshot is a single compacted copy at `<db>.v<version>.bak`, where the
version is the one the store is at when `migrate` runs — `library.db.v2.bak` for
a store 1.3.0 left. `--snapshot PATH` puts it elsewhere; `--no-snapshot` skips
it, and the upgrade is then one-way. `migrate` refuses to overwrite an existing
snapshot, and moves the copy under the snapshot's name only once it is complete,
so a run killed while copying leaves nothing there to restore from by mistake.
Such a run leaves a `.partial-` file beside it, which `migrate` names and does not delete.
On a filesystem without hard links, under FreeBSD, the copy cannot be given its
name without risking replacing a file, so `migrate` refuses before upgrading:
put the snapshot on another filesystem with `--snapshot PATH`, or pass
`--no-snapshot`.
There is no restore command: to go back, stop everything, replace the
store with the snapshot, delete any leftover `library.db-wal` and
`library.db-shm`, and run 1.3.0.

The upgraded store is larger than the old one. `migrate` says by how much and
offers a `vacuum`.

**3. Rows the new schema refuses** ([#705]). This release tightens what a store
row may hold ([#693], [#716], [#718]). Before anything is copied or written,
`migrate` refuses a store that something else added a table, view, index, trigger or
column to, since the upgrade would lose it, and names what it found. Then it offers every
row to the new tables. If any are refused, it reports how many per table and stops, with
nothing changed. It then tries the whole upgrade on a throwaway copy without the images,
and stops if that fails. The refused shapes are ones a writer has to produce by binding
the wrong type or by turning the store's constraints off:

- a value stored in the wrong class — text in a blob column, bytes in a text
  column, a fractional number where an integer belongs;
- an embedded NUL in a tag key, a picture's MIME type or description, or an art
  row's digest;
- a picture dimension past `u32`, an empty `backing_path`, or one over 64 KiB
  ([#758]);
- an art row whose digest is not 64 lowercase hex characters ([#761]), or whose length
  is not that of its image;
- a tag, picture link or structural block whose track is gone, or a link whose
  image is;
- the same `backing_path` stored twice, once as text and once as bytes: before
  2.0.0 nothing compared the two spellings, and the upgrade stores both as bytes.

Fix the rows with whatever wrote them, or pass `--repair` to have `migrate`
delete them, apart from the pictures below. It does so after the confirmation and the snapshot, so the rows are
still in the copy — which is why `--repair` refuses `--no-snapshot` — and as part
of the upgrade's own transaction, so if the upgrade then fails nothing has been
deleted. Deleting a track takes its tags and picture links with it, and the
report counts those too. For a path stored twice, `--repair` keeps the row
carrying tags or picture links (the older one when neither does); when both
carry some, it refuses and names both track ids, and you delete the one you do
not want first.

An art row with a wrong digest or length can only have come from a tool other than
musefs or its plugins. Its image is fine, so `--repair` keeps it and corrects the row, or
moves its links to the row that already holds the same image. Each link keeps its own
type, dimensions and description. A digest that is another image's does not stop the upgrade;
`migrate` says how many there are, and `--repair` corrects those
[too](guide/maintenance.md#rows-the-new-schema-refuses).

**4. Revalidate afterwards.** Accept `migrate`'s offer to revalidate your
library, or run `musefs revalidate /path/to/music --db library.db` yourself. The
upgrade leaves several things only a revalidate puts right, and it is the
**first** revalidate that does it, as long as it runs at the default checksum
tier or above, as the offer does. A `--checksum=none` revalidate skips an
unchanged file on a filesystem whose inode numbers musefs does not record (see
[Freshness](architecture/tree-scanning.md#freshness-two-version-counters)), so
there it restores neither picture metadata nor an Ogg FLAC's bounds.

The offer revalidates the deepest directory every stored track shares. Stored
paths are already resolved, symlinks included, so that walk reaches every track
without following symlinks. If your tracks resolve into unrelated trees — a
library of symlinks pointing into two different disks, say — they share no
directory below `/`, so `migrate` makes no offer and prints the command instead:
run `musefs revalidate` over each tree yourself. Until
every track has been re-probed, `mount`, `scan` and `revalidate` each warn with
the number still waiting ([#705]). That number counts tracks with neither a
fingerprint nor an inode, so a track on a filesystem where musefs records no
inode that was scanned at `--checksum=none` stays in it until a default-tier `revalidate` records its
fingerprint. What waits for the revalidate:

- **Fingerprints are cleared** ([#691]). Until they are recomputed, a moved file
  is not recognised: `scan` ingests it as a new track and leaves its curated
  row behind. A plain `scan` does not recompute them for files already in the
  store; `revalidate` does.
- **Full-file hashes are cleared too** ([#689]). A 1.x rescan could leave a
  row's `content_hash` describing bytes its file no longer holds, so none is
  carried across. If you scan with `--checksum=full`, run
  `musefs revalidate --checksum=full` to recompute them. Until then
  `--match=auto` confirms a move by fingerprint alone, and `--match=strict`
  refuses to retarget.
- **Stored inodes start unknown** ([#674]). The check that catches a backing
  file replaced in place cannot use the inode until a revalidate records it.
  One is recorded only on filesystems known to keep their inode numbers across
  a remount, such as ext4, btrfs, XFS, ZFS, APFS and NFS ([#757]). FAT and
  exFAT renumber files on every mount, and SMB shares, FUSE mounts and overlayfs
  can, so an inode recorded there could fail every file after a remount. The
  check is weaker on them as a result, and FAT and exFAT are
  [not recommended](guide/installation.md) for the backing library.
- **Picture metadata is copied, not per file** ([#716], [#746]). 1.3.0 kept one
  MIME type and one set of dimensions per image, so the upgrade copies those
  onto every file that embeds it, with FLAC's bit depth and colour count at 0.
  The revalidate restores each file's own values for the pictures the file
  itself embeds. A picture a plugin linked keeps what the plugin wrote.

A few files need more than that:

- **Ogg FLAC with a zero header-packet count** ([#723]). The revalidate corrects
  where their audio starts; until it does, they serve as 1.3.0 served them. Tags and art that 1.3.0 never read from those files
  arrive only through `musefs scan --force <file>`, which replaces that file's
  curated tags and art with what it embeds.
- **MP3s with an appended ID3v2 tag** ([#768]). 1.3.0 counted a tag appended
  after the audio as part of it, so the served file carried the backing file's
  own tag at its end. The revalidate re-probes every MP3 and corrects where its
  audio ends, keeping your tags. That tag's contents reach the store only through
  `musefs scan --force <file>`, which replaces that file's curated tags and art.
  MP3s 1.3.0 refused because they begin with more than one ID3v2 tag ([#767])
  have no row yet; a plain `musefs scan` adds them.
- **Files 1.3.0 refused for a stray tag or padding.** An M4A with tags appended
  ([#807]), an MP3 with padding or an APE tag before the audio ([#808]), and an Ogg,
  Opus or WAV file with ID3v2 tags in front ([#809]) have no row yet either; a plain
  `musefs scan` adds them.
- **FLAC and Ogg files over 64 MiB.** 1.3.0 could store one whose metadata
  needed many reads to walk, several large cover images say, with its audio
  ending at 64 MiB, and served it truncated. The revalidate re-probes each row
  whose stored audio stops short of its file, corrects its bounds and keeps your
  tags.
- **M4A files with QuickTime keyed metadata** ([#771]). The mount stops serving
  a file's own keyed metadata beside the store's tags straight away, but 1.3.0
  never ingested it, and a revalidate never adds tags. Its values reach the
  store only through `musefs scan --force <file>`, which replaces that file's
  curated tags and art.
- **Files with metadata 1.3.0 did not read.** A revalidate never adds or changes tags,
  so what follows reaches a file already in the store only through
  `musefs scan --force <file>`, which replaces that file's curated tags and art:
  - MP3 and WAV files with ID3v2.3 dates ([#814]). Until then `$date` stays empty for
    them, and they keep the place it gives them in the tree. The date is stored as
    `TYER`, and is served as an ID3v2.4 date straight away, unless you have set a
    `date`. `sqlite3 library.db "SELECT DISTINCT CAST(backing_path AS TEXT) FROM tracks
    JOIN tags ON track_id = tracks.id WHERE key = 'TYER'"` lists them;
  - genres stored as references, such as `(17)` ([#824]);
  - ID3 tags with unsynchronisation, an extended header or chapters, of which nothing
    was read ([#815]), and FLAC and Ogg files with a comment that is not UTF-8 or a
    malformed picture ([#816]);
  - WAV `INFO` text with accented letters shown as `�` ([#820]), and M4A tags in
    the older QuickTime places ([#821]).

  If a tagger fills your store, sync it again instead.
- **Files 1.3.0 stored and 2.0.0 refuses**, besides chained Ogg below: AAC (ADTS) named
  `.mp3` ([#826]), Ogg files whose audio begins on the last header page ([#819]), WAV
  files with the `fmt ` chunk after `data` ([#818]), and M4A files that locate data
  outside the `mdat` box ([#822]). They too count as `unsupported` in every
  `revalidate` until one with `--prune` removes them. Until then the AAC files still
  play from the mount, and the others fail to open. A prune deletes the tags you
  edited along with the track: `--prune --dry-run` lists what would go, and why.
- **Damaged files that 1.3.0 stored and 2.0.0 refuses**: an M4A whose sample tables point
  outside its `mdat` box, contradict themselves or are there twice ([#859](https://github.com/Sohex/musefs/issues/859)), an Ogg FLAC with
  a wrong header-packet count ([#858](https://github.com/Sohex/musefs/issues/858)), and a WAV
  with two `data` chunks, or an empty one with audio behind it ([#860](https://github.com/Sohex/musefs/issues/860)).
  1.3.0 served them with audio missing. They count as `unparseable` in every
  `revalidate`, with `damaged file` in the log, and no prune removes them while they are
  there, since a file that is still being written can look the same. Until then the WAVs
  play as they did, and the others fail to open. Replace such a file, or delete it and run
  `musefs revalidate <library> --prune --db <store>`. If that leaves its folder empty, or
  you delete the folder as well,
  [the prune takes another flag](guide/maintenance.md#what-a-prune-keeps).
- **MP3s and FLACs that lost the end of their last frame** ([#857](https://github.com/Sohex/musefs/issues/857)).
  Where the audio happened to spell an ID3v1 tag, 1.3.0 left out the last 128 bytes. The
  revalidate puts them back.
- **WAVs over 64 MiB with tags behind the audio.** 1.3.0 did not read those. They reach a
  file already in the store only through `musefs scan --force <file>`. That replaces the
  tags you edited in the store with those of the file, so note them first.
- **Chained Ogg** stored by 1.3.0 ([#722], [#747]). 2.0.0's scan refuses these,
  so they cannot be refreshed. Each counts as `failed` (reason `unsupported`),
  and `revalidate` exits `2` while any remain. Until they are removed, the mount
  still plays a chain's first stream, but reads into its second stream fail with
  `EIO`. `musefs revalidate --prune`
  removes them. The run that does so still exits `2`, and the next one does not.
  `migrate`'s offer never prunes; if its revalidate counts failures, or leaves
  a track not re-probed because its file is gone, `migrate` exits `2` ([#750]).
- **Files whose names are not valid UTF-8** ([#680]). 1.3.0 stored each under
  a mangled path it could not serve, and merged two whose names differed only in
  those bytes into one track. A `scan` adds the real files as new tracks. Until
  `revalidate --prune` removes the mangled row, along with any tags you had put
  on it (with `--recursive` if a folder's name was the mangled part), the mount lists that row as an entry that fails to open, and a real
  file with the same displayed name appears with a ` (2)` suffix.

**Sync tools will see changed files, twice unless you revalidate first**
([#725], [#696]). A synthesized file's modification time now carries its
content version in the nanoseconds, so a tag edit is visible to a tool that
compares size and mtime. 1.3.0 served whole seconds, so on the first mount
nearly every synthesized file's mtime changes. The first revalidate then moves
it again. The upgrade cleared every fingerprint, so at the default checksum tier
that revalidate re-probes every file, and a re-probe moves a file's mtime only
where it records something the store did not hold ([#757]). Where musefs records
inodes, that includes the file's inode, recorded for the first time, so nearly every file's mtime moves again, seconds included. On a filesystem where
musefs records no inode (FAT, exFAT, SMB shares, FUSE mounts and overlayfs),
the mtime moves only where the revalidate corrects what
the store holds for the file: its picture metadata, an Ogg FLAC's bounds, or
FLAC structural data an older scan never recorded. A restored picture or Ogg
FLAC bound can change the size too. To have rsync without `--checksum`,
Syncthing or a backup tool re-copy the library once rather than twice,
revalidate before the first sync from the new mount. A whole-second comparison
sees only the second change. `--mode structure-only` is unaffected.

**Ogg Vorbis, Ogg FLAC and `.m4b` files have new paths** ([#923](https://github.com/Sohex/musefs/issues/923),
[#929](https://github.com/Sohex/musefs/issues/929)). 1.3.0 served them as `.vorbis`, `.oggflac` and
`.m4a`. They are `.ogg`, `.oga` and `.m4b` now, from the first mount with 2.0.0. Playlists that name
the old paths no longer find those songs: change the extension in them. Rescan the mount in your
media server, which can take such a song for a new one, and drop its play count or rating. A sync
tool copies them again. Opus files stay `.opus`.

The mark in an M4A or M4B file that says it is an audiobook is served as well now, and so are its
narrator, publisher, descriptions and other tags that musefs has no name for
([#932](https://github.com/Sohex/musefs/issues/932)). For a file that
is in the store already, that takes a `scan --force`, which replaces the tags you edited with those in
the file. If you edited some, set the tags in the store instead: `itunesmediatype` to `2`, and
`mp4:©nrt` to the narrator, for example. A file with such a tag that is over
[a limit](architecture/store.md#what-one-track-can-hold), 16 MB or so for one tag, was served without
it, and is refused now. The scan names it and counts it as `oversize`.

**`scan` exits `2` when the store rejects a file** ([#662]). A constraint
violation on one file used to stop the scan with exit `1`. Now that file fails,
everything else is stored, and the scan exits `2` with the file counted under
`rejected` in the `failed N: …` summary. A script that treated exit `1` as "the
store refused something" should check for `2` and read the summary.

**`scan` and `revalidate` exit `2` when they could not read all of the library.** A folder
they may not read, a followed link that leads nowhere, or a file that changes while it is
read used to leave the exit code at `0`. The rest of the library is in the store as before.

This can stop a `scan && mount`, or make a timer's unit fail, **if you scan a whole drive** and
not a folder on it: `/mnt/drive`, or `/mnt/music` with the drive mounted there. At the top of
one there are often folders that only root or another user may read, such as `lost+found` on
ext4, `.snapshots` from snapper, `.Trash-1000`, or `.Trashes` and `.Spotlight-V100` from macOS.
The warnings name the first ten, and `-vv` shows them all. Scan the folder with the music in it instead, or leave them out with
the new [`--exclude`](guide/scanning.md#leaving-folders-out):

```bash
musefs scan /mnt/drive --db library.db --exclude lost+found --exclude '.Trash-*'
```

**`revalidate` refuses a file that is another track's** ([#890](https://github.com/Sohex/musefs/issues/890)).
After files swapped names, or an album was renumbered, it used to accept them, and each title played
another song. Now it names them and exits `2`, on each run until
[you settle it](guide/maintenance.md#files-that-took-each-others-names). It goes by the stored
fingerprints, which the upgrade clears. So it finds nothing wrong with files that were renamed before
the first `revalidate`: put them in order before you upgrade, or run `scan --force` on them, which
replaces the tags you edited.

#### Names of tags in path templates

Many tags now go where players look for them, and have another name in the store for it
([#886](https://github.com/Sohex/musefs/issues/886)). **If your `--template` has one of the old names,
change it**, or its folders become `Unknown`.

From the beets plugin, with the first sync:

| Before | Now |
| --- | --- |
| `$albumstatus` | `$releasestatus` |
| `$albumtype` | `$releasetype` |
| `$catalognum` | `$catalognumber` |
| `$composer_sort` | `$composersort` |
| `$country` | `$releasecountry` |
| `$disctitle` | `$discsubtitle` |
| `$encoder` | `$encodedby` |
| `$initial_key` | `$initialkey` |
| `$original_year`, `$original_month`, `$original_day` | in `$originaldate` |

**For folders by the original year**, write `${originaldate:year}`
([#938](https://github.com/Sohex/musefs/issues/938)), or `${originaldate|date:year}` to use the year of
the release where there is no original one. For any other name, you can also keep the old one beside the
new, with a line for it under `fields:` in the beets config:

```yaml
musefs:
  fields:
    country: country
```

From the tags of an MP3 or a WAV, for files that are scanned from now on:

| Before | Now |
| --- | --- |
| `$TIT3`, `$TSST` | `$subtitle`, `$discsubtitle` |
| `$TPE4`, `$TPUB` | `$remixer`, `$label` |
| `$TENC`, `$TKEY`, `$TLAN`, `$TMED` | `$encodedby`, `$key`, `$language`, `$media` |
| `$TDOR` | `$originaldate` |
| `$TSOT`, `$TSOP`, `$TSOA`, `$TSO2`, `$TSOC` | `$titlesort`, `$artistsort`, `$albumsort`, `$albumartistsort`, `$composersort` |
| `MusicBrainz …` and `Acoustid …`, also in an M4A | as in a FLAC, such as `$musicbrainz_releasegroupid` and `$releasecountry` |

Files that are in the store already keep the old name until a sync or a `scan --force`. A template with
both finds either: `${label|TPUB}`.

An M4A now keeps its names to sort by as well. For one that is in the store already, that takes a
sync that writes them, or a `scan --force`, which replaces the tags you edited.

#### Credits in MP3 and WAV files

The arranger, the producer and the other credits of an MP3 or a WAV are text tags now, so an edit in beets or
Picard replaces the old name, and a path template can use them ([#937](https://github.com/Sohex/musefs/issues/937)).
What is in the store already may need a new scan for it. There are two cases, and a library can have both.
In either, **[copy the store first](guide/maintenance.md#copying-the-store-first)**: `scan --force` replaces the
tags and the art of the files in the store with what is in them, without asking.

**Credits that the store has in the old form.** They are served as before, but an edited one goes to a custom
tag, and path templates do not see them. To convert them:

1. List the files:

   ```bash
   sqlite3 -readonly library.db "SELECT hex(backing_path) FROM tracks WHERE format IN ('mp3', 'wav') AND id IN (SELECT track_id FROM tags WHERE key IN ('TIPL', 'IPLS', 'TMCL'))" | perl -ne 'chomp; $_ = pack("H*", $_); print "$_\0" if -f' > credits.list
   ```

   and look at them. If there are none, there is nothing to convert:

   ```bash
   tr '\0' '\n' < credits.list
   ```

   It takes `perl` as well, so that a file with any name comes out right, and one that is gone, or is a folder
   by now, is left out.
2. Scan those, and not the whole library:

   ```bash
   perl -0ne 'chomp; print "$_\0" if -f' credits.list | xargs -0 musefs scan --force --db library.db --
   ```

   This looks again whether each is a file, in case one has become a folder since you made the list.

3. Sync them from beets or Picard. Tags that you edited in another way have to be edited again, or put the copy
   back.

A few files stay on the list: their credits [cannot be text](formats/mp3.md#credits).

**Credits that 1.3.0 dropped.** It did so with those in ID3v2.4 tags, which Picard writes unless it is set to
ID3v2.3. The store does not know which files had them, so they are not on the list above, also if it is empty.

- If you tag with Picard, sync the files from it. That writes all their credits, and needs no scan. A sync from
  beets writes the arranger, and no others.
- To take them from the files, run `musefs scan --force --db library.db <file>` on the MP3 and WAV files that you
  want them for, and then sync those as in step 3. Given a folder, it replaces the tags of everything in it.
- If you do not need them, there is nothing to do: an edit takes effect in these files without a scan.

**A mount with `--allow-other`, `--owner` or `--group` opens up** ([#943](https://github.com/Sohex/musefs/pull/943)).
In 1.3.0 these flags let nobody in but the account that mounted. Now they do what they say, and with
the default modes every account on the machine can read the music, and the metrics file if you use
`--expose-metrics`. To keep it to an owner and a group, add `--file-mode 440 --dir-mode 550`. Root can
always read it.

**The modification time of a folder moves** ([#944](https://github.com/Sohex/musefs/issues/944)) when something in it is added, removed or
renamed. It used to be the time of the mount. NFS clients that share the mount see changes for it, and a
program that skips folders by their time looks at those that changed. There is nothing to do.

**If you share the mount with Samba 4.22 or later**, clients can go on showing old names after a retag. This was so
before. [Whether to turn off its directory leases](guide/mounting.md#over-smb) is up to you: it
affects every share of the server. With NFS 3, a song that is open can fail with ["Stale file
handle"](guide/mounting.md#over-nfs).

**If you copy songs to a NAS over NFS 4.2**, scan them on the NAS itself, or unmount the share and mount it
again before you scan ([#945](https://github.com/Sohex/musefs/issues/945)). Otherwise [they can be refused
later](guide/installation.md#songs-copied-to-a-nas-over-nfs-42), until you revalidate.

**The systemd timer that we ship no longer prunes** ([#889](https://github.com/Sohex/musefs/issues/889)).
Your copy of `musefs-scan.service` stays as it is, with `revalidate --prune`, until you replace it.
That takes a file that was renamed since the last `scan` for a deleted one, and deletes its edited
tags. Copy the new unit, set your library path in it, and run `systemctl --user daemon-reload`. It
[adds new files each day as well](integrations/systemd.md#install), and has the prune as a line to
turn on.

**The `._` files that macOS writes beside songs count as `skipped`**
([#892](https://github.com/Sohex/musefs/issues/892)), no longer as `failed`, and do not make `scan`
exit `2`. There is nothing to do. If you left them out with a wrapper script, or did not go by the exit code
because of them, [that is no longer needed](guide/scanning.md#files-that-macos-writes-beside-songs).

**Other `scan` output a script may read:**

- A file whose metadata exceeds a store limit — an oversize tag, picture or
  binary tag — now fails, counted under `oversize` ([#644], [#651]). 1.3.0
  stored such a file without the oversize picture or binary tag, and stopped
  the whole scan on an oversize tag.
- A `--checksum=full` scan that cannot hash a file now fails it, counted under
  `checksum-failed`, instead of storing it with no full-file hash ([#690]).
- Piped progress lines read `processed N/M (P%)`, not `ingested N/M (P%)`, and
  now reach `100%` when files fail ([#655]).
- The per-extension breakdown of `skipped` is logged at `info`, not `warn`, so it
  needs `-v` or `RUST_LOG=info`. The `skipped N` count still prints at any level
  ([#651]).

**`revalidate --prune` keeps more.** 1.3.0 deleted the track, and its edited tags, of
every file it did not find, which on a day one drive was not mounted meant all of that
drive's. Now `--prune` alone deletes a track only when its file is gone from a folder
that still has something in it, hidden files aside. Tracks whose folder is gone or empty are kept and
reported, and the run exits `2`; with none of a target's files there it exits `1`. After
deleting whole folders, run it with `--recursive`. `--confirm` is for when all that is
left is an empty folder, or nothing: [what a prune
keeps](guide/maintenance.md#what-a-prune-keeps) lists the cases. A scheduled prune needs
no change, but now fails on such a day, and after you delete a folder until you run it
with the flag.

If you give `revalidate` a folder and another folder inside it, it now takes only the
outer one and says so. Of an inner folder without any of its files it keeps the tracks,
unless you add `--confirm`. If a target does not exist, a prune does nothing for the
others either. For drives that come and go, use one command for each.

**Scan flags removed.** Both changes fail loudly rather than quietly doing
something different, so a script or unit that needs updating will tell you:

- **`scan --revalidate` is gone**, with its `MUSEFS_REVALIDATE` variable
  ([#707]). It has been a deprecated alias since v1.2.0. Run
  `musefs revalidate` instead — the alias never pruned, so neither does the
  replacement unless you add `--prune`. The flag is now a usage error (exit `2`).
- **`scan --fast` and `--strict` are replaced by `--match`** ([#709]):
  `--fast` becomes `--match=fast` and `--strict` becomes `--match=strict`. If you
  passed neither, there is nothing to change: `--match=auto` is the default and
  behaves exactly as before. The variables follow: `MUSEFS_FAST=true` becomes
  `MUSEFS_MATCH=fast`, `MUSEFS_STRICT=true` becomes `MUSEFS_MATCH=strict`. The old
  flags are usage errors (exit `2`).

**Retired variables stop `scan`.** An environment variable that no flag reads
any more would otherwise be ignored in silence — turning a revalidate into a full
scan, or quietly weakening how a moved file is confirmed. So `scan` refuses to
start (exit `1`) while `MUSEFS_REVALIDATE`, `MUSEFS_FAST` or `MUSEFS_STRICT` is
set, and names the replacement. That includes a value of `false`: delete the
line from a systemd `EnvironmentFile=` or container environment rather than
switching it off. An empty value is treated as unset. `mount` does not read
these variables and is unaffected, so an environment file shared by the mount
and scan units only matters to the scan.

**Templates naming a tag key that contains a colon need one more.** In
`${field:02}` the text after the last `:` is now a format spec, so in a braced
field, add a `:` after each key that has a colon in it: `${my:key}` becomes
`${my:key:}`, and `${my:key|title}` becomes `${my:key:|title}`. Most such
templates are refused at mount with an error naming the spec. Two kinds are not,
and look up the wrong key instead:

- a key that ends in a colon, as an MP3 comment with a language and no
  description does: `${id3:COMM:eng:}` becomes `${id3:COMM:eng::}`;
- a last or only key that ends like a spec, such as `${id3:COMM:eng:02}`, which
  becomes `${id3:COMM:eng:02:}`. The specs are `0` and a number, `.` or `-.` and a
  number from 1 to 255, and `year`: `${my:year}` becomes `${my:year:}`.

**`vacuum` refuses a store that is in use.** It always said it did, but it only
noticed a mount that was actively reading, and compacted the store underneath
one sitting idle. It now refuses while any mount or scan has the store open
([#721]). A scheduled `vacuum` that used to run while the library was mounted
will start failing with *the store is in use*; stop the mount around it.

**External writers.** Upgrade the `contrib/` packages together with musefs:
they open only a store at the new schema version, just as musefs 1.3.0 refuses
the new one. The [contrib changelog](integrations/overview.md#contrib-changelog)
has the package side.

If you use the Lidarr plugin, run `musefs-lidarr-sync --all` once afterwards. It
corrects the recording, release-track and release ids, which earlier versions
wrote under the wrong tags
([what changed](integrations/lidarr.md#musicbrainz-ids-changed-in-200)); a template
that uses one of those tags will give different paths. It also removes tracks that
upgrades left behind in symlink mode. Do this only if one
Lidarr writes to the store: two sharing it would
[remove each other's tracks](integrations/lidarr.md#notes).

A sync now leaves a track alone once another tool has changed its tags, and tracks written
by an earlier version give no sign of that. So this first run writes only to those that have
what Lidarr had written, with its cover or the file's own, and says how many it left. If no other tool edits them, run it as
`MUSEFS_LIDARR_TAGS=replace musefs-lidarr-sync --all` to correct them all. And if you delete
an album in Lidarr but keep its files, its tracks now stay in the mount
([details](integrations/lidarr.md#together-with-beets-or-another-tool)).

That run now finishes on a large library, where it could take hours or be cut off. The
plugin also makes two small lock files beside the store, so that
[one sync runs at a time](integrations/lidarr.md#one-sync-at-a-time): the user that Lidarr
runs as has to be able to create files in that folder.

The beets plugin no longer replaces what other tools wrote to the store. It
used to run `musefs scan --force` before each sync. A tag that beets does not
manage, and that you change in a file, now stays as it was in the store until you
run that yourself, or `beet musefs --restore-backing`
([details](integrations/beets.md#notes)). Run `beet musefs` once after the upgrade:
a file with several artist ids or album types then has all of them. The album type is now
in `releasetype`, where players look for it; [other fields have new names too](#names-of-tags-in-path-templates).

Songs by several artists have the `artist` that beets writes, "A feat. B", and the names one by
one in `artists`. It used to be the first name in `$artist` and `$albumartist`, so that sync can
move their folders, with the default template too. A date of which beets knows the month and not
the day is `1999-04` in `$date`, where it was `1999`.

A sync now skips a track that would hold more tags or pictures than musefs can
serve, and `musefs scan` refuses such a file. A track like that in your store
already failed to open ([the limits](architecture/store.md#what-one-track-can-hold)).

If you installed the Picard plugin, delete its old folder and
[install it again](integrations/picard.md#install). The old one never loaded. On
Picard 3 the folder goes in a different place.

For anything writing to the store without the packages, this is what changed
underneath:

- `tracks.backing_path` is a `BLOB` holding the filesystem's bytes, not text
  ([#680]), of at most 64 KiB ([#758]). Bind paths as bytes; a text value is
  refused. The helpers'
  `path_param` and `path_value` do this, and `realpath_key` returns a non-UTF-8
  name as the string `os.fsdecode` gives, not a lossy one.
- A picture's MIME type and dimensions describe one file's embedding, so they
  moved from `art` to `track_art`, which also gains `depth` and `colors`
  ([#716]). `upsert_art` takes only the bytes, and `replace_track_art` takes
  `(art_id, picture_type, description, mime)` or
  `(art_id, picture_type, description, mime, width, height)` rows; any other
  length, the 1.x three-field form included, raises `ValueError`. A link written
  without a MIME type is served with an empty one. `image_dimensions` reads the
  width and height from a PNG or JPEG header, which is how `sync_files` now fills
  them ([#737]).
- `tags` has no primary key any more. A unique index on
  `(track_id, key, ordinal, (value_blob IS NULL))` takes its place, so text and
  binary tags number their ordinals independently, and an upsert naming
  `ON CONFLICT(track_id, key, ordinal)` no longer matches a constraint ([#663]).
- `art` rows cannot be changed once written, and a row filed under a digest must
  hold the bytes that digest names. `upsert_art` raises `ArtDigestMismatch` when
  it does not ([#724]).
- That digest is the lowercase hex SHA-256 of the bytes, and the store refuses
  any other spelling; `fingerprint` and `content_hash` follow the same grammar
  ([#761]). `upsert_art` produces the canonical form.
- A tag or picture link cannot be moved to another track by updating its
  `track_id`; delete it and insert it under the new one ([#717]).
- A track's `id` cannot be changed once assigned. It is the identity the mount's
  refresh keys on, so the store refuses the update ([#762]).
- A `structural_blocks` row cannot be updated in place ([#759]). The table is
  scanner-owned and outside this contract, and the scanner replaces a track's
  blocks by delete-then-insert; the store now refuses the `UPDATE` a writer
  ignoring the contract could make.
- In the helpers, `run_scan` returns a `ScanResult` for a partial scan (exit
  `2`) instead of raising ([#647]), so a caller that relied on the exception
  needs updating. `MAX_TAG_VALUE_LEN` exports the store's byte cap on
  `tags.value`.

The scan-flag changes above need no plugin update: the packages have called the
`revalidate` subcommand since their 1.2.0 and pass neither `--fast` nor
`--strict`.

**Rust crate API.** This only affects code depending on the musefs crates
directly.

- The store model follows the schema ([#674], [#680], [#716]).
  - `Track` and `NewTrack` carry `backing_path` as a `PathBuf` and gain
    `backing_ino`. `Db::get_track_by_path` and `Db::retarget_track` take a
    `&Path`.
  - `Db::track_version_and_path` is replaced by `Db::track_identity`, which
    returns the new `TrackIdentity`.
  - `NewArt` is only the bytes, and `ArtMeta` loses the MIME type and
    dimensions. `Art` and `Db::get_art` are no longer public (see below).
  - `TrackArt` gains `mime`, `width`, `height`, `depth` and `colors`, and the
    synthesis inputs `ArtInput` and `EmbeddedPicture` gain `depth` and `colors`.
  - `NewTrack`, `TrackArt`, `ArtInput` and `EmbeddedPicture` stay exhaustive, so
    code that builds them must fill the new fields.
  - `Db::refresh_embedded_art` and its `EmbeddedArt` input are new ([#746]), as
    is `Db::count_tracks_awaiting_revalidate` ([#705]).
  - `DbError::FieldTooLarge` gains `unit`, saying whether it measured bytes or
    characters ([#693]).
- `Db::list_render_keys` and `Db::render_keys_for` return the new `RenderKey`, with the
  extension of the served file in place of its `Format` ([#929](https://github.com/Sohex/musefs/issues/929)).
- `Db::set_track_checksums` and the retarget writer take a `ChecksumWrite`
  instead of an `Option<&str>` ([#689]).
- `Db::open` refuses a store that needs a gated step, with
  `DbError::StoreNeedsMigration`. `PendingMigration` is the API `musefs migrate`
  drives ([#705], [#706]). `DbError::StoreInUse` now names the operation it
  refused, and `DbError::ArtDigestMismatch` is new ([#724]).
- `CoreError::BackingChanged` carries the path as a `PathBuf`. The messages it
  used to carry in its place are now `CoreError::DerivedStateStale` ([#680]).
- `Attr::mtime_secs` is replaced by `mtime: Option<VirtualMtime>`, which is
  `None` only for a virtual directory, and `ResolvedFile::mtime_secs` by
  `mtime: VirtualMtime` ([#696], [#725]).
- `BackingStamp` gains `ino`. Compare a stored stamp with a live one through
  `matches_live`, not `==` ([#674]).
- `Segment::OggAudio` gains `serial: u32`, the stream's serial, which the serve
  path checks every page against. `Segment` stays exhaustive ([#722]).
- `VirtualTree::build`, `build_with` and `build_with_ci` take rendered paths as
  `Arc<str>`, and `Node`'s names and `remove_track`'s result are `Arc<str>`
  ([#617], [#629]).
- `render_prometheus` takes a `&ProcessStats` ([#631]), and `FuseTelemetry`,
  which the caller fills in and which stays exhaustive, gains `dir_listings`,
  `dir_handle_rejections`, `readdirplus_calls` and `pool_over_cap`.
- `ChangelogRead` gains `malformed`, set when `changelog_since` skipped a
  changelog row whose track id was not an integer. The refresh treats that
  window as a gap and rebuilds ([#760]).
- `musefs_cli::run_scan` no longer takes `revalidate`, and takes a
  `musefs_cli::MatchMode` in place of `fast`/`strict`.
- The public enums a caller matches on — the error types, `Format`, the scan and
  mount option enums, and `musefs-cli`'s `Command` and value enums — are
  `#[non_exhaustive]` ([#708]). A `match` on one outside its crate needs a
  wildcard arm; in exchange, a new audio format or error case is no longer a
  breaking change. The changelog lists which enums, and which were deliberately
  left exhaustive.
- Test scaffolding, and anything else only tests called, is no longer public
  ([#710], [#751]). It is compiled for tests only:
  - `musefs-core`: `scan_directory_full_oracle`, the `*_for_test` methods on
    `Musefs`, `Musefs::read` and `Musefs::parent`, `VirtualTree::track_id`,
    `metrics::reset`, the `scan_directory` and `revalidate` shims (call
    `scan_directory_with` and `revalidate_with`), and the backing-read fault
    seam under `metrics` (`BackingFault`, `BackingFaultGuard`,
    `set_backing_fault`, `set_fault_pread`);
  - `musefs-db`: the `*_for_test` methods on `Db`, `seed_store_at_version`,
    `get_art` and `Art`, `get_art_meta`, `get_track_art`, `tags_grouped`,
    `read_binary_tag_chunk` and `user_version`, and `delete_track` (use
    `delete_track_if`);
  - `musefs-format`: `ogg::page_test_support`, `ogg::patch_page_header` and
    `mp4::read_binary_tags` (use `read_binary_tags_reporting`);
  - `musefs-fuse`: `spawn` and `spawn_with`.
- `DbPool`, `ChecksumWrite` and `TableRejections` are `#[non_exhaustive]`.
  `Rejections`, `TableRejections` and `DuplicatePath` are re-exported beside
  `PendingMigration`.
- `TreeSnapshot::generation` is new, and so is `musefs_cli::parse`, which parses
  arguments as the binary does, reading an empty boolean environment variable
  as unset.
- The configuration and result structs follow the enums ([#743]):
  `ScanOptions`, `MountConfig`, `FuseConfig`, `musefs-cli`'s argument structs and
  the crates' result types are `#[non_exhaustive]`, so outside their crate they
  can no longer be built with a struct literal, `..Default::default()` included.
  Start from `default()` — new for `MountConfig`, matching a bare `musefs mount`
  — and assign the fields you change. The store-row and synthesis input structs
  (`NewTrack`, `TrackArt`, `ArtInput` and the like) are not marked, so a new
  store column is still a breaking change for code that writes rows, as the new
  fields above are.

[#617]: https://github.com/Sohex/musefs/issues/617
[#629]: https://github.com/Sohex/musefs/issues/629
[#631]: https://github.com/Sohex/musefs/issues/631
[#644]: https://github.com/Sohex/musefs/issues/644
[#647]: https://github.com/Sohex/musefs/issues/647
[#651]: https://github.com/Sohex/musefs/issues/651
[#655]: https://github.com/Sohex/musefs/issues/655
[#662]: https://github.com/Sohex/musefs/issues/662
[#663]: https://github.com/Sohex/musefs/issues/663
[#667]: https://github.com/Sohex/musefs/issues/667
[#668]: https://github.com/Sohex/musefs/issues/668
[#672]: https://github.com/Sohex/musefs/issues/672
[#674]: https://github.com/Sohex/musefs/issues/674
[#675]: https://github.com/Sohex/musefs/issues/675
[#678]: https://github.com/Sohex/musefs/issues/678
[#680]: https://github.com/Sohex/musefs/issues/680
[#682]: https://github.com/Sohex/musefs/issues/682
[#689]: https://github.com/Sohex/musefs/issues/689
[#690]: https://github.com/Sohex/musefs/issues/690
[#691]: https://github.com/Sohex/musefs/issues/691
[#693]: https://github.com/Sohex/musefs/issues/693
[#694]: https://github.com/Sohex/musefs/issues/694
[#695]: https://github.com/Sohex/musefs/issues/695
[#696]: https://github.com/Sohex/musefs/issues/696
[#705]: https://github.com/Sohex/musefs/issues/705
[#706]: https://github.com/Sohex/musefs/issues/706
[#707]: https://github.com/Sohex/musefs/issues/707
[#708]: https://github.com/Sohex/musefs/issues/708
[#709]: https://github.com/Sohex/musefs/issues/709
[#710]: https://github.com/Sohex/musefs/issues/710
[#716]: https://github.com/Sohex/musefs/issues/716
[#717]: https://github.com/Sohex/musefs/issues/717
[#718]: https://github.com/Sohex/musefs/issues/718
[#721]: https://github.com/Sohex/musefs/issues/721
[#722]: https://github.com/Sohex/musefs/issues/722
[#723]: https://github.com/Sohex/musefs/issues/723
[#724]: https://github.com/Sohex/musefs/issues/724
[#725]: https://github.com/Sohex/musefs/issues/725
[#737]: https://github.com/Sohex/musefs/issues/737
[#743]: https://github.com/Sohex/musefs/issues/743
[#746]: https://github.com/Sohex/musefs/issues/746
[#747]: https://github.com/Sohex/musefs/issues/747
[#749]: https://github.com/Sohex/musefs/issues/749
[#750]: https://github.com/Sohex/musefs/issues/750
[#751]: https://github.com/Sohex/musefs/issues/751
[#757]: https://github.com/Sohex/musefs/issues/757
[#758]: https://github.com/Sohex/musefs/issues/758
[#759]: https://github.com/Sohex/musefs/issues/759
[#760]: https://github.com/Sohex/musefs/issues/760
[#761]: https://github.com/Sohex/musefs/issues/761
[#762]: https://github.com/Sohex/musefs/issues/762
[#766]: https://github.com/Sohex/musefs/issues/766
[#767]: https://github.com/Sohex/musefs/issues/767
[#768]: https://github.com/Sohex/musefs/issues/768
[#769]: https://github.com/Sohex/musefs/issues/769
[#770]: https://github.com/Sohex/musefs/issues/770
[#771]: https://github.com/Sohex/musefs/issues/771
[#774]: https://github.com/Sohex/musefs/issues/774
[#776]: https://github.com/Sohex/musefs/issues/776
[#778]: https://github.com/Sohex/musefs/issues/778
[#807]: https://github.com/Sohex/musefs/issues/807
[#808]: https://github.com/Sohex/musefs/issues/808
[#809]: https://github.com/Sohex/musefs/issues/809
[#812]: https://github.com/Sohex/musefs/issues/812
[#814]: https://github.com/Sohex/musefs/issues/814
[#815]: https://github.com/Sohex/musefs/issues/815
[#816]: https://github.com/Sohex/musefs/issues/816
[#818]: https://github.com/Sohex/musefs/issues/818
[#819]: https://github.com/Sohex/musefs/issues/819
[#820]: https://github.com/Sohex/musefs/issues/820
[#821]: https://github.com/Sohex/musefs/issues/821
[#822]: https://github.com/Sohex/musefs/issues/822
[#824]: https://github.com/Sohex/musefs/issues/824
[#826]: https://github.com/Sohex/musefs/issues/826
[#833]: https://github.com/Sohex/musefs/issues/833

## v1.3.0

A compatibility and maintenance release. The headline change makes musefs
ingest **FLAC files that carry a leading ID3 tag** instead of rejecting them,
and the dependency tree is clear of open RUSTSEC advisories. The on-disk schema
is unchanged (still version 2) and no CLI flag or default moved, so upgrading is
a drop-in — but a re-scan is worth running, see
[Upgrading from v1.2.0](#upgrading-from-v120).

### Highlights

- **FLAC with a leading ID3 tag now scans** ([#602]). Some FLAC files put one or
  more ID3v2 tags in front of the `fLaC` marker — non-standard, but common in
  the wild, often a blank header left behind by a converter. musefs used to
  reject these with `no parseable audio metadata`, counting them `failed`; they
  now parse normally.
- **Their ID3 tags come with them.** Text frames and embedded cover art in the
  ID3 header are ingested as a *fallback*: the FLAC's own `VORBIS_COMMENT` and
  `PICTURE` blocks win, and the ID3 tag only supplies what the FLAC itself does
  not carry. A FLAC whose tags live only in its ID3 header therefore arrives
  tagged rather than blank. The served file is a stock FLAC with no ID3 tag —
  the tag is metadata, and musefs regenerates metadata rather than copying it.
- **No open security advisories.** `musefs-core`'s persistent collections moved
  from the archived `im` crate to the maintained `imbl` fork, clearing two
  unsoundness advisories along with the unmaintained ones, and a
  `crossbeam-epoch` vulnerability was patched. Both lockfiles were refreshed.

See the [Changelog](changelog.md#130---2026-08-19) for the full list.

### Upgrading from v1.2.0

**No schema migration.** The store stays at `user_version` 2, and you can roll
back to v1.2.0 without touching it.

**Re-scan to pick up previously-rejected files.** FLACs with a leading ID3 tag
were never added to the store, so a bare `musefs scan <dir>` ingests them now —
no `--force` needed, and files already tracked are left alone. If a scripted
pipeline was exiting **2** because of these files (`failed Y` with `Y > 0`), it
will now succeed.

**`musefs-core` API.** `VirtualTree::children` returns an opaque
`impl ExactSizeIterator<Item = (&str, u64)>` instead of borrowing the backing
`OrdMap`. This only affects code depending on the `musefs-core` crate directly;
callers that iterated are unaffected apart from the item type, and by-name
lookups have always had `VirtualTree::lookup`. The change takes the
persistent-collection crate out of the public API, so swapping it again cannot
break a downstream consumer.

**External writers.** The `contrib/` packages are unchanged this cycle; no
update is needed alongside musefs.

[#602]: https://github.com/Sohex/musefs/issues/602
[#836]: https://github.com/Sohex/musefs/issues/836
[#837]: https://github.com/Sohex/musefs/issues/837
[#838]: https://github.com/Sohex/musefs/issues/838
[#839]: https://github.com/Sohex/musefs/issues/839
[#866]: https://github.com/Sohex/musefs/issues/866
[#884]: https://github.com/Sohex/musefs/issues/884

## v1.2.0

A behavior-focused release: the headline change makes `scan` **non-destructive
by default**. The on-disk schema is unchanged (still version 2), so there is no
migration — but a default that previously overwrote curated metadata has been
removed, so read [Upgrading from v1.1.0](#upgrading-from-v110) before you update
any automation that calls `scan`.

### Highlights

- **`scan` is now additive.** A bare `musefs scan` ingests only files not already
  in the store and **never overwrites curated tags or art**. Re-running it to
  pick up newly-added files is safe; the old full-reimport-from-disk behavior is
  now opt-in via `scan --force`. This closes a footgun where a routine re-scan
  silently clobbered tags written by Picard / beets / the store.
- **`revalidate` is its own subcommand.** Promoted from the `scan --revalidate`
  flag, it refreshes the structural/serving facts (audio bounds, checksums, FLAC
  structural blocks) of in-store files whose backing bytes changed, while
  **preserving curated tags, art, and binary tags**. Files not yet in the store
  are ignored — that is `scan`'s job.
- **Deletion is opt-in.** `revalidate` no longer prunes by default; pass
  `revalidate --prune` to drop rows whose backing file is gone and
  garbage-collect orphaned art. No bare command deletes or overwrites store data.
- **Data-loss fix.** Revalidating a changed file no longer clobbers curated tags,
  art, or binary tags — previously the structural/checksum backfill routed
  through a full re-seed from disk.

See the [Changelog](changelog.md#120---2026-06-18) for the full list.

### Upgrading from v1.1.0

**No schema migration.** The store stays at `user_version` 2; nothing about the
on-disk format changes, and you can roll back to v1.1.0 without touching it.

**Behavior changes to check:**

- **Bare `scan` no longer re-imports existing tracks.** Automation that runs
  `musefs scan <dir>` expecting it to refresh tags on files already in the store
  now **skips** them (reported as `already present`). To re-seed curated metadata
  from disk, use `scan --force`. The common case — re-running `scan` to pick up
  newly-added files — is unchanged.
- **`scan --revalidate` is deprecated.** It still works but prints a warning and
  forwards to the non-pruning `revalidate` path; it will be removed next release.
  Switch to the `musefs revalidate` subcommand — and note it **no longer prunes**,
  so add `--prune` for the old delete-gone-rows-and-GC behavior.
- **`revalidate` does not prune by default.** Scripted maintenance that relied on
  `scan --revalidate` to remove rows for deleted files must now pass
  `revalidate --prune` explicitly.

**External writers.** The `contrib/` packages are bumped to 1.2.0; the beets and
Picard plugins are updated for the new CLI — the beets plugin's autoscan now
resets the store with `scan --force`, and `beet musefs --revalidate` maps to
`revalidate --prune` (both transparent to you). Update these packages alongside
the binary; older copies invoke the deprecated `scan --revalidate` alias, which
still works for this release.

## v1.1.0

A feature-and-hardening release on top of the v1.0.0 stable line. No CLI flags
or store columns were removed, but the on-disk schema steps to **version 2** and
a few defaults change observable behavior — read [Upgrading from
v1.0.0](#upgrading-from-v100) before you update an existing store.

### Highlights

- **Runtime telemetry.** An opt-in `--expose-metrics` (env
  `MUSEFS_EXPOSE_METRICS`) surfaces a synthetic `.musefs-metrics/` directory at
  the mount root whose `metrics` file renders Prometheus-format counters for
  getattr/read/open activity, backing read-ahead behavior, and (with the
  jemalloc build) allocator stats. Off by default. See
  [Tuning & metrics](guide/tuning.md#metrics).
- **Scan progress indicator.** `scan` and `scan --revalidate` render a live
  progress bar on an interactive terminal and fall back to periodic
  `ingested N/M (P%)` lines when output is redirected. A new `--quiet`/`-q`
  suppresses it.
- **`--skip-on-missing` template flag.** Opt-in (env `MUSEFS_SKIP_ON_MISSING`):
  drops a track from the mount when a top-level template field stays unresolved,
  instead of substituting `--default-fallback`. The motivating case is
  `--template '$!{beets_path}' --skip-on-missing`, hiding tracks beets left
  without a `beets_path` rather than collapsing them into an `Unknown` bucket.
- **`--read-ahead-prefetch` flag.** Opt-in background prefetch threads layered on
  read amplification, default off — benchmarks found amplification alone
  delivers the read-ahead win, so enable this only when profiling a backend where
  a single large read does not self-pipeline.
- **riscv64 release platform.** Prebuilt `riscv64gc-unknown-linux-{gnu,musl}`
  binaries and `linux/riscv64` Docker images now ship with each tagged release.
  Container bases moved to current stable (Debian trixie, Alpine 3.23).
- **`statfs` reply.** The mount now reports a synthetic non-zero capacity with
  ample free space, so `df` no longer shows a 0-byte filesystem and
  capacity-checking importers (Lidarr et al.) no longer balk.
- **Per-extension skip breakdown.** End-of-scan summary breaks the `skipped`
  count down by lowercased extension (e.g. `skipped 42: jpg=20, cue=10, log=8`)
  so a large skip count is diagnosable. Log-only; the counters are unchanged.
- **`musefs vacuum`.** A maintenance command that compacts the SQLite store —
  reclaiming the free pages that prunes, orphan-art GC, and the migration leave
  behind — and reports the space reclaimed. Run it while unmounted. See
  [Maintenance](guide/maintenance.md).

Plus a substantial round of correctness and robustness fixes across the read
fast path (rowid-reuse consistency for art segments), the MP4/QuickTime
metadata walk, ID3 synthesis, and the prune/delete paths — see the
[Changelog](changelog.md#110---2026-06-17) for the full list.

### Upgrading from v1.0.0

**1. Back up your store.** The schema migration below is one-way. While no scan
or external writer is touching the database, copy `musefs.db` (and its `-wal` /
`-shm` sidecars if present). A v1.0.0 binary has no guard against a newer store
and may misread one that has been migrated, so keep the backup if you might roll
back. From v1.1.0 onward a binary instead **refuses** to open a store whose
schema is newer than it understands, with a clear error.

**2. Automatic schema migration (`user_version` 1 → 2).** The first time a
v1.1.0 binary opens the store — for example `musefs scan` — it migrates in a
single transaction. The migration:

- Adds scanner-owned `tracks.fingerprint` and `tracks.content_hash` columns
  (nullable SHA-256 hex, non-unique by design) plus a `fingerprint` index. They
  start `NULL` and are populated on the next scan; external writers do not set
  them.
- Rebuilds the `tags` table so the 256 KiB `value` cap counts bytes rather than
  characters (the v1 `CHECK` was up to ~4× looser for multibyte text). Any row
  that was already over the byte cap is dropped in the rebuild (this only reaches
  genuinely pathological data — a single tag value larger than 256 KiB of bytes,
  which a real library never has, and such rows were already unreadable under the
  byte-counting read guard anyway; in practice no store is affected).

The migration applies automatically the first time a v1.1.0 binary opens the
store, but you should still run `musefs scan --db <store>` once after upgrading:
that is what populates the new `fingerprint` / `content_hash` columns, which the
scanner's content-identity refind logic relies on. Then remount. See
[The SQLite store](architecture/store.md) for the full schema contract.

**3. Behavior changes to check.**

- **`scan` exit code.** `scan`/`scan --revalidate` now exit `2` when any file
  fails to parse or ingest (previously always `0` on a non-fatal run). A clean
  scan still exits `0`; a hard error still exits `1`. Pipelines that key off the
  exit status — e.g. `musefs scan … && musefs mount …` — will now correctly stop
  on a partial-ingest failure; update any script that assumed `0`.
- **`--fallback` keys are case-insensitive.** A per-field `--fallback
  AlbumArtist=…` (or any non-lowercase key) is now matched against the template
  field instead of silently never applying. If you worked around the old bug by
  lowercasing keys, no change is needed; uppercase keys now take effect.
- **`df` on the mount** now shows a synthetic capacity instead of zeros.
- **Extended attributes** (`getxattr`/`setxattr`/…) now return `ENOTSUP`
  explicitly on the read-only mount; the caller-visible result is unchanged, but
  the per-probe `[Not Implemented]` warning is gone.

**4. External writers** (beets, Picard, Lidarr, `python-musefs`) version
independently and need no change for this upgrade: the new `fingerprint` /
`content_hash` columns are scanner-owned and nullable, so the external-writer
contract is unchanged. Update those packages on their own cadence.

## Earlier releases

For v1.0.0 and earlier, see the [Changelog](changelog.md).
