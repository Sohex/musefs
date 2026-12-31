# Scanning

<a id="scan"></a>

`musefs scan` reads the tags, the art and the place of the audio from your files, and puts them in the
store. It never writes to the files.

```bash
musefs scan /path/to/music --db library.db             # add what is new
musefs scan /path/to/music --db library.db --force     # read everything again, over your edits
```

**A plain `scan` only adds.** It makes the store if there is none, and leaves every track that is in it
alone. So it is safe to run again whenever you have new music.

**`--force` replaces the tags and art you edited** with those in the files. To take in files that changed
on disk and keep your edits, use
[`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) instead.

The formats are FLAC, MP3, M4A/M4B, Ogg and WAV ([Formats](../formats/overview.md)). You can name several
files or folders in one command.

| Flag | What it does |
| ---- | ------------ |
| `--force` | Read the tags and art of stored files again, over what you edited. |
| `--exclude NAME\|PATH` | [Leave a folder or file out](#leaving-folders-out). |
| `--follow-symlinks` | [Follow symlinks](#symlinks). Off by default. |
| `--jobs N` | How many files to read at once. `0`, the default, is one for each CPU. |
| `--checksum`, `--match` | [How moved files are recognised](moving-files.md#how-a-moved-file-is-recognised). |
| `--quiet`, `-q` | No progress and no summary, for scripts. Failures still go to stderr. |
| `-v`, `-vv` | [More detail in the log](troubleshooting.md#raising-log-detail). |

`musefs scan --help` lists them all, and `musefs --version` prints the version.

## What the counts mean

At the end, each target gets a line:

```text
scanned /path/to/music: 940 added, 12 moved, 12000 already present, skipped 310, failed 2 in 41 seconds
```

| Count | Meaning |
| ----- | ------- |
| `added` | New to the store. |
| `moved` | Recognised as a file that was elsewhere before, so its track went along with it. |
| `already present` | In the store before, and left alone. With `--force` it is `replaced`: read again, with the tags and art in the store replaced. |
| `skipped` | Not a supported audio format: cover art, `.cue`, `.log` and `.nfo` files, and the like. Hundreds or thousands are normal in a big library. |
| `failed` | **The one to watch.** Files that musefs took for audio by their extension, and could not parse, does not serve, or could not store. |

`scan` exits with `0` if all went well. It exits with **`2`** if a file failed, changed while it was read,
or is in a folder that musefs may not read. Everything else is in the store then. So
`musefs scan … && musefs mount …` stops, and does not mount an incomplete library. A hard error, such as a
missing target, exits with `1` ([all exit codes](troubleshooting.md#exit-codes)).

### Why files fail

The log names each file, and a last line counts the reasons:
`failed 38: unparseable=30, io=5, oversize=2, rejected=1`.

| Reason | Meaning |
| ------ | ------- |
| `unparseable` | The contents did not parse as the format the extension names. |
| `unsupported` | A kind of file musefs knows and does not serve ([below](#files-musefs-does-not-serve)). |
| `oversize` | A tag, picture or binary tag is over a [store limit](../architecture/store.md#the-external-writer-contract), or the file has [more of them than can be served](../architecture/store.md#what-one-track-can-hold). |
| `rejected` | The store refused the file's rows on a constraint. |
| `io` | The file could not be opened or read. |
| `checksum-failed` | The full-file hash `--checksum=full` asks for could not be computed. |
| `another-track` | Only of `revalidate`: the file seems to be the song of [another track](moving-files.md#files-that-took-each-others-names). |
| `not-checked` | Only of `revalidate`: the file could not be read when it was compared with the other tracks, and then could. That run prunes nothing. The next one does it again. |
| `possibly-moved` | Only of `revalidate`: another file cannot be read, and [may be what this track had](moving-files.md#if-one-of-them-cannot-be-read). |
| `panicked` | A bug in a parser, caught. The rest of the scan goes on. |

Nothing partial is stored for a failed file, so the mount never shows a track quietly missing its tags.
Please report `rejected` and `panicked`: unlike `oversize`, which names a documented limit, they are
shapes musefs did not anticipate.

### Other lines at the end

- **`walk errors N: unreadable=9, symlink=3`** counts folders and links that the scan could not read. They
  are in neither `skipped` nor `failed`, since nothing is known of the files in them. The run's last line
  has their number too, and the run exits with `2`. `symlink-cycle` counts links to a folder that has been
  walked already; nothing is left out for those.
- **`stored with problems N: metadata-read-in-part=N`** counts files that were stored without a tag or a
  picture that could not be read. A line for each says what is missing. These are no failures. `revalidate`
  says nothing of them, since it writes no tags.
- **A file that changed** while it was being read, or before what was read of it was stored, is in none of
  the counts. It is logged and nothing is stored; the next scan picks it up. The last line says how many
  there were, and the run exits with `2`.
- **`skipped 42: jpg=20, cue=10, log=8, <none>=4`**, with `-v`, says what was skipped, by extension.
  `appledouble` in it counts [files that macOS wrote beside your songs](#files-that-macos-writes-beside-songs).

The log names at most ten files for each reason, so that a share that vanished during the scan does not
fill it. The rest are at `-vv`. The counts are always complete.

### Progress

On a terminal, `scan` shows a bar with the position, the time left and the current file. Warnings are
printed above it. Elsewhere it prints `processed N/M (P%)` lines from time to time, and one that says it is
still working if none has come for ten seconds, or as soon as the file it is at is done if that takes
longer.

## Which files are read

musefs goes by the **extension only**. It does not look at the contents to find the format, and does not
try another parser. A FLAC that is named `.mp3` fails and is counted, and a track whose file you rename to
the extension of another format is gone from the mount. Give the file its right extension and scan again.

**Stray tags do not stop a scan.** ID3v2 tags in front of a FLAC, Ogg or WAV file are stepped over, and
fill in the tags and art that the file itself does not have
([Leading ID3 tags](../formats/flac.md#leading-id3-tags)). APE tags and padding in front of an
[MP3](../formats/mp3.md#where-the-tags-are), and tags appended to an
[M4A](../formats/m4a.md#lossy-edges), are stepped over unread. None of them is served.

### Symlinks

By default, symlinked files and folders are logged and skipped. `--follow-symlinks` walks them. A link is
judged by the file it points at, not by its own name: a link named `track` or `notes.txt` that points at a
FLAC is scanned as that FLAC, and one named `song.flac` that points at a text file counts as skipped. The
track is stored under the path that the link resolves to.

The flag also affects **hard links** (several names for the same file). This matters if your download folder and your
library contain hard links to the same songs:

- **By default**, each name gets its own track, so those songs show up twice.
- **With `--follow-symlinks`**, they show up once, if you scan one folder that contains both: `musefs scan music/`. If
  you list the folders separately, as in `musefs scan music/downloads music/artist`, they still show up twice.
  Duplicates that are already in the store stay there.

To avoid the duplicates without the flag, [exclude the download folder](#leaving-folders-out).

## Leaving folders out

`--exclude` leaves a folder or a file alone, with all that is in it. Repeat it for more:

```bash
musefs scan /mnt/music --db library.db --exclude lost+found --exclude '.Trash-*'
musefs scan /mnt/music --db library.db --exclude /mnt/music/incoming
```

You need it mostly when you scan a whole drive, rather than a folder on it. At the top of a
drive there are often folders that only root, or another user, may read, and
[a scan that cannot read a folder exits with `2`](troubleshooting.md#exit-codes):

| Folder | Where it comes from |
| ------ | ------------------- |
| `lost+found` | ext4, ext3 and ext2; other filesystems after a repair |
| `.snapshots` | snapper, mostly on btrfs |
| `.Trash-*` | deleted files of each user, by file managers |
| `.Trashes`, `.Spotlight-V100`, `.fseventsd` | macOS |

The warnings name the first ten folders that could not be read. `-vv` shows them all. If your music is in one folder of the
drive, scan that one, and you need no `--exclude`.

### Names and paths

- Without a slash it is a **name**, and counts at any depth below the target. `*` stands for
  any characters, and `?` for one. Quote those, or the shell may expand them. `'*.wav'`
  leaves out files. Upper and lower case differ.
- With a slash it is the **path** of one folder or file, as it would be for a target:
  `./incoming` is the one in the current folder. `*` and `?` mean nothing special here. A
  slash at the end makes no path of a name: `incoming/` is the same as `incoming`. Links in it
  are followed, also to a drive that is not mounted, but it is an error if musefs may not look at one. The
  path of each link counts as well as where it leads: if you replaced a folder with a link,
  tracks stored from that folder are left out too. If there is nothing at the path, a warning
  says so.
  Type it in the same upper and lower case as on the disk, also on a filesystem that ignores
  case, as that of macOS does by default. If the folder is gone by now, or a link has taken its
  place, nothing else tells musefs how its name was written, and tracks that are stored from it
  are not left out under another spelling.

### What happens to tracks in the store

`--exclude` is about what this run reads. Tracks that are in the store already stay there, and in the
mount. [`revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) takes it too, and neither
updates nor prunes such tracks. Give both the same.

