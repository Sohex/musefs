# beets-musefs

A [beets](https://beets.io) plugin that syncs your beets metadata (tags + cover
art) into a [musefs](../introduction.md) SQLite store, so a live musefs mount shows
a re-tagged view of your library without rewriting any audio.

## How it fits together

- The plugin owns the **tags** (and **cover art**, when beets has it) of each
  track, keyed by the file's canonical real path.
- The structural columns (audio offsets, size, mtime) can only come from musefs
  probing the file, so the plugin runs `musefs scan` and then `musefs revalidate`
  for you (via the `bin` config) before syncing — it never tries to compute those
  itself. The first adds the files the store does not have, and the second takes in
  how the others have changed. Neither touches a tag or picture that is in the store
  already, so what another tool wrote there stays, unless it is of a field that beets
  manages.
- `beet musefs` scans the library and then syncs; the import/write hooks scan
  just the touched file and then sync. musefs's auto-refresh shows changes live —
  no remount, and **no separate scan step**.

## Install

```bash
pip install beets-musefs
```

This pulls in the shared [`python-musefs`](python-musefs.md) runtime
library from PyPI automatically — both packages are published, so no
working-tree install is needed.

### Use via pluginpath (no package install)

The plugin itself doesn't need to be installed — point beets at the plugin's
`beetsplug` directory and it loads at runtime. It still needs the shared
`python-musefs` runtime library importable, so install that first:

```bash
pip install python-musefs
```

beets adds `pluginpath` entries directly to the `beetsplug` package path, so it
must be the `beetsplug` dir itself (not its parent). In your beets `config.yaml`:

```yaml
pluginpath: /path/to/musefs/contrib/beets/beetsplug
plugins: musefs
musefs:
  db: ~/musefs.db          # path to the musefs SQLite store (required)
  bin: musefs              # musefs executable for auto-scan; use a full path if
                           # not on $PATH, e.g. /path/to/musefs/target/release/musefs
  # autoscan: yes          # default; runs `musefs scan` for you. Set `no` to
  #                        # manage scanning yourself (hooks then best-effort).
  # fields:                # optional: map extra beets fields to musefs keys
  #   comments: comment
```

### Development install (from a checkout)

To hack on the plugin or run the test suite against your working tree, install
both packages editable from the repo so imports resolve to the local source:

```bash
pip install -e contrib/python-musefs       # shared library
pip install -e "contrib/beets[test]"       # plugin + test deps
```

## Workflow (test drive)

```bash
# Sync beets metadata into the store. Auto-scans the library first (creating the
# DB if needed) — no separate `musefs scan` step.
beet musefs                      # everything
beet musefs albumartist:"Boards of Canada"   # a subset (scans just those files)
beet musefs -n                   # dry run: report counts, write nothing
beet musefs --revalidate         # prune rows whose backing file is gone

# Mount the re-tagged view.
musefs mount ~/mnt --db ~/musefs.db \
    --template '$albumartist/$album/$tracknumber - $title'

# ...or mirror your beets library layout exactly, via the computed beets_path tag.
musefs mount ~/mnt --db ~/musefs.db --template '$!{beets_path}'
```

Imports and tag write-backs auto-sync via event hooks: `beet import` and
`beet modify -w …` record the touched items and reconcile them once the command
finishes — when each file's path is final (beets has no move event, and a write
fires *before* its move). The reconcile scans the new path and writes its tags,
but it **never prunes** — pruning is a deliberate act (see below). A move
therefore leaves the old path's row behind until you run `beet musefs
--revalidate`. A metadata-only `beet modify` (no `-w`) doesn't fire a hook —
re-run `beet musefs`. With `autoscan: no`, run `musefs scan` yourself first; the
hooks then skip gracefully if the DB is missing.

## Never writing to your backing audio files

If your backing files must stay byte-for-byte untouched — you're seeding them as
a torrent, the library is immutable, or you simply want beets to drive the musefs
view without ever rewriting a tag — configure beets to never write to disk:

```yaml
import:
    copy: no
    move: no
    write: no
