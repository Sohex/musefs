# Mounting

```bash
musefs mount ~/mnt/music --db library.db
```

This shows the library in the store at `~/mnt/music`. The folder must exist. `mount` keeps running until
you press Ctrl-C or unmount it with `fusermount3 -u ~/mnt/music` (`umount` on FreeBSD and macOS). To have it
start at login, use the [systemd units](../integrations/systemd.md).

**Edits show up by themselves.** Scan again, sync from beets, Picard or Lidarr, or change the store with
SQL, and the mount follows within about a second of being looked at.

**The store has to exist.** `mount` never makes one, unlike `scan`, and fails without it. That matters when
it starts at boot before anything was scanned: run a first `scan` by hand, or order the mount after it. A
store from musefs 1.x is refused until you have [upgraded it](upgrading.md).

The flags most people want:

| Flag | What it does |
| ---- | ------------ |
| `--template` | [How folders and files are named](templates.md). `$albumartist/$album/$title` by default. |
| `--dry-run` | Shows a sample of the paths, and does not mount. |
| `--allow-other` | [Lets other users in](configuration.md#ownership-and-permissions), such as a media server. |
| `--mode` | [What is served](#two-modes). |
| `-v` | [Says what the mount does](troubleshooting.md#raising-log-detail): how many files it has, and how it serves them. |

[Tuning](tuning.md) has the flags for speed and memory, and `musefs mount --help` lists them all.

## Two modes

- **`--mode synthesis`** (the default): files have the tags and art of the store, in front of the original
  audio.
- **`--mode structure-only`**: files are served byte for byte as they are on disk. Only the folders and
  names are made by musefs. On Linux 6.9 and later the kernel can read them directly, if musefs has
  `CAP_SYS_ADMIN`.

## Path templates

`--template` sets the folder and name of each song, from its tags:

```bash
musefs mount ~/mnt/music --db library.db \
    --template '${albumartist|artist}/[${date:year} - ]$album/${tracknumber:02} $title'
```

[Path templates](templates.md) has the syntax, examples, and what happens when a tag is missing.

## Upper and lower case

`--case-insensitive <true|false>` says whether names that differ only in case count as the same. The default
is `true` on macOS and `false` on Linux and FreeBSD.

If it is on, folders that differ only in case are merged into one, under the spelling that was seen first,
and files get a number, as in `Song (2)`. After an edit, such a mount builds its whole tree anew instead of
only what changed.

Names are compared in lowercase, in any alphabet: `BJÖRK` and `Björk` are the same. These stay different, though a
Mac's own disk usually takes them for the same:

- `Straße` and `STRASSE`: `ß` is not compared as `ss`.
- Two names that look alike, where one has `é` as a single character and the other as an `e` with a separate accent.

So you can get two folders where you expect one. Giving both the same spelling in your tags merges them. We know of
nobody who has met this. If it is a problem for you, please [open an issue](https://github.com/Sohex/musefs/issues/new),
and this will be looked at again.

## Where you can mount

**On Ubuntu 25.04 and later, AppArmor lets you mount only under certain folders**: `$HOME/**`, `/mnt`,
`/media`, `/tmp`, `/cvmfs`, `$XDG_RUNTIME_DIR` and those of flatpak. The same goes for other distributions
with an AppArmor profile for `fusermount3`. Elsewhere, such as at `/data/music`, you get:

```text
fusermount3: mount failed: Permission denied
```

The kernel's audit log then has `apparmor="DENIED" operation="mount" … profile="fusermount3"`. Who owns the
folder makes no difference. Mount under one of those folders, or allow yours in
`/etc/apparmor.d/local/fusermount3`, which the shipped profile includes if it exists.

## Sharing the mount over the network

NFS and Samba can share a mount that was made with `--allow-other`. Retags and new songs then reach
the clients too, with these exceptions.

### Over NFS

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

### Over SMB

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
