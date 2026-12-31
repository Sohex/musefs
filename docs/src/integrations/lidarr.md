# lidarr-musefs

A [Lidarr](https://lidarr.audio/) integration that syncs Lidarr's metadata
into a [musefs](../introduction.md) SQLite store, so a live musefs mount shows a
re-tagged view of your library without Lidarr ever copying, moving, or
rewriting backing audio bytes.

Lidarr stays the downloader, matcher, and metadata source; its destination
tree becomes a placeholder of symlinks that exists only so Lidarr can track
files. Point Navidrome, Plex, Jellyfin, or other consumers at the musefs
mount instead.

## How it fits together

The package installs two console scripts that plug into Lidarr's hooks:

- **`musefs-lidarr-import`** (Import Using Script) — replaces Lidarr's own
  copy/move when it imports a download: it creates the destination entry as a
  **symlink** (or hardlink) to the downloaded file and **fails closed** — it
  never falls back to copying bytes.
- **`musefs-lidarr-sync`** (Custom Script notification) — fires after an
  import or rename: it queries Lidarr's API for the affected tracks' metadata
  (title, artist/albumartist, album, track/disc numbers, release date,
  MusicBrainz ids, genres) plus each album's cover art, runs `musefs scan` on
  the files to create the track rows they lack (the structural columns only
  musefs can compute) and `musefs revalidate` to re-probe any that were
  replaced, and writes the tags and art into the store. Transient
  API failures (network errors, timeouts, 5xx) are retried with backoff so a
  blip or a Lidarr restart mid-import doesn't silently drop the sync.

musefs's auto-refresh surfaces each sync at the mount with no remount. Both
scripts build on the shared [`python-musefs`](python-musefs.md)
store-contract library.

## Install

Install the package — with its `python-musefs` dependency — into the
environment Lidarr uses to run custom scripts, so both scripts are on
Lidarr's `PATH`:

```bash
pip install lidarr-musefs
```

This pulls in the shared [`python-musefs`](python-musefs.md) dependency
from PyPI automatically. To install from a checkout instead (e.g. for
development), install both editable so imports resolve to the local source:

```bash
pip install -e contrib/python-musefs
pip install -e contrib/lidarr
```

You also need the `musefs` binary reachable by the sync script (see
`MUSEFS_BIN` below) and a musefs store/mount of your own — see the
[quick start](../guide/quick-start.md).

## Required Lidarr settings

- Settings -> Media Management -> Import Using Script: enabled.
- Import Script Path: `musefs-lidarr-import`.
- Metadata Provider -> Write Audio Tags: `Never`.
- File Date: `None`.
- Linux permission management: disabled.

Do not rely on Lidarr's built-in "Use Hardlinks instead of Copy" for this
workflow. Lidarr uses a hardlink-or-copy transfer mode internally, so a hardlink
failure can copy bytes. `musefs-lidarr-import` creates the destination entry
itself and fails closed.

`musefs-lidarr-sync --doctor` verifies these settings over the API (see
[Doctor](#doctor)).

## Lidarr Custom Script

Configure a Custom Script notification (Settings -> Connect):

- On Release Import: enabled.
- On Rename: enabled.
- On Album Delete: enabled.
- On Artist Delete: enabled.
- Path: `musefs-lidarr-sync`.

Test events exit successfully without touching files or the database.
`TrackRetag` events are skipped with a warning because they fire after Lidarr
writes tags.

## Environment

Set these where Lidarr finds them when it starts its scripts:

```bash
MUSEFS_DB=/path/to/musefs.db
MUSEFS_LIDARR_URL=http://localhost:8686
MUSEFS_LIDARR_API_KEY=your-api-key
```

| Variable | Default | What it is |
| -------- | ------- | ---------- |
| `MUSEFS_DB` | — | The musefs store. Required. |
| `MUSEFS_LIDARR_URL` | — | Where Lidarr is. Required. |
| `MUSEFS_LIDARR_API_KEY` | — | Lidarr's API key. Required. It is left out of logs and errors. |
| `MUSEFS_BIN` | `musefs` | The musefs program, with its full path if it is not on `PATH` |
| `MUSEFS_LIDARR_AUTOSCAN` | `1` | Run `musefs scan` and `musefs revalidate` before each sync |
| `MUSEFS_LIDARR_TAGS` | `keep` | `replace` overwrites [what other tools have changed](#together-with-beets-or-another-tool) |
| `MUSEFS_LIDARR_LINK_MODE` | `symlink` | `hardlink`, if symlinks do not suit you |

`MUSEFS_DB` and `MUSEFS_BIN` can begin with `~`: the home folder of the user that Lidarr runs as.

In `hardlink` mode the import fails if a symlink to the download is still at the
destination, as when Lidarr has no record of it: the library's file would be gone once the
download is deleted. Delete the symlink, which leaves the download as it is, and import
again.

## Doctor

To verify your Lidarr settings are musefs-safe:

```bash
musefs-lidarr-sync --doctor
```

The doctor checks Lidarr's API for:

- `writeAudioTags = no`
- `fileDate = none`
- `setPermissionsLinux = false`

If `MUSEFS_LIDARR_URL` and `MUSEFS_LIDARR_API_KEY` are not configured, `doctor`
and sync fail because the integration cannot verify safe settings or build
complete per-track metadata.

`--doctor` is a **runtime / post-deploy** check, not an offline one: it makes a
live Lidarr API call, so it needs `MUSEFS_LIDARR_URL` + `MUSEFS_LIDARR_API_KEY`
and a reachable Lidarr instance. Run it after deployment, not at container
**build** time — offline it fails with connection-refused even when the
toolchain itself is wired up correctly. There is no offline "are the binary and
plugins installed/wired" check; to confirm installation at build time, test that
the `musefs-lidarr-import` / `musefs-lidarr-sync` scripts and the `musefs`
binary are importable/on `PATH`.

## Try it

1. Import a small album. Lidarr's library should then have symlinks to the downloaded files.
2. Mount: `mkdir -p /tmp/mnt`, and then `musefs mount /tmp/mnt --db "$MUSEFS_DB"`.
3. The album should be there with Lidarr's tags, and the downloaded files as they were.

If you have music in Lidarr already, go on with [Manual backfill](#manual-backfill), or with
[Migrating an existing Lidarr library](#migrating-an-existing-lidarr-library).

## Manual backfill

To sync every track file Lidarr already knows about (e.g. on first setup):

```bash
musefs-lidarr-sync --all
```

Manual backfill requires `MUSEFS_LIDARR_URL` and `MUSEFS_LIDARR_API_KEY`. It
runs the doctor preflight first (skip with `--skip-lidarr-preflight`), then
syncs one artist after another, and says every 25 artists how far it is. On a
local disk 10,000 files took 24 seconds, besides the time Lidarr takes to answer,
and 33 if they were in the store before the plugin first ran.
On a network disk, reading each file for the first time takes most of it.

If an artist fails, it is named, the others are still synced, and the exit code
is 1. After three in a row it gives up, since then it is Lidarr, the store or
`musefs` that does not work. What was synced stays, and you can run it again.
An artist or album that is deleted in Lidarr meanwhile is no failure, nor is a file
that is not there, cannot be read, or that musefs refuses: it is named and skipped, and what
the store has of it stays as it is. Sync again once it can be read. With `MUSEFS_LIDARR_AUTOSCAN=0` the sync does not look, and writes the tags
of every file that has a track.

Imports can go on meanwhile. Their syncs get their turn after the artist that is
being synced; see [One sync at a time](#one-sync-at-a-time).

## One sync at a time

A sync asks Lidarr for its data and then writes it. Were two to overlap, the one
that asked first could write last, and put the tags from before an upgrade on the
new file. So each takes a lock on the store before it asks Lidarr anything, and
the next waits until it is done. While it waits it says so.

- A sync that waits for 30 minutes gives up, with a message and exit code 1. Run
  `musefs-lidarr-sync --all` to make up for it.
- The lock is on two small files beside the store, `musefs.db.lidarr-lock` and
  `musefs.db.lidarr-queue`. They stay there. That is no sign of a sync that hangs:
  the lock itself goes with the process, however that ends. Do not delete them
  while a sync runs.
- The user that runs the sync has to be able to create them in the store's folder,
  or to read them once they are there.
- The lock holds between processes on one machine, containers included. Do not run
  syncs of one store from two machines. SQLite does not support that for the store
  either.

## Together with beets or another tool

You can have Lidarr bring music in, and curate it with another tool afterwards. Once
that tool has changed a track's tags or pictures in the store, syncs leave the track
as it is, and say how many they left. To tell, the plugin notes on each track what it
last wrote.

- **An upgrade or a rename** takes the changed tags and pictures along to the new file,
  as long as that has the same tracks as the old one. A track that had no pictures has none
  afterwards, whatever Lidarr has as the cover. If it does not, as when one file
  for a whole album becomes a file for each track, the old track stays in the store
  beside the new ones, and the sync names it. ReplayGain values come along too, though
  they were measured on the old file: have your tool measure again.
  The same track is the one with the same id on its release. If Lidarr has another release
  of the album by then, it is the one with the same recording. Where an album has a
  recording more than once, that does not tell them apart, and the old track stays.
- **A track the plugin has not written yet**, a new one included, is compared with a fresh
  scan of its file. If its tags and pictures are those of the file, or Lidarr's, nobody has
  changed it, and it gets Lidarr's. That needs the `musefs` binary, also with
  `MUSEFS_LIDARR_AUTOSCAN=0`. Without it, such tracks are left alone.
- **A track that a plugin before 2.0.0 wrote** has no such note. It gets Lidarr's tags if its
  tags are what Lidarr had written, and its picture is Lidarr's cover or the file's own. If
  not, it is left alone.

To have Lidarr's tags win always, set `MUSEFS_LIDARR_TAGS=replace`. To do so once, for
everything:

```bash
MUSEFS_LIDARR_TAGS=replace musefs-lidarr-sync --all
```

### When you delete in Lidarr

Lidarr asks whether to delete the files too.

- **If you keep them**, the tracks stay in the store, with their tags. So you can stop
  following an album in Lidarr and go on listening to it. To drop them later, delete the
  files and run `musefs revalidate <folder> --prune --db <store>`, with the folder they were
  in. With hard links that is the library's. With symlinks it is that of the downloads,
  which are the files to delete then: the store does not have the links. See
  [What a prune keeps](../guide/maintenance.md#what-a-prune-keeps) for `--recursive` and `--confirm`, which it takes if
  a whole folder is gone or the folder is empty.
- **If you delete them**, the tracks that the plugin wrote go from the store, those that
  another tool has changed since among them. With symlinks, Lidarr deletes only the links:
  the downloads stay, and a `musefs scan` of their folder adds them again, with the tags in
  the files. A track whose download another album in Lidarr uses too stays
  ([Files that several albums use](#files-that-several-albums-use)).

## Tags it writes

A sync gives a track these text tags in place of the ones it has, unless
[another tool has changed them](#together-with-beets-or-another-tool). A field Lidarr has
no value for is left out.

| Tag | From Lidarr |
| --- | ----------- |
| `title` | track title |
| `tracknumber`, `discnumber` | track number, medium number |
| `artist`, `albumartist` | artist name, the same in both |
| `album`, `date` | album title, release date |
| `genre` | the album's genres, then the artist's |
| `musicbrainz_trackid` | the recording |
| `musicbrainz_releasetrackid` | the track on that release |
| `musicbrainz_albumid` | the release Lidarr has selected for the album |
| `musicbrainz_releasegroupid` | the release group, which is what Lidarr calls an album |
| `musicbrainz_artistid` | the artist |
| `musefs_lidarr_managed` | three values or more; see [The ownership marker](#the-ownership-marker) |

The MusicBrainz tags have the names Picard and beets use, where
`musicbrainz_trackid` is the recording and not the track.

### MusicBrainz ids changed in 2.0.0

Earlier versions wrote three of these ids under the wrong names:

| Tag | Before 2.0.0 | From 2.0.0 |
| --- | ------------ | ---------- |
| `musicbrainz_trackid` | release track | recording |
| `musicbrainz_releasetrackid` | recording | release track |
| `musicbrainz_albumid` | release group | release |
| `musicbrainz_releasegroupid` | not written | release group |

A track keeps the old values, and the mount serves them, until it is next synced.
To correct everything at once, run this after upgrading both musefs and the
plugin:

```bash
musefs-lidarr-sync --all
```

A track whose tags are not as the plugin wrote them, or as Lidarr has them by now, or that
has a picture that is neither Lidarr's cover nor the file's own, is left as it is, and the sync says how many there are. If no other tool edits these tracks,
run it with `MUSEFS_LIDARR_TAGS=replace` to correct those too.

If your mount's `--template`, or anything that reads the served files, uses one of
these tags, expect its value to change. Files on disk are not touched.

## Migrating an existing Lidarr library

The forward path above (new import → import script symlink → sync) works
cleanly on a fresh import. Re-homing a **pre-existing** Lidarr library onto the
musefs symlink tree runs into several Lidarr behaviors; this is the working
order (observed on Lidarr v1, lsio image). None of it is a musefs bug — these
are Lidarr quirks an integrator only hits here.

1. **Reassign the artists to the new (musefs) root folder.**
2. **Clear the stale trackfile records before re-importing.** If the artists'
   existing trackfiles still reference the *old* root, re-import fails with
   `NotParentException` (`/old/root/... is not a child of /new/root`) —
   Lidarr's `RemoveExistingTrackFiles` chokes computing the relative path.
   Delete the stale trackfile records first.
   - **The empty-root deletion guard:** Lidarr blocks trackfile deletion while
     the new root folder is empty ("Artist's root folder is empty", a
     mass-deletion safety guard) — a chicken-and-egg with the symlinks not
     existing yet. Drop a placeholder file in the root until the first symlinks
     land, then remove it.
   - **Batch the bulk delete:** `DELETE /api/v1/trackfile/bulk` returns 500 on
     large batches (~200 ids); send ~25 ids per call.
3. **Re-import.** The import script creates the destination symlinks.
4. **Backfill the store:** `musefs-lidarr-sync --all`.

Point `musefs scan` at the **backing directory, not the symlink tree.** The
default (`--follow-symlinks` off) is exactly right here: the store should key
off the real files, while Lidarr's symlink tree is just its own tracking view.

## Notes

### Tags and pictures

- **Binary tags** that the scan stored always survive a sync — see the
  [external-writer contract](../architecture/store.md#the-external-writer-contract).
- **Cover art:** each album's Lidarr cover is fetched and written as the front
  cover, replacing the art of each track whose tags the sync writes (an over-cap or
  unreachable cover is skipped, leaving any scanner-ingested art in place, and the sync
  names the album and the reason).
- **Schema version:** the sync refuses to run if the DB's `user_version`
  differs from the version it targets. The message says which side is behind:
  upgrade the plugin for a store newer than it, or run [`musefs migrate`](../guide/upgrading.md) for an
  older one.

### When Lidarr upgrades a file

**An upgrade replaces the old track.** With symlinks the upgrade is a new
download with a track of its own, so the sync removes the old download's: a row
this plugin wrote, for the same album, that is not a file Lidarr has now, and
whose tracks are all on files it does have.

The mount has to be able to open those
files, and their rows in the store have to be of those tracks: an upgrade to one that
musefs refuses leaves the old track. The download itself is not touched, but a later
`musefs scan` over the downloads directory adds it back as a
track of its own if it is still there.

With hardlinks an upgrade that keeps the file's
name also keeps its track. One that changes it, as from MP3 to FLAC, gets a track of
its own, and the old one is removed as above.

### When Lidarr renames a file

This matters with hard links only: the destination entry is
then the path the store holds. The scan usually recognises the file and moves its row
along. If it did not, the sync removes the row of the old path, if the plugin wrote it,
its file is gone, and the new path has a row of the same track that the mount can open. If
the path has another track by then, the old row stays, and the sync names it. With symlinks the
stored path is the downloaded file, which a rename does not move.

### When Lidarr deletes an album or artist

When you delete an
album or artist [with its files](#when-you-delete-in-lidarr), the sync removes the
matching store rows (`musicbrainz_releasegroupid` / `musicbrainz_artistid`) so the mount
stops presenting them. The backing audio is never touched.

If the album or artist has been
added again by then, the files that Lidarr has now keep theirs. For that the sync asks
Lidarr. If it gets no answer, it removes nothing, and the exit code is 1. Without
`MUSEFS_LIDARR_URL` and `MUSEFS_LIDARR_API_KEY` it cannot ask, and removes them all. A delete event for a
release with no MusicBrainz id cannot be mapped and is logged and skipped.

### When you delete a finished download

That tells the sync nothing. With hardlinks the
mount goes on serving the library's copy. With symlinks the audio itself is
gone, and `musefs revalidate --prune` drops its track, with `--recursive` if the
download's folder went with it.

### Files that several albums use

**A download that several albums use keeps its track** until none of them does. That can
happen with symlinks. The store has one track for it, with the tags of the album that was
synced last, or those another tool gave it. Each track notes which albums use its file.
An upgrade of one album, or deleting it, takes only that album off the note. The track gets
another album's tags with the next sync of that. A sync can only know of an album that was
synced since it got the file, and `--all` asks Lidarr for the files of the others as well.

What another tool has changed on the track goes to one new file: that of the last album to
leave the download. The other albums' new files get Lidarr's tags.

An album that goes from Lidarr with its files kept stays on the note, and so does one
that goes while the sync script is not run. The track then stays too.

**A path that two of Lidarr's track files share** is skipped, and both are named,
since there is no telling whose tags it should have. This happens with symlinks if
one download was imported twice. If the two are of different artists, `--all` leaves
it to the first, and names the other.

### One Lidarr to a store

Two that share a store and have the same album would
remove each other's tracks, on an upgrade as on an album delete. Give each its own
store. If you need two to share one,
[open an issue](https://github.com/Sohex/musefs/issues) and support for it can be
added.

### The ownership marker

Every track the sync writes is stamped with a
`musefs_lidarr_managed=1` tag, and the sync only removes rows carrying that
marker.

Without the marker, a `musicbrainz_releasegroupid` the *scanner* seeded from a file's
own native tags is indistinguishable from one Lidarr wrote, so an unrelated
Lidarr delete could drop an unmanaged track's metadata. The marker is a normal
text tag, so it **does appear in served files** (e.g. as a
`MUSEFS_LIDARR_MANAGED` Vorbis comment / a `TXXX` frame / an iTunes freeform
atom). Neither a scan nor the Picard plugin stores it, so a file copied out of the mount and scanned
is not taken for one of the plugin's. A track imported under an older plugin version (before the marker
existed) is treated as unmanaged and is left in place on delete — re-sync it to
stamp the marker.

**What is in it.** The tag has a second value, with how many of Lidarr's tracks the file has and a
digest of the tags and pictures as written, and one of what the store says of the pictures
(MIME type, size, depth and colours). Then there is one for each album that uses the file,
with the MusicBrainz ids of the album, its artist and those tracks, and whether it has left
the file.

## Tests

A fast smoke (real Lidarr exec path + mocked API) gates PRs,
and a full real-instance download-client import e2e gates the Python
releases — see
[the Python plugins guide](../contributing/plugins.md#python-plugins-contrib).

```bash
cd contrib/lidarr
python -m venv .venv && source .venv/bin/activate
pip install -e ../python-musefs    # shared library (editable, from the working tree)
pip install -e ".[test]"

python -m pytest                   # unit + integration + the binary gate
python -m pytest -m musefs_bin     # just the gate vs the real `musefs` binary
```

The `musefs_bin` gate shells out to the real `musefs` binary, so build it first
from the repo root (`cargo build`) — it warns if the binary is older than the
Rust sources. It **runs by default**: it is the only tier that sees the real
schema rather than a fixture's, so a store-shape change breaks it and nothing
else. Where the binary or `ffmpeg` is absent it skips cleanly, so a Rust
toolchain is not required to work on the plugin.