```

`write: no` is enough on its own: every stock beets plugin gates its file writes
on `import.write`. The musefs plugin reads canonical metadata from the **beets
database**, not from the files, and `musefs scan` ingests/synthesizes embedded
art itself — so `write: no` loses nothing in the musefs view.

A few plugins ignore that gate or are redundant in this mode:

- **scrub** — deletes all tags from files directly via mutagen, *ignoring*
  `import.write`; its auto-import hook would wipe tags from your backing files.
  Don't enable it.
- **embedart** — embeds cover art into the audio files. Redundant: musefs already
  presents embedded art in the virtual files (scan ingestion plus the plugin's
  overlay of the album's `artpath`).
- **zero** — only acts during a file write, so it is inert with `write: no`
  (nothing to do, but nothing to worry about either).

## Notes

- **Field coverage:** every tag beets writes to a file (its `_media_tag_fields`)
  is synced — ReplayGain, MusicBrainz IDs, comment, lyrics, grouping, isrc,
  multi-valued artists, and any custom field — where beets itself would write it. An arranger
  replaces the old one in an MP3 or a WAV, unless its credits are
  [stored whole](../formats/mp3.md#credits), as they are in a store from before 2.0.0.
  Read-only file facts (bitrate, length, …) are never written as tags.
- **Names in path templates:** some fields go under the name that they have in files, and not
  the one in beets: `albumstatus` is `$releasestatus`, `albumtype` `$releasetype`, `catalognum`
  `$catalognumber`, `country` `$releasecountry`, `disctitle` `$discsubtitle`, `encoder`
  `$encodedby`, and `initial_key` `$initialkey`. The original date is `$originaldate`. To have
  one under the name in beets as well, add it to `fields:`, as in `country: country`. For
  the year alone, a template has `${date:year}` and `${originaldate:year}`
  ([path templates](../guide/mounting.md#path-templates)). To have it as a tag as well, add
  `year: release_year` or `original_year: original_year`.
- **Artists** are as beets has them: `artist` is one text, "A feat. B", and `artists` has "A"
  and "B".
- **Merge, not replace:** beets' values win for the fields it manages; any other
  tag in the store is preserved in the view. Those come from the file when it is first
  scanned, or from another tool.
- **A tag changed in the file later** is not read again, if it is one that beets does
  not manage: the store's stays. To take in the files' own, run `musefs scan --force`
  over them, or sync with `--restore-backing`. Both replace every tag and picture that
  the store has for those files, another tool's too.
- **Your own `MUSEFS_FORCE` and `MUSEFS_PRUNE`** do not reach the scans that the plugin
  runs. Other `MUSEFS_*` variables do.
- **Missing files:** a file that beets knows and that is not there, or that a folder has
  taken the place of, is left out of the scan, and the plugin says how many there were. Its row in the store stays, with
  `--revalidate` and a query too; `beet musefs --revalidate` without one prunes it.
- **Too much for one file:** a sync that would leave a track with more tags or pictures
  than the mount can serve is refused for that track, and counted as invalid
  ([the limits](../architecture/store.md#what-one-track-can-hold)).
- **Deletions stick:** the plugin records the keys it manages per track in a
  `musefs_managed_keys` beets flexattr (stored in the beets DB only — never in your
  audio files or the musefs store). Remove a tag in beets and the next sync
  removes it from the view, and every later one keeps it out, whether or not the
  file was re-scanned. Before 2.0.0 that list was `musefs_managed`, and could not show
  where one key ended and the next began. If it can be read in two ways, or has a name in
  it that is not the plugin's, such as that of a mapping you have since removed, nothing is
  deleted by it, and a tag you removed in beets before
  the upgrade can stay in the view. `beet musefs --restore-backing`
  puts back what the file itself has.
- **`--restore-backing`** (or `restore_backing: yes`): when you remove a tag in
  beets, let the file's original embedded value reappear instead of disappearing.
  It runs `musefs scan --force` over the files being synced, and no others, before the
  sync. That replaces every tag and picture the store has for them, so what another tool
  wrote there is lost. A file that is missing, or that the scan could not read, is synced as
  without the option. With `autoscan: no` it does so only together with `--revalidate`;
  otherwise run that scan yourself first.
- **Cover art:** taken from the album's `artpath` (beets' external cover file).
  beets art wins when present; otherwise any art `musefs scan` ingested from
  embedded pictures is preserved.
- **Computed path (`beets_path`):** each sync also writes a `beets_path` text tag
  holding the track's beets library-relative path (from your `paths:` config, via
  `item.destination`), with the file extension removed — musefs re-appends it. Mount
  with `--template '$!{beets_path}'` (the `$!{}` path field keeps `/` as directory
  separators) to mirror your beets layout, including layouts musefs's own template
  engine can't express. Set `write_path: no` in the `musefs:` config to skip it.
  Do not add an extension in a template that consumes `beets_path`. See the
  path layout offload in
  [the external-writer contract](../architecture/store.md#the-external-writer-contract)
  and [path templates](../guide/mounting.md#path-templates).
- **Pruning is a deliberate act.** The plugin never prunes on its own. Pruning
  track rows whose backing file is gone from disk (renames/moves/deletes) is owned
  entirely by `musefs revalidate --prune`, reachable from beets as `beet musefs
  --revalidate` (which forwards to the pruning revalidate pass). Plain `beet
  musefs` and the passive end-of-command reconcile (`beet import` / `beet
  modify -w`) only sync, so a transient backing-storage loss — an unmounted
  network share, an offline drive, a momentary realpath divergence — can never
  mass-delete plugin metadata. Run `beet musefs --revalidate` (or `musefs
  revalidate --prune`) while the library is available to clear stale rows left
  by a move or an on-disk delete. It keeps the tracks of a folder that is gone or
  empty, and says so, since an unmounted library looks the same; see [what takes a flag
  of its own](../guide/maintenance.md#what-a-prune-keeps).
- **Removals are not auto-pruned.** `beet remove` / `beet remove -d` does not
  prune the store; run `beet musefs --revalidate` afterwards to drop the rows whose
  backing file is now gone. If `beet remove -d` took the album's folder as well, run
  `musefs revalidate --prune --recursive` instead. A bare `beet remove` (which keeps
  the file on disk) leaves a servable row in place even then — musefs can still serve
  those bytes.
- **Orphaned art:** replacing art can orphan old blobs; `musefs revalidate --prune`
  over the library garbage-collects them. Given single files, it does so only if it
  deletes a track.
- **Schema version:** the plugin refuses to run if the DB's `user_version`
  differs from the version it targets. The message says which side is behind:
  upgrade the plugin for a store newer than it, or run `musefs migrate` for an
  older one.

## Tests

The tests live under `tests/` and use a local virtualenv with beets + pytest.

```bash
cd contrib/beets
uv venv                                   # create .venv (once)
source .venv/bin/activate
uv pip install -e ../python-musefs        # shared library (editable, from the working tree)
uv pip install -r requirements.txt        # beets + pytest

python -m pytest                          # unit + integration + the binary gate
python -m pytest -m e2e                   # full beets -> mount -> playback end-to-end
```

The `musefs_bin` gate shells out to the real `musefs` binary, so build it first
from the repo root (`cargo build`) and run it against a fresh build — it warns
if the binary is older than the Rust sources. It **runs by default**: it is the
only tier that sees the real schema rather than a fixture's, so a store-shape
change breaks it and nothing else. Where the binary is absent it skips cleanly,
so a Rust toolchain is not required to work on the plugin.

The `e2e` tier stays opt-in locally: it needs `ffmpeg` and `/dev/fuse` +
`fusermount3`/`fusermount`, and it generates audio, imports it with beets,
retags, syncs, mounts via FUSE, and verifies the mount's tags and byte-identical
audio (including a move-reconcile case) — not what a default `pytest` should
do. Run it with `-m e2e`; it skips cleanly if its tools are absent. CI's
`contract` job runs it on every change with `MUSEFS_REQUIRE_BIN=1`, which turns
that skip into a failure ([#728](https://github.com/Sohex/musefs/issues/728)).
