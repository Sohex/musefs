# Moved and renamed files

You can move and rename the files of your library, and keep the tags and art you edited in the store. In
short:

1. Before you move anything, make sure that every track has a fingerprint. It does if you scanned with the
   default settings, and `MUSEFS_CHECKSUM` is not set to `none`. After an [upgrade from 1.x](upgrading.md), run `musefs revalidate` once first.
2. Move or rename the files.
3. Run `musefs scan` on the new places. The tracks of files that it recognises go along with them. If you want a link at
   an old path, make it after this scan.
4. See whether a track was left behind, with `--prune --recursive --dry-run`. It writes nothing. If it ends with
   `0 missing, 0 would be pruned`, you are done, unless
   [something else is at an old path now](#if-something-else-is-at-the-old-path).

```bash
musefs scan ~/Music --db library.db
musefs revalidate ~/Music --db library.db --prune --recursive --dry-run   # was a track left behind?
```

## If a track was left behind

The scan says how many files `moved`:

```text
scanned /home/me/Music: 1 added, 11 moved, 12000 already present, skipped 310, failed 0 in 41 seconds
```

If that is fewer than you moved, some were not recognised, and were added as new ones. The number alone does not prove
that all went along, since it counts every file that was found elsewhere. The dry run lists the
tracks whose file is gone:

```text
would prune /home/me/Music/old name.flac: the file is gone
```

If the old path of a file that you moved is there, its track did not go along. The tags you edited are still in the
store, on that track. **Do not prune until you have
[brought the two together](#bringing-a-track-and-its-file-together-again)**, or they are deleted.

A track can also be kept for a file that has none yet:

```text
kept /home/me/Music/old name.flac: it may be /home/me/Music/new name.flac now, which has no track; run `musefs scan`
```

Then there was no scan since the move, or it could not read that file. See to that, and scan. If the file counts as
`added` and not as `moved`, its track did not go along. The next prune would then delete the old one.

A folder that is empty now is not listed file by file: its tracks count as `missing`, and the dry run says
`kept … because … is empty` ([why](maintenance.md#what-a-prune-keeps)). Delete the folder if you emptied it yourself,
and look again.

If only files that are gone for good are listed, you can
[delete their tracks](maintenance.md#deleting-the-tracks-of-files-that-are-gone). **Never prune before the scan**: to a
prune, a file that moved since the last scan is a file that is gone. It keeps the track only if the file still has its
size, and its modification time or inode.

### If something else is at the old path

Then the old path is not gone. The scan does not take the file for a moved one, and the dry run does not list its track.

- **A link**, to the new place or to nowhere, in place of the file or of a folder above it: remove the link, and look
  again with the dry run. If the old path is listed now,
  [bring the two together](#bringing-a-track-and-its-file-together-again), and make the link after that.
- **Another file**: see [Files that took each other's names](#files-that-took-each-others-names).

### Bringing a track and its file together again

[Copy the store first](maintenance.md#copying-the-store-first). Then:

1. Move the files back to their old paths, and scan. This also takes back the tracks that did go along:

   ```bash
   musefs scan ~/Music --db library.db --checksum=full
   ```

2. See what a prune would delete now. It should be only the *new* paths, and files that are gone for good:

   ```bash
   musefs revalidate ~/Music --db library.db --checksum=full --prune --recursive --dry-run
   ```

   If it says `kept … because … is empty`, moving the files back has emptied their new folder. Delete that folder, and
   look again. Otherwise the second tracks stay, and step 4 does not work.

3. If only those are listed, run that again without `--dry-run`. It deletes the second tracks, and gives the old ones
   what they are recognised by.
4. Move the files again, and scan as in step 1. They should count as `moved` now.
   If several files are identical, move and scan them one at a time: a file that two missing tracks match is not
   recognised.

**Give `--checksum=full` each time.** Without it, a `MUSEFS_CHECKSUM=none` that is set somewhere goes on applying, and the
file is not recognised this time either. With `full` it works under `MUSEFS_MATCH=strict` too. It reads every file whole,
so for a large library name a smaller folder that has both the old and the new paths in it.

**If a file was also rewritten**, by a tagger for example, it depends on the fingerprints. If the old or the new track has
none, the steps work as above. If both have one, step 2 skips the file as `another-track`, and nothing is deleted. Then
move the file to its new path again, and scan. Make your edits again on the new track. After that, the old one can go
with a prune: see first what it would delete.

## What is not recognised

- **A file that was moved and also rewritten**, even if a tagger wrote the same tags, only in other bytes.
  It gets a new track without the tags you edited, and a prune deletes the old one. So scan between moving
  files and saving them in a tagger.
- **A file scanned with `--checksum=none`**, or with `MUSEFS_CHECKSUM=none` set, be it before the move or after. A
  track without a fingerprint cannot get one while its file is elsewhere. Run
  `musefs revalidate --checksum=fingerprint` *before* moving the files, and scan with the same flag afterwards.
- **A file that several missing tracks match.** Only a unique match is moved.
- **A file that left something at its old path**, such as [a link to the new place](#if-something-else-is-at-the-old-path).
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

### If one of them cannot be read

`revalidate` cannot tell which song is in a file that it cannot read. It goes by the size, and the modification time or
inode: if they are those of another track's file, it leaves that other track as it is
([#935](https://github.com/Sohex/musefs/issues/935)). It cannot tell if the file that was there before had the same size
and modification time.

```text
skipping /path/to/music/01.flac: what its track had may be /path/to/music/02.flac now, which cannot be read; it goes by the size and times, so this is not certain
```

Make the file readable, and run `revalidate` again. The fingerprints then tell whether that is so. If the other track
has none, as after `--checksum=none`, they cannot, and the file is accepted as a new version of the one that was there.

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
