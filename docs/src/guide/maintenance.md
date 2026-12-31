# Maintenance

What to run, and when:

| What happened | Run |
| ------------- | --- |
| You added music | `musefs scan` ([Scanning](scanning.md)) |
| Files changed on disk: retagged, or encoded again | `musefs revalidate` |
| You moved or renamed files | `musefs scan` ([Moved and renamed files](moving-files.md)) |
| You deleted files | `musefs revalidate --prune` ([below](#deleting-the-tracks-of-files-that-are-gone)) |
| You moved the library to another drive or share | `musefs revalidate` ([why](storage.md#after-replacing-the-storage)) |
| You are about to prune, or to use `scan --force` | [Copy the store](#copying-the-store-first) |
| The store has become too large | `musefs vacuum` ([below](#compacting-the-store-musefs-vacuum)) |
| You upgraded from 1.x to 2.x | `musefs migrate` ([Upgrading the store](upgrading.md)) |

The [systemd timer](../integrations/systemd.md) runs `scan` and `revalidate` every day.

## Refreshing the store (`musefs revalidate`)

```bash
musefs revalidate /path/to/music --db library.db
```

This brings the store up to date with files that changed on disk. **It keeps the tags and art in the store**,
and deletes nothing unless you say `--prune`. It ignores files that are not in the store: those are for
`scan`.

Until it has run, musefs refuses to serve a file that changed, rather than put its metadata in front of the
wrong bytes.

At the end, each target gets a line:

```text
revalidated /path/to/music: 12 updated, 940 unchanged, 3 missing, 0 pruned, 1 failed in 3 seconds
```

**`missing`** counts the tracks whose file is gone, and that a prune has not deleted. The files can be deleted, on a
drive that is not connected, or moved: without a `scan` since, or
[not recognised by it](moving-files.md#if-a-track-was-left-behind). A file that goes while `revalidate` runs may count only the next time.
The count does not change the exit code, and nothing happens to the tracks until you [prune](#deleting-the-tracks-of-files-that-are-gone).

It exits with `2` if a file failed ([exit codes](troubleshooting.md#exit-codes)). `--jobs`,
`--follow-symlinks`, `--exclude`, `--quiet` and `--checksum` work as for [`scan`](scanning.md). If there is no
store at `--db`, it fails and makes none.

### What it reads again

It reads a file again if its size, times or inode differ from those in the store. An unchanged file is read
again if the store lacks something about it:

- the checksum that `--checksum` asks for;
- the structural blocks of a FLAC file;
- the inode, on a filesystem [where musefs records it](storage.md#how-musefs-tells-that-a-file-has-changed).
  After [`musefs migrate`](upgrading.md) that is every file there;
- the end of the audio, once, in a FLAC or Ogg file over 64 MiB. An earlier scan could store a large file
  with a lot of embedded art as shorter than it is, so that it was served cut short.

It refreshes where the audio is, the checksums, and the structural blocks of a FLAC. It also takes back what
a file says of its own pictures: their MIME type, dimensions, bit depth and number of colours, for a picture
that the file has with the same type and description. That restores what the upgrade to 2.0.0 could not carry
over ([#746](https://github.com/Sohex/musefs/issues/746)). A picture that another tool put there, or gave
another description, stays as it is.

### When to run it

After files in your library changed on disk. If you also moved or renamed files, **run `scan` first**, so that
their tracks follow them. It does not recognise every file, so
[see whether a track was left behind](moving-files.md) before you prune.

## Deleting the tracks of files that are gone

```bash
musefs revalidate /path/to/music --db library.db --prune --dry-run    # see what would go
musefs revalidate /path/to/music --db library.db --prune
```

**A pruned track takes the tags you edited with it.** So look first with `--dry-run`, and
[copy the store](#copying-the-store-first) if you are not sure.

`--prune` deletes, under the target:

- the tracks of files that are gone;
- the tracks of files that are there, but that this version
  [does not serve](scanning.md#files-musefs-does-not-serve), such as a chained Ogg that 1.3.0 stored. No scan
  can refresh those, and they fail every revalidate
  ([#747](https://github.com/Sohex/musefs/issues/747)). A file that does not parse, or cannot be read, keeps
  its track;
- art that nothing uses any more.

**It does not look for files that have moved.** One that was renamed since the last `scan` counts as gone
([#889](https://github.com/Sohex/musefs/issues/889)). It keeps the track only if it comes upon a file without one
[that may be it](#what-else-keeps-a-track), so scan first.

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

If a folder has since been replaced by a link, a file missing from where it leads needs
`--confirm` as well, since the link says nothing of the drive that the folder was on. And
a link in place of the file itself keeps the track, also if it leads nowhere: its drive
may be away. Remove the link if the file is gone for good.

This is clunky, and partly on purpose. Music collections overwhelmingly grow rather than shrink, so removing
something from the store is rare, and the rough edges help to make sure that it is always deliberate.

Tracks that were kept for want of a flag are counted by folder on stderr, with the flags that would delete
them, and the run exits with `2`:

```text
kept 212 track(s) whose files are gone, because /path/to/music/usb is empty, as when a drive is not mounted; if they were deleted for good, add --recursive --confirm
```

**Some systems remove a drive's folder when it is unplugged**, and that cannot be told from a folder you
deleted. With `--recursive`, make sure your drives are there, or name the folder above the deleted one as the
target instead of the whole library.

### Previewing a prune

`--dry-run` prints a line for each track, with the reason, and a summary. It writes nothing to the store:

```text
would prune /path/to/music/a.wav: unsupported WAV: RF64/BW64 (64-bit sizes)
would prune /path/to/music/b.flac: the file is gone
dry run of /path/to/music: 3 would be updated, 940 unchanged, 0 missing, 2 would be pruned, 1 failed in 2 seconds; nothing was written
```

- Give it the same `--recursive` and `--confirm` as the prune: it lists what they add.
- It reads the files that the prune would, so it takes about as long.
- It is refused where the prune would be, and exits with `2` where the prune would. A refused file is
  enough for that, and so is a track that is kept for want of a flag.
- `missing` counts those whose file is gone too, and that the prune would keep.
- `--quiet` leaves out only the summary.

After a prune that you did not preview, `-v` logs each track as it is deleted.

### Targets of a prune

- **A target without any of its files needs `--confirm`**, whatever is left there. Without it, that is an
  error: it exits with `1` and prunes nothing under that target. The other targets are still done.
- **A target that does not exist** stops the whole run: it exits with `1` and does nothing for the others
  either. It could be a drive inside one of them.
- **A target inside another** is done in one pass with it, and `revalidate` says so. The inner one keeps the
  protection of a target: if it is a folder and none of its stored files is there, its tracks are kept without
  `--confirm`. So if a drive can be offline and leave files in its folder, name it as well as the library
  around it.
- **A target that is a link** stands for the folder that it leads to when the command begins, also if the link
  is changed before its turn. If that folder itself, or a target inside it, has become a link by then, the
  command stops there and exits with `1`.
- **What counts as there.** A file that musefs cannot look at, because of its folder's permissions for example,
  does not count. Neither does a folder or a link that has taken its name, or a file behind a link that has
  taken its folder's. Its own track is never deleted.
- **Files behind symlinks.** Tracks are stored under the path that a link resolves to. So
  `revalidate --prune /music --follow-symlinks` never prunes a track whose file is in `/nas/…`, even once that
  file is gone. Run `revalidate --prune` on the folder that the files are really in.
- **[`--exclude`](scanning.md#leaving-folders-out)** leaves a folder out of it all. Its tracks are neither
  updated nor pruned, whatever became of their files, and with whichever flags.

### What else keeps a track

A prune can run beside scans and plugins. Before it deletes a track it looks at the file once more, while
nothing else can write to the store. It keeps the track if:

- the file is back;
- the track has been tagged, scanned or given another file since the prune of that target began;
- a folder above the file has become a link, unless you said `--confirm`;
- another track's file has turned out [to be the missing one](moving-files.md#files-that-took-each-others-names), or
  cannot be read and [may be it](moving-files.md#if-one-of-them-cannot-be-read);
- a file under the target that has no track may be the missing one: it has the same size, and the same modification time
  or inode ([#987](https://github.com/Sohex/musefs/issues/987)). Run `scan`, and
  [see that the track moved along](moving-files.md#if-a-track-was-left-behind) before you prune again. Once the file has
  a track, its own or a new one, the old one is no longer kept. If no scan can read that file, delete it or
  [leave it out](scanning.md#leaving-folders-out) with `--exclude` to have the track pruned. For a hard link that you
  renamed, scan without `--follow-symlinks`: with it, a scan [takes all names of a file for one](scanning.md#symlinks).

The last of these does not change the exit code, and the other tracks are pruned as usual.

It deletes nothing at all in a run in which another file changed while it was read, or could not be read at
first: that one may be the missing file. Run it again.

So a prune does not have to wait for other programs, with one rare exception: an M4A that already has a track,
and that a program is writing again in place. If the prune comes while that write is paused, or after it broke off,
and part of the file's index is still zeros, the file can look like
[a kind that musefs does not serve](scanning.md#files-musefs-does-not-serve). Its track is then deleted, with the
tags you edited. New files have no track to lose, and one that is only cut short keeps its track. If you are
replacing M4As that you have scanned, let that finish before you prune.

<a id="files-that-took-each-others-names"></a>

## Copying the store first

The tags you edited are only in the store, and `revalidate --prune` and `scan --force` can remove
them. To be able to go back, make a copy first, with the `sqlite3` program:

```bash
sqlite3 -readonly library.db ".backup 'library.db.bak'"
```

This is safe while musefs or a plugin uses the store, and it replaces an older copy of that name.
Leave `-readonly` in: without it, if there is no store at that path, `sqlite3` makes an empty one and
puts that in place of your copy. A plain `cp` is not safe while something uses the store: the last
changes can be in `library.db-wal`, and are missing from the copy.

To go back:

1. Unmount, and stop everything else that uses the store. If you use the timer for the daily scan,
   stop it as well, since its next run can replace the copy:
   `systemctl --user stop musefs-scan.timer musefs-scan.service`
2. Delete `library.db-wal` and `library.db-shm`, if they are there.
3. Copy `library.db.bak` over `library.db`.
4. Mount again. Start the timer again if you stopped it: `systemctl --user start musefs-scan.timer`

[`migrate`](upgrading.md#the-snapshot) makes a copy by itself. The systemd unit for the daily scan has
[a line for it](../integrations/systemd.md#copying-the-store-first) that you can turn on.

## Compacting the store (`musefs vacuum`)

The store does not shrink by itself. What is deleted, such as tracks, or art that nothing uses any more, leaves
free space in the file, and so does an upgrade. Pictures are kept in the store, up to about 16 MiB each, so this
can be a lot if you change art often.

`musefs vacuum` compacts the store and reports how much it reclaimed:

```bash
musefs vacuum --db library.db        # or: MUSEFS_DB=library.db musefs vacuum
```

```text
vacuumed library.db: 412.7 MiB → 318.2 MiB (reclaimed 94.5 MiB)
```

**Unmount first**, and stop any scan. If anything else has the store open, even a mount that is idle, `vacuum`
refuses before it changes anything:

```text
musefs: the store is in use — unmount the filesystem or stop any scan before vacuuming: <SQLite error>
```

It needs free space of about twice the size of the store: once in SQLite's temporary directory (the first of
`SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`, `/usr/tmp` and `/tmp` that it can write to), and once beside the store.
Running it on a store that is compact already does no harm, and says `(already compact)`.

## Upgrading the store (`musefs migrate`)

<a id="rows-the-new-schema-refuses"></a><a id="the-snapshot"></a><a id="disk-space"></a>

Only a new major version of musefs can need this, as 2.0.0 does. Unmount, and run:

```bash
musefs migrate --db library.db
```

It says what it is about to do, asks, and makes a copy of the store first. [Upgrading the store](upgrading.md)
has the steps, the space it needs, and what to do if it refuses.