A track that is left out does not move along with its file either. If you moved a song out of such a
folder, `scan` says so, and adds it as a new one with the tags in the file. To keep the tags you gave it,
run that scan without `--exclude`.

With `-v`, a line says how much each one left out.

### Targets and links

- A target that is itself left out is an error. So is a link to one, one whose own name is left out, or
  one inside another target that leaves it out.
- What a link of that name leads to is only known by the link: give the path of the link, not its name,
  if another target names the folder behind it.
- **With `--follow-symlinks`, one case is missed.** If a symlink outside an excluded directory points to a
  symlink inside it, and that second symlink points to a file or directory outside it, that file or
  directory is still scanned. With `--force`, this replaces the tags you edited for those files. Files
  stored in the excluded directory itself are not affected. To exclude the scanned files too, pass the
  path of the file or directory that the second symlink points to as another `--exclude`.

## Files that macOS writes beside songs

On drives and shares that have no room for its extra file data (exFAT, FAT, many network
shares), macOS keeps that in a second file: `._01.flac` beside `01.flac`. `scan` counts these
as `skipped`, and they do not change the exit code. It goes by the name, which begins with
`._`, and by the first eight bytes, `00 05 16 07 00 02 00 00`. A song that only has such a
name is scanned as any other. A `01.flac` with those contents still fails, since a song was
lost there.

