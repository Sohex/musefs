# musefs-picard

A [MusicBrainz Picard](https://picard.musicbrainz.org/) plugin that syncs your
Picard metadata (tags + cover art) into a [musefs](../introduction.md) SQLite
store, so a live musefs mount shows a re-tagged view of your library **without
rewriting any audio**.

## How it fits together

Picard has no way to redirect its Save to a database, so this plugin adds a
**context-menu action** instead: match/edit as usual, then right-click your
selection → **"Sync to musefs"** *instead of* pressing Save. The plugin:

1. runs `musefs scan` on the selected files, to create the track rows they lack
   with their structural columns (the offsets only musefs can compute), and
   `musefs revalidate`, to re-probe any that changed on disk, then
2. writes Picard's tags and cover art into the store, keyed by the file's
   canonical real path.

musefs's auto-refresh surfaces the change at the mount with no remount. The
audio file is never saved by Picard.

## Which Picard

| Picard | Status |
| ------ | ------ |
| 3.x | Supported. |
| 2.x | Supported, but **deprecated**: a later musefs release will drop it. Its last release, 2.13.3, is from February 2025. |

The same folder works in both, but each keeps its own settings, so set the options again
after moving to Picard 3. Earlier releases of this plugin do not load in any
Picard: if you installed one and never saw its menu entry, that is why. Replace the
folder with this one.

## Install

Picard loads plugins from a folder in its own data directory. Picard 3 uses another
one than Picard 2 did:

| | Picard 3 | Picard 2 |
| - | -------- | -------- |
| Linux | `~/.local/share/MusicBrainz/Picard/plugins3/` | `~/.config/MusicBrainz/Picard/plugins/` |
| macOS | `~/Library/Application Support/MusicBrainz/Picard/plugins3/` | `~/Library/Preferences/MusicBrainz/Picard/plugins/` |
| Windows | `%APPDATA%\MusicBrainz\Picard\plugins3\` | `%LOCALAPPDATA%\MusicBrainz\Picard\plugins\` |

Copy (or symlink) the `musefs/` folder there and restart Picard. For Picard 3 on Linux:

```bash
mkdir -p ~/.local/share/MusicBrainz/Picard/plugins3
cp -r contrib/picard/musefs ~/.local/share/MusicBrainz/Picard/plugins3/
```

Picard 3 can also install a plugin from a git URL. That does not work with the musefs
repository, because Picard looks for the plugin at the top of it.

Then enable **musefs sync** in Options → Plugins, and configure it in
Options → musefs sync:

- **musefs DB path** — path to the musefs SQLite store (required). It can begin with `~`.
- **musefs binary** — the `musefs` executable (PATH name, or full path, which can
  begin with `~`), used to auto-create rows. Default `musefs`.
- **Run `musefs scan` and `musefs revalidate` before syncing** — autoscan toggle
  (default on). With it off, run `musefs scan` yourself first or the sync errors
  on a missing DB, and `musefs revalidate` after a file changes on disk.
- **Extra field map** — optional `key=value` mappings from additional or custom
  Picard tag names to musefs store keys, **one per line** (applied verbatim, last-wins,
  on top of the automatic full-tag-set sync):

  ```text
  mymood=mood
  comment=description
  ```

  A comma does not separate mappings: it is part of the value.

`MUSEFS_DB` and `MUSEFS_BIN` environment variables override the DB/binary
settings (handy for testing).

## Workflow

1. `musefs mount ~/mnt --db ~/musefs.db --template '$albumartist/$album/$tracknumber - $title'`
2. In Picard, match/cluster an album as usual.
3. Right-click the album/files → **Sync to musefs**.
4. The plugin reports the result, or why it failed, in Picard's log (in the Help
   menu), not on screen.
5. Browse `~/mnt` — the files show Picard's tags and cover, audio byte-identical.

## Notes

- **Tags are replaced as a whole.** After a sync, the track has the tags that Picard shows. All of them are synced:
  MusicBrainz ids, sort names, credits, movements, totals and custom tags, with each value of a tag that has several.
  Performers are written as `Name (Role)`. Picard's hidden ones, which begin with `~`, are not written.
- **Credits in an MP3 or a WAV** replace the old ones, unless those are
  [stored whole](../formats/mp3.md#credits), as in a store from before 2.0.0.
- **Cover art:** every picture that Picard would save is synced, in its order, with its type (front, back, booklet or
  medium, and otherwise Other) and its comment. One that is too large for the store, which is over
  15.9 MiB, is left out, and Picard's log names a file that has it. **If Picard has none,
  those in the store stay.** To go back to the picture in the file, remove the pictures of the song in
  Picard, run `musefs scan --force` on the file, and sync again. With a picture still in Picard, the sync would put that
  one back.
- **If you save a file in Picard after all**, it has changed on disk, and the mount refuses it. Sync it again, or run
  `musefs revalidate` over it.
- **Art that nothing uses any more** goes with a `musefs revalidate --prune` over the library. Given single files, only
  if that deletes a track.
- **If the plugin says that the version does not fit**, the message says which side is behind: upgrade the plugin, or run
  [`musefs migrate`](../guide/upgrading.md).

## Working on the plugin

The `musefs/_common/` subfolder is the vendored `python-musefs` library, copied
in so the plugin folder is self-contained (Picard does not install plugin
dependencies). It is committed; you don't need to do anything to use it. If you
change the shared library, re-run `python contrib/python-musefs/vendor_to_picard.py`
and commit the refreshed copy — CI's drift guard enforces it.

## Tests

```bash
cd contrib/picard
python -m venv .venv && source .venv/bin/activate
pip install -r requirements.txt

python -m pytest                 # unit + integration + the binary gate (no Picard)
python -m pytest -m musefs_bin   # just the gate vs the real `musefs` binary
```

The `musefs_bin` gate shells out to the real `musefs` binary, so build it first
from the repo root (`cargo build`) — it warns if the binary is older than the
Rust sources. It **runs by default**: it is the only tier that sees the real
schema rather than a fixture's, so a store-shape change breaks it and nothing
else. Where the binary is absent it skips cleanly, so a Rust toolchain is not
required to work on the plugin.

### Tests against a real Picard

The adapter (`musefs/__init__.py`) is tested against a real Picard, headless. CI runs
all of it on Picard 2 and on Picard 3 for every pull request that changes code, and
again before a release. There are two tiers:

- **Unit tests**, which import the plugin from the path. Without Picard they skip.
- **`e2e`**, which runs the plugin the way you do. It copies the folder where this
  page says, starts the Picard application, enables the plugin, sets its options, edits
  a file, picks **Sync to musefs** from the context menu, and reads the tags, the cover
  and the audio from a real mount. It also needs the `musefs` binary, `ffmpeg` and
  `/dev/fuse`.

Run both from the root of the repository, in an environment whose Python can import
Picard:

```bash
pip install -r contrib/picard/requirements-picard3.txt -r contrib/picard/requirements.txt
cargo build
QT_QPA_PLATFORM=offscreen python -m pytest contrib/picard/tests
QT_QPA_PLATFORM=offscreen python -m pytest contrib/picard/tests -m e2e
```

On Linux that builds Picard from source, which needs a C compiler and gettext. Your
distribution's Picard works as well, from a virtual environment made with
`--system-site-packages`; Debian and Ubuntu also need `PYTHONPATH=/usr/lib/picard`.

A test that cannot find Picard skips. `MUSEFS_REQUIRE_PICARD=3` (or `2`) makes a
missing or different Picard an error, which is how CI makes sure they ran.

### Manual smoke test (full GUI round-trip)

1. `cargo build` and create a store: `musefs scan /path/to/album --db /tmp/m.db`.
2. Copy the plugin into Picard's plugins dir; enable it; set DB path `/tmp/m.db`.
3. Load the album in Picard, change a tag (e.g. title), add a front cover.
4. Right-click → **Sync to musefs**; confirm Picard's log reports
   `synced=N`.
5. `musefs mount /tmp/mnt --db /tmp/m.db` and verify the mounted file carries the
   new tag and cover, with byte-identical audio.
