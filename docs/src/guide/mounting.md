# Mounting & path templates

## Mount

```bash
musefs mount /path/to/mountpoint --db library.db \
    --template '$albumartist/$album/$title' \
    --default-fallback Unknown \
    --fallback albumartist='Unknown Artist' \
    --mode synthesis        # or: structure-only
```

`mount` blocks until the filesystem is unmounted (`fusermount3 -u`, or
Ctrl-C).

> **`mount` never creates the store** — unlike `scan`, it requires a populated
> DB to already exist and exits non-zero otherwise. Interactively this is
> invisible (the `scan` → `mount` quick start always seeds it first), but it
> bites automation: a `mount` started at boot before anything has scanned
> hard-fails (and crash-loops under `Restart=`). Seed the store with an initial
> `scan`, or order the mount after it — see
> [`contrib/systemd`](../integrations/systemd.md).
>
> The same happens to a mount started over a store an older musefs left: 2.0.0
> refuses it until `musefs migrate --db <store>` upgrades it (see
> [Maintenance](maintenance.md#upgrading-the-store-musefs-migrate)). Until the
> revalidate that follows has run, `mount` also prints a warning with the number
> of tracks still waiting.

> **Mounting at an arbitrary path may be denied by AppArmor.** On distros that
> ship an AppArmor profile for `fusermount3` (Ubuntu 25.04 and later),
> unprivileged FUSE mounts are only allowed when the mountpoint is under a
> whitelisted prefix — the shipped profile permits `$HOME/**`, `/mnt`, `/media`,
> `/tmp`, `/cvmfs`, `$XDG_RUNTIME_DIR`, plus flatpak dirs. Mounting elsewhere
> (e.g. a data volume at `/data/...`) fails with `fusermount3: mount failed:
> Permission denied`, and the kernel audit log shows
> `apparmor="DENIED" operation="mount" … profile="fusermount3"`. The mountpoint's
> own ownership is irrelevant — AppArmor rejects the `mount()` syscall first. Fix
> it by mounting under a permitted prefix, or by whitelisting your prefix in
> `/etc/apparmor.d/local/fusermount3` (the shipped profile ends with
> `include if exists <local/fusermount3>`).

Two modes:

- **`synthesis`** (default) — files carry metadata freshly generated from
  the store, spliced ahead of the original audio bytes.
- **`structure-only`** — files are served byte-for-byte as they are on disk;
  only the directory tree is virtual.

Edit tags or art in the database while mounted (another `scan`, a
beets/Picard/Lidarr sync, raw SQL) and the view refreshes automatically.

Run `musefs <command> --help` for the full flag list.

### Sharing the mount over the network

NFS and Samba can share a mount that was made with `--allow-other`. Retags and new songs then reach
the clients too, with these exceptions.

#### Over NFS

Give the export an `fsid`, since NFS cannot tell a FUSE mount by itself:

```text
/mnt/music  192.168.1.0/24(ro,fsid=1,no_subtree_check)
```

A client goes by the time of a folder to tell whether the list it has is still good, and musefs
moves that when something in the folder changes. In our tests, clients had the new names within
seconds. One that keeps file attributes for longer can take as long as that, which is up to a minute with
the usual mount options of Linux.

**With NFS 3, a song that is open can fail with "Stale file handle".** That can happen if the server
drops the file from its cache meanwhile, such as when it is short of memory. With NFS 4.2 it did not
happen in our tests. You are affected if all of this is so:

- A song stops, or does not go on after a pause, and the player or its log says `Stale file handle`
  (`ESTALE`). Playing it again works at once.
- The client uses NFS 3: `nfsstat -m` there shows `vers=3` for the share.
- musefs is running, and its log says nothing about it. If every file fails until musefs runs again,
  that is because it was stopped, which is something else.

We have only seen this by making a server drop its caches. If you meet it in actual use, please
[open an issue](https://github.com/Sohex/musefs/issues/new).

#### Over SMB

**With Samba 4.22 or later, a client can go on showing the old names after a retag, and miss new
songs.** Samba lets clients keep the list of a folder until it tells them of a change (a "directory
lease"), and it does not learn of the changes that musefs makes. A client that leaves the folder alone
for a while asks again. One that keeps looking at it may not.

You can turn that off in the `[global]` section of `smb.conf`:

```ini
smb3 directory leases = no
```

- **Turn leases off** if clients stay connected, and should see retags and new songs soon. In our tests
  they did the next time they listed the folder. We cannot promise that for every client, since each
  has caches of its own.
- **Leave them on** if your library seldom changes, or if browsing over a slow connection matters more.
  With leases, clients answer from their cache. Without them they ask the server more often, which
  shows most with large folders.

**The setting is for the whole Samba server**, so every other share loses its leases as well.

### Raising log detail

A mount logs at `warn` by default, which means it says nothing while it is
working normally. The lines that explain what it *did* — the post-mount summary
naming the store, mountpoint, and file/directory counts, and whether reads are
being served by the kernel or by the daemon — are `info`, so add `-v` (or set
`RUST_LOG=info`) when a mount is not behaving as expected:

```bash
musefs mount /path/to/mountpoint --db library.db -v
```

See [Logging & troubleshooting](troubleshooting.md) for the full level model,
the serve-path warn limiter, and reading the log under systemd or in a
container.

### Path templates

Paths come from a beets-style template (matched case-insensitively;
any tag key in the store works):

- `$field` / `${field}` — substitute a tag field (e.g. `$artist`, `$album`,
  `$title`, `$tracknumber`, `$date`, `$genre`).
- `${albumartist|artist}` — **fallback chain**: the first present field wins,
  before the `--default-fallback` value (default `Unknown`) is used.
- `${field:0<width>}` — **zero-pad**: left-pad the value's leading run of digits
  with `0` up to `width`, so `${tracknumber:02}` turns `3` into `03` and
  leaves `12` alone. It never truncates (`123` stays `123`) and leaves a value
  with no leading digit untouched (`A1` stays `A1`). A track number stored as
  `N/M` (common in M4A) has only its leading number padded: `3/12` becomes
  `03_12`, the `/` being sanitized to `_` like any other field. The spec goes
  after the *last* `:` in the braces and applies to whichever field of a
  fallback chain wins (`${track|trackno:02}`), so write it once: a spec on an
  earlier field of the chain is rejected. It also pads a per-field
  `--fallback` value, but not `--default-fallback`. Only the braced form takes
  a spec — `$tracknumber:02` is still `$tracknumber` followed by the text
  `:02`. Widths go up to 255, and a malformed spec (`${title:2x}`) or a spec on
  a `$!{…}` path field is rejected at mount time like any other template error.
  A tag key that itself contains a colon takes one more after it, an empty spec,
  anywhere in a chain: `${my:key:}`, `${my:key:|title}`. That includes the
  M4A tags that musefs has no name for (`${mp4:©nrt:}`), and the MP3
  comment and lyrics keys, some of which already end in a colon: a comment with
  a language and no description is stored as `id3:COMM:eng:`, so write
  `${id3:COMM:eng::}`.
- `${field:year}` — **the year of a date**: `${date:year} - $album` gives
  `1999 - Album` for `1999`, `1999-04-05` and `05.04.1999` alike. It takes four
  digits at the start of the value, or else at its end, that are not part of a
  longer number and not `0000`. Nothing else is checked, so `Live at 1200` has the
  year `1200`. A value without a year, such as `19990405` or `05.04.99`, counts as
  missing, so the search goes on in the usual order: each field's value and then its
  own `--fallback`, before the next field of the chain, and `--default-fallback` at
  the end. With `${originaldate|date:year}`, a `--fallback originaldate=1990` is
  therefore used before the `date`. **With `--skip-on-missing`, a track is hidden if
  no field of the chain has a year that can be read**, in its value or its
  `--fallback`, unless the field is in a `[ … ]` section.
- `${field:.<n>}` and `${field:-.<n>}` — **cut**: keep the first or the last `n`
  characters, from 1 to 255. A shorter value stays whole.
  - Alphabetical folders: `${albumartist:.1}/$albumartist/$album/$title` puts ABBA
    under `A/ABBA`.
  - Catalog numbers: of `CAD 3420`, `${catalognumber:.3}` is the label's `CAD`, and
    `${catalognumber:-.4}` the number `3420`. The length is fixed, so this suits
    labels whose numbers all look alike.

  A cut takes the characters as they are: `a` and `A` get a folder each (but for a
  mount with `--case-insensitive`, the default on macOS), a space at the end stays,
  and an accent stored as a character of its own can be cut off. **An artist such as
  `.38 Special` gets no folder for its letter**, since a folder cannot be called `.`:
  it is listed beside the letters.

  What is said of zero-padding above goes for the year and for cuts too: one spec,
  after the last field of a chain, only in braces, and not on `$!{…}`.
- A missing field resolves in order: the field's value, then a **per-field
  fallback** from `--fallback FIELD=VALUE` (repeatable, e.g. `--fallback
  albumartist='Unknown Artist'`), then `--default-fallback`. Per-field
  fallbacks let one field default differently from the rest.
- `--skip-on-missing` — drop a track from the mount entirely when a **top-level**
  template field stays unresolved, instead of substituting `--default-fallback`.
  Per-field `--fallback` chains and `[ … ]` sections are unaffected (a field
  resolved via its fallback counts as present, and section fields stay optional).
  Handy when an external tool tags only some tracks, e.g.
  `--template '$!{beets_path}' --skip-on-missing` hides tracks beets left without
  a `beets_path` (such as deduplicated albums). A file that is open when its track
  drops out can be read to its end.
- `[ … ]` — **conditional section**: the bracketed text is emitted only when at
  least one field inside it is present. So `$album[ - CD $disc]` yields
  `Album - CD 2`, or just `Album` on a single-disc release. Write `$[` / `$]`
  for literal brackets.
- `$!{field}` — **path field**: the value's `/` are kept as directory
  separators (each segment sanitized; empty/`.`/`..` dropped). Lets an external
  tool precompute a whole relative path into one tag and mount it as
  `--template '$!{beets_path}'`.

The padding width is fixed per mount, not per album: an album with more than 99
tracks under `${tracknumber:02}` renders `99`, then `100`, which a plain
lexicographic listing sorts between `10` and `11`. Use `:03` if your library
has such albums and you sort that way; it pads every album to three digits.

musefs adds the extension, so leave it out of the template. It is `.flac`, `.mp3` or `.wav`
as in the original, and `.m4b` for an audiobook that is called so, or else `.m4a`. For an Ogg file it
goes by the codec, whatever the original is called: `.opus`, `.ogg` for Vorbis and `.oga` for FLAC.

Anything else is literal. Name collisions get a deterministic `(2)`, `(3)`, …
suffix. Every rendered component is capped at 255 bytes (NAME_MAX, truncated on
a UTF-8 boundary, extension preserved), and a plain field whose value is
exactly `.` or `..` is dropped rather than creating an unusable directory. The
default template is `$albumartist/$album/$title`.

Brackets and braces must be balanced: an unclosed `[` section or an
unterminated `${` / `$!{` field is rejected at mount time with an error naming
the problem, rather than silently folding the rest of the template into the
open construct. To check a template before committing to a mount, add
`--dry-run`: it validates the template, prints a sample of the paths the mount
would expose along with the total file and directory counts, then exits without
mounting.
