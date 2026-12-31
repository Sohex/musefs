# Upgrading the store

**You need this only when you cross a major version**, as from 1.x to 2.x. Upgrading 2.0 to 2.1, or 2.1.3 to
2.1.4, never asks for it. That is a promise and not a habit: musefs does not build if such a step is added
anywhere but in a major release.

Until you have done it, every other command refuses the store, and changes nothing in it:

```text
musefs: opening database at library.db: store schema version 2 needs an explicit
upgrade to version 4 before this musefs build can open it; run `musefs migrate
--db <store>`. The upgrade rewrites the store in place and older musefs builds
will no longer open it, which is why it is not applied automatically
```

## The steps

1. **Unmount**, and stop everything else that uses the store: scans, plugins, a timer or a container.
2. **Run the upgrade.** It says what it will do, and asks before it does it. A copy of the store as it was is
   written beside it first.

   ```bash
   musefs migrate --db library.db
   ```

3. **Say yes to the revalidate that it offers.** Make sure first that your drives are connected. Until it has
   run, [moved files are not recognised](moving-files.md#after-an-upgrade-from-1x).
4. **Mount again.** Once all is well, you can delete the copy, such as `library.db.v2.bak`.

Going from 1.x to 2.0.0, the [release notes](../release-notes.md#upgrading-from-v130) say what else changes.
With systemd or containers, see there too: [systemd](../integrations/systemd.md),
[containers](containers.md#upgrading-from-1x).

It looks like this:

```text
store library.db is at schema version 2; this build needs 4.
  v3 (musefs 2.0.0) — widens the tags.value and track_art.description caps
  v4 (musefs 2.0.0) — clears every stored fingerprint and content hash; a revalidate recomputes them  [needs this command]
This rewrites the store in place. Once it is done, musefs builds older than this one will no longer open it.
store is 412.7 MiB; the upgrade needs, on each filesystem it writes to:
  /srv/musefs (the store, the snapshot): about 1.21 GiB free, has 27.7 GiB
  /var/tmp (SQLite's temporary files): about 412.7 MiB free, has 9.3 GiB
a snapshot will be written to library.db.v2.bak first.
Upgrade library.db now? [y/N]
```

If something still has the store open, `migrate` refuses to start:

```text
musefs: the store is in use — unmount the filesystem or stop any scan before migrating: <SQLite error>
```

## Going back

The copy is your store as it was. The number in its name is the version that the store had: `library.db.v2.bak` if it is
from musefs 1.1.0 to 1.3.0, and `library.db.v1.bak` if it is from 1.0.0 and no later 1.x opened it. `migrate` says the
name before it asks.

To go back to the older musefs, unmount, move `library.db` away along with `library.db-wal` and `library.db-shm` if they
are there, and copy the `.bak` file to `library.db`.

**If `migrate` fails or is interrupted**, the store is whole, and either still the old one or already upgraded:

- **Before the upgrade is written**, nothing has changed, and the older musefs still opens the store.
- **After it**, as while it compacts the store or revalidates, the store is upgraded. To go back, put the copy in its
  place as above. **With `--no-snapshot` there is no copy, and no way back.**

**Never run 1.0.0 on an upgraded store.** It does not notice, and may misread it. 1.1.0 to 1.3.0 refuse one.

To see which it is, ask for the version of the store. This only reads it, and needs `sqlite3`:

```bash
sqlite3 -readonly library.db 'PRAGMA user_version;'
```

| Answer | The store is from |
| ------ | ----------------- |
| `1` | musefs 1.0.0 |
| `2` | 1.1.0 to 1.3.0 |
| `4` | 2.0.0: it is upgraded |

Do not run `musefs migrate` to find out: with `--yes`, or `MUSEFS_YES` set, it upgrades an old store without asking.

## In scripts

`migrate` never waits for an answer if there is no terminal. Without `--yes` it then refuses, and says so. The
two offers after the upgrade count as declined unless you ask for them.

```bash
musefs migrate --db library.db --yes --revalidate
```

| Flag | Effect |
| ---- | ------ |
| `--yes` / `-y` | Upgrade without asking. |
| `--revalidate` / `--revalidate=false` | [Revalidate afterwards](#the-revalidate-afterwards), or do not. |
| `--vacuum` / `--vacuum=false` | Compact the store afterwards, or do not. On a store that is already upgraded it does nothing and says so: run `musefs vacuum`. |
| `--snapshot PATH` | Write [the copy](#the-snapshot) here instead of beside the store. |
| `--no-snapshot` | Make no copy. There is then no way back. |
| `--repair` | [Delete or correct](#rows-the-new-schema-refuses) what the new version does not take. Not together with `--no-snapshot`. |
| `--jobs N` | How many files the revalidate reads at once. |
| `--exclude NAME\|PATH` | Leave a folder or file out of the revalidate, [as elsewhere](scanning.md#leaving-folders-out). Can be repeated. |

`MUSEFS_DB`, `MUSEFS_YES` and `MUSEFS_JOBS` work too. A `MUSEFS_YES` in an environment file, such as that of a
systemd unit, therefore confirms the upgrade without asking. The other flags have no variable.

On a store that is up to date, `migrate` says so and changes nothing. So it can stay in a script in front of
`mount`.

## The revalidate afterwards

The upgrade clears the fingerprint of every track. The revalidate computes them again, records the inode of
each file [where musefs keeps that](storage.md#how-musefs-tells-that-a-file-has-changed), and restores what
each file says of its own pictures. A plain `scan` does not do this. The revalidate never prunes.

**If a file is not there, or fails, `migrate` exits with `2`**, although the store is upgraded
([#750](https://github.com/Sohex/musefs/issues/750)). Then:

1. Connect the drive that was missing. Or, if the files were deleted for good, remove their tracks with
   `revalidate --prune` ([which flags](maintenance.md#what-a-prune-keeps)).
2. Run `musefs migrate --db library.db --revalidate` again. On an upgraded store it does only the revalidate,
   and only while a track is still waiting for one.

**Until every track has had it, `mount`, `scan` and `revalidate` each print a warning** with how many are left
([#705](https://github.com/Sohex/musefs/issues/705)). That counts tracks with neither a fingerprint nor an
inode. Two kinds stay in it for longer:

- files that a revalidate cannot read again, such as a chained Ogg
  ([#747](https://github.com/Sohex/musefs/issues/747)), until `revalidate --prune` removes them;
- files scanned with `--checksum none` where no inode is recorded, until a revalidate with the default
  `--checksum`.

Tracks in a folder that you leave out with `--exclude` are left waiting too.

**It covers the deepest folder that all your tracks share.** If they share none below `/`, as with symlinks
into two separate disks, `migrate` does not offer it, and prints the command instead: run `musefs revalidate`
on each. If you asked for it with `--revalidate`, the command then fails once the store is upgraded. It does so
too if `--exclude` leaves out every track.

## The snapshot

Before it changes anything, `migrate` writes a compact copy of the store to `<db>.v<version>.bak`. That takes
about as long as a vacuum. The copy is of the store as it is: if that is damaged, so is the copy.

- It never overwrites a file. If a snapshot is there already, `migrate` refuses.
- If the upgrade fails after the copy was written, the copy stays. Before you run `migrate` again, move it away,
  or delete it if the store is fine.
- A file under the snapshot's name is always complete. The copy is written under another name first, synced to
  disk and then renamed. If a run is killed meanwhile, a file such as
  `library.db.v2.bak.partial-<pid>-<seq>-<nanos>`, with three numbers, is left. The next `migrate` names it and
  leaves it alone. You can delete it once you have made sure that it is not a file of yours with a name like
  that, and that no other `migrate` is running.
- The name cannot end in `-wal`, `-shm` or `-journal`, nor have files with those endings beside it. SQLite uses
  those names for its own files, and deletes them.
- **On FreeBSD, the filesystem needs hard links**, so FAT, exFAT and some network shares do not do. `migrate`
  then stops before the upgrade and changes nothing. Give `--snapshot PATH` on another filesystem. Linux and
  macOS have another way there.

## Disk space

`migrate` works out the free space it needs on each filesystem, and refuses at the start if one is short. As a
rule, with everything on one filesystem:

- **three times the size of the store**, or four with a vacuum afterwards;
- one less with `--no-snapshot`.

In detail, in multiples of the store's size on disk, with its `-wal` and `-shm`:

| Phase | Beside the store | The snapshot's filesystem | SQLite's temporary directory |
| ----- | ---------------- | ------------------------- | ---------------------------- |
| Checking the rows, and the upgrade | — | — | 1×, deleted afterwards |
| The snapshot | — | 1×, kept | — |
| The upgrade | 2× | 1× | — |
| A vacuum afterwards | 2× | 1× | 1× |

Each filesystem needs enough for its largest phase, adding up what that phase puts on it. A `--snapshot` in
another folder of the same disk counts against the same space.

- The first phase can need more in a store with few pictures: up to three times what is in the store besides
  them. It is checked on its own, before that phase runs.
- On a terminal, the vacuum counts until you have declined it with `--vacuum=false`, since you may accept the
  offer.
- SQLite's temporary directory is the first of `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`, `/usr/tmp` and `/tmp` that
  it can write to. If that is in memory, as `/tmp` often is, checking and vacuuming each hold a copy of the
  store in memory. Point `SQLITE_TMPDIR` at a disk with room to avoid that.

## When it refuses

`migrate` checks everything before it writes a copy or changes anything. When it refuses, nothing has happened
yet.

### Rows the new schema refuses

A row can fail the rules of the new version if it was written before there was such a rule, or by a tool that
turned the rules off:

```text
2 rows in this store are not valid under the new schema:
  tags: 1 row(s)
  art: 1 row(s)
  1 art row(s) hold a picture under a digest or length that is not its own: --repair corrects them
In all, --repair deletes 1 row(s), corrects 1 picture(s) and moves 0 picture link(s).
The refused rows were written before the constraint that now refuses them, or by a writer with the constraints turned off.
musefs: refusing to upgrade library.db: 2 row(s) would be rejected. Pass --repair to delete 1 and correct 1, or fix them yourself first. The upgrade changes nothing until this is resolved
```

You can fix the rows with whatever wrote them, or run `musefs migrate --db library.db --repair`. **`--repair` deletes them**,
apart from pictures, which it can correct:

- It deletes only after the copy has been written, so the rows are still in there.
- The number it gives is all that will go, with what belongs to a deleted row. That includes rows that point
  at a track or picture that does not exist, which a tool can leave behind if it has foreign keys turned off.
- The deletes are part of the upgrade. If that fails, they are undone with it, and the message says whether the
  store was rolled back and where the copy is.

**A picture with a wrong digest or length.** From 2.0.0, the `sha256` of a picture has to be 64 lowercase
hexadecimal characters ([#761](https://github.com/Sohex/musefs/issues/761)), and `byte_len` its length. musefs
and its plugins have always written them so. The picture itself is fine, so `--repair` keeps it and works out
the right values. If the same picture is there already, what used the wrong row uses that one, and keeps its own
type, dimensions and description.

A digest can also look right and be that of *another* picture, as when a tool resizes a cover and keeps the old
digest. That does not stop the upgrade, but `migrate` says how many there are, and `--repair` corrects them too.
Without it they stay, and a later `scan --force` fails for a file whose own picture has that digest.

**One path stored twice.** Before 2.0.0, a tool that wrote a path as bytes could add a second row for a file
that musefs already had. Now they are the same path, and only one row can keep it. `migrate` names each such path,
both tracks, and the one that `--repair` keeps:

- the one with tags or pictures;
- the older one, if neither has any;
- if both have, `--repair` cannot know which you want, and refuses. Delete the one you do not want yourself,
  which takes its tags with it, and run `migrate` again.

### Something that is not musefs's

The upgrade makes the tables anew, so a table, view, index, trigger or column that something else added would be
lost, and a trigger could act on what the upgrade does. `migrate` refuses a store that has one:

```text
musefs: refusing to upgrade library.db: it holds something that is not musefs's, and that the upgrade would lose: table my_notes (unexpected). If that is yours, copy what you need of it and drop just that, then run `musefs migrate` again. Nothing has been changed
```

musefs 1.x does not open such a store either.

It also refuses one of musefs's own tables that is defined in another way than musefs does it, as with an extra
foreign key, since the upgrade could then delete rows. **Do not drop such a table**: it holds what is in the
store. Put its definition back instead.

A store that musefs 0.x made is refused like this as well. Scan your music into a new store.

### A trial run that fails

Then `migrate` goes through the whole upgrade on a throwaway copy, without the pictures, in SQLite's temporary
directory. That finds what a check of the rows cannot, such as a trigger that is missing. If it fails there,
`migrate` says why and stops.

## Automatic upgrades

Most changes to the store are small, and the first musefs command that opens the store makes them. You can see
that in the log at `warn`. `musefs vacuum` does so too, before it compacts. A change that rewrites data, needs
the store's size again in free space, or ends compatibility with older versions waits for `musefs migrate`. While
one of those is waiting, no step is taken, not even an automatic one, so the version before still opens the store
([#749](https://github.com/Sohex/musefs/issues/749)). The bytes of the store's file can still change: closing it
can move what an earlier writer left in the `-wal` file into it.
