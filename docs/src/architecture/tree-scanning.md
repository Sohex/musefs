# Freshness, tree & scanning

How musefs notices changes, how it lays out the tree of the mount, and how a scan fills the store.

## Freshness: two version counters

In short:

- **An edit in the store** raises the track's `content_version`. The mount sees that something was committed by
  `PRAGMA data_version`, reads which tracks changed, renders those again, and tells the kernel what to drop.
- **A change of the original on disk** is not in the store. musefs notices it by the file's *stamp*, which is its
  size, mtime, ctime and inode. It compares that on every open and every read that reaches it, and refuses the file
  until a `revalidate`.

### `content_version`: did this track change?

This column of `tracks` answers *"did this track's served
bytes change?"*. The DB triggers increment it on any input the database can see that changes
synthesized bytes: tag and `track_art` edits, `art`-row deletes that orphan a
reference, scanner-owned geometry changes (`format`, audio bounds, backing
size/nanosecond-mtime and, from v4, the inode — including the one-time fill of
an inode not yet recorded — and a checksum that differs from the stored one of its
kind), and FLAC structural-block changes. It is
therefore a superset key — the one input it cannot cover is an on-disk backing
change with no DB write, which `resolve` (and, since #279, a size-cache
`getattr` hit) catches by re-statting the backing file and degrading to
`BackingChanged`.

### The stamp of a file

