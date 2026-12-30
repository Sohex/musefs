# Installation

There are three ways to get musefs:

- a [prebuilt binary](#prebuilt-binaries), for Linux, with no toolchain needed;
- [building from source](#building-from-source), on any platform;
- a [container image](containers.md#container-images).

Whichever you pick, mounting needs a 64-bit system with FUSE: Linux, FreeBSD or macOS
([Platform support](#platform-support)).

> **Upgrading from 1.x:** 2.0.0 changes the store's schema, and every command
> other than `musefs migrate` refuses a 1.x store until it has been upgraded.
> Stop any running mount, then run `musefs migrate --db <store>`; the
> [release notes](../release-notes.md#upgrading-from-v130) walk through it.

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

> **Note:** On Ubuntu 25.04 and later the `fusermount3` AppArmor
> profile only permits unprivileged mounts under whitelisted prefixes
> (`$HOME/**`, `/mnt`, `/media`, `/tmp`, …). Mounting elsewhere fails with
> `fusermount3: mount failed: Permission denied` — see
> [Where you can mount](mounting.md#where-you-can-mount) for the whitelist and the fix.

<a id="songs-copied-to-a-nas-over-nfs-42"></a>
**Is your library on a NAS, an SMB share, or a drive with FAT or exFAT?** Read
[Drives & network storage](storage.md) before you scan it.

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

Linux and FreeBSD are tested end to end. I don't have anything running macOS to test on, if you run
this on one let me know if it works, or especially if it doesn't!

AMD64, AArch64 and RISC-V 64 are supported. If you'd like 32-bit support please open an issue.

| Platform | FUSE | Kernel passthrough (StructureOnly) | Notes |
| --- | --- | --- | --- |
| Linux | Yes (`/dev/fuse` + `fusermount3`, from the `fuse3` package) | Yes (6.9+, falls back to daemon serving otherwise) | Full support. |
| FreeBSD | Yes (pure-rust `/dev/fuse` backend; `fusefs` kernel module, no libfuse) | No | Full FUSE support. The kernel [caches less](#freebsd). |
| macOS | Best-effort ([macFUSE](https://macfuse.github.io) 5.5 or newer, on macOS 27 or newer) | No | Nobody has tried a mount yet, and it [guarantees less](#macos). |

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

### macOS

**Nobody has tried a mount on macOS yet.** musefs is built and unit-tested there, no more. What follows is what
[fuser](https://github.com/cberner/fuser), the library that musefs mounts with, says about macFUSE.

You need [macFUSE](https://macfuse.github.io) 5.5 or newer on macOS 27 or newer, with its file system extension turned on in
System Settings, under General > Login Items & Extensions > File System Extensions. An older macOS is not supported, even
where `--allow-other` makes it mount.

Two things that hold on Linux and FreeBSD do not hold there:

- **Other accounts may be able to read the mount**, with or without `--allow-other`. Root always can. Others can get at what
  macFUSE has cached, or at a file that another program has open. macFUSE ignores owners and groups, so `--owner`,
  `--group`, `--file-mode` and `--dir-mode` cannot reliably restrict access to particular users or groups. **If others use
  your Mac, mount inside a folder that only you can enter:**

  ```bash
  mkdir -p ~/private/music
  chmod 700 ~/private
  musefs mount ~/private/music --db library.db
  ```

- **A file can stay as it was after an edit in the store.** musefs cannot tell macFUSE to drop what it has cached. If you
  see old tags, mount again.
