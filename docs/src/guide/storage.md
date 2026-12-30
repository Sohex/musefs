# Drives & network storage

musefs reads your library from any filesystem. They differ in how well musefs can tell that a file has
changed since it was scanned, and a few need some care. Find yours:

| Your library is on | What to know |
| ------------------ | ------------ |
| ext4, btrfs, XFS, ZFS, APFS or another usual disk filesystem | Nothing. The full check applies. |
| NFS | The full check applies. If you copy songs over NFS 4.2 and scan them from the same computer, [read this first](#songs-copied-to-a-nas-over-nfs-42). |
| An SMB share, a FUSE mount (sshfs, rclone, s3fs) or overlayfs | Works, with [a slightly weaker check](#smb-shares-fuse-mounts-and-overlayfs). |
| FAT or exFAT | Works, but [not recommended](#fat-and-exfat). |

If the storage is slow, [Tuning](tuning.md) has the settings that help. To share the *mount* with other
computers, see [Sharing the mount over the network](mounting.md#sharing-the-mount-over-the-network).

## How musefs tells that a file has changed

A served file is new metadata in front of audio at a known place in the original. So musefs refuses to
serve a file that is not as it was scanned, until
[`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) has looked at it again. It
compares four things: size, modification time, change time and inode number.

It records the inode only on filesystems that it knows to keep their inode numbers across a remount.
Elsewhere, a recorded number could make every file fail to open after each remount.
[Freshness](../architecture/tree-scanning.md#freshness-two-version-counters) has the full list, and how
the check works.

## SMB shares, FUSE mounts and overlayfs

No inode is recorded for files on network shares over SMB, on FUSE mounts (sshfs, rclone, s3fs) or on
overlayfs, because their numbers can change with a remount. Those keep their real timestamps, so
they lose only the inode's protection against a same-size replacement inside the timestamp resolution.

## FAT and exFAT

FAT (FAT12, FAT16 and FAT32) and exFAT are not recommended for the music library musefs serves from.
musefs is fully functional on them, but the check for changed files is weaker:

- FAT stores the modification time in two-second steps and exFAT in 10 ms steps.
- Both report the change time as the modification time.
- Neither keeps inode numbers stable, so none is recorded.

What is left is the size and a coarse modification time. **A same-size replacement or rewrite inside
that window goes undetected**, and the file is served with metadata laid out for its old content.

**FAT also keeps its times in local time.** On Linux, all of them shift when the kernel's time zone
does: at the next boot after you change the time zone, or between winter and summer if the hardware
clock keeps local time, as is common beside Windows. musefs then refuses every file on the drive, until
you run [`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate) on it. Mount the
drive with the option `tz=UTC` to avoid that. If it already has a library that you scanned, revalidate
once after you add the option.

## Songs copied to a NAS over NFS 4.2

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

## After replacing the storage

Run `musefs revalidate` after you replace the storage under the library's path, even when the files look
the same. That goes for a swapped drive, and for a network or FUSE mount replaced by another.

musefs goes by the path and the four things above, not by the device that a file is on. Copying a library
onto new storage gives every file a new change time, so every file reads as changed, and does not open
until a revalidate has looked at it.

A file that agrees on all four cannot be told apart, and is served as the original. On filesystems with
real timestamps that takes a coincidence nothing ordinary produces. On FAT and exFAT, where only the
size and a coarse modification time are compared, a copy that preserved its timestamps can agree.
