# Moved and renamed files

You can move and rename the files of your library, and keep the tags and art you edited in the store. In
short:

1. Before you move anything, make sure that every track has a fingerprint. It does if you scanned with the
   default settings. After an [upgrade from 1.x](upgrading.md), run `musefs revalidate` once first.
2. Move or rename the files.
3. Run `musefs scan` on the new places. The tracks of files that it recognises go along with them.
4. See what a prune would delete, with `--prune --dry-run`. A file that you moved should not be there.
5. If only files that are gone for good are listed, run
   [`musefs revalidate --prune`](maintenance.md#deleting-the-tracks-of-files-that-are-gone).

```bash
musefs scan ~/Music --db library.db
musefs revalidate ~/Music --db library.db --prune --dry-run   # see what would go
musefs revalidate ~/Music --db library.db --prune
```

## Before you prune

**Do not prune before the scan.** To a prune, a file that moved since the last scan is a file that is gone, and
its track goes with the tags you gave it.

**The scan does not say which files it recognised**, and it succeeds if it recognised none. The dry run shows it. If
the old path of a file that you moved is there, its track did not go along:

```text
would prune /home/me/Music/old name.flac: the file is gone
```

Its edited tags are still in the store, on that old track, and a second track has the new path. To bring them together:

1. Move the file back to its old path.
2. Run `musefs revalidate ~/Music --db library.db --prune --dry-run`. Now only the new path should be listed. If so, run
   it without `--dry-run`. That deletes the second track, and gives the first one a fingerprint.
3. Move the file again, and run `musefs scan`.

That is for a file that was scanned with `--checksum=none`. One that was rewritten as well is refused in step 2, with
`another-track`, and nothing is deleted. Edit its new track instead, and prune the old one after that.

## What is not recognised

- **A file that was moved and also rewritten**, even if a tagger wrote the same tags, only in other bytes.
  It gets a new track without the tags you edited, and a prune deletes the old one. So scan between moving
  files and saving them in a tagger.
- **A file scanned with `--checksum=none`.** It has no fingerprint, and once it has moved nothing can give
  it one: `revalidate` ignores files at new paths, and the old one is gone. Run a `musefs revalidate` with
  the default `--checksum` *before* moving the files, while each track still points at its file.
- **A file that several missing tracks match.** Only a unique match is moved.
- **A file whose size, times or inode have changed** since the scan read it. It gets a track of its own.

## Copies

A row moves only while its old file is gone, and the scan looks again just before it moves the row. A copy
of a file that is still there gets a track of its own.

**If the original's drive is offline when you scan the copy, musefs cannot tell that from a move**: the
track goes to the copy, with the tags you edited. Once the drive is back, a scan gives the original a new
track, with the tags in the file. Bring the drive back before you scan if the original is to keep its tags.

## Files that took each other's names

If two files swap names, or you renumber an album, the tags stay with the names. `revalidate` does not
accept a file for a track if it can tell that it is another song
([#890](https://github.com/Sohex/musefs/issues/890)). It names both files, leaves the track
as it was, and exits `2`:

```text
skipping /path/to/music/02.flac: it is now what the track of /path/to/music/01.flac had
```

Such a track does not play, as a rule, until you do one of these:

- Put the files back under the names they had, and run `revalidate`.
- Run `musefs scan --force` on the folder. It takes the tags from the files, and replaces the ones you
  edited.

To rename such files and keep your edits, do it in two steps: move them to a new folder and run `scan`,
and then to where they belong and run it again. That also works after they were renamed, if there has
been no `scan` since.

musefs can tell only by the fingerprints that it has stored. A file that was also retagged, or a song
that it has never seen, is a new version of the file that was there. So is anything that was scanned
with `--checksum=none`. And run `scan` before `revalidate`, so that it knows the files under new names.
If two tracks have identical files and you replace one of them, that one is refused too. The same goes
for both, if you change them alike and their files are targets of their own, as when a plugin updates one
file at a time. A `revalidate` of the folder with both in it then updates them.

## How a moved file is recognised

For each file that is not in the store, the scan looks for a track with the same fingerprint whose old path
is gone. If there is exactly one, that track gets the new path. Its id, tags and art stay.

Two flags control this. The defaults suit most libraries.

### `--checksum`: what a scan computes

Also `MUSEFS_CHECKSUM`.

| Value | What is stored | Use it |
| ----- | -------------- | ------ |
| `fingerprint` (default) | A cheap fingerprint of each file | For everyday use |
| `full` | The fingerprint, and a SHA-256 of the whole file | If you want moves confirmed beyond doubt, or an identity of each file's contents. It reads every byte. |
| `none` | Nothing | If you never move files |

The **fingerprint** covers the bytes that the tags and art are in, where the audio is, and three samples of
the audio, from its start, middle and end
([exactly what](../architecture/store.md#fingerprints-and-hashes)). It adds at most 24 KiB of reads
per file. It is a heuristic: two files that agree on every sample and differ only between them have
the same one.

With `full`, a file that cannot be hashed **fails**, under `checksum-failed`. It is not stored with less.

### `--match`: how a match is confirmed

Also `MUSEFS_MATCH`.

| Value | What it takes to move a track |
| ----- | ----------------------------- |
| `auto` (default) | The full hash, if the track has one stored. Otherwise the fingerprint. |
| `fast` | The fingerprint is always enough. The whole file is never read. |
| `strict` | The full hash. If the track has none stored, the file gets a new track instead. |

### When a full hash is kept

A stored full hash always describes the file as it is now:

- A pass that computes none clears it if the file changed, as a `revalidate` with the default
  `--checksum` does, or a `--match=fast` move. `revalidate --checksum=full` restores it.
- A pass over a file that has not changed keeps it, so a cheap pass never undoes an expensive one.
- A `chmod` counts as a change here: it moves the file's ctime, and a fingerprint is not enough to stand in
  for a full hash. For the same reason, a file whose ctime moved and that gets its first full hash gets a
  new mtime in the mount, once, even if a `chmod` was all it was.

**`--checksum=full` is no check for bytes that went bad on the disk.** `revalidate` does not read a file
again that has the size, mtime, ctime and inode it had and all the checksums asked for.

## After an upgrade from 1.x

`musefs migrate` clears every stored fingerprint and full hash: a fingerprint now includes sampled audio,
and a full hash from 1.x can be of bytes that the file no longer has
([#689](https://github.com/Sohex/musefs/issues/689)). Until they are computed again, moved files are not
recognised.

- **Run `musefs revalidate` before you move any files.** It computes the fingerprints, with no flag needed.
  A plain `scan` does not, since it leaves tracks in the store alone. `mount`, `scan` and `revalidate` each
  print a warning with the number of tracks still waiting.
- **If you use full hashes**, run `musefs revalidate --checksum=full`. Until then `--match=auto` goes by the
  fingerprint alone, and `--match=strict` moves nothing.
