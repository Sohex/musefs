# FAQ

**Does musefs ever write to my audio files?**
No. The mount is read-only and the scanner only reads. The served files are
put together as they are read: new metadata, and then the audio straight from
your originals. Nothing is ever copied or rewritten.

**Where do my edited tags live?**
In the SQLite store (`--db`), and only there, so
[back it up](maintenance.md#copying-the-store-first). Edit it with the
[beets](../integrations/beets.md) or [Picard](../integrations/picard.md)
plugins, the [Lidarr](../integrations/lidarr.md) integration, or with plain
SQL — the schema is a documented, stable contract
(see [the SQLite store](../architecture/store.md#the-sqlite-store)).

**Do edits show up without remounting?**
Yes, and files that are open keep playing. The mount looks for edits about once a second, also while nobody uses it
([`--poll-interval-ms`](tuning.md#how-soon-edits-show-up)). A script that looks at the mount right after a sync can still
be too early: have it wait for that long, and for the refresh itself, which takes longer the more was edited.

**I moved or renamed my files. Are my edits lost?**
Not if musefs recognises the files. Run `musefs scan` after you move them, and
[see whether a track was left behind](moving-files.md).
[Some it cannot recognise](moving-files.md#what-is-not-recognised), such as those scanned with `--checksum=none`. Their edits are still in the store, and
[you can get them back](moving-files.md#bringing-a-track-and-its-file-together-again) until you prune.

**Can I write through the mount?**
No — and it's not planned. Out-of-band editing against the store *is* the
design: it's what keeps your originals [as they are](../contributing/guarantees.md#the-files-of-the-library-stay-as-they-are).

**Is it fast enough for a big library on a NAS?**
That is what it is made for. It reads ahead, keeps what it has worked out, and a slow disk
[does not hold up the rest](../contributing/guarantees.md#a-slow-disk-does-not-hold-up-the-rest-of-the-mount).
The defaults suit most setups, and [Tuning](tuning.md#tuning) has the rest.
[Drives & network storage](storage.md) says what to mind on a NAS.

**A file in the mount won't open / reads error — why?**
Most often, the original changed since it was scanned. Run
[`musefs revalidate`](maintenance.md#refreshing-the-store-musefs-revalidate). musefs refuses a file whose
size, times or inode are not those in the store, because the audio may not be where it was. A change of ctime alone, which a `chmod` or
removing the file's other hard link makes, is forgiven when the file still has
the fingerprint the scan stored.
