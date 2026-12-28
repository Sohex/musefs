# Maintenance

## Refreshing the store (`musefs revalidate`)

`musefs revalidate` is the maintenance pass over a library you have already
scanned. It re-probes the tracks whose backing file changed on disk (by
size / mtime / ctime / recorded inode) and refreshes their structural serving
data — audio byte range, content checksums, and FLAC structural blocks — while
**preserving the curated tags, art, and binary tags in the store**. It also
re-probes an unchanged file whose row lacks something a probe records: the
checksum the `--checksum` tier asks for, a FLAC file's structural blocks, or an
inode on a filesystem whose inode numbers musefs records — which, after
[`musefs migrate`](#upgrading-the-store-musefs-migrate), is every row there. It
also re-probes, once, a FLAC or Ogg file over 64 MiB whose stored audio stops
short of the end of the file, which is how an earlier scan stored a large file
with a lot of embedded art: served cut short, with nothing to say so. Other
unchanged files are skipped. A file that was renamed or moved keeps its track, tags and all
([below](#files-that-were-renamed-or-moved)). Other files not yet in the store are ignored
(ingesting new files is `scan`'s job — see [Scanning](scanning.md)).

The one thing about art it does refresh is what a file declares about its own
pictures. A link to an image the file embeds, under the same picture type and
description, takes back the file's MIME type, dimensions, bit depth and colour
count; a link an external writer made to other bytes, or re-described, is left
as it is. That is how a revalidate restores the per-file picture metadata the
schema v4 migration could not carry over
([#746](https://github.com/Sohex/musefs/issues/746)).

```bash
musefs revalidate /path/to/music --db library.db          # refresh changed rows
musefs revalidate /path/to/music --db library.db --prune  # also delete gone or refused tracks
musefs revalidate /path/to/music --db library.db --prune --recursive  # and the tracks of deleted folders
musefs revalidate /path/to/music --db library.db --prune --dry-run  # list what --prune would delete and move
```

If there is no store at `--db`, it fails and makes none; `musefs scan` does that.

By default `revalidate` never deletes anything. Pass `--prune` to delete tracks
whose backing file is gone from disk (scoped to the revalidated root) and
garbage-collect any art left unreferenced. It also deletes a track whose file is
still there but in a form this version refuses to serve — a chained Ogg stored
by 1.3.0, say, or [another on the list](scanning.md#files-musefs-does-not-serve) —
which no scan can refresh and which otherwise fails every revalidate
([#747](https://github.com/Sohex/musefs/issues/747)). Only that refusal counts:
a file that fails to parse, or cannot be read, keeps its row. Without
`--prune`, a revalidate that meets one says so. Pruning is opt-in because it
removes a track's curated metadata along with its row, so a transient mount blip or an
unplugged drive can't silently drop your edits.

### Files that were renamed or moved

A track belongs to what is in its file, not to the name. `revalidate` looks for the file of
each track that is missing, among the files without a track and those that have changed, and
points the track at it. That goes for a renamed file or folder, for two files that swapped
names, and for an album that was renumbered. [`scan`](scanning.md#content-checksums-and-move-re-identification)
does so too when it comes to a new path, and adds new files as well, but it does not look at
files that it knows: two that swapped names take a `revalidate`. They know a file by its fingerprint, so one that was
both moved and retagged is a new file to them.

If you delete a song and give its name to another, the deleted one's track is in the way.
`--prune` deletes that track and moves the other one there. Without `--prune` both stay as they
are, the file counts as failed, under `unclear-whose`, and the mount does not serve it: it
would be one song under the title of another.

musefs does that only if it is sure of both: that this is the very file the one track had, and
that no file could still be the one of the track in the way. If not, it changes nothing, says so,
and exits with `2`, also with `--prune`. `--confirm` settles it. That is so if

- the file has the right bytes but another inode number. It is a copy then, or was moved to another
  drive, or is on a filesystem that [does not keep inode numbers](installation.md);
- the missing file may be in a folder that is left out, behind a link, or be one that cannot be read;
- there is another file with the bytes of the missing one, and nothing says whose it is.

Two files that are the same, byte for byte, are told apart by their inode numbers, which a rename
keeps. Nothing tells hard links apart, which share one number: if there are fewer of them than
tracks without a file, it is not known whose they are, and none of these tracks is moved or
deleted until you add `--confirm`, which deletes them. A track whose file is known to be at another
path is never deleted. `scan` does not add a file that can be that of several tracks, and counts it
as failed: with a track of its own it would look like a new file, and the next prune would delete
the others. After `revalidate --prune --confirm` it is added like any other. If one of the tracks is excluded, or
has a link in the place of its file, that does not delete it, and `scan` says what to do instead. To add it without
that, and give up what those tracks have, use `scan --force` with its path.

All targets of a command are looked at before anything is changed. So the order in which you give
them makes no difference, and `--dry-run` lists what a prune would do.

If a file is replaced by a copy with the same bytes, the copy keeps the track of that path.

A track from before an [upgrade](#upgrading-the-store-musefs-migrate) has neither fingerprint nor
inode number until the first `revalidate`. If what is at its path by then has the size and time of
its file, but is known as the file of another track, both are kept and the file is not served. The
two can have been hard links, or the other was renamed. With `--confirm` the other track gets the
file.

### Do not rename files during a run

`scan`, `revalidate` and `--prune` first look at all files, then decide, then write. If you rename,
move or replace files meanwhile, as a tagger does, musefs leaves alone what it sees has changed,
and the next run sees to it. It cannot notice everything, though: a song can lose the tags you
edited in the store, or get those of another. So do not use a tagger on the files at the same time,
and set the [timer](../integrations/systemd.md) to an hour at which you do not.

The tags you edited are only in the store, so keep a copy of it. This makes one, also while
musefs is running:

```bash
sqlite3 library.db ".backup library-backup.db"
```

### What a prune keeps

A drive that is not mounted looks much like a library that was deleted, so `--prune`
deletes a gone file's track only while the folder it was in still has something in
it. Anything more takes a flag of its own:

| What is left | Deletes the tracks |
| ------------ | ------------------ |
| the folder, with something in it | `--prune` |
| no folder: it was deleted with the files | `--prune --recursive` |
| an empty folder, the files deleted from it | `--prune --confirm` |
| an empty folder, whole folders deleted from it | `--prune --recursive --confirm` |

`--confirm` says that you have checked the storage is there. An empty folder needs it
because that is what an unmounted drive leaves behind, and a folder that cannot be
listed needs it because nothing shows what is in it. Hidden files, whose names begin with
a dot, do not count as something: macOS leaves a `.DS_Store` in such a folder. An album
or song with such a name does, like `...And Justice for All`, if the store has it.

If you moved a folder and left a link in its place, a `scan` or `revalidate` that gets to where it
leads, with `--follow-symlinks` or as a target, moves the tracks there. Otherwise, a file missing
from where it leads needs `--confirm` as well, since the link says nothing of the drive that the
folder was on. And a link in place of the file itself keeps the track, also if it leads nowhere:
its drive may be away. Remove the link if the file is gone for good.

A target under which no stored track has its file needs `--confirm` too, whatever is
left there. Without it that is an error, which exits `1` and prunes nothing under that
target. The other targets are still done. A file that musefs cannot look at, because of its
folder's permissions for example, does not count as there, and neither does a folder or a
link that has taken its name, or a file behind a link that has taken its folder's. Its own track is never deleted.

If a target does not exist at all, `--prune` exits `1` and does nothing for the others
either. It could be a drive inside one of them. A target that is
a link stands for the folder that it leads to when the command begins, also if the link is
changed before its turn. If that folder itself, or a target inside it, has become a link
by then, the command stops there and exits `1`.

A target inside another one is covered by it: `revalidate` says so, and does both in one
pass. The inner one keeps the protection of a target: if it is a folder and none of its
stored files is there, its tracks are kept without `--confirm`. So name each drive as well
as the library around it, if a drive can be offline and leave files in its folder.

A prune can run beside scans and plugins. Before it deletes a track it looks at the file
once more, while nothing else can write to the store. It keeps the track if the file is
back, or if the track has been tagged, scanned or given another file since the prune of
that target began. Without `--confirm` it also keeps it if a folder above the file has become a link.

Before it deletes anything it looks for [files that have moved](#files-that-were-renamed-or-moved),
in all the targets you gave it. If it may not look somewhere, it keeps the track, unless you add
`--confirm`: when a file as large as the missing one is in a folder that
[`--exclude`](scanning.md#leaving-folders-out) leaves out, or cannot be read,
or could be the file of more than one track. If it cannot even look at a file, only see its name,
that keeps every missing track. That goes for one in a folder that is left out as well. The same goes for a track without a fingerprint,
as all of them are after an [upgrade](#upgrading-the-store-musefs-migrate) until the first
`revalidate`, if there is a new file of its size. It only looks at the sizes in a folder that is left
out, so a deleted song of which a snapshot or the trash has a copy keeps its track too. What it
does not consider is that a file may be in a folder it cannot list, or outside the targets. Give
it the whole library, or run `scan` where the files are now, before you prune a part of it.

This is clunky, and partly on purpose. Music collections overwhelmingly grow rather
than shrink, so removing something from the store is rare, and the rough edges help to
make sure that it is always deliberate.

Tracks kept for want of a flag are counted by folder on stderr, with the flags that
would delete them, and the run exits `2`:

```text
kept 212 track(s) whose files are gone, because /path/to/music/usb is empty, as when a drive is not mounted; if they were deleted for good, add --recursive --confirm
```

Some systems remove a drive's folder when it is unplugged, and that cannot be told
from a folder you deleted. With `--recursive`, make sure your drives are there, or name
the folder above the deleted one as the target instead of the whole library.

### Previewing a prune

To see what a prune would delete first, add `--dry-run`. It prints a line for each
track, with the reason, one for each that would move, and a summary, and writes nothing to
the store:

```text
would prune /path/to/music/a.wav: unsupported WAV: RF64/BW64 (64-bit sizes)
would prune /path/to/music/b.flac: the file is gone
would move /path/to/music/c.flac to /path/to/music/d.flac
dry run of /path/to/music: 3 would be updated, 940 unchanged, 1 would be moved, 2 would be pruned, 1 failed in 2 seconds; nothing was written
```

It reads the files the prune would, so it takes about as long. Give it the same
`--recursive` and `--confirm`: it lists what they add. It is refused where the prune
would be, and exits `2` where the prune would, which a refused file or a kept track is
enough for. `--quiet` leaves out only the summary. After a prune that was not
previewed, `-v` has it log each track as it deletes it.

The scope is the track's stored path, which is always fully resolved. With
`--follow-symlinks`, a track reached through a symlink is stored under the path
it resolves to, so `revalidate --prune /music --follow-symlinks` never prunes a
track whose file resolved to `/nas/...`, even once that file is gone. Prune such
tracks by running `revalidate --prune` over the directory their files resolve
into.

[`--exclude`](scanning.md#leaving-folders-out) leaves a folder out of it all. Its tracks are
neither updated nor pruned, whatever became of their files, and with whichever flags.

It shares `scan`'s probe flags — `--jobs N`, `--follow-symlinks`, `--quiet` /
`-q`, and `--checksum` (a row missing a checksum that tier computes is
re-probed to fill it, whether or not its file changed) — and shows the same
live progress indicator. The per-target summary reads
`revalidated <target>: U updated, C unchanged, P pruned, F failed in <duration>`, with
`M moved` before the pruned ones if there are any.

### When to run it

Run `revalidate` after the contents of your backing library change on disk —
files re-encoded, retagged at the source, or deleted — to bring the store's
structural data back in sync without disturbing your curated metadata. To pick
up newly-added files run `scan` (which is additive); to drop rows for deleted
files add `--prune`. After moving files run `revalidate` too, with where they are now among its
targets.

Run it too after replacing the storage under the backing path — a swapped drive,
or a network or FUSE mount replaced by another — even when the files look the
same. musefs recognises a backing file by its path plus its size, modification
time, change time and inode number, not by the device it is on. Copying a
library onto new storage gives every file a new change time, so every file reads
as changed: opens fail until a revalidate re-probes them. A file that agrees on
all four fields cannot be told apart and is served as the original. On
filesystems with real timestamps that takes a coincidence nothing ordinary
produces, but on FAT and exFAT, where only the size and a coarse modification
time are compared, a copy that preserved its timestamps can agree — one more
reason [they are not recommended](installation.md) for the backing library.

## Compacting the store (`musefs vacuum`)

The SQLite store only grows as you use it: deleting tracks (beets/Lidarr
prunes), garbage-collecting orphaned art, and the schema migration all leave
free pages behind that are not automatically reclaimed. Because embedded art is
stored inline (up to ~16 MiB per image), a library that has churned art can
carry significant dead space.

`musefs vacuum` compacts the store and reports how much it reclaimed:

```bash
musefs vacuum --db library.db        # or: MUSEFS_DB=library.db musefs vacuum
```

```text
vacuumed library.db: 412.7 MiB → 318.2 MiB (reclaimed 94.5 MiB)
```

It runs SQLite's `VACUUM` followed by a WAL checkpoint, rewriting the database
into a compact form.

### Run it while unmounted

`VACUUM` rewrites the whole file, so it takes the store for itself first, the
same way [`musefs migrate`](#upgrading-the-store-musefs-migrate) does. Anything
else with the store open — a mount, including one sitting idle between reads, or
a scan — makes it refuse before anything is rewritten:

```text
musefs: the store is in use — unmount the filesystem or stop any scan before vacuuming: <SQLite error>
```

Once it has the store, nothing else can attach until it finishes. One case it
cannot see is a process that has opened the store and not yet read from it:
SQLite only registers a connection on its first statement, so that process is
kept out from the moment it tries rather than detected in advance.

### Notes

- **Full rewrite.** Each run rewrites the entire database and transiently needs
  free disk space of about the store's size twice over: SQLite builds the
  compacted copy in its temporary directory (the first of `SQLITE_TMPDIR`,
  `TMPDIR`, `/var/tmp`, `/usr/tmp` and `/tmp` it can write to), then writes it
  back through the write-ahead log beside the store. Running it again on an already-compact store is safe and
  reports `(already compact)`.
- **May upgrade the schema.** Like every musefs command that opens the store,
  `vacuum` applies any pending *transparent* migration before compacting. A
  store needing a **gated** one is refused instead, naming
  [`musefs migrate`](#upgrading-the-store-musefs-migrate).

## Upgrading the store (`musefs migrate`)

**You need this only when crossing a major version.** Upgrading 2.0 to 2.1, or
2.1.3 to 2.1.4, never asks for it; going from 1.x to 2.x may. That is a promise,
not a habit: a migration invasive enough to be gated is only ever introduced by
a major release, and musefs will not build if one is added anywhere else.

Most schema changes are applied the moment any musefs command opens the store,
and you never hear about them. Some are not: a change that rewrites data,
transiently needs the store's size again in free disk, or ends compatibility
with older musefs builds is more than anyone running `mount` can reasonably
expect. Those are **gated**, and a major release is the only place they appear.
Every command that opens a store for ordinary work refuses one that needs it:

```text
musefs: opening database at library.db: store schema version 2 needs an explicit
upgrade to version 4 before this musefs build can open it; run `musefs migrate
--db <store>`. The upgrade rewrites the store in place and older musefs builds
will no longer open it, which is why it is not applied automatically
```

A command that refuses changes neither the store's data nor its schema version,
so the previous release can still open it. The raw file bytes are not
guaranteed identical: closing the connection checkpoints any write-ahead-log
frames a previous writer left pending into the database file. While a gated
step is pending no step is applied, not even an automatic one, so the previous
release still opens the store until `musefs migrate` has run
([#749](https://github.com/Sohex/musefs/issues/749)).

`musefs migrate` is where that upgrade happens, deliberately:

```bash
musefs migrate --db library.db
```

It reports what it is about to do, checks that every row survives the new
schema, takes a snapshot, upgrades the store, and then offers to clean up after
itself:

```text
store library.db is at schema version 2; this build needs 4.
  v3 (musefs 2.0.0) — widens the tags.value and track_art.description caps
  v4 (musefs 2.0.0) — clears every stored fingerprint and content hash; a revalidate recomputes them  [needs this command]
This rewrites the store in place. Once it is done, musefs builds older than this one will no longer open it.
store is 412.7 MiB; the upgrade needs, on each filesystem it writes to:
  /srv/musefs (the store, the snapshot): about 1.21 GiB free, has 27.7 GiB
  /var/tmp (SQLite's temporary files): about 412.7 MiB free, has 9.3 GiB
a snapshot will be written to library.db.v2.bak first.
Upgrade library.db now? [y/N]
```

### Run it while unmounted

The upgrade takes the store for itself and refuses to start if anything else
has it open — a mount, a running scan, another `musefs migrate`:

```text
musefs: the store is in use — unmount the filesystem or stop any scan before migrating: <SQLite error>
```

### What is not musefs's

The upgrade makes the store's tables anew, so anything that something else added to it
would be lost: a table, a view, an index, a trigger, or a column. A trigger could also act
on what the upgrade does. `migrate` looks for these first, and refuses the store if it
finds one:

```text
musefs: refusing to upgrade library.db: it holds something that is not musefs's, and that the upgrade would lose: table my_notes (unexpected). If that is yours, copy what you need of it and drop just that, then run `musefs migrate` again. Nothing has been changed
```

musefs 1.x does not open such a store either.

A table of musefs's own can also be defined in another way than musefs does it, as with a
foreign key more. What the upgrade does could then delete rows, so `migrate` refuses that too.
**Do not drop such a table**: it holds what is in the store. Put its definition back instead.
A store that musefs 0.x made is refused like this as well. Scan your music into a new store.

### Rows the new schema refuses

Before it writes a snapshot or changes anything, `migrate` checks whether every row in
the store is valid under the schema it is about to become. A row can fail that for
one of two reasons: it was written before the constraint that now refuses it, or
it was written by a tool with the constraints turned off.

If any are found, the command reports them per table and stops:

```text
2 rows in this store are not valid under the new schema:
  tags: 1 row(s)
  art: 1 row(s)
  1 art row(s) hold a picture under a digest or length that is not its own: --repair corrects them
In all, --repair deletes 1 row(s), corrects 1 picture(s) and moves 0 picture link(s).
The refused rows were written before the constraint that now refuses them, or by a writer with the constraints turned off.
musefs: refusing to upgrade library.db: 2 row(s) would be rejected. Pass --repair to delete 1 and correct 1, or fix them yourself first. The upgrade changes nothing until this is resolved
```

Nothing has happened at this point — no snapshot, no rewrite. Either fix the
rows with whatever wrote them, or pass `--repair` to have `migrate` **delete**
them, apart from pictures it can correct (below). It will not do that on its own:
dropping a row an external tool chose to write is exactly the kind of thing that
should not happen without being asked.

`--repair` deletes after the snapshot is taken, so the rows are still in the copy
you can go back to — which is why it refuses to run alongside `--no-snapshot`.
The deletes are part of the upgrade itself, in the same transaction: if the
upgrade then fails, on a full disk for instance, they are undone with it and the
store is left exactly as it was. So `migrate` first says how many rows the
upgrade will delete, and reports them as deleted only once it has succeeded. If
it fails, the error says whether the store was rolled back and where the
snapshot is. The count is what will actually go: a child
whose parent does not survive is reported with it, rather than left to the
cascade to take silently.

**A picture filed under a wrong digest or length.** From 2.0.0 an `art` row's
`sha256` must be 64 lowercase hexadecimal characters
([#761](https://github.com/Sohex/musefs/issues/761)), and its `byte_len` the length of
the image. musefs and the `contrib` plugins have always written them so, and a row that
fails this was written by another tool. The image itself is fine, so `--repair` **keeps
it** and works out the right digest and length from its bytes. If another row already
holds the same image, the links move to that row and the refused one goes. Every link
keeps its own type, dimensions and description.

A digest can also look right and be that of *another* image, as when a tool resizes a cover
and stores it under the digest from before. The new schema cannot tell, so that does not stop
the upgrade. But `migrate` compares each digest with the image, says how many are wrong,
and `--repair` corrects them too. Without it they stay as they are, and a later `scan --force`
fails for a file whose own picture has that digest.

**One path stored twice.** Before 2.0.0 a track's path was text, and a tool that
bound it as bytes could add a second row for a file musefs already had: SQLite
never compares the two spellings equal, so nothing refused it. 2.0.0 stores
every path as bytes, which makes the two one path, and only one row can keep it.
`migrate` reports each such path with both track ids and the one `--repair`
keeps. `--repair` keeps the row that carries tags or picture links and deletes
the other; when neither carries any, nothing is lost either way, and it keeps the
older one. When both do, it cannot know which you want, so `migrate --repair`
refuses before taking the snapshot and changes nothing: delete the row you do not
want yourself (deleting a track takes its tags and links with it), then run
`migrate` again.

The check also catches a row that is fine in itself but points at a parent that
is not there — the kind an external tool can leave behind with foreign keys
turned off. Such a row passes every constraint in its own table and fails only
when the upgrade puts it back.

Then `migrate` goes through the whole upgrade on a throwaway copy, without the image
bytes, in SQLite's temporary directory. That finds what a check of the rows cannot, such
as a trigger that is missing. If the upgrade would fail, `migrate` says
why and stops there, with no snapshot written and nothing changed.

The check reports what the migration would actually do, because it asks the
migration's own schema rather than a second description of it: the target
tables are built exactly as the upgrade builds them, and every row is offered to
them. That is one pass over the store. A second pass, over what the first
accepted, finds the rows whose parent did not survive it, which is how a child
of a refused track is reported with it.

### The snapshot

Before touching anything, `migrate` writes a compacted, consistent copy of the
store to `<db>.v<version>.bak` using SQLite's `VACUUM INTO`. It takes about as
long as a vacuum — under two seconds on a reference-shaped library — and it is
what makes an otherwise one-way upgrade reversible: if anything goes wrong,
that file is your store exactly as it was. Put it somewhere else with
`--snapshot PATH`, or skip it with `--no-snapshot`. `migrate` refuses to
overwrite an existing snapshot.

The snapshot is a copy of the store as it is. If the store has rows that the new schema
refuses, or is damaged, so is the snapshot.

The copy is written under a temporary name beside the snapshot's —
`library.db.v2.bak.partial-<pid>-<seq>-<nanos>`, three numbers — synced to disk,
and only then given the snapshot's name, so a file under the snapshot's own name
is always complete. A run that is killed or crashes while copying leaves the
temporary file instead. The next `migrate` names it and leaves it where it is, since it
has only the name to go by. Such a file is not a usable snapshot, and can be deleted
once you have made sure that it is one, and not a file of yours with a name like it, and
that no other `migrate` is running.

`migrate` refuses a name for the snapshot that ends in `-wal`, `-shm` or `-journal`.
SQLite uses those for the files of the database without that ending, this store or another,
and deletes them. It also refuses a name that has files with those endings beside it, which
SQLite would take for part of the snapshot.

If the upgrade fails after the snapshot was written, the snapshot stays. Before you run
`migrate` again, move it away, or delete it if the store is fine.

The name is given by an operation that fails rather than replace a file already
there, so a file something else creates under the snapshot's name while the copy
is written is never overwritten. That operation is a hard link. On a filesystem
without hard links — FAT, exFAT, some network shares — it is a rename that
checks the name is free in the same step as the move, on Linux and macOS. Where
neither exists, as on such a filesystem under FreeBSD, `migrate` stops before
the upgrade: it removes the copy, leaves nothing under the snapshot's name, and
changes nothing in the store. Give `--snapshot PATH` on a filesystem that
supports hard links, or pass `--no-snapshot`.

### Disk space

Before asking anything, `migrate` works out the free space the upgrade needs on
each filesystem it writes to, and refuses up front if one is short, rather than
failing part-way through. Filesystems are told apart by device, so a
`--snapshot` in another directory on the store's disk counts against the same
space as the store.

The run writes in phases, and each holds copies of the store at its peak. In
multiples of the store's size on disk (with its `-wal` and `-shm`):

| Phase | Beside the store | The snapshot's filesystem | SQLite's temporary directory |
| ----- | ---------------- | ------------------------- | ---------------------------- |
| Checking the rows, and the upgrade | — | — | 1×, deleted afterwards |
| The snapshot | — | 1×, kept | — |
| The upgrade | 2× | 1× | — |
| A vacuum afterwards | 2× | 1× | 1× |

The first phase can need more in a store with few pictures: the copy that the upgrade is
tried on takes up to three times what is in the store besides them.

Each filesystem needs its largest phase, adding up whatever that phase puts on
it. With everything on one filesystem that is three times the store, or four
with a vacuum; `--no-snapshot` takes one copy away and `--vacuum=false` another.
A vacuum offer you have not answered counts when `migrate` runs on a terminal,
since you may accept it, and not otherwise. The upgrade's two copies are the
store growing by a copy of its tables and the rollback journal holding the
original of every page it overwrites; if the run is interrupted, the next open
of the store rolls the journal back, leaving the store as it was.

SQLite's temporary directory is the first of `SQLITE_TMPDIR`, `TMPDIR`,
`/var/tmp`, `/usr/tmp` and `/tmp` that it can write to. Where that is a
RAM-backed `/tmp`, checking the rows and vacuuming each hold a copy of the store
in memory; point `SQLITE_TMPDIR` at a disk with room to avoid that. The space
for checking the rows is checked on its own, before the check runs.

### Afterwards

An upgrade that rewrites rows leaves the store larger than it was, so `migrate`
offers a vacuum. It also reports how many tracks lost a scanner-derived value
the upgrade retired — the fingerprint, in the 2.0.0 upgrade — and offers to run
a [`revalidate`](#refreshing-the-store-musefs-revalidate) over the directory
your library shares. A plain `scan` does not recompute a stored file's
fingerprint; the revalidate does. Until it runs, those tracks cannot be
re-identified after a move.

The 2.0.0 upgrade leaves more than fingerprints for that revalidate: it records
each file's inode, except on filesystems whose inode numbers musefs does not
record (FAT and exFAT, SMB shares, FUSE mounts and others — see
[installation](installation.md)), and
restores each file's own picture metadata. The offer
never prunes. If the revalidate counts any file as failed, or leaves any track
not re-probed because its file is not there, `migrate` exits `2` once it is done,
even though the store is upgraded
([#750](https://github.com/Sohex/musefs/issues/750)). Mount the library, or
remove the tracks of deleted files with `revalidate --prune` (with `--recursive` if
their folders are gone too, and `--confirm` if that is all of them), and run
`migrate --revalidate` again: on an upgraded store it runs only the revalidate,
and only while a track is owed one. The
[release notes](../release-notes.md#upgrading-from-v130) list what else the
first revalidate changes, including every synthesized file's modification time.

The offer covers the deepest directory every stored track shares. Stored paths
are already resolved, symlinks included, so walking that directory reaches every
track without following any symlink. The one library it cannot cover is one
whose tracks resolve into unrelated trees, such as symlinks into two separate
disks: they share no directory below `/`, so `migrate` prints the command
instead of offering it, and you run `musefs revalidate` over each tree.

The report is printed once, but the gap it describes lasts. So until every
track has been re-probed, `mount`, `scan` and `revalidate` each print a warning
with the number still waiting
([#705](https://github.com/Sohex/musefs/issues/705)). A track counts while it
has neither a fingerprint nor a recorded inode, which is how the upgrade leaves
every row. A `--checksum none` scan on a filesystem where no inode is recorded
writes neither, so its
tracks count too until a revalidate at the default `--checksum` tier
fingerprints them. A file the revalidate cannot re-probe, such as a chained Ogg
([#747](https://github.com/Sohex/musefs/issues/747)), stays counted until
`revalidate --prune` removes it.

### Flags, for scripts

There is no terminal in a pipeline, so `migrate` never blocks waiting on one.
The confirmation has to come from `--yes`, or the command refuses and says so.
The two offers decline themselves unless you ask for them:

| Flag | Effect |
| ---- | ------ |
| `--yes` / `-y` | Upgrade without asking. Required off a terminal. |
| `--repair` | Delete rows the new schema refuses, and correct pictures filed under a wrong digest or length, also where the schema would take them. Nothing is deleted without it; refuses alongside `--no-snapshot`. |
| `--snapshot PATH` | Write the snapshot here instead of beside the store. |
| `--no-snapshot` | Take no snapshot. The upgrade is then not reversible. |
| `--vacuum` / `--vacuum=false` | Compact afterwards, or do not. Omit to be asked. On a store already upgraded it does nothing and says so; run `musefs vacuum`. |
| `--revalidate` / `--revalidate=false` | Revalidate afterwards, or do not. Omit to be asked. One that counts failures, or leaves a track not re-probed, makes `migrate` exit `2`; given again on an upgraded store, it runs while any track is still owed one; one that cannot run at all, because the tracks share no directory below `/`, or `--exclude` leaves out all of them, fails the command once the store is upgraded. |
| `--jobs N` | Probe worker threads for that revalidate. |
| `--exclude NAME\|PATH` | Leave a folder or file out of that revalidate, [as elsewhere](scanning.md#leaving-folders-out). Tracks in it stay owed one. Can be repeated. |

`--db`, `--yes` and `--jobs` also read `MUSEFS_DB`, `MUSEFS_YES` and
`MUSEFS_JOBS`, so a `MUSEFS_YES` set in an environment file, such as a systemd
`EnvironmentFile`, confirms the upgrade without asking. `--snapshot`,
`--repair`, `--no-snapshot`, `--vacuum` and `--revalidate` have no environment
form.

Running it against a store that is already current reports so and changes
nothing, so it is safe to put in a provisioning script ahead of `mount` — and
because only a major release can ever need it, that script will sit there doing
nothing for every upgrade in between.