The scanner stamps the backing file's `(size, mtime_ns,
ctime_ns, ino)` tuple from the **probed file descriptor** using a pre/post
`fstat` sandwich: if the file's metadata changes between the two stats, the
entry is dropped. `ctime` defeats an mtime-forging writer (e.g. `touch -m`),
and `ino` covers a case the timestamps cannot: a backing filesystem with coarse
timestamps — ext3 and HFS+ keep whole seconds, and some SMB and NFS mounts
truncate the nanosecond fields — where a same-size *replacement* inside the
granularity window leaves all three identical. It does not help against a true
in-place rewrite, which is a POSIX timestamp limit rather than something musefs
can fix; it catches the shape almost every tagger actually produces, writing a
temporary file and renaming over the original.

### Where the inode is recorded

The inode is recorded only where musefs knows the filesystem's inode numbers
survive a remount ([#757](https://github.com/Sohex/musefs/issues/757)). The
scanner asks the probed descriptor's filesystem (`statfs`) — once per
filesystem per pass, since NFS and SMB clients do not cache the answer and a
query per file was a network round trip per file — and checks it against an
allowlist: on Linux ext2/3/4, btrfs, XFS, ZFS, F2FS, bcachefs, JFS, ReiserFS,
NTFS, HFS+, tmpfs, SquashFS, EROFS, ISO 9660, UDF, NFS and CephFS; on macOS
APFS, HFS+ and NFS; on FreeBSD UFS, ZFS, tmpfs, NFS and ext2fs. Every other
filesystem records none, and so does one that cannot be asked.

That leaves out FAT and exFAT, which number a file each time it enters the
inode cache, so an untouched file reports a different number after a remount
or after eviction. It also leaves out the filesystems whose numbers depend on a
mount option `statfs` cannot see: SMB and CIFS mounted `noserverino` (which the
kernel also falls back to on its own), FUSE mounts without `use_ino` (sshfs's
default, `exfat-fuse`, many `rclone` and `s3fs` mounts, whose numbers are node
ids reassigned after a remount), 9p, vboxsf, and overlayfs over any of these.
The trade-off is lopsided. A recorded number that changes after a remount fails
every serve of an untouched file with `EIO` (`BackingChanged`) until a
revalidate rewrites the row, and that repeats after every remount. An absent
number costs only the case the inode exists for: a same-size replacement
inside the timestamp granularity window. So a filesystem musefs cannot vouch
for gets the weaker stamp rather than the one that can take the mount dark.

`revalidate` asks the same question before re-probing a row that has no inode,
so a library where none is recorded converges rather than being rewritten on
every pass. The answer belongs to the filesystem, so it is asked, not stored.
Where no inode is recorded the stamp is size, mtime and ctime; on FAT and exFAT
that is size plus a coarse mtime — two-second steps on FAT, 10 ms on exFAT, with
ctime reported as mtime on both — which is why the
[guide to storage](../guide/storage.md#fat-and-exfat) recommends against them for the library.

### Why not the device number

The stamp does not include the device number. An inode is unique only
within one filesystem, so a different filesystem appearing at the backing path —
a swapped drive, a replaced network or FUSE mount — could hold a file agreeing
on all four fields, and musefs would serve it as the original. `st_dev` would
not close that reliably: the kernel assigns it at mount or detection time, so
network mounts, FUSE, btrfs subvolumes and renumbered disks come back with a
different number after a reboot, which would fail every row of a library at
once, while a swapped drive at the same mount point often gets the same number.
The coincidence also needs ctime to agree, which the kernel sets when a file is
written and nothing can set backward, so on filesystems with real timestamps a
copy onto new storage never matches: every file reads as changed until
[`musefs revalidate`](../guide/storage.md#after-replacing-the-storage) re-probes it.

### Rows without an inode

A stored inode of zero means "not recorded" — every row a store migrated into
v4 carries, until `musefs revalidate` (or a `scan --force` of the file) fills it
in, since a plain `scan` leaves tracked rows alone, and every row on a
filesystem whose inode numbers musefs does not record — and such a
row is compared on the other three fields alone rather than failing closed on a
field the store has nothing to say about. `revalidate` re-probes those rows,
except where the filesystem's inode numbers are not recorded, which is what
makes it the repopulation path for an upgraded store. The
wildcard is one-directional: it belongs to the *stored* side only, and a live
stat that cannot produce an inode fails closed against a row that has one,
rather than being excused in turn. This comparison is therefore deliberately
*not* equality — a stamp with no recorded inode matches two live files that do
not match each other — so it is a named, asymmetric check rather than an `==`
that would not be transitive.

### The header cache

The
`HeaderCache` (`reader.rs`) — a byte-budgeted concurrent cache (64 MiB
default) of resolved layouts — keys each entry on it *and* on the
**backing-source identity** the entry was built from: the row's
`backing_path` and its stamp. Both axes are load-bearing. `content_version`
answers a question about content, so a scan that retargets a row to a moved
file — same bytes, new locator — deliberately leaves it alone, while the
cached entry still carries the pre-move path that `open_handle` opens and the
pre-move stamp that every serve validates against. A hit that mismatches
either axis rebuilds. The `getattr` size cache compares `content_version` and
the stamp for the same reason; it needs no path comparison of its own, because
it re-stats the live path and holds no locator anything opens
([#679](https://github.com/Sohex/musefs/issues/679)).

The cache is in four parts, each with a quarter of the budget, on any number of CPUs. A
layout larger than that is built for each `open`. The largest are those of long M4As: the
index of ten hours takes about 6 MiB, of the 16 that a part has by default. If several programs open a file at
once, its layout is built once, and the others wait for it
([#865](https://github.com/Sohex/musefs/issues/865)). If that fails, each tries for itself.

### When the file is checked

Independently of the cache, **every**
resolve re-stats the backing file and errors with `BackingChanged` if its
size, mtime, ctime, or inode drifted from the scanned values, so a silently replaced
backing file is never spliced at stale offsets.

**A ctime that moved alone gets a second look.** ctime alone gets a second look:
removing the file's other hard link, or a `chmod`, moves it and leaves the bytes,
so where size, mtime and inode still agree the resolve probes the file once and
serves it if its fingerprint is the stored one
([#830](https://github.com/Sohex/musefs/issues/830)). That is the proof
`revalidate` keeps `content_version` by, with the same limit: audio rewritten
between the fingerprint's samples, at the same size and with its mtime put back,
passes. A row that has a full hash is still checked by its fingerprint here, because the
check runs while something waits to open or list the file: after a `chmod -R`, one
listing would otherwise read the whole library. `revalidate --checksum full` does hold
the file to its full hash. The answer is held in the cached entry and the row is not written. A row
with no fingerprint (`--checksum=none`) is refused.

**Every read is checked too.** The per-handle read path
re-stats the held descriptor on every read it serves too — after acquiring the
bytes, so a rewrite that lands mid-read fails that read — and this guarantee
holds on the hot path and not only through `resolve()`.

It covers the reads that reach musefs, which is not every read. With
`--keep-cache`, on by default except on FreeBSD, a read the kernel can satisfy from its page cache
never becomes a FUSE request, so no re-stat runs for it. An in-place rewrite of a
backing file behind a file that is already open and cached is therefore not seen
by those cached reads. The next open resolves the file again, and fails with `EIO`
if the rewrite moved the freshness stamp — size, mtime, ctime or inode. A
same-size rewrite in place on a filesystem with coarse timestamps can leave all
four unchanged, and then no open catches it either (see above). That is deliberate rather than an oversight: bypassing the
page cache would give up the one measured storage win in the benchmarks, and an
in-place rewrite of a backing file is outside the contract to begin with.

**`--trust-backing-mtime`** opts out of the `getattr` half of that, and of
nothing else ([#668](https://github.com/Sohex/musefs/issues/668)). On a
size-cache hit the mount then serves the cached size and mtime without the
re-stat, because on NFS, SMB, or a spun-down array that stat is a network round
trip or a head seek rather than a microsecond — one per track per traversal, on
every traversal after the first. Resolve, `open`, and the per-handle read path
keep validating unconditionally, so a silently replaced backing is still caught
before musefs serves a single byte of it, and the cold traversal that populates the cache
stats regardless. That covers the reads musefs serves. A read the kernel answers
itself never reaches it: a `StructureOnly` handle on a passthrough-capable kernel
is checked only at `open`, and a page cached under `--keep-cache` is caught only
at the next `open` (see [serving](serving.md)). What the flag trades away is the freshness of the one
metadata surface that can outrun a backing change: between such a change and
the next `open`, a `stat` reports the pre-change size and mtime. Off by
default. `musefs_trust_backing_mtime` in `.musefs-metrics` reports the flag
state, which is what tells a quiet `musefs_backing_stats_total` from a disabled
counter.

### `data_version`: did anything change?

`PRAGMA data_version`, which is of the whole database, answers *"did anyone
commit anything?"*. `Musefs::poll_refresh` compares it to the last seen
value; on a change it consults the `track_changes` ring and applies an
**incremental, O(changed)** rebuild: only the affected tracks' tree entries
are re-rendered, exactly the removed tracks' cache entries are dropped, and the FUSE
layer is told what a kernel may have cached that is no longer true (`Invalidation`):

- a **file** whose track has a new `content_version`, or is gone;
- a **name** that is gone, or leads to another file or folder than it did. When a refresh
  changes which track wins a name collision, `X.flac` is one of those, and neither file
  is, since each track keeps its own inode and bytes
  ([#836](https://github.com/Sohex/musefs/issues/836));
- a **folder** that was there before and whose entries changed, since it has
  [a new time](serving.md#what-a-folders-timestamp-promises).

### Finding what changed

The incremental rebuild finds the names and folders by checking only the tracks it re-inserted into
the tree, the changed ones and every member of a collision group it rebuilt, so it stays
O(changed); a full rebuild checks every track. Whether a track has moved goes by its
rendered path, not by the names it is listed under. A track `X` that is listed as `X (2)`
for a collision and is retagged to be called that keeps its name, but others now collide
with it. A track that `skip_on_missing` hides is
reported too when it changes or is deleted, since it may be open from before it was
hidden. Such a file can still be read, and `getattr` answers for its inode, which names
the track, although no name leads there.

### Files that are open during a refresh

An open handle caches its resolved layout, backing path and stamp included, until the
layout generation moves, which any poll whose changelog names a track makes it do — not
only one that changed a render key. The generation moves after the new tree is out and
**before** anything is reported
([#838](https://github.com/Sohex/musefs/issues/838)). A page that the kernel drops can be
read again at once, and if the handle still had the old layout, the old bytes would go
back into the cache with nothing left to drop them. The layout and the generation it was
resolved in are one value, so a read that began before the refresh cannot put its old
layout under the new generation. The open file belongs to that value too. If the row names
another path, stamp or checksum than the one the file was opened for, the file at the path
is opened and checked as for a new handle, and compared with the one that is open. If it is
the same file, the handle goes on with it, without what was read ahead. If it is another,
the handle fails until it is closed, since a program that is copying the file would get
half of each. The stamp alone cannot tell that where no inode is recorded, but two open
files can be told apart on any filesystem. The generation in
`musefs_refresh_generation` is another counter, which moves when the refresh is over.

### Reports, and refreshes that fail

Everything a refresh has to report goes into a queue before the new tree is published, and
leaves it when the FUSE layer has passed it on. A refresh that is cut short in between by a
panic has changed the tree already, so the next one would find nothing to compare. It
finishes the queue first.

If the mount slept past the ring's capacity, the ring is empty, or a
changelog row past the watermark carries a non-integer `track_id` (possible only
in a store written with its constraints off,
[#760](https://github.com/Sohex/musefs/issues/760)), it
falls back to a full tree rebuild — correct by construction, and a bulk
change wants one anyway. The new version stamp is committed **only after** a
successful rebuild. After any look or refresh that failed, a panic included, metadata ops start no
other for the poll interval, but at least 100 ms and at most a second
([#996](https://github.com/Sohex/musefs/issues/996)). There is no such pause with an interval of `0`,
or while a rebuild after a poisoned lock is still to be done.

### What the kernel is told

The FUSE layer fires `poll_refresh` on metadata ops (`lookup`, `readdir`,
…) off the dispatch thread, so external edits appear **without remounting**. The op that
fires it is answered from the old tree. It cannot wait: dropping a name takes a lock that the
kernel holds until the op is answered. So a timer (`IdleLooks`) fires it as well, on the same
lane, and a mount that nobody uses takes up edits too
([#990](https://github.com/Sohex/musefs/issues/990)). A listing that comes before that refresh is
over may still have the old names. When it is due is up to
`Musefs::until_next_look`: an interval after the last look, or a pause of at most a second after
one that failed, of which the lane tells it.
Polling is debounced (`--poll-interval-ms`) and rebuilds are single-flighted:
a metadata-op storm costs at most one rebuild per interval. What a refresh reports
is passed on to the kernel, which drops the cached attributes and pages of a file
(`inval_inode`) and a cached name (`inval_entry`), with `--keep-cache` and without
([#839](https://github.com/Sohex/musefs/issues/839)): a file that stays open keeps its
pages whatever that flag says. So a re-tagged file, or a name another track has taken,
never serves the previous bytes or size, and a name that is gone does not linger.

**On FreeBSD.** The kernel finds the inode of an `inval_inode` through its entry, and ignores the
notification once the lifetime of that has passed. So there, unless `--keep-cache` is
given, files are opened with `FOPEN_DIRECT_IO`, a `getattr` reply has no lifetime, and on a
mount that folds case neither has an entry. It also gives a process that opens a folder
twice the same handle both times, so a folder is listed there without one, by cookies that
carry the tree's generation.

**One inode, one entry.** No two entries of the tree ever have one inode. The allocator sees to that, and the tree
checks it for each file and folder it adds: a track that would need an inode in use is left
out with an `error` in the log. So a mistake there costs a track, and cannot
put a folder below itself, where every walk up to the root would go on for ever.

**What the kernel may not keep.** Two kinds of entry get no lifetime in the kernel at all, because no notification would
name them. One is a name looked up in another case than it is listed in, on a
case-insensitive mount. The other comes from a folder that was opened before a refresh
and is still being listed: each `readdirplus` entry is checked against the current tree,
and one that is no longer in it is listed but not cached
([#866](https://github.com/Sohex/musefs/issues/866)).

That covers changes recorded in the store; a backing file rewritten in
place writes nothing to the store and raises no notification (see
[above](#freshness-two-version-counters)).

## Virtual tree

`VirtualTree::build` (`musefs-core/src/tree.rs`) materializes an inode → node
mapping from rendered paths.

### From tags to paths

Paths come from [templates](../guide/templates.md)
(`template.rs`): `$field` / `${field}` substitutions (with `${a|b}` fallback
chains) over the track's tag fields, each resolving through per-field fallbacks
and then a global `default_fallback`; a spec such as `${date:year}` formats the
value, and one that finds nothing in it moves on as if it were missing;
`[...]` conditional sections suppress
their literals when every field they reference is empty. With `skip_on_missing`
set (CLI `--skip-on-missing`), an unresolved *top-level* field instead drops the
track from the mount: `render_one` returns `None`, so the track enters neither
the snapshot nor the tree, and the incremental refresh path reclassifies a track
that loses (or regains) such a field as a removal (or addition). Plain values are
sanitized to a single path component ('/' and control characters become '_',
components equal to `.` or `..` are dropped, and any component is truncated to
255 bytes on a UTF-8 boundary so it stays within NAME_MAX),
while a `$!{field}` path field keeps '/' as directory separators (sanitizing
each segment and dropping empty/`.`/`..` segments) so a precomputed multi-level
path expands into real directories.

`mapping.rs` bridges DB tag rows to the format layer's inputs and to template
fields — ordering and multi-value semantics live there.

### Names that collide

Path collisions are resolved
deterministically by appending ` (k)` before the extension
(`disambiguate`). A node therefore carries two names: the `rendered_name` it
came from and the possibly-ranked `name` it is served under. Which directory a
path component belongs to is decided by the *rendered* name
(`dir_child_named`), so every track under one rendered directory lands in one
directory even when that directory was ranked away from its base name, and a
directory whose rendered name is literally someone else's rank stays a separate
directory.

**Reserved names.** The names the FUSE layer injects at the mount root — `.musefs-metrics` and
`.metadata_never_index`, listed in `RESERVED_ROOT_NAMES` — are reserved in that
namespace. The synthetic entry holds the base key the way a sibling node would
(`taken`), so a rendered root component landing on one is ranked to ` (2)` by
the ordinary collision path and `readdir` can never emit a root name `lookup`
will not return (#681). The reservation is unconditional — independent of
`--expose-metrics` and of the host OS — so a library mounts to the same paths
and inodes however the flag is set and wherever it runs.

### Inodes

Inodes are **stable across rebuilds**, and across remounts for files. A file's inode is
made from its track's id (`2 × id + 1`), and track ids are never reused, so a file keeps
its inode when it is renamed, and a file that is held open goes on being the same track
([#836](https://github.com/Sohex/musefs/issues/836)). Before 2.0.0 an inode belonged to a
path, and two tracks that traded names traded inodes with them, under whoever had them
open.

A folder has no track, so its inode, an even number, belongs to its path. `InodeAllocator`
keeps those, and never gives a retired one to another path. On case-insensitive mounts the
key is case-folded, so a folder keeps its inode even when an unrelated deletion flips the
display casing of a merged one (#305). Retired paths are pruned once they outnumber the
live ones, which bounds the allocator; a folder that returns after that gets a fresh
inode.

## Paths, missing files and links

How musefs stores paths, decides that a file is missing, and treats symlinks and hard links.

### Stored paths

`backing_path` is an absolute path with all symlinks resolved. If a file can be reached through several symlinks, it
still has one path, and so one track. `python-musefs` resolves paths the same way (`realpath_key`).

The folder or file you pass to `scan` is always resolved, even without `--follow-symlinks`. The flag only controls
symlinks found inside it.

Because stored paths contain no symlinks, finding one there later means that the original file or folder was replaced.

### When a file counts as missing

musefs checks the stored path itself and does not follow a symlink there. There are three possible results:

| Result | When | Effect |
| ------ | ---- | ------ |
| **Present** (`is_there`) | A regular file is at the path, and no parent folder is a symlink. | Shows that the drive is mounted. |
| **Missing** (`is_gone`) | The system reports "not found". | `--prune` may delete the track, and a scan may match it to a moved file. |
| **Unknown** | Anything else. | The track is kept. |

The result is unknown when:

- there is a symlink at the path, even a broken one, since it may point to a drive that is not mounted;
- there is a folder or another kind of non-file at the path;
- the path cannot be checked, for example because permission is denied;
- the file is only reachable because a parent folder is now a symlink (`linked_folder`). It may be a different file on a
  different drive.

A missing file alone is not enough for `--prune` to delete a track, because files on an unmounted drive look missing
too. [`--prune`](#--prune) therefore also checks the folder. If a parent folder is now a symlink, it needs `--confirm`.

`python-musefs` follows the same rules in `store.py`. Both are tested against the same cases, in
`musefs-core/tests/data/prune_cases.json`.

### Hard links

Hard links are several names for the same file. How many tracks they get depends on `--follow-symlinks`:

- **Without the flag, each name gets its own track.** The scan does not check whether two names are the same file.
- **With the flag, the names get one track between them**, if they are in the same scan target. When following symlinks,
  a scan can reach the same file more than once, so it recognises files by device and inode number. Hard links share
  those numbers, so they are recognised too. The track gets whichever name the scan finds first.

Each target is scanned separately. Hard links in two separate targets, such as `music/downloads` and `music/artist`,
get one track each, even with the flag.

With the flag, names that already have a track take priority (`prefer_tracked`):

- If one of the names in the target already has a track, the others do not get one.
- If several already have tracks, all are kept, and `revalidate` and `scan --force` update each of them.

It is deliberate that a flag about symlinks also affects hard links
([#894](https://github.com/Sohex/musefs/issues/894)). The alternatives are worse:

- **Never combining hard links** would add duplicate tracks to existing stores on the next scan with the flag. The
  duplicates would not have the user's edited tags.
- **Always combining them** would make every scan slower, since each file needs an extra `stat`. Users who want both
  names in the mount would get only one, chosen by the order of the folder listing.

If you delete the name that has the track, the next scan can move the track to a remaining name, as for any
[moved file](../guide/moving-files.md#how-a-moved-file-is-recognised). This needs a fingerprint. Without one, as with
`--checksum none`, the remaining name gets a new track, and the edited tags stay on the old one.

## Scanning

`scan_directory_with` (`musefs-core/src/scan.rs`) ingests a backing directory:
collect supported audio files, probe each (format detection → audio
offset/length, tags, pictures, structural blocks) on a parallel probe
pipeline feeding a single DB writer, committing in batches.

### Probing

Probing reads
are bounded — the scanner never slurps whole files. A probe reads a 64 KiB
window from the front of the file and, while the format needs more, widens it
to what the format asks for but at least double, up to a 64 MiB ceiling; each
widening reads only the bytes the window lacks. An M4A and a WAV are read by their box and
chunk headers instead, seeking past the audio, since their tags may follow it. Where the audio ends always
comes from the file's real length and its real last bytes, never from how much
of the file the probe read. A probe that needed many widening steps, such as a
FLAC with several large cover scans, used to fall back to parsing its 64 MiB
buffer as though it were the whole file: a larger file was stored with its
audio cut short at the ceiling, and a chained Ogg was judged from a page in the
middle of the file.

### Files that fail

Ingestion caps
per-item sizes (`MAX_ART_BYTES`, `MAX_BINARY_TAG_BYTES`, and the store's
`tags.key`/`tags.value`/`track_art.mime`/`track_art.description` limits) so a crafted
file cannot balloon the store.

`check_storable` applies every one of those caps in a single place, before
anything is written. **A file that exceeds any of them fails — that file, not
the scan.** It is logged with its path, what was too big, its size, and the
limit (`RUST_LOG=warn`), and counted `failed`; the rest of the directory scans
normally. Nothing partial is stored for it, so the mount never contains a track
that is quietly missing a tag or its cover art. FLAC and Ogg FLAC get one extra check: tags
merged from a leading ID3v2 tag (#602, #809) can push the total past what a
`VORBIS_COMMENT` block can hold, which would scan clean and then serve `EIO` on
every read, so that total is checked at scan time too. A supported-extension
file that fails to parse, or errors mid-probe, is likewise logged with the
reason and counted `failed`.

**One kind of file is skipped instead**, by `is_appledouble`: the `._01.flac` that macOS writes beside
`01.flac`, known by its name and its first eight bytes, is `skipped`. A probe worker looks,
before it probes, and only of files with such a name, so a share with thousands of
them is still read in parallel. A `revalidate` does not ask: what it probes has a track, and if
its file is no song any more, that is a failure. [Why this is no
precedent](../contributing/guarantees.md#a-failure-is-never-reported-as-success) is part of
the promise that it limits.

`check_storable` covers the caps the scanner knows to look for, and no set of
pre-checks can cover the rest: `CHECK`, `UNIQUE` and primary-key constraints are
enforced by SQLite inside the ingest transaction, which is where #659 was
discovered and where the next unanticipated shape will be. So the outcome is
classified at the ingest boundary instead of enumerated ahead of time. A
constraint violation (`SQLITE_CONSTRAINT`, any extended code) is attributable to
the rows one file wrote: it fails that file, which is named in the log with the
constraint text and counted in the `rejected` bucket of `failed`. Anything else
— a corrupt, full, read-only or I/O-failing store, and any code this build does
not recognise — still aborts the run, because carrying on would produce one
identical failure per remaining file. `SQLITE_BUSY` is neither, and belongs to
the writer's locking policy.

The production path commits through `BulkWriter`, whose transaction holds a
whole batch, so failing one file means undoing only its rows. Each file is
ingested inside a `SAVEPOINT` (`BulkWriter::item`) for exactly that: a
statement-level `ABORT` rolls back only the statement that hit the constraint,
which would otherwise leave the batch committing a half-ingested track — a
`tracks` row whose tags or art never landed. The savepoint rolls the file back
whole, and the rest of the batch stays committable (#662).

Before 2.0.0 an over-cap picture or binary tag was instead dropped with a warning
and the rest of the track stored. That left users with a mount quietly missing
data behind a `warn` that is easy to lose in a scan of ten thousand files, and
it did not cover text tags at all — an over-cap `tags.value` reached the DB
`CHECK` and aborted the entire scan with an error naming neither the file nor
the limit (#644).

### Folders left out, and symlinks

What `--exclude` names is left out before anything else is asked of it (`exclude.rs`), so a
folder that cannot be read raises no error. A followed link is left out by its own name and by
what it leads to. A prune asks the same of each stored path, since there may be nothing left to
walk. An excluded track whose file is gone is not retargeted, and still counts as a candidate for
a file that has moved: leaving it out must not make an ambiguous match a sure one.

Symlinks are **not followed by default**: a symlinked file or directory is
logged (`RUST_LOG=debug`) and skipped, which keeps the walk immune to
directory-symlink cycles. Passing `--follow-symlinks` resolves them — symlinked
audio files and directories are scanned — guarded by a visited `(dev, ino)` set
so symlink cycles terminate, and by a second file-level `(dev, ino)` set so a
file reached via both a real path and a symlink is ingested once rather than
upserting its canonical track row twice. That makes [hard links](#hard-links) one
track as well. Broken or looping symlinks are logged and counted as
`symlink` walk errors without aborting the scan. The `root` argument is always
followed regardless of the flag; only links encountered during recursion are
gated.

The walk resolves each link it follows exactly once, to its canonical path, and
hands that path on: the **target** decides eligibility, not the link's name.
`track -> song.flac` and `notes.txt -> song.flac` are scanned as the FLAC;
`song.flac -> cover.jpg` is a `jpg` skip; `song.flac -> song.mp3` is scanned as
the MP3. A link is therefore ingested the same whether the walk reaches it or it
is passed as the scan root, which is canonicalized the same way
([#766](https://github.com/Sohex/musefs/issues/766)). A followed directory is
descended through its resolved path, so every file under it is yielded
canonical too. That resolved path is the one the already-present check, the
`revalidate` lookup and the probe use, and the one stored as `backing_path`:
nothing resolves it a second time, so a link retargeted mid-scan cannot pair
one target's geometry with another's path
([#684](https://github.com/Sohex/musefs/issues/684)). Without the flag the walk
yields paths under the canonicalized root that are canonical by construction,
and nothing is resolved at all.

### `revalidate`

`revalidate` is the maintenance pass: it re-probes only files whose `(size,
mtime_ns, ctime_ns, ino)` freshness stamp changed — a ctime-only move (e.g. a
forged-mtime in-place rewrite) is still re-probed — and it preserves any
external tag edits in the DB by refreshing only what a probe derives from the
file: audio bounds, freshness stamp, checksums, structural blocks, and what it
declares about its own pictures. It also re-probes rows the stamp *cannot* fully
decide: a FLAC missing its structural blocks, a row below the requested checksum
tier, and a row with no recorded inode on a filesystem whose inode numbers are
recorded. That one is what makes it the repopulation path for a store upgraded
to v4, where every row starts without one. It re-probes, once, a FLAC or Ogg row
for a file over the 64 MiB probe ceiling whose audio stops more than 128 bytes
short of the file's end: no correct probe of those formats leaves more than an
ID3v1 trailer out, and that is the shape an earlier probe stored when it cut
such a file's audio short at the ceiling. The re-probe refreshes the bounds and
leaves curated tags and art alone, and a corrected row no longer matches. New
files are ignored: `revalidate` only touches rows that already exist in the
store.

Before the first of these updates, `distrust` (`musefs-core/src/scan.rs`) leaves out the files
that are another track's ([#890](https://github.com/Sohex/musefs/issues/890)). It goes by the
fingerprints in the store, which an update would replace, so all of it is decided first. To know
the fingerprint of a changed file takes a probe, so each changed file is probed twice, for this and
for the update. Its size cannot stand in for that: a tag after the audio changes the size and not the
fingerprint. The stamp that a file had then goes into the pipeline with it: one with
another stamp when it is probed for the update counts as changed while being read.

A file that cannot be read has no fingerprint to go by, only its stamp ([#935](https://github.com/Sohex/musefs/issues/935)).
`Lookalikes` matches that with the stamps in the store: the same size, and the same mtime or stored inode. If
it is not that of its own track and is that of another, the other one is not updated, unless that
leaves its fingerprint as it is: with `--checksum=none` it may not. A prune keeps it as well. It only counts if opening
or reading the file failed, not if what was read is no song that musefs serves.

### `--prune`

Deletion is opt-in via `--prune`, which removes tracks under the scanned
root whose backing file is gone, or is present but refused as unsupported (a
chained Ogg that an older binary stored, for example,
[#747](https://github.com/Sohex/musefs/issues/747); [the full
list](../guide/scanning.md#files-musefs-does-not-serve)), and garbage-collects
now-unreferenced art. Storage that is not there must not pass for deleted files, so
only a gone file whose folder still has something in it is taken for deleted. If the
folder is gone too the track is kept unless `--recursive` is given; if the highest
folder that vanished with it is still there but empty, or has only hidden files in it, as
an unmounted drive's does, unless `--confirm` is. When every track under the root is gone
the pass fails and deletes nothing, unless `--confirm` is given. When a file counts
as missing is [explained above](#when-a-file-counts-as-missing). A folder that was named as
a target inside the root is held to that too, and its tracks are kept. The files are all looked at before the
folders, and each once more after its folder, so a drive that comes or goes during the
pass keeps its tracks. The delete (`Db::delete_track_if`) takes the write lock, looks at
the file and the folders above it one last time, and requires the row to be as it was when
the pass began, since another scan may have pointed it at a moved file or a plugin tagged
it. A missing file's track is also kept if `Lookalikes` finds it among the files of the walk that have no
track ([#987](https://github.com/Sohex/musefs/issues/987)). Those are not opened, and they do not count as a sign that
the storage is there. It changes no exit code, so that one such file does not stop a prune that runs by itself. A root, or a target inside it, that has become a link by the start of its pass fails
the pass. `ingest_unit` looks
at the file again as well, and stores nothing of one that has been replaced since it was
read: no update, no new track, and no move of another track to it. `--dry-run` (`preview_prune`)
is the same pass without a writer, so the tracks it lists are the ones the prune
would delete. For several roots, `Previewed` takes along what the ones before would have
done. Pruning is scoped to the scanned root, so revalidating one library
root never removes tracks belonging to another. Because a track is keyed by its
*canonical* backing path, a file scanned via `--follow-symlinks` whose real
target lives outside the scanned root falls outside the prune scope: if that
target later disappears, its stale row is not pruned by revalidating this root.

## The contrib ecosystem

External writers live under `contrib/`: `python-musefs` is the shared
store-contract library (schema-version check, tag/art writes, sha256 art
content-addressing, the `musefs scan` shell-out); the
[beets plugin](../integrations/beets.md), the
[Picard plugin](../integrations/picard.md), and the
[Lidarr integration](../integrations/lidarr.md) (a Custom Script workflow)
build host-specific tag mapping on top of it. Each one's page covers its own
setup and behavior;
[Python plugins](../contributing/plugins.md) covers their test suites and how the
schema and the library are copied into them.
