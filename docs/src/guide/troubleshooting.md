# Troubleshooting

**Start with `-v`.** By default musefs logs only failures. With `-v`, it also says what it does:

```bash
musefs mount /mnt/music --db library.db -v
```

```text
musefs mounted at /mnt/music: 41230 files in 3812 directories (Synthesis)
```

If the number of files is not what you expect, the store is not the one you meant, or was not scanned. How to do
this [under systemd](#reading-the-logs-under-systemd) and [in a container](#reading-the-logs-in-a-container) is
below.

## Common problems

| What you see | What to do |
| ------------ | ---------- |
| A song does not open, or stops with an I/O error | Its file changed since the last scan. Run [`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate). |
| After a remount or a clock change, *every* song on a drive fails | See [Drives & network storage](storage.md). |
| `store schema version … needs an explicit upgrade` | The store is from an older version. [Upgrade it](upgrading.md). |
| `database does not exist` | Run `musefs scan` first, or check `--db`. `mount` never makes a store. |
| `Permission denied` for the database or the mountpoint | You do not have access to one of the folders in its path. Fix the folder's permissions, or run musefs as a user who has access. |
| `Transport endpoint is not connected` for the mountpoint | An earlier mount there crashed or was killed. Run `fusermount3 -u <mnt>`, then mount again. |
| `the store is in use` | Unmount, and stop scans and plugins, before `vacuum` or `migrate`. |
| `fusermount3: mount failed: Permission denied` | [AppArmor](mounting.md#where-you-can-mount), or in a container [missing flags](containers.md#required-flags). |
| Another user, a media server or root cannot see into the mount | [`--allow-other`](configuration.md#ownership-and-permissions) |
| Songs are missing from the mount | Look at [what the scan skipped or failed](scanning.md#why-files-fail), and at `--skip-on-missing`. |
| A song is listed, and its file is gone | [Prune](maintenance.md#deleting-the-tracks-of-files-that-are-gone) its track. |
| Moved files lost the tags you edited | [Moved and renamed files](moving-files.md) |
| Other computers show old names | [Sharing the mount](mounting.md#sharing-the-mount-over-the-network) |
| `structure-only` is slower than expected | `-v` says whether the [kernel reads the files directly](#info--v). |
| A media server is slow, or musefs takes much memory | [Tuning](tuning.md) |

If none of this helps, please [open an issue](https://github.com/Sohex/musefs/issues/new), with what `-v` shows.

## Exit codes

| Code | Meaning |
| ---- | ------- |
| `0` | All went well. For `mount`: it was unmounted, also by Ctrl-C or `SIGTERM`. |
| `1` | It could not be done. The message begins with `musefs:`. |
| `2` | It was done, but not for everything ([below](#exit-code-2)). A mistake on the command line gives `2` as well, before anything is done. |
| `130` | `mount`: a second Ctrl-C or `SIGTERM` came before the first was done unmounting. The mount may be left behind. |

### Exit code 2

- **`scan` and `revalidate`**: a file failed, or changed while it was read, or a folder or link could not be read.
  Everything else is in the store. `--exclude` [leaves such a folder out](scanning.md#leaving-folders-out).
- **`revalidate --prune`**, with or without `--dry-run`: also if it kept tracks
  [whose folder is gone or empty](maintenance.md#what-a-prune-keeps).
- **`migrate`**: the store is upgraded, but the revalidate after it had failures, or files that are not there
  ([what to do](upgrading.md#the-revalidate-afterwards)).

So `musefs scan … && musefs mount …` does not mount a library that is incomplete.

## Raising log detail

musefs logs to **stderr**: your terminal, the journal or the log of the container.

| Flag | Level | What it adds |
| ---- | ----- | ------------ |
| *(none)* | `warn` | Failures only |
| `-v` | `info` | What musefs does |
| `-vv` | `debug` | Every single failure, and more on each operation |
| `-vvv` | `trace` | Nothing of musefs, only of the libraries it uses |

`-v` can come before or after the command.

**`RUST_LOG` does the same without the command line**, and wins over `-v`. It can also set the level of one part
of musefs:

```bash
RUST_LOG=info musefs mount /mnt/music --db library.db
RUST_LOG=warn,musefs_fuse=debug musefs mount /mnt/music --db library.db
```

The parts are `musefs`, `musefs_cli`, `musefs_core`, `musefs_db`, `musefs_fuse` and `musefs_format`. There is no
`MUSEFS_` variable for this.

Progress and summaries of `scan` and `revalidate` do not depend on the level: `--quiet` turns them off. A few
warnings about the command line, and the last line of a command that failed, are always printed.

## Reading the logs under systemd

The [user units](../integrations/systemd.md) send stderr to the journal:

```bash
journalctl --user -u musefs -f          # follow the mount
journalctl --user -u musefs-scan -e     # the last of a scan run
```

`ExecStart` in the shipped unit is a bare `musefs mount` driven by `MUSEFS_*`
environment variables, so the least invasive way to raise detail is the
environment rather than the command line — add `RUST_LOG=info` to
`~/.config/musefs/musefs.conf`, or set it in a drop-in
(`systemctl --user edit musefs`):

```ini
[Service]
Environment=RUST_LOG=info
```

Then `systemctl --user restart musefs`. Adding `-v` works too, but it means
editing `ExecStart` itself.

## Reading the logs in a container

stderr is the container's log stream, so nothing special is needed to capture
it:

```bash
docker logs -f musefs        # podman logs -f musefs
```

Raise detail with `-e RUST_LOG=info` on `docker run` / `podman run`, or by
appending `-v` to the command after the image name. If the container exits with `1` and
`musefs: mounting at /mnt/musefs: …`, it most likely lacks `--device /dev/fuse` or `--cap-add SYS_ADMIN`
([Required flags](containers.md#required-flags)).

## What the messages mean

### `warn`, the default

| Message | Meaning |
| ------- | ------- |
| `read(…) failed: …`, `lookup(…) failed: …` | A program asked the mount for something and got an error. |
| `read(…) rejected: EAGAIN` | Too many reads at once. The program was told to try again. |
| `skipping <path>: …` | A file that a scan did not take, and why. At most ten for each reason. |
| `failed 38: unparseable=30, …` | [The reasons](scanning.md#why-files-fail), counted |
| `walk errors 12: unreadable=9, symlink=3` | [Folders and links](scanning.md#other-lines-at-the-end) that could not be read |
| `<path>: stored without what could not be read of its metadata: …` | The file is served, without that tag or picture. |
| `track N: dropping tag key … (not a valid field name)` | FLAC and Ogg cannot hold a tag of that name. |
| `warning: N track(s) have not been re-probed since the store was upgraded …` | Run [`musefs revalidate`](upgrading.md#the-revalidate-afterwards). |
| `upgrading store schema at …; this is irreversible …` | The store is being [upgraded](upgrading.md). Older versions will not open it. |
| `the kernel would not drop …` | The kernel goes on using an old name or old contents. The name can stay until its cache time is over, the contents under `--keep-cache` for longer. Mount again to be rid of it, and please report it. |
| `incremental tree mutation failed …; falling back to full rebuild`, `poll_refresh_notify failed` | A refresh took the slow way, or will be tried again. |

At `error` there is only what should not happen: a bug that was caught, a scan that was cut short, or
`track N is not shown: …`, which means a bug or a damaged store. Please report those.

### `info` (`-v`)

- **The mount's own lines**: the store, the folder and the template, and then the number of files and folders.
- **How `structure-only` files are read.** If the kernel cannot read them directly, one of these says why, and musefs
  reads them itself:

  ```text
  FUSE passthrough unavailable; serving reads through the daemon: <error>
  StructureOnly mount without CAP_SYS_ADMIN: kernel passthrough unavailable; reads will be served by the daemon
  StructureOnly mount: kernel passthrough is Linux-only; reads will be served by the daemon
  ```

- **`skipped 42: jpg=20, cue=10, …`**: what a scan passed over, by extension.
- **Each track that a prune deletes.**
- **`changelog gap; falling back to full refresh`**: the store had more edits than the mount can follow one by one, so
  it read everything anew. That is slower, and nothing is wrong.
- **`store schema at … is now at version 4 (took 0.4s)`**: an upgrade is done.

### `debug` (`-vv`)

- Every failure that the limit below left out, marked `(over warn budget)`, and every skipped file past the first ten.
- `lookup(…) failed: no such inode: …` and the like. Programs often ask for names that do not exist. That is normal.
- `opendir(…) over the 1024-handle cap: serving it statelessly`: very many folders are open at once.
  `musefs_dir_handle_rejections_total` in the [metrics](tuning.md#metrics) counts these.
- Links that were followed, and files that were found twice.

## The serve-path warn limiter

A media server that goes through a library whose files have moved could fill the log with a line for each file. So the
mount writes at most **10 warnings in 30 seconds**. The rest go to `debug`, and the next warning says how many there
were:

```text
read(1042) failed: backing file changed since scan: /music/a.flac (317 similar serve-path warnings suppressed in the last 30s)
```

**Those 317 are not necessarily the same failure**, nor of the same file. To see them all, use `-vv`. To count them,
watch `musefs_serve_warns_suppressed_total` in the [metrics](tuning.md#metrics).

**Refreshes have a limit of their own**, also 10 in 30 seconds, for `poll_refresh_notify failed …` and
`incremental tree mutation failed …` together. If the store cannot be read, a mount tries again about once a second, also
while nobody uses it. Those warnings leave room for the ones above, and say `similar refresh warnings suppressed`. The
metric does not count them.
