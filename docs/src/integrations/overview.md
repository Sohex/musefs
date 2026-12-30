# Integrations

Other programs can put their tags and art into the musefs store. A mount that is running shows them by itself, and no
audio file is changed.

| If you use | You get | Page |
| ---------- | ------- | ---- |
| beets | Imports and `beet modify -w` show up in the mount. Your beets folders, if you like. | [beets](beets.md) |
| MusicBrainz Picard | "Sync to musefs" in the menu, in place of saving | [Picard](picard.md) |
| Lidarr | Downloads show up with Lidarr's tags, and are never copied or rewritten | [Lidarr](lidarr.md) |
| systemd | musefs mounts at login, and scans every day | [systemd](systemd.md) |
| Python | A library to write your own | [python-musefs](python-musefs.md) |

They can share one store. [Together with beets or another tool](lidarr.md#together-with-beets-or-another-tool) says how
Lidarr's syncs treat what others wrote. To write from another language, see the
[external-writer contract](../architecture/store.md#the-external-writer-contract).

<a id="contrib-changelog"></a>
The plugin packages have their own changelog at
[`contrib/CHANGELOG.md`](https://github.com/Sohex/musefs/blob/main/contrib/CHANGELOG.md).
