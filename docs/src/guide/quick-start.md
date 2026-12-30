# Quick start

This takes you from nothing to a mounted, re-tagged view of your library. Your files are only
read, never changed.

**1. Install musefs**, and on Linux the `fuse3` package (`apt install fuse3`, `dnf install fuse3`
or `apk add fuse3`).

```bash
cargo install musefs    # needs a Rust toolchain, a C compiler and make
```

To avoid compiling, take a [prebuilt binary](installation.md#prebuilt-binaries). There is a container image too: follow
[Running in containers](containers.md) for that, in place of the steps below.

**2. Scan your library.** This reads the tags and art of your files into a database, the *store*.

```bash
musefs scan ~/Music --db library.db
```

**3. Mount it.**

```bash
mkdir -p ~/mnt/music
musefs mount ~/mnt/music --db library.db \
    --template '$albumartist/$album/$title'
```

`~/mnt/music` now has your library as `Album Artist/Album/Title.flac`. The metadata of each file is
made from the store, in front of your original, untouched audio. `mount` keeps running until you
press Ctrl-C or run `fusermount3 -u ~/mnt/music`, or `umount ~/mnt/music` on FreeBSD and macOS.

## Where to go next

| You want to | Read |
| ----------- | ---- |
| Edit tags and art | [Integrations](../integrations/overview.md): beets, Picard and Lidarr |
| Lay out the folders in another way | [Path templates](templates.md) |
| Add new music, or take in changed files | [Maintenance](maintenance.md) |
| Mount at login, and scan every day | [systemd](../integrations/systemd.md) |
| Find out why something does not work | [Troubleshooting](troubleshooting.md) |
