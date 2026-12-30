# Scanning

`musefs --version` (or `-V`) prints the build version; `--help` on the root or
any subcommand lists its flags.

## Scan

```bash
musefs scan /path/to/music --db library.db             # additive ingest
musefs scan /path/to/music --db library.db --force     # reseed existing rows
```

`scan` probes each audio file (FLAC, MP3, M4A/M4B, Ogg, WAV), recording its
audio byte range, tags, and embedded art in the store. Bare `scan` is
additive: it leaves already tracked rows alone, while `--force` re-seeds
existing rows from disk, replacing their curated tags and art. (Refreshing
already-tracked files and pruning gone ones is the job of `musefs revalidate` —
see [Maintenance](maintenance.md#refreshing-the-store-musefs-revalidate).) It
takes one or more files or directories, and `--jobs N` controls probe
parallelism.

`--follow-symlinks` walks symlinked files and directories (off by default, so
symlinks are logged and skipped).
A followed link is judged by the file it points at, not by its own name: a link
named `track` or `notes.txt` that points at a FLAC is scanned as that FLAC, and
one named `song.flac` that points at a text file counts as skipped. It is stored
under the path it resolves to.

`--exclude` leaves something out: see [below](#leaving-folders-out).

`scan` (with or without `--force`) shows a live progress indicator: on an
interactive terminal, a discovery spinner followed by a determinate bar
(position, percent, ETA, current file); on a non-interactive stderr (piped or
logged), throttled `processed N/M (P%)` lines, and one that says it is still
working if none has come for ten seconds, or as soon as the file it is at is done if that takes longer. `--quiet` (`-q`) suppresses the
progress indicator and the per-target summary, for scripting; scan failures
still surface on stderr (raise detail with `-v`/`-vv`, or `RUST_LOG=info`).
Anything logged during the scan (skip warnings, per-file
failures) is printed above the bar, which is lifted out of the way and redrawn
underneath, so warnings stay readable and scroll back intact.

The per-target summary reads `scanned <target>: N file(s), Z already present,
skipped X, failed Y in <elapsed>`, where `N` counts the files stored or
refreshed. `already present` counts files bare `scan` skipped because they were
already tracked. `skipped` counts every file that isn't a supported audio format
— cover art, `.cue` / `.log` / `.nfo` sidecars, and anything else non-audio — so
a large `skipped` number (hundreds or thousands on a big library) is expected,
not an error. A per-extension breakdown of the skip count is logged at end of
scan at `info` (e.g. `skipped 42: jpg=20, cue=10, log=8, <none>=4`, so it needs
`-v` or `RUST_LOG=info`), letting you tell expected sidecars from anything
genuinely unexpected. `appledouble` in it counts [files that macOS wrote beside your
songs](#files-that-macos-writes-beside-songs). `failed` is the one to watch: those are audio files musefs
recognised by extension but could not parse, does not serve, or could not store.
Its own breakdown by reason is logged at end of scan too — `failed 38:
unparseable=30, io=5, oversize=2, rejected=1` — at `warn`, so it is visible
without `-v`; a further `walk errors N: unreadable=9, symlink=3` line accounts
for directories and entries the walk itself could not read (those are counted in
neither `skipped` nor `failed`, since no file was ever queued for them). The run's last
line has their number too, and the run [exits with `2`](troubleshooting.md#exit-codes).
`symlink-cycle` counts links to a folder that has been walked already. Nothing is left out
for those.

The reasons are:

| Reason | Meaning |
| ------ | ------- |
| `unparseable` | The contents did not parse as the format the extension names. |
| `unsupported` | A kind of file musefs knows and does not serve ([below](#files-musefs-does-not-serve)). |
| `oversize` | A tag, picture or binary tag is over a [store limit](../architecture/store.md#the-external-writer-contract), or the file has [more of them than can be served](../architecture/store.md#what-one-track-can-hold). |
| `rejected` | The store refused the file's rows on a constraint. |
| `io` | The file could not be opened or read. |
| `checksum-failed` | The full-file hash `--checksum=full` asks for could not be computed. |
| `another-track` | Only of `revalidate`: the file seems to be the song of [another track](maintenance.md#files-that-took-each-others-names). |
| `not-checked` | Only of `revalidate`: the file could not be read when it was compared with the other tracks, and then could. That run prunes nothing. The next one does it again. |
| `panicked` | A bug in a parser, caught. The rest of the scan goes on. |

Nothing partial is stored for a failed file, so the mount never shows a track
quietly missing its tags. `rejected` and `panicked` are worth reporting: unlike
`oversize`, which names a documented limit, they are shapes musefs did not
anticipate.

A file that changes while it is being read, or before what was read of it is stored,
is in none of these counts. It is logged and nothing is stored; the next scan picks it
up. The last line says how many there were, and the run exits with `2`.

A file whose tags or pictures could only be read in part is stored without the parts
that could not, and is not a failure. The scan logs a line saying what is missing, and
a last one, `stored with problems N: metadata-read-in-part=N`, counts such files.
`revalidate` says nothing of them, since it writes no tags.

Per-file skip messages are capped at ten per reason per scan; the rest drop to
`debug` (`-vv` / `RUST_LOG=debug`) so an unreadable subtree or a share that
vanished mid-scan cannot emit one line per file. The end-of-scan breakdowns
carry the full counts either way. Format dispatch is by **extension only** —
there is no content sniffing to find the format, and no fallback to another parser, so a file
whose contents don't match its extension (e.g. a FLAC named `.mp3`) is handed
to the wrong parser, fails, and is counted here rather than retried. Renaming
files across formats makes them vanish from the mount; fix the extension and
rescan.

Tags and padding where a format has no place for them do not stop a scan. ID3v2
tags in front of a FLAC, Ogg or WAV file are stepped over, and their tags and
cover art fill in what the file itself does not carry (see
[Leading ID3 tags](../formats/flac.md#leading-id3-tags)). APE tags and padding in
front of an [MP3](../formats/mp3.md#where-the-tags-are), and tags appended to an
[M4A](../formats/m4a.md#lossy-edges), are stepped over unread. None of them is
served.

If any file fails (`failed Y` with `Y > 0`), changes while it is read, or is in a folder
that musefs may not read, `scan` exits **2** even though the
batch otherwise completes and the parseable files are ingested — so a pipeline
like `musefs scan … && musefs mount …` stops on a partial or total ingest
failure rather than mounting an incomplete library. A successful scan exits `0`;
a hard error (a missing target, an unreadable DB) still exits `1`. The exit code
is the only machine-detectable signal; per-file failures otherwise surface only
on stderr. The full exit-code contract, and how to raise log detail on those
failures, are in
[Logging & troubleshooting](troubleshooting.md#exit-codes).

### Files that macOS writes beside songs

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

### Leaving folders out

`--exclude` leaves a folder or a file alone, with all that is in it. Repeat it for more:

```bash
musefs scan /mnt/music --db library.db --exclude lost+found --exclude '.Trash-*'
musefs scan /mnt/music --db library.db --exclude /mnt/music/incoming
```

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

It is about what this run reads. Tracks that are in the store already stay there, and in the
mount. [`revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) takes it too, and
neither updates nor prunes such tracks. Give both the same. Nor does a track that is left out
move along with its file: if you moved a song out of such a folder, `scan` says so, and adds it
as a new one with the tags in the file. To keep the tags you gave it, run that scan without
`--exclude`. With `-v`, a line says how much
each one left out. A target that is itself left out is an error, and so is a link to one, one
whose own name is left out, or one inside another target that leaves it out. What a link of that name leads to is only
known by the link: give the path of the link, not its name, if another target names the folder
behind it.

With `--follow-symlinks`, `--exclude` misses one case. If a symlink outside an excluded directory
points to a symlink inside it, and that second symlink points to a file or directory outside it,
that file or directory is still scanned. With `--force`, this replaces the tags you edited for those
files. Files stored in the excluded directory itself are not affected. To exclude the scanned files
too, pass the path of the file or directory that the second symlink points to as another `--exclude`.

### Files musefs does not serve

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

### Content checksums and move re-identification

`--checksum=none|fingerprint|full` (env `MUSEFS_CHECKSUM`, default
`fingerprint`) controls what content checksums `scan` computes and stores.

- **`none`** — no checksums (legacy behavior).
- **`fingerprint`** — compute a cheap fingerprint for each file, from the bytes that
  its tags and art are in, where its audio is, and three
  bounded windows of audio sampled at the start, midpoint and end of the audio
  region ([exactly what](../architecture/store.md#the-external-writer-contract)). This is the default: it rides the existing probe, adding at most
  24 KiB of positioned reads per file and no whole-file pass, and it is
  sufficient for routine move detection. The audio windows are what make it so
  for every format — without them, two different MP3, M4A, Ogg or WAV files
  with the same tags, the same art and an equal audio length share one
  fingerprint, and a move can retarget the wrong row. It samples the audio
  rather than hashing all of it, so it remains a heuristic: two files that agree
  on every sampled window and differ only between them still collide.
- **`full`** — fingerprint plus an eager full-file SHA-256. Use this when you
  want collision-proof retargeting or a forensic content identity for every
  file. A file this tier cannot hash is **failed**, not ingested one tier
  lower: it is counted in `failed` (under `checksum-failed` in the end-of-scan
  breakdown) and so reaches the exit-`2` partial-failure signal.

`--match` (env `MUSEFS_MATCH`) governs how a fingerprint match is confirmed
before a moved file is retargeted:

- **`auto`** (default) — escalate when there is something to escalate to:
  full-hash the new file when the matched candidate already has a
  `content_hash`, and trust the fingerprint alone when it does not.
- **`fast`** — a fingerprint match is always sufficient; never reads the full
  file, even when a stored `content_hash` exists.
- **`strict`** — require a full-hash match; if the matched candidate has no
  stored `content_hash`, refuse the retarget and insert a fresh row instead.

With any of them, a file whose size, times or inode have changed since the scan read it gets a
track of its own.

**Upgrading from musefs 1.3.0 or earlier.** Every command other than
`migrate` refuses a 1.3.0 store until `musefs migrate --db library.db` upgrades it (see
[Maintenance](maintenance.md#upgrading-the-store-musefs-migrate)). That upgrade
clears every stored fingerprint, because the value now includes sampled audio
and the old ones were computed without it. The next `revalidate` recomputes
them with no flag needed, since it re-probes a row missing the checksum its tier
asks for; a plain `scan` does not, because it leaves already-tracked rows alone.
Until then those rows cannot be move-recovered, exactly as an unfingerprinted
row never could, so run one pass before moving files around, and `mount`,
`scan` and `revalidate` each print a warning with the number still waiting.
The upgrade clears every stored `content_hash` too. Before #689 was fixed, a
fingerprint-tier rescan of a rewritten file could keep the old bytes' hash, so
none is carried across. Run `musefs revalidate --checksum=full` to recompute
them; until then `--match=auto` confirms a move by fingerprint alone, and
`--match=strict` refuses to retarget.

**Move re-identification workflow.** After moving or reorganizing your backing
library, run a normal `musefs scan` on the new locations. For each file not
already in the store, the scanner looks up rows whose fingerprint matches and
whose old path is gone, and retargets the unique match in place — its `id`,
tags, and art are preserved. Move recovery only applies to rows that were
fingerprinted before the move. Rows scanned under `--checksum=none` have no
fingerprint, and once their files move nothing can give them one: `revalidate`
ignores files at new paths, and the old ones are gone. Run a fingerprint-tier
`musefs revalidate` over them *before* moving the files, while each row still
points at its file.

Scan between moving files and saving them in a tagger. A file that was moved and also
rewritten is not recognised, even if the tagger wrote the same tags, only in other bytes: it
gets a new track without the tags you edited, and a prune deletes the old one.

A `content_hash` only ever describes the file a row currently points at. A pass
that computes no full hash — a `fingerprint`-tier revalidate of a rewritten file,
or a `--match=fast` retarget that confirms nothing — clears the column rather than
leaving the previous bytes' hash standing. A `revalidate --checksum=full`
restores it. A pass over a file that has not changed keeps the hash it already
has, so a cheap pass never undoes an expensive one. A `chmod` counts as a change here:
it moves the file's ctime, and a fingerprint is not enough to stand in for a full hash. For
the same reason, a file whose ctime moved and that gets its first full hash gets a new
mtime in the mount, once, even if a `chmod` was all it was.

`revalidate` does not read a file again that has the size, mtime, ctime and inode it had and
all the checksums the tier asks for. `--checksum=full` is therefore no check for bytes that
went bad on the disk.

**Copies.** A row moves only while its old file is gone, and the scan looks again just
before it moves the row. A copy of a file that is still there gets a track of its own. If
the original's drive is offline when you scan the copy, musefs cannot tell that from a
move: the track goes to the copy, with the tags you edited. Once the drive is back, a
scan gives the original a new track, with the tags in the file. Bring the drive back
before you scan if the original is to keep its tags.

Run `scan` after a move and ideally **before** any `revalidate` — `revalidate`
only refreshes already tracked rows, so a moved file must be re-seeded before
the maintenance pass can see it. Use `revalidate --prune` only when you are
ready to drop missing rows.
