# Python packages changelog

Changelog for the musefs `contrib/` Python packages — `python-musefs`,
`beets-musefs`, `lidarr-musefs`, and the (unpublished) Picard plugin. These
share a single version, released on `py-v*` tags and decoupled from the Rust
crate version tracked in the [root CHANGELOG](../CHANGELOG.md).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and these packages adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **`beet musefs` no longer adds files that beets does not know**
  (musefs [#989](https://github.com/Sohex/musefs/issues/989)). Without a query, it scanned all of beets' `directory`, so
  albums that were not imported yet, or were skipped, showed up in the mount. Now it takes the files of beets' items, as it
  does with a query and after an import. What was added before stays, and `musefs scan` adds such files if you want them
  ([more](https://sohex.github.io/musefs/release-notes.html#upgrading-from-v200)). The first sync into a new store takes
  longer than before.

- **`beet musefs` makes no store if there is no file to put in it**, and says so. Without a query, it made an empty one. With
  a query, it failed, and said to turn on `autoscan`, which was on.

### Fixed

- **`beet musefs` syncs files outside beets' `directory`, and symlinked ones**
  (musefs [#989](https://github.com/Sohex/musefs/issues/989)), as `import: link: yes` makes them. Without a query, it left
  out those that were not in the store yet, and did not take in how the others had changed.

- **`beet musefs -n` shows a message and no Python traceback if the store can't be used**, as when it is another file or is
  damaged. So does `beet musefs` with `autoscan: no`.

- **The beets plugin checks again for files that have become folders before each step of a sync**: the scan, the
  revalidate, and the forced scan of `--restore-backing`. It only checked once, at the start. A file that becomes a folder
  during a step can still be missed ([the limit](https://sohex.github.io/musefs/integrations/beets.html#tags-you-remove)).

- **The Picard plugin no longer has a folder scanned that has taken the place of a selected file.** It logs a warning. All
  songs in the folder were added to the store.

- **The Picard plugin's "Extra field map" takes several mappings**
  (musefs [#973](https://github.com/Sohex/musefs/issues/973)). It takes one per line, but
  its field had only one line, so Enter could not start another. It is now a box of four
  lines. Saved settings are left as they are: if you put several mappings on one line with
  commas between them, they still count as one, so
  [put each on its own line](https://sohex.github.io/musefs/release-notes.html#upgrading-from-v200).

- **The beets plugin no longer gives an M4A or M4B a WebP cover**, or any other that is neither JPEG nor PNG. It was
  served as a JPEG, which players could not show, and took the place of a cover that worked. The track now keeps the
  pictures that the store has for it, and the sync names the cover and counts it in `skipped_art`. Other formats still
  get it. M4As that have such a cover already
  [need one more step](https://sohex.github.io/musefs/release-notes.html#upgrading-from-v200).

- **`~` works in the beets plugin's `bin`**, as it does in `db`
  (musefs [#992](https://github.com/Sohex/musefs/issues/992)). The program was reported as not found.

- **`~` works in the Picard plugin's "musefs DB path" and "musefs binary"**, and in `MUSEFS_DB` and `MUSEFS_BIN` where it
  reads them (musefs [#992](https://github.com/Sohex/musefs/issues/992)). It was taken as part of the name.

- **`~` works in `MUSEFS_DB` and `MUSEFS_BIN` for `lidarr-musefs`**
  (musefs [#992](https://github.com/Sohex/musefs/issues/992)), also where no shell expands it, as in a systemd unit.

- **The beets plugin names each cover that it leaves out because it is too large or can't be read**, with the reason
  (musefs [#991](https://github.com/Sohex/musefs/issues/991)). It only counted them, in `skipped_art`.

- **The Picard plugin logs a warning for each picture that is too large for the store**, with its size and a file that has
  it (musefs [#991](https://github.com/Sohex/musefs/issues/991)). It only counted them.

- **`musefs-lidarr-sync` gives the album's title when it can't fetch a cover**
  (musefs [#991](https://github.com/Sohex/musefs/issues/991)), not only Lidarr's number for it.

### Documentation

- **The beets guide says how to have `smartplaylist` name the files in a mount**, and which tracks that leaves out
  (musefs [#980](https://github.com/Sohex/musefs/issues/980),
  [more](https://sohex.github.io/musefs/integrations/beets.html#playlists)). The plugin has not changed.

## [2.0.0] - 2026-12-30

### Added

- **`TrackTooLarge`** (musefs #870), a `sqlite3.IntegrityError`: `replace_tags`,
  `merge_tags` and `replace_track_art` raise it, and write nothing, for a track that would
  then hold more than the mount can open. `sync_files` skips such a record and counts it
  in `skipped_invalid`. The limits are in `musefs_common.constants`, and
  [listed](https://sohex.github.io/musefs/architecture/store.html#what-one-track-can-hold).

- **`ForeignSideFile`**, a `sqlite3.OperationalError`: `connect` raises it rather than have
  SQLite write over a file that has the name of one of its own beside the store, such as a
  hard link to a song. If that is the store's own log, to which a backup has made a hard
  link, the message says how to keep what is in it.

- **Picard 3 is supported** (musefs #833), by the same plugin folder as Picard 2. It
  goes in another place, `plugins3`:
  [where](https://sohex.github.io/musefs/integrations/picard.html#install).

- **Synced art states its dimensions** (musefs #737). `sync_files` linked a
  plugin's art with `width` and `height` unset, so a FLAC whose picture a plugin
  replaced served a block declaring no dimensions until the file was rescanned.
  It now reads them from each image's own header — PNG's `IHDR`, a JPEG's
  start-of-frame — with the new `image_dimensions(data)`, which decodes nothing
  and needs no dependency. `replace_track_art` accepts
  `(art_id, picture_type, description, mime, width, height)` rows alongside the
  four-field ones, which still leave them unset. A WebP, an unreadable header or
  a zero dimension stays `NULL`, and bit depth and colour count are still not
  written.

- **`musefs_common.path_param` / `musefs_common.path_value`** — the
  `backing_path` boundary encode and decode. See the `backing_path` change
  below.
- **`musefs_common.ScanResult`** — what a completed `run_scan` did. Carries
  `binary`, `target`, `verb`, `returncode`, `partial` and `stderr`, and renders
  the shared non-fatal message via `.warning()` (`None` for a clean run). See
  the `run_scan` change below.
- **`prune_missing`'s `unreadable` keyword** — pass a list to collect
  `(track_id, backing_path, message)` for every row kept because its backing
  path could not be stat'd, so a pass that pruned nothing can be told from one
  that could not look. Existing callers are unaffected: the return value is
  still the count actually pruned. See the `prune_missing` fix below.
- **`musefs_common.MAX_TAG_VALUE_LEN`** — the store's byte cap on a
  `tags.value`, generated from the Rust constant into the schema mirror rather
  than hand-kept. A writer can now check a value against the contract instead of
  discovering the limit as an `IntegrityError` from the `CHECK`. The cap moved
  in the same change (musefs #644), which is exactly why it should not be a
  literal in anyone's source.

### Deprecated

- **Picard 2.** The plugin still supports it, and logs a warning when it loads there.
  Its last release is from February 2025, and a later release of this plugin will need
  Picard 3.

### Changed

- **The beets plugin writes `artist` and `artists` as beets does** (musefs #886): "A feat. B" in
  the one, and "A" and "B" in the other, where `artist` had the list. The same goes for
  `albumartist`, and the names to sort by and credited names of both. Folders of songs by several
  artists can move at the next sync.

- **The beets plugin uses the names that fields have in files** (musefs #886), so that players find
  them: `releasestatus` for `albumstatus`, `catalognumber` for `catalognum`, `releasecountry` for
  `country`, `discsubtitle` for `disctitle`, `composersort` for `composer_sort`, `encodedby` for
  `encoder`, `initialkey` for `initial_key`, and `originaldate` for `original_year`,
  `original_month` and `original_day`. The next sync removes the old names. A path template with
  one of them [needs the new one](https://sohex.github.io/musefs/release-notes.html#names-of-tags-in-path-templates).

- **`merge_tags` replaces more names of the same field**: `label` also `TPUB`, and the other way, for
  every field that has a key since 2.0.0
  ([the rule](https://sohex.github.io/musefs/integrations/python-musefs.html)). The values of
  `NATIVE_NAMES` are tuples, and `M4A_NAMES` and `VORBIS_NAMES` are for those files.

- **Lidarr: a sync leaves a track alone once another tool has changed it** (musefs #856),
  and says how many it left. An upgrade or a rename takes the changed tags and pictures
  along. Before, every sync wrote Lidarr's tags over them, and
  `MUSEFS_LIDARR_TAGS=replace` still does. To tell, each file that is new to the plugin is
  scanned a second time, so a first `--all` takes about half as long again
  ([details](https://sohex.github.io/musefs/integrations/lidarr.html#together-with-beets-or-another-tool)).

  A change counts too if it is only to what the store says of a picture: its MIME type,
  width, height, depth or colours. `--all` removes no track of an upgrade whose file Lidarr
  has for another artist.
- **Lidarr: deleting an album or artist but keeping its files keeps the tracks** (musefs
  #856). They went from the store, with their tags. Deleting the files too still removes them.

- **Lidarr: `musefs_lidarr_managed` has more values**. The second notes what the sync wrote,
  and then there is one for each album that uses the file. The first is still `1`.

- **Lidarr: a download that several albums use keeps its track until none of them does**
  (musefs #887). With symlinks, an upgrade of one album, or deleting it, could remove the
  track that another was using, until that one's next sync.

- **`run_scan`'s `timeout` is for a scan that shows no sign of life** (musefs #868), not
  for one that takes long, and `SCAN_TIMEOUT_SECONDS` is 600 instead of 120. A first scan
  of a large library, or of one on a slow disk, was stopped after two minutes. `musefs`
  now prints a line every ten seconds while it gets on, or once the file it is at is
  done.

- **Lidarr: one sync at a time** (musefs #869). Each takes a lock on the store before it
  asks Lidarr anything, and the others wait. It makes
  [two small files beside the store](https://sohex.github.io/musefs/integrations/lidarr.html#one-sync-at-a-time).
  `--all` works through one artist at a time, and lets waiting syncs go first in between.
  An artist that fails no longer stops the rest: it is named, and the exit code is 1. After
  three in a row `--all` gives up, and those after them are not synced. It asks for each
  artist's data in that artist's turn.

- **Lidarr: what goes while a sync runs does not stop it.** An album or an artist that
  Lidarr has deleted since it was asked, or a file that is gone when it is scanned, is
  named and passed over. If no file is there and no scan has made the store yet, the files are
  skipped. That failed, left an empty store behind, and advised a migration.
  What the store has of a file that is skipped stays as it is, unless
  `MUSEFS_LIDARR_AUTOSCAN=0` keeps the sync from looking: it got Lidarr's tags, and counted
  as synced. So does that of a file that is there but cannot be read, or that musefs
  refuses. Which albums use such a file is still noted, but not which tracks they have it for.

- **Lidarr: an upgrade deletes the old row only if the new file's row has its tracks.**
  Where two artists had one file, the row could be the other artist's, and the only one
  with the track was deleted.

- **Lidarr: a path that two of its track files share is skipped**, with a message. It
  stopped the whole sync.

- **beets: a sync keeps what other tools wrote** (musefs #844). It ran
  `musefs scan --force`, which replaces every tag and picture in the store with the
  file's own, for the whole music directory: other tools' tags went, and so did those of
  files that beets does not know. It now runs `musefs scan` and `musefs revalidate`. A tag
  that beets does not manage, and that is changed in a file later, therefore no longer
  gets to the store by itself: use `musefs scan --force`, or `--restore-backing`, which
  forces the scan for the files being synced and no others. `--restore-backing` now works
  together with `--revalidate` too.

- **beets: every artist id and album type** (musefs #871). `mb_artistids`,
  `mb_albumartistids` and `albumtypes` went under those names, which nothing reads, and
  `musicbrainz_artistid`, `musicbrainz_albumartistid` and `albumtype` had only the first
  value. These now have every value, and the next sync removes the other three. The album
  type goes under `releasetype` instead of `albumtype`, which beets itself did not find in the file. A template
  that has `$albumtype` in it needs the new name.

- **`prune_missing` keeps what an unmounted drive would have taken.** A pass over the
  whole store deleted the row of every file it did not find. It now keeps a track
  whose folder is gone or empty too, and collects it in `unreadable`:
  `recursive=True` deletes those whose folder is gone, and `confirm=True` those where
  only an empty folder is left, or one with only hidden files in it, or one that cannot be
  listed, or a link in its place. A track takes both when
  its folder is gone and the one above is empty. When some files are gone and none is there it deletes nothing and raises
  the new `LibraryMissing`, unless `confirm=True`. A pass given `track_ids` is
  unchanged. `beet musefs --revalidate` keeps and reports the same tracks, through
  `musefs revalidate --prune`, and goes on with the sync; it fails when every file is
  gone.

- **Lidarr: a rename keeps the old path's track if there is a dead link now.** It can lead
  to a drive that is not there.

- **`replace_track_art` takes a fourth element per row: the mime.** Rows are now
  `(art_id, picture_type, description, mime)`. From schema v4 the MIME type
  lives on the `track_art` link rather than on the deduplicated `art` row,
  because it describes one file's picture block and not the bytes every file
  shares — and it is the value musefs writes into the synthesized picture block,
  so a link stored without one produces art whose declared type is the empty
  string. `sync_files` passes each `ArtImage`'s own mime, so callers using it are
  unaffected; a caller driving `replace_track_art` directly must add the field.
  A row of any other length, including the 1.x three-field form, raises
  `ValueError` naming the accepted shapes.

- **A text-tag sync can no longer collide with a scanner-written binary tag.**
  Schema v4 replaces `tags`' primary key with a unique index that folds the
  row class in as a fourth column, so the text rows these helpers rewrite and
  the binary rows they deliberately preserve get independent ordinal spaces per
  key. `tags_for_track`, which reads both classes at once, keeps using an index
  for the lookup.
  `replace_tags` scopes its `DELETE` to `value_blob IS NULL` precisely so
  scanner-written payloads survive a sync, and that is the shape that could
  previously fail with `UNIQUE constraint failed: tags.track_id, tags.key,
  tags.ordinal` against a key a binary row already used. No API change.

- **Tag and art-link ownership is immutable.** `UPDATE tags SET track_id = ...`
  (and the same on `track_art`) is now refused by a trigger. Neither helper does
  this — both replace by delete-then-insert — so nothing here changes; it is
  noted because a third-party writer doing it will now get an abort rather than
  silently leaving the old track serving stale bytes.

- **Three more store rules a direct writer must follow** (musefs #758, #761,
  #762). None changes what these helpers do, since they already comply, but a
  third-party writer that breaks one now gets an abort:
  - `tracks.backing_path` is at most 64 KiB, as bytes.
  - A digest is 64 lowercase hex characters. That covers `art.sha256`, which
    `upsert_art` already writes in that form, and the scanner-owned
    `fingerprint` and `content_hash`.
  - A track's `id` cannot be updated once assigned.

- **`backing_path` is bytes.** Schema v4 changes the column from `TEXT` to
  `BLOB`, because a filesystem path is a byte string. SQLite never compares a
  `TEXT` value equal to a `BLOB`, so every query that matches on a path had to
  move with it — and the failure mode if it does not is silence, not an error:
  the lookup simply matches no row. `track_id_for_path`, `track_ids_for_paths`
  and `prune_missing` encode and decode at the boundary, so their callers are
  unaffected and keep passing and receiving `str`.

  **A writer that queries `tracks` directly must do the same.** The two helpers
  doing it are exported for that: `path_param(key)` encodes on the way in and
  `path_value(raw)` decodes on the way out, via `os.fsencode`/`os.fsdecode` so
  the round trip is lossless.

- **`run_scan` no longer treats a partial scan as a failure** (musefs #647).
  `musefs scan` exits `2` when the batch completed and committed but some file
  could not be ingested; `run_scan` raised `ScanError` for any non-zero code, so
  a single unparseable file took down the whole sync. Picard reported
  `sync failed` and wrote **no tags at all**; the beets `cli_exit` hook skipped
  its sync silently, surfacing only as a `WARNING` beets hides at default
  verbosity; `beet musefs` and the Lidarr adapter aborted outright. `run_scan`
  now reads the three-state contract — `0` success, `2` partial, anything else a
  hard failure — and returns a `ScanResult` for the first two. All three
  adapters warn and go on to sync. Hard failures still raise `ScanError`.
  **Callers of `run_scan` that relied on it raising for exit `2` need updating.**
- **`SchemaMismatch` now names the direction of the skew and the remedy**
  (musefs #654). It reported both version numbers and said the versions "have
  diverged", leaving the user to work out which side was behind and what to do.
  It now says whether the store was written by a newer musefs (upgrade the
  plugin) or predates the plugin (upgrade musefs and run `musefs migrate`, which
  upgrades it in place). This string is what Picard and beets surface verbatim.
- The store schema is now at `user_version` 4. V3 widens the `tags.value` and
  `track_art.description` caps (musefs #644); V4 rebuilds the core tables — the
  path, art and ownership changes above — and retires every stored
  `tracks.fingerprint`, whose value now includes sampled audio (musefs #691).
  `EXPECTED_USER_VERSION` tracks it automatically, and a store must be upgraded
  with `musefs migrate` from a build carrying those migrations before these
  packages will open it. `fingerprint` is scanner-owned and was never part of
  the tag contract.

### Removed

- **`upsert_art` no longer takes a mime.** It is `upsert_art(conn, data)` now.
  The argument was already being ignored whenever the image had been seen before
  — the insert is `ON CONFLICT(sha256) DO NOTHING`, so the stored row won — and
  from schema v4 there is no column on `art` for it to write.
  `replace_track_art` is where the mime goes now — see its entry under
  *Changed*. `sync_files` callers are unaffected; a caller driving `upsert_art`
  directly must drop the argument, and a caller that was relying on it to
  record the mime must pass one to `replace_track_art`.

### Fixed

- **The Lidarr guide says what an upgrade to another format does with hard links**
  (musefs #918): the file's name changes, so it gets a track of its own, and the old one is
  removed. The guide said that the new file always takes the old one's name. That, renames
  and deletes are now tested with a real Lidarr.

- **R128 gains from beets are in 256ths of a decibel** (musefs #886), as beets writes them.

- **A part of a date that beets does not know is not written as `0`** (musefs #886), if `fields:`
  maps it.

- **A date from beets keeps its month when the day is not known** (musefs #886): `1999-04`, where
  it was `1999`.

- **Lidarr: a rename no longer deletes a track that the plugin did not write** (musefs
  #845), or one whose file has no track under its new name yet, or has another one there.

- **Lidarr: an upgrade removes the old file's track only once the new one can take its
  place** (musefs #846). It went also if musefs refuses the new file, if that was damaged
  after it was scanned, if the store had refused its tags, or if only one of two tracks was
  replaced, also where both have the same recording.

- **Lidarr: a delete that waits for its turn spares what was added again meanwhile.**

- **Lidarr: `--all` finishes on a large library** (musefs #868). It looked every file up
  again for each of the others, which comes to about 2½ hours for 20,000 files, and then gave
  all of them to `musefs` in one command line, which the system refuses at some tens of
  thousands. The first is now done once for each file, and `run_scan` splits the second,
  for beets and Picard as well.

- **Lidarr: a slow sync no longer puts old tags on a file that has since been upgraded**
  (musefs #869). It could ask Lidarr before the upgrade and write after it.

- **Lidarr: a sync no longer stops at a file that is gone**, as after another upgrade
  meanwhile. That one is named and the rest are synced. Whatever else goes wrong is one
  line and exit code 1, not a traceback.

- **Lidarr: `hardlink` mode refuses a symlink that is already there** (musefs #873). It
  passed for a hard link, and the library's file was gone once the download was deleted.

- **`run_scan` takes a file called like an option for a file.** With one called `--prune`, it
  passed on the option. Files now come last on the command line, after `--`.
- **`run_scan` accepts `bytes` paths** (musefs #868). It turned one into a list of numbers.

- **`run_scan` no longer passes on `MUSEFS_FORCE` and `MUSEFS_PRUNE`** (musefs #847). Set
  for the user's own runs, they made every plugin's scan replace the tags in the store, or
  delete tracks. Every other variable is still passed on.

- **beets: a key with a comma in it no longer takes another tag with it** (musefs #848).
  The list of keys that the plugin wrote was joined by commas, so a field mapped to
  `x,manual` made a later sync delete the tag `manual`. It is now JSON, under
  `musefs_managed_keys`. The old list, `musefs_managed`, is still read, if there is one way
  to read it as keys that the plugin wrote. If not, nothing is deleted by it: a name in it
  can be of a mapping that is no longer in the config, and have been part of a key.

- **beets: `--restore-backing` only touches the files being synced.** Where a folder had
  taken the place of a file, it reset the tags of everything in that folder. And a track
  whose file was missing, or could not be read, forgot which tags were still to be deleted
  from it.

- **`merge_tags` replaces what an older scan called the same field.** An MP3, a WAV or an
  M4A scanned before 2.0.0 has `MusicBrainz Album Artist Id` and `MusicBrainz Album Type`
  in the store, beside which `musicbrainz_albumartistid` and `releasetype` would have been
  served as a second value (`NATIVE_NAMES`).

- **beets: a field mapped to a key in other letter case replaces it.** `Title` was written
  beside `title`, and a sync after the case of a mapping changed deleted the tag that it
  was to write. A field mapped to `beets_path` wins over the computed one.

- **beets: a missing file no longer stops the scan of the rest**, and a long list of files
  no longer fails with "Argument list too long".

- **Lidarr: the two MusicBrainz track ids are no longer swapped.** The recording id
  was written as `musicbrainz_releasetrackid` and the release track's id as
  `musicbrainz_trackid`, the reverse of what Picard, beets and every reader use.
  `musefs-lidarr-sync --all` corrects the tracks already synced.

- **Lidarr: `musicbrainz_albumid` is the release's id.** It held the release
  group's, which is what Lidarr calls an album; that now goes in
  `musicbrainz_releasegroupid`. `--all` corrects these too. Album deletes still
  find rows that have not been synced since.

- **The Picard plugin loads** (musefs #833). It imported its own files as
  `musefs._common`, a name that does not exist inside Picard, so Picard logged
  `No module named 'musefs'` and showed neither the menu entry nor the options page.
  Every earlier release has this fault. If you installed one, replace its folder. The
  plugin is now tested in the real application, on Picard 2 and 3.

- **Picard: the Lidarr plugin's ownership marker is not copied** from a file that
  came out of a mount. The Lidarr plugin deletes rows by it (musefs #829).

- **Lidarr: an upgrade in symlink mode no longer leaves the old track in the
  mount** (musefs #829). The upgrade is a new download with a row of its own, so
  the mount showed the track twice. After each sync the plugin now deletes the rows
  it wrote for that album whose file Lidarr no longer has and whose recordings are
  all on files it does have and that are there, and prints each path. Downloads are not
  touched. Two Lidarrs must not share a store.

- **A prune no longer races another writer.** `prune_missing` deleted by id after
  looking at the path, so a row a scan had meanwhile pointed at its moved file went
  too. It now looks at each file again with the write lock held, and deletes a row
  only if nothing about it has changed since it was read, its tags included
  (musefs #842). A Lidarr album or artist delete reads which rows are its own and
  deletes them in one write transaction.

- **A sync is not refused with `database is locked` for having read first**
  (musefs #855). `sync_one` and the helpers that write take the write lock before
  they read, so they wait their turn under the busy timeout. `sync_one` also looks the
  track up under it, so a scan that finds the file moved cannot come in between.
  `prune_missing` does the same when called inside an open transaction, and holds the
  lock while it looks at the files.

- **beets: a sync claims only the tags it wrote.** The plugin remembers which keys
  it has written, to delete them once beets drops them. It also remembered those of
  a record the store had rejected, or had no track for, so a later sync could delete
  a tag that came from the file.

- **A dry run reports what the store would reject.** `sync_one` and `sync_files`
  counted every record as synced under `dry_run=True` without the store seeing it.
  They now write each record and roll it back. `beet musefs -n` needs the store to be
  writable, as the sync does.

- **Picard and Lidarr syncs re-probe a file that changed on disk.** Both ran only
  `musefs scan`, which since 1.2.0 leaves a file already in the store alone. A
  file saved in Picard and then synced, or one a Lidarr upgrade replaced under
  the same name in hardlink mode, was synced without a warning and failed to open
  in the mount until someone ran `musefs revalidate`. The sync now runs that too,
  on the same files, when autoscan is on. Tags and art in the store are kept.

- **`upsert_art` refuses an `art` row whose digest names other bytes**
  (musefs #724). On a `sha256` conflict it returned the row already filed under
  the digest without looking at it, so a crafted or corrupt store holding a row
  whose `sha256` does not match its `data` handed that row's image to every
  track syncing the real one. It now compares the conflicting row's bytes with
  the incoming image and raises the new `ArtDigestMismatch` on a mismatch. That
  exception is a `sqlite3.IntegrityError`, so `sync_one` skips the one record
  and counts it under `skipped_invalid`, exactly as it does for a constraint
  violation, rather than aborting the sync. `musefs scan` does the same on the
  Rust side.

- **A backing path that is not valid UTF-8 now resolves to the right track, and
  two such files stay two.** `realpath_key` used to normalize undecodable bytes
  to `U+FFFD`, reproducing what the scanner itself stored back when it wrote a
  lossy conversion. Both sides agreed, and both were wrong: that mapping is not
  injective, so two files differing only in such a byte collapsed onto one key —
  and onto one row. From musefs 2.0.0 the scanner stores the real bytes, so the
  old form matched nothing at all and a plugin skipped those files silently.

  The key now resolves on bytes and decodes with `os.fsdecode`, so
  `os.fsencode(realpath_key(p))` is exactly the path on disk. `path_param` and
  `path_value` use `os.fsencode`/`os.fsdecode` rather than a hardcoded `utf-8`,
  which keeps both directions on one codec and makes the round trip hold
  whatever the filesystem encoding is.

  **This changes what `realpath_key` returns** for a non-UTF-8 path: the byte
  itself, as the filesystem encoding spells it (a surrogate such as `\udc80`
  under UTF-8), where it used to give `U+FFFD`. A caller that stores or compares
  keys across the upgrade should recompute them. Callers that pass the key
  straight to `sync_files` need no change.

- **`prune_missing` no longer treats an unstattable path as a deletion**
  (musefs #692). It decided with `os.path.exists`, which answers `False` both
  for "absent" and for "there, but I could not stat it" — so a permissions
  change on a parent directory, or a network or removable mount that was
  momentarily unreachable, deleted the track row and cascaded away exactly the
  plugin-written `tags` and `track_art` rows these packages exist to preserve.
  It now deletes only on a `FileNotFoundError` and keeps the row for every other
  `OSError`, mirroring `musefs revalidate --prune`. The scoped
  `prune_missing(track_ids=…)` form gets the same rule. #538 fixed the beets
  blast radius; this fixes the shared helper every consumer calls.
- **Lidarr rename pruning says when it could not look.** `sync_rename_prune`
  now logs each store row it kept because the old path could not be stat'd, so
  a rename that pruned nothing because the mount was unreachable is
  distinguishable from one with nothing to prune.

## [1.2.0] - 2026-06-18

Recorded after the fact: this release shipped without a section here.

### Changed

- **`run_scan` drives the `musefs revalidate` subcommand.** With
  `revalidate=True` it runs `musefs revalidate <targets…>`, adding `--prune`
  when `prune=True`, instead of `musefs scan --revalidate`, which musefs 1.2.0
  deprecated. `force=True` adds `--force` to a plain scan. `beet musefs
  --revalidate` forwards to `musefs revalidate --prune`, so it still prunes rows
  whose backing file is gone.

### Fixed

- **`run_scan` rejects flag combinations it would otherwise drop.** `force`
  with `revalidate`, `prune` without `revalidate`, and an empty target list each
  raise `ValueError`, instead of silently losing a flag or failing with an
  `IndexError`.

## [1.1.0] - 2026-06-17

### Changed

- **beets: pruning is now a deliberate act.** The passive `cli_exit` reconcile
  hook no longer prunes store rows — it only syncs touched items. Previously
  every command ran an unscoped, existence-based `prune_missing` over the whole
  library, so a transient backing-storage loss (an unmounted share, an offline
  drive, a momentary realpath divergence) mass-deleted plugin-written metadata.
  Pruning rows for moved-away/deleted files now happens only on the explicit
  `beet musefs` command (or `musefs scan`); the `item_removed`/`album_removed`
  listeners are removed (#538).

### Fixed

- **Lidarr deletes no longer touch unmanaged tracks.** `prune_deleted` mapped an
  Album/Artist delete to store rows by `musicbrainz_albumid` /
  `musicbrainz_artistid`, which also matched ids the *scanner* seeded from a
  file's own native tags. Lidarr now stamps a `musefs_lidarr_managed=1` ownership
  marker on every track it writes and only deletes rows carrying it, so an
  unrelated delete can't drop an unmanaged track's metadata. The marker is a
  normal text tag and appears in served files (#546).
- **Lidarr no longer records duplicate album/artist tags for single-file
  releases.** A backing file linking multiple tracks (cue-style) emitted the
  album/artist-level fields (`artist`, `album`, `date`, the MBIDs, genres) once
  per linked track, so the store held N duplicate copies. Album/artist-level tags
  are now emitted once per file; only track-level tags repeat per track (#539).
- **Schema guard now covers the destructive prune/delete paths.** beets
  `_prune_missing`, and Lidarr `sync_rename_prune` / `prune_deleted`, ran without
  `check_schema_version`, so an out-of-date plugin could still mass-delete/prune
  a store whose schema it does not understand. These paths now refuse on a
  `user_version` mismatch (#545).

- **Duplicate rendered tags from case-only key differences:** a `musefs scan`
  seeds an unmapped tag under the backing file's native key case (e.g. Vorbis
  `LABEL`), while the beets/Picard plugins canonicalize keys to lowercase
  (`label`). `merge_tags` deleted by exact key, so the plugin's `label` insert
  never displaced the scanner's `LABEL` and both rows survived — rendering a
  duplicated value. The merge/delete key match is now case-insensitive, so a
  writer's canonical lowercase key replaces the scan-seeded native-case row;
  existing duplicates self-heal on the next sync of the affected key (#407).
- **beets reconcile failures no longer silent:** the beets `cli_exit` reconcile
  hook degraded every failure to a `_log.warning`, which beets hides at default
  verbosity — so a persistent setup failure (read-only DB, `EACCES`) became a
  silent no-op. Persistent permission/read-only failures are now surfaced loudly
  via `ui.print_` while transient failures (locked DB, vanished file) stay quiet;
  the beets operation is still never aborted (#405).

## [1.0.0] - 2026-06-12

First stable release.

### Added

- PyPI distribution: `python-musefs`, `beets-musefs`, and `lidarr-musefs` are
  published to PyPI on `py-v*` tags via a trusted-publishing release workflow.

[Unreleased]: https://github.com/Sohex/musefs/compare/py-v2.0.0...HEAD
[2.0.0]: https://github.com/Sohex/musefs/releases/tag/py-v2.0.0
[1.2.0]: https://github.com/Sohex/musefs/releases/tag/py-v1.2.0
[1.1.0]: https://github.com/Sohex/musefs/releases/tag/py-v1.1.0
[1.0.0]: https://github.com/Sohex/musefs/releases/tag/py-v1.0.0
