# Installation

Three ways to get musefs: a [prebuilt binary](#prebuilt-binaries) (no
toolchain needed), [building from source](#building-from-source), or a
[container image](containers.md#container-images).
Whichever you pick, mounting needs a 64-bit FUSE-capable OS (Linux, FreeBSD, macOS) — see
[Platform support](#platform-support).

> **Upgrading from 1.x:** 2.0.0 changes the store's schema, and every command
> other than `musefs migrate` refuses a 1.x store until it has been upgraded.
> Stop any running mount, then run `musefs migrate --db <store>`; the
> [release notes](../release-notes.md#upgrading-from-v130) walk through it.

> **Important:** Linux and FreeBSD are E2E tested. I don't have anything running macOS to test on, if you run this on one let me know if it works, or especially if it doesn't!
>
> At present AMD64, AARCH64, and RISC-V 64 are supported. If you'd like 32-bit support please open an issue.

## Prebuilt binaries

Each tagged release attaches static/portable Linux binaries for six targets:

| Target | libc | Notes |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu`  | glibc | Pinned to glibc 2.17 — runs on essentially any current distro. |
| `aarch64-unknown-linux-gnu` | glibc | glibc 2.17 floor, ARM64. |
| `x86_64-unknown-linux-musl`  | musl | Fully static — runs on Alpine / scratch containers. |
| `aarch64-unknown-linux-musl` | musl | Fully static, ARM64. |
| `riscv64gc-unknown-linux-gnu` | glibc | glibc 2.27 floor, RISC-V 64. |
| `riscv64gc-unknown-linux-musl` | musl | Fully static, RISC-V 64. |

The `*-musl` build is statically linked, so it runs on **any** Linux host of
that architecture regardless of libc — glibc distros (Debian/Ubuntu/Fedora)
included, not just Alpine/musl. For mixed or containerized deployments it is the
simplest choice: one binary you can drop onto a glibc host and an Alpine image
alike.

Download the tarball for your target from the
[latest release](https://github.com/Sohex/musefs/releases/latest), verify it,
and extract:

```bash
sha256sum -c musefs-<version>-<target>.tar.gz.sha256
tar -xzf musefs-<version>-<target>.tar.gz   # yields ./musefs
```

**Runtime requirements:** the binaries mount via FUSE's `fusermount3` helper, so
the target needs the FUSE userspace tools and `/dev/fuse`:

- Debian/Ubuntu: `apt-get install fuse3`
- Alpine: `apk add fuse3`

No glibc/libfuse install is needed for the musl binaries beyond `fuse3`.

**Backing storage:** FAT (FAT12, FAT16 and FAT32) and exFAT are not
recommended for the music library musefs serves from. musefs is fully
functional on them, but its check that a backing file has not changed on disk
is weaker there. That check normally
compares a file's size, modification time, change time and inode number. FAT
stores the modification time in two-second steps and exFAT in 10 ms steps, both
report the change time as the modification time, and neither keeps inode
numbers stable, so musefs records no inode for their files. What is left is size
plus a coarse modification time: a same-size replacement or rewrite inside that
window goes undetected, and the file is served with metadata laid out for its
old content.

FAT also keeps its times in local time. On Linux, all of them shift when the
kernel's time zone does: at the next boot after you change the time zone, or
between winter and summer if the hardware clock keeps local time, as is common
beside Windows. musefs then refuses every file on the drive, until you run
[`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) on
it. Mount the drive with the option `tz=UTC` to avoid that. If it already has a
library that you scanned, revalidate once after you add the option.

musefs records an inode only on filesystems it knows keep their inode numbers
across a remount, such as ext4, btrfs, XFS, ZFS, APFS and NFS. Network shares
over SMB, FUSE mounts (sshfs, rclone, s3fs) and overlayfs record none either,
because their numbers can change with a remount: recording them would make every
file on the mount fail to open after each remount until a revalidate. Those keep
their real timestamps, so they lose only the inode's protection against a
same-size replacement inside the timestamp resolution. Filesystems with real
timestamps and stable inode numbers get the full check; see
[freshness](../architecture/tree-scanning.md) for how it works and the full
list.

#### Songs copied to a NAS over NFS 4.2

**If you copy songs to a NAS over NFS 4.2 and scan them right away from the same computer, musefs can
refuse to play them later**, until you revalidate. It takes this order:

1. A computer mounts the share, and copies songs **onto the share** through that mount.
2. The same computer scans them **on the share**, through the same mount, while it still holds the
   files it copied.
3. It hands the files back to the server, at the latest when it unmounts the share. The NFS server of
   Linux can then replace their modification times. To musefs, they are files that have changed
   since the scan.

It does not affect songs that were on the share before, or songs that you scan on a local disk.

**To avoid it**, do one of these:

- Scan with a musefs that runs on the NAS itself.
- After copying, unmount the share and mount it again. Then scan.

**To fix it**, unmount the share, mount it again, and run
[`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) on it. A revalidate only
helps once the server has settled on the final time. One that runs while the computer still holds
the files records a time that is replaced again, and you have to repeat it.

This is known to happen with servers that run Linux 6.18 or later with "delegated timestamps" on, as
Ubuntu 26.04 has them. It happens every time with copies that keep their old time (`cp -p`,
`rsync -a`), and at certain times with other copies. 6.14 to 6.17 work differently and we have not
examined them, and we cannot say that earlier versions are safe. The fault is in the kernel, not in
musefs ([#945](https://github.com/Sohex/musefs/issues/945)).

> **Note:** On Ubuntu 25.04 and later the `fusermount3` AppArmor
> profile only permits unprivileged mounts under whitelisted prefixes
> (`$HOME/**`, `/mnt`, `/media`, `/tmp`, …). Mounting elsewhere fails with
> `fusermount3: mount failed: Permission denied` — see
> [Mounting](mounting.md#mount) for the whitelist and the fix.

## Building from source

`cargo install musefs` compiles the latest release; building needs Rust 1.95
or newer (2024 edition) plus a C compiler, for the bundled SQLite, and `make`,
for jemalloc (not on FreeBSD). No FUSE headers or `pkg-config` are needed: musefs does not link
libfuse (on Linux it mounts through `fusermount3`). To install the latest
development version instead:

```bash
cargo install --git https://github.com/Sohex/musefs musefs
```

On Linux the same `fuse3` runtime requirement as the prebuilt binaries applies;
FreeBSD and macOS use their own FUSE implementations, listed under
[Platform support](#platform-support).

The binary uses **jemalloc** as its global allocator by default (it bounds
resident memory for the long-lived mount daemon under heavy concurrent reads).
Distribution packagers or anyone debugging memory with valgrind/heaptrack can
build against the system allocator instead with
`cargo build -p musefs --no-default-features` (or `cargo install musefs
--no-default-features`). On FreeBSD it always uses the system's, which is jemalloc too.

## Platform support

| Platform | FUSE | Kernel passthrough (StructureOnly) | Notes |
| --- | --- | --- | --- |
| Linux | Yes (`/dev/fuse` + `fusermount3`, from the `fuse3` package) | Yes (6.9+, falls back to daemon serving otherwise) | Full support. |
| FreeBSD | Yes (pure-rust `/dev/fuse` backend; `fusefs` kernel module, no libfuse) | No | Full FUSE support. The kernel [caches less](#freebsd). |
| macOS (FUSE-T) | Best-effort | No | Compiles and runs unit tests with `macos-no-mount`; mounted e2e is not yet validated. |

On platforms without kernel passthrough, `--mode structure-only` still serves
the original bytes, just through the daemon instead of the kernel.

### FreeBSD

FreeBSD's kernel does not always drop what it has cached of a file when musefs tells it
that the file has changed: once the lifetime of the file's name has passed
(`--attr-ttl-ms`, one second by default), it ignores that. So `--keep-cache` is off by
default there, and the kernel caches no file contents: every read reaches musefs, which
costs speed on repeated and on small reads.

You can turn it on with `--keep-cache`. A file can then go on being served as it was
before a re-tag, header and all, for as long as the kernel keeps its pages. That is no
trouble if the store does not change while the library is mounted. If it does, mount
again afterwards. A higher `--attr-ttl-ms` makes it less likely.

Two things can be late on FreeBSD whatever the setting. A name or a size can be the one
from before a refresh for up to `--attr-ttl-ms`, and a file that a program has mapped into
memory (`mmap`) keeps the pages it has.

A program that opens a file it has open already gets the same handle again. If the
original was replaced by another file in the meantime, that handle fails with an I/O error,
as it does everywhere, and on FreeBSD so does opening the file again, until the program
has closed it. Other programs are not affected.

### Case-folding

Filename **case-folding** is platform-aware: `--case-insensitive <true|false>`
defaults to `true` on macOS and `false` on Linux/FreeBSD. When enabled,
filenames are compared case-insensitively — case-variant directories merge into
one (first-seen casing wins) and case-variant files get a numeric suffix (e.g.
`Song (2)`); case-insensitive mounts refresh via a full rebuild rather than the
incremental fast path.
