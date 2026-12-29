# Running musefs as a systemd user service

These units run musefs on the host (the recommended deployment) under your own
user account — no root, no `CAP_SYS_ADMIN`.

## Files

- `musefs.service` — the mount daemon (`musefs mount`); blocks until stopped.
- `musefs-scan.service` + `musefs-scan.timer` — optional daily `musefs scan` and
  `musefs revalidate` over the library.
- `musefs.conf.example` — the common `MUSEFS_*` settings, commented with
  defaults.

## Install

```bash
mkdir -p ~/.config/systemd/user ~/.config/musefs
cp musefs.service musefs-scan.service musefs-scan.timer ~/.config/systemd/user/
cp musefs.conf.example ~/.config/musefs/musefs.conf
$EDITOR ~/.config/musefs/musefs.conf   # set MUSEFS_MOUNTPOINT and MUSEFS_DB
systemctl --user daemon-reload
systemctl --user enable --now musefs.service
```

Enable the periodic re-scan too, after you have set the library path in
`musefs-scan.service`. Once a day it runs two commands:

- **`musefs scan` adds every new file in the library** to the store. A file that was
  [moved](../guide/scanning.md#content-checksums-and-move-re-identification) keeps its track.
  **If there is no store yet, this makes one**, at `MUSEFS_DB`.
- **`musefs revalidate` refreshes the tracks of files that changed** on disk.

It deletes no track, so the mount goes on listing files that are gone. The second command runs
even if the first had failures, and the unit fails if either did: `systemctl --user --failed`
lists it, and `journalctl --user -u musefs-scan` has the reason. A single file that musefs cannot
read is enough for that. The timer goes on all the same.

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

### Turn it on

```bash
systemctl --user enable --now musefs-scan.timer
```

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

## Notes

- **The store must exist before the mount starts.** `musefs mount` never
  creates the DB — it requires a populated store and exits non-zero otherwise,
  so a mount unit that starts before anything has scanned hard-fails and (with
  `Restart=on-failure`) crash-loops. Seed the store with an initial
  `musefs scan` before `enable --now musefs.service`. If you generate the store
  from another unit, order this one after it with a drop-in
  (`systemctl --user edit musefs`):

  ```ini
  [Unit]
  After=musefs-initial-scan.service
  Requires=musefs-initial-scan.service
  ```

  (The `musefs-scan.timer` is a periodic *re-scan*, not the initial seed.)
- **Upgrading to 2.0.0.** A 2.0.0 `musefs mount` refuses a 1.x store until
  `musefs migrate` upgrades it, and with `Restart=on-failure` the mount unit
  restart-loops on that refusal. `migrate` itself refuses while a mount or scan
  has the store open, so stop the units first, upgrade, then start them again:

  ```bash
  systemctl --user stop musefs.service musefs-scan.timer musefs-scan.service
  musefs migrate --db ~/.local/share/musefs/library.db   # your MUSEFS_DB
  systemctl --user start musefs.service musefs-scan.timer
  ```

  Run `migrate` from a terminal, or pass `--yes`: with no terminal to ask on it
  will not upgrade without it. Delete any `MUSEFS_REVALIDATE`, `MUSEFS_FAST` or
  `MUSEFS_STRICT` line from `musefs.conf` as well, since `scan` refuses to start
  while one is set. Until a revalidate has re-probed every track, the journal
  shows a `warning: N track(s) have not been re-probed since the store was
  upgraded …` line on each mount start and scan run. See
  [Upgrading from v1.3.0](../release-notes.md#upgrading-from-v130).
- **Binary location.** The `--user` manager does not inherit your shell's
  `PATH`. The units set `PATH` for a `cargo install` binary in `~/.cargo/bin`;
  if musefs is elsewhere, edit the `Environment=PATH=` line (or make
  `ExecStart` an absolute path).
- **`%h` vs `~`.** Unit files expand `%h` to your home directory; the
  `musefs.conf` EnvironmentFile does **not** expand `%h` or `~` — use absolute
  paths there, and never paste `~/...` into a unit directive (it is taken
  literally).
- **Settings.** `musefs.conf.example` is a commented example of the common
  `MUSEFS_*` mount/scan variables; it leaves some out, such as
  `MUSEFS_WORKERS` and `MUSEFS_CHECKSUM`. Every scalar `mount`, `scan` and
  `revalidate` flag except `--dry-run`, `--recursive` and `--confirm` has a `MUSEFS_*` form —
  uppercase the long flag, dashes to underscores. Explicit flags override env vars;
  `--fallback` and scan targets are command-line only (set them in
  `ExecStart`).
- **Inline overrides.** Prefer `systemctl --user edit musefs` to add
  `Environment=` lines in a drop-in; it survives reinstalls.
- **Headless servers.** A `--user` timer only fires while your user manager
  runs. For a daily scan when you are not logged in:
  `loginctl enable-linger <user>`.
- **Logs.** `journalctl --user -u musefs -f`. The units log at `warn` by
  default; raise it with `Environment=RUST_LOG=info` in a drop-in or in
  `musefs.conf` — see
  [Logging & troubleshooting](../guide/troubleshooting.md#reading-the-logs-under-systemd).
