# beets-musefs

A [beets](https://beets.io) plugin that puts your beets tags and cover art into a [musefs](../introduction.md)
store. A mount then shows your library as beets has it, and no audio file is rewritten.

It scans the files that beets knows, so you need no `musefs scan` for those, and a mount that is running shows the
changes by itself.

## Install

You need the [`musefs` program](../guide/installation.md), and the plugin in the environment that beets runs in:

```bash
pip install beets-musefs
```

Then add it to your beets `config.yaml`:

```yaml
plugins: musefs            # with the others you use
musefs:
  db: ~/musefs.db          # the musefs store (required); it is made if there is none
  bin: musefs              # the musefs program; give the full path if it is not on $PATH
```

| Option | Default | What it does |
| ------ | ------- | ------------ |
| `db` | — | The store. Required. |
| `bin` | `musefs` | The musefs program: a name on `$PATH`, or a full path, which can begin with `~` |
| `autoscan` | `yes` | Runs `musefs scan` and `musefs revalidate` before a sync. With `no`, run `musefs scan` yourself first. |
| `fields` | — | More beets fields to sync, and the names to give them, as in `comments: comment` |
| `write_path` | `yes` | Writes [`beets_path`](#the-same-folders-as-in-beets) |
| `restore_backing` | `no` | Always sync with [`--restore-backing`](#tags-you-remove) |

## Use

```bash
beet musefs                                  # sync everything that beets has
beet musefs albumartist:"Boards of Canada"   # or only some of it
beet musefs -n                               # say what would change, and write nothing
```

Then mount, with a template of musefs or with the folders that beets has:

```bash
musefs mount ~/mnt --db ~/musefs.db \
    --template '$albumartist/$album/$tracknumber - $title'

musefs mount ~/mnt --db ~/musefs.db --template '$!{beets_path}'
```

**From then on, imports sync by themselves.** So does `beet modify -w`, at the end of the command. A plain
`beet modify`, which only changes the beets database, does not: run `beet musefs` after it.

**Files that beets does not know are not added**, also if they are in its `directory`. To have those in the mount too,
run `musefs scan` over them. [More on which files a sync takes](#which-files-a-sync-takes).

**After moving or deleting files**, the old tracks stay in the store until you run `beet musefs --revalidate`
([Files that are gone](#files-that-are-gone)).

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

### Which files a sync takes

- **The files of beets' items**, wherever they are: also outside beets' `directory`, and behind symlinks, as
  `import: link: yes` makes them.
- **No others are added**, such as albums in `directory` that are not imported yet, or that you skipped. One that is in
  the store already stays there, whether an earlier version of the plugin or a `musefs scan` added it.
- **If `directory` can't be read**, as when its drive is offline, `beet musefs` without a query stops and changes nothing.
- **If there is no store yet and no file to put in it**, `beet musefs` says so and makes none.
- **The first sync of a large library takes longest**, since each file is read then. Later ones only read what is new or has
  changed.
- **A file outside `directory` is only read again if it has changed.** If the store lacks something else about it, such as a
  [checksum](../guide/maintenance.md#what-it-reads-again), run `musefs revalidate` over it.

### What is synced

- **Every tag that beets writes to a file**, and any custom field, where beets itself would write it. That includes
  ReplayGain, MusicBrainz ids, comments, lyrics, grouping, ISRC and artists with several values. Facts of the file,
  such as its bitrate, are not tags.
- **beets wins for its own fields. All other tags in the store stay**, whether they came from the file or from another
  tool.
- **Cover art** is the album's `artpath`, the picture file that beets keeps. If the album has none, the pictures in the
  store stay as they are. They also stay if the cover can't be read or is too large, which is over 15.9 MiB, and
  `beet musefs` names each such cover with the reason. To have beets make the covers it fetches smaller, set `maxwidth`
  under `fetchart`, which takes ImageMagick or Pillow, and run `beet fetchart -f` for the album. Then run `beet musefs`.
- **An M4A or M4B only takes a cover that is a JPEG or a PNG**, since it has no way to say that a picture is a WebP. With
  any other cover it keeps the pictures that the store has for it, and `beet musefs` names the cover. FLACs, MP3s and the
  rest do get a WebP. To have beets convert the covers it fetches, set `cover_format: JPEG` under `fetchart`, which takes
  ImageMagick or Pillow. An album that has a WebP already keeps it until you run `beet fetchart -f` for it, which only
  looks online. Or put a `cover.jpg` in the album's folder in place of the WebP, and run `beet fetchart`. Then run
  `beet musefs`.
- **Artists** are as beets has them: `artist` is one text, "A feat. B", and `artists` has "A" and "B".
- **An arranger** replaces the old one in an MP3 or a WAV, unless its credits are
  [stored whole](../formats/mp3.md#credits), as they are in a store from before 2.0.0.

### Names in path templates

Some fields have another name in files than in beets, and [templates](../guide/templates.md) use that of the file:

| In beets | In a template |
| -------- | ------------- |
| `albumstatus` | `$releasestatus` |
| `albumtype` | `$releasetype` |
| `catalognum` | `$catalognumber` |
| `country` | `$releasecountry` |
| `disctitle` | `$discsubtitle` |
| `encoder` | `$encodedby` |
| `initial_key` | `$initialkey` |
| the original date | `$originaldate` |

To have one under its beets name as well, add it to `fields:`, as in `country: country`. For the year alone, use
`${date:year}` or `${originaldate:year}`. To have that as a tag, add `year: release_year` or
`original_year: original_year`.

### The same folders as in beets

Each sync writes a tag `beets_path`: the path that beets would give the file, from your `paths:` config, without the
extension. `--template '$!{beets_path}'` uses it as it is, so the mount has the layout of beets, also where a musefs
template could not express it. musefs adds the extension, so do not put one in the template.

### Playlists

By default, the playlists of beets' [`smartplaylist`](https://docs.beets.io/en/stable/plugins/smartplaylist.html) name
your own files, so a player shows the tags in those and not the ones in the mount. For a mount with
`--template '$!{beets_path}'`, these settings make them name the files in the mount:

```yaml
smartplaylist:
  dest_regen: yes
  relative_to: /path/to/music    # the same folder as `directory:`; from beets 2.15 on, `library` will do
  prefix: /path/to/mount/        # the full path, with a / at the end
  # and your playlist_dir and playlists, as usual
```

Then update the playlists after each sync, in this order:

```bash
beet musefs
beet splupdate
```

The other way round, a playlist can name a path that the mount does not have yet. `smartplaylist` is meant to
update the playlists by itself too, but up to beets 2.15.0 [it does not](https://github.com/beetbox/beets/issues/7280).

`smartplaylist` works the paths out by itself and does not look at the mount, so some tracks do not match:

- **Of two tracks with the same path in beets, only one is in the playlist**, and nothing says so. The mount has both,
  the second with a ` (2)`. Give each its own path, with a track number or
  [`%aunique{}` or `%sunique{}`](https://docs.beets.io/en/stable/reference/pathformat.html) in your `paths:`.
- **A file whose extension musefs changes is not found**, such as an Opus file that is called `.ogg`, which the mount has
  as `.opus` ([the extensions](../guide/templates.md#names-musefs-makes)).
- **With any other template**, the entries are right only where it gives the same paths as your `paths:`.

If you need more than this, please [open an issue](https://github.com/Sohex/musefs/issues/new) and say how you use your
playlists.

### Tags you remove

If you remove a tag in beets, the next sync removes it from the store, and it stays away. The plugin keeps a list of
the tags it manages for each track, in the beets database only (`musefs_managed_keys`).

**To have the file's own value come back instead**, use `beet musefs --restore-backing`, or `restore_backing: yes`. It
runs `musefs scan --force` over the files being synced, and no others. **That replaces every tag and picture that the
store has for them**, those of other tools too. A file that is missing, or that cannot be read, is synced as without
the option. With `autoscan: no` it does so only together with `--revalidate`; otherwise run that scan yourself first.
If a file is replaced by a folder with the same name while `--restore-backing` is running, the songs in that folder can be restored too.

*Coming from a plugin before 2.0.0:* its list, `musefs_managed`, could not show where one name ended and the next
began. If it can be read in two ways, or has a name in it that is not the plugin's, such as that of a mapping you have
since removed, nothing is deleted by it. A tag that you removed in beets before the upgrade can then stay.
`--restore-backing` puts back what the file has.

### Tags changed in the file

If something other than beets changes a file's tags later, the store keeps its own for those that beets does not
manage. To take in the file's, run `musefs scan --force` over it, or sync with `--restore-backing`. Both replace all
that the store has for the file.

### Files that are gone

**The plugin never deletes a track by itself**, since a drive that is offline looks much like deleted files.

- **`beet musefs --revalidate`**, without a query, removes the tracks of files that are gone, as after a move, or after
  `beet remove -d`. It runs `musefs revalidate --prune`. Do it while the library is there.
- **If a whole folder is gone or empty, it keeps the tracks and says so.** Run
  `musefs revalidate --prune --recursive` for a folder that `beet remove -d` took along
  ([which flags](../guide/maintenance.md#what-a-prune-keeps)).
- **`beet remove` without `-d`** keeps the file, so its track stays too.
- **A file that beets knows and that is not there** is left out of a sync, and the plugin says how many there were. So
  is one whose place a folder has taken.
- **Art that nothing uses any more** goes with a prune over the library. Given single files, only if that deletes a
  track.

### When a sync is refused

- **The store has another version than the plugin.** The message says which is behind: upgrade the plugin, or run
  [`musefs migrate`](../guide/upgrading.md).
- **A track would have more tags or pictures than the mount can serve.** It is left as it was, and counted as invalid
  ([the limits](../architecture/store.md#what-one-track-can-hold)).

### Environment variables

`MUSEFS_FORCE` and `MUSEFS_PRUNE` do not reach the scans that the plugin runs. Other `MUSEFS_*` variables do.

## Other ways to install

**Without installing the plugin**, beets can load it from a folder. It still needs the shared library:

```bash
pip install python-musefs
```

```yaml
pluginpath: /path/to/musefs/contrib/beets/beetsplug   # this folder itself, not the one above
plugins: musefs
musefs:
  db: ~/musefs.db
```

**To work on it**, install both packages from a checkout:

```bash
pip install -e contrib/python-musefs       # shared library
pip install -e "contrib/beets[test]"       # plugin and what its tests need
```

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
