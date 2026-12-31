# Running musefs as a systemd user service

These units mount your library when you log in, and scan it once a day. They run under your own account, without root.
They are in [`contrib/systemd/`](https://github.com/Sohex/musefs/tree/main/contrib/systemd):

- `musefs.service` mounts.
- `musefs-scan.service` and `musefs-scan.timer` run `musefs scan` and `musefs revalidate` every day. You can leave
  them out.
- `musefs.conf.example` has the common settings, with comments.

## Install

**1. Copy the files**, from `contrib/systemd/`:

```bash
mkdir -p ~/.config/systemd/user ~/.config/musefs
cp musefs.service musefs-scan.service musefs-scan.timer ~/.config/systemd/user/
cp musefs.conf.example ~/.config/musefs/musefs.conf
```

**2. Set `MUSEFS_MOUNTPOINT` and `MUSEFS_DB`** in `~/.config/musefs/musefs.conf`. Write the paths out in full: `~` and
`%h` do not work there. The folder to mount at has to exist.

**3. Scan once.** The mount does not start without a store:

```bash
mkdir -p ~/.local/share/musefs                              # the folder of your MUSEFS_DB
musefs scan ~/Music --db ~/.local/share/musefs/library.db   # your MUSEFS_DB
```

**4. Turn the mount on:**

```bash
systemctl --user daemon-reload
systemctl --user enable --now musefs.service
```

**5. Turn the daily scan on**, if you want it. First set the path of your library in `musefs-scan.service`:

```bash
systemctl --user daemon-reload
systemctl --user enable --now musefs-scan.timer
```

On a server where you are not logged in, also run `loginctl enable-linger <user>`. Without it, your units run only while
you are logged in.

## The daily scan

It runs two commands:

- **`musefs scan` adds every new file.** One that was moved keeps its track, if musefs
  [recognises it](../guide/moving-files.md#what-is-not-recognised).
- **`musefs revalidate` refreshes the tracks of files that changed.**

It deletes no track, so the mount goes on listing files that are gone. The log says how many are `missing`.

**If anything failed, the unit fails**, and the timer goes on all the same. A single file that musefs cannot read is
enough. `systemctl --user --failed` lists the unit, and `journalctl --user -u musefs-scan` has the reason.

### Deleting the tracks of files that are gone

`musefs-scan.service` has a second `ExecStart=` line, commented out, with `--prune`. Use it in place
of the first if you delete music now and then and want its tracks to go by themselves.

Leave it out if you edit tags in musefs and part of the library can be away, or if you tag and
rename files yourself. A deleted track takes its edited tags with it, and nobody is there to look
at what goes. You can prune by hand instead, and see first what would be deleted:

```bash
musefs revalidate ~/Music --prune --dry-run --db ~/.local/share/musefs/library.db
```

With that line:

- It prunes only after a scan without failures.
- It also deletes the tracks of files that this version [refuses as
  unsupported](../guide/scanning.md#files-musefs-does-not-serve).
- If the whole library is on a drive that is not mounted, its tracks are kept and the unit fails.
  **Name a drive that is mounted inside the library as a target of its own**, as in
  `sh %h/Music %h/Music/usb`. Without that, its tracks are deleted while it is away if there is
  anything in its folder that is not hidden.
- After you delete a whole folder, its tracks are kept and the unit fails. Run the prune by hand
  with `--recursive` then, as [the maintenance page](../guide/maintenance.md#what-a-prune-keeps)
  describes. Do not put `--recursive` or `--confirm` in the unit, where nobody has checked that the
  drives are there.

### Copying the store first

`musefs-scan.service` has an `ExecStartPre=` line, commented out, that
[copies the store](../guide/maintenance.md#copying-the-store-first) before each run. It needs the
`sqlite3` program. If your `MUSEFS_DB` is somewhere else, change both paths in it. There is one copy,
replaced each time, so it only takes you back to before the last run. If the copy fails, the unit
fails and nothing is scanned. That is also so while there is no store yet: scan once before you turn
the line on.

## Settings

- **In `musefs.conf`**, most flags have a [`MUSEFS_*` variable](../guide/configuration.md#configuring-with-environment-variables).
  The example does not list all of them.
- **In the unit**, set what has no variable, such as `--fallback`, `--exclude` and the folders to scan. Change a unit with
  `systemctl --user edit musefs`, which survives when you copy a newer one over it. In a unit, write `%h` for your home
  folder and not `~`, and each `$` of a template as `$$`.
- **If musefs is not found**, it is because systemd does not use your shell's `PATH`. The units look in `~/.cargo/bin`,
  `/usr/local/bin` and `/usr/bin`. For another place, change the `Environment=PATH=` line.
- **To see more in the log**, set `RUST_LOG=info`
  ([Reading the logs under systemd](../guide/troubleshooting.md#reading-the-logs-under-systemd)).

If another unit makes the store, have the mount wait for it, with `systemctl --user edit musefs`:

```ini
[Unit]
After=musefs-initial-scan.service
Requires=musefs-initial-scan.service
```

## Upgrading to 2.0.0

The mount refuses a store from 1.x, and its unit then starts over and over. So:

**1. Stop the units and upgrade.** Run `migrate` in a terminal, where it can ask, or add `--yes`:

```bash
systemctl --user stop musefs.service musefs-scan.timer musefs-scan.service
musefs migrate --db ~/.local/share/musefs/library.db   # your MUSEFS_DB
```

**2. If you use the daily scan, replace `musefs-scan.service`** with the new one, and set your path in it again. The old
one [deletes tracks](../release-notes.md#scripts-and-timers).

**3. Delete any line with `MUSEFS_REVALIDATE`, `MUSEFS_FAST` or `MUSEFS_STRICT`** from `musefs.conf`. `scan` does not
start while one is set.

**4. Start the mount again**, and the timer if you use it:

```bash
systemctl --user daemon-reload
systemctl --user start musefs.service
systemctl --user start musefs-scan.timer   # only if you use the daily scan
```

The log warns about tracks that `have not been re-probed` until a
[revalidate](../guide/upgrading.md#the-revalidate-afterwards) has been through.

## Hardening

These units run under the `--user` manager, which constrains what systemd
sandboxing is possible. The two units differ sharply:

- **`musefs-scan.service` is fully sandboxed.** The scanner creates no FUSE
  mount, so it takes a strong sandbox (`ProtectSystem=true`, `SystemCallFilter=`,
  plus namespace and seccomp restrictions). `ProtectSystem=true` (not `strict`)
  keeps system directories read-only while leaving your library and `MUSEFS_DB`
  writable, so a custom DB location needs no `ReadWritePaths=` edit. A few
  directives that require capability-bounding-set drops
  (`CapabilityBoundingSet=`, `PrivateDevices`, `ProtectKernelModules`,
  `ProtectKernelLogs`, `ProtectClock`) are omitted: the unprivileged user
  manager cannot apply them, and the process is already capability-less, so
  nothing is lost. Inspect with
  `systemd-analyze --user security musefs-scan.service`.

- **`musefs.service` is intentionally *not* sandboxed, and cannot be.** musefs
  mounts via the **setuid** `fusermount3` helper. `NoNewPrivileges=true` — and
  nearly every other systemd hardening directive, since installing a seccomp
  filter for an unprivileged process forces the kernel `no_new_privs` flag —
  disables the setuid escalation, and the mount then fails with `fusermount3:
  mount failed: Operation not permitted`. The unit comment explains this in
  full.