This is the only kind of file that is treated so. Everything else that has the extension of
a song and does not parse is a failure, also if it is junk. These files are different: the
system writes them and not you, so there is nothing to fix. It gives them the extension of
music, which is the only reason why a scan takes them for songs. And no real song has
both that name and those bytes, though one could be constructed. To leave out others, use `--exclude`.

## Files musefs does not serve

A file counted `unsupported` is one musefs understands and cannot serve, or will not.
Its log line says which of these it is:

- **MP3**: AAC in ADTS frames, named `.mp3`
  ([MP3](../formats/mp3.md#what-is-taken-for-an-mp3)).
- **M4A**: a fragmented file, one with several `mdat` boxes or no `ftyp`, one with a
  video or second audio track, and one whose audio is elsewhere or cannot be moved
  ([M4A](../formats/m4a.md#what-is-not-served)).
- **Ogg**: a chained file, several streams end to end
  ([Ogg](../formats/ogg.md#one-bitstream-per-file)), and one whose audio begins on the
  last header page.
- **WAV**: RF64 and BW64, a waveform stored as `LIST('wavl')`, and a `fmt ` chunk after
  `data` ([WAV](../formats/wav.md#supported-surface)).

A file that contradicts itself about where its audio is counts as `unparseable`, and its log
line says `damaged file` and what is wrong with it. Players differ in what they make of one, or read
bytes that the served file has elsewhere.

If an earlier version stored a row for an `unsupported` file, no scan can refresh it, and every
`revalidate` counts it as failed until `musefs revalidate --prune` removes it, along
with any tags you had put on it.

With `--checksum none`, on a filesystem whose inode numbers musefs does not record (FAT,
network shares and the like), an unchanged file is not read again, so such a row counts
as unchanged and stays. Leave the option out to find it.

## Content checksums and move re-identification

A scan stores a fingerprint of each file, unless you turn that off with `--checksum=none`. When you move or rename
files and scan again, musefs knows most of them by it, and their tracks keep the tags and art you edited. **Scan
after you move files, and [see whether a track was left behind](moving-files.md) before you prune.**

A row moves only while its old file is gone. So a copy gets a track of its own, unless the original's
drive is offline when you scan the copy: then the track goes to the copy, with your edits.

[Moved and renamed files](moving-files.md) has the steps, the cases that are not recognised, and what
`--checksum` and `--match` change.
