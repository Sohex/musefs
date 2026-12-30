# Permissions & configuration

## Ownership and permissions

**By default, only the user who mounted can use the mount.** Not even root can.

> **On macOS, none of this reliably keeps anyone out**, with or without these flags. If others use your Mac,
> [mount inside a private folder](installation.md#macos).

To let others in, such as the account that a media server runs as, use `--allow-other`:

```bash
musefs mount /mnt/music --db library.db --allow-other
```

Every account can then read it, as far as the owner and permissions that the mount shows allow. By default those
are your own user and group, `444` for files and `555` for folders, which lets everyone read.

**On Linux, if you are not root, `/etc/fuse.conf` needs a line `user_allow_other`.** That is a rule of FUSE, not of musefs.
musefs checks it first, and says so if the line is missing. The published container images have it.

| Flag | Default | What it does |
| ---- | ------- | ------------ |
| `--owner <NAME\|UID>` | process uid | User presented as the owner of every entry. Accepts a username or a numeric uid. Implies `--allow-other`. |
| `--group <NAME\|GID>` | process gid | Group presented for every entry. Accepts a group name or a numeric gid. Implies `--allow-other`. |
| `--allow-other` | off | Mount with `allow_other` + `default_permissions` so accounts other than the mounting user can reach the mount and the owner/mode bits are enforced. Implied by `--owner`/`--group`. |
| `--file-mode <OCTAL>` | `444` | Permission bits for regular files, in octal. The mount is read-only, so write bits are advertised but writes still fail with `EROFS`. |
| `--dir-mode <OCTAL>` | `555` | Permission bits for directories, in octal. |

**`--owner` or `--group` alone lets everyone in**, not just that user or group: each implies `--allow-other`, and `444`
and `555` let every account read. To let in only one user or group, take the permissions of everyone else away. This does not work on macOS:

```bash
musefs mount /mnt/music --db library.db --group 1001 --file-mode 440 --dir-mode 550
```

A group is given by its number, as here, or by its name.

**Root and the default mount.** Without `--allow-other`, tools that run as root, such as Ansible or boot scripts,
cannot `stat` the mount, and `mountpoint -q` fails. Look for it with `findmnt <mnt>` or in `/proc/mounts`, and make
its folder before mounting. With `--allow-other`, root gets in whatever the permissions say.

## Configuring with environment variables

Most flags can also be set with a variable, which suits systemd and containers. Take the long flag in capitals,
with `MUSEFS_` in front and `_` for each dash:

| Flag | Variable |
| ---- | -------- |
| `--db` | `MUSEFS_DB` |
| `--poll-interval-ms` | `MUSEFS_POLL_INTERVAL_MS` |
| the folder to mount at | `MUSEFS_MOUNTPOINT` |

- A flag on the command line wins over the variable, and that over the default.
- On and off can be written `true`/`false`, `yes`/`no`, `on`/`off` or `1`/`0`, in upper or lower case. Anything
  else is an error. An empty value counts as not set.
- An empty value for any other variable is taken as a value, or refused. Leave the variable out instead.

It makes no difference whether they are exported in a shell, set by systemd (`EnvironmentFile=` or
`Environment=`), or passed to a container with `-e` or `--env-file`. The
[example file](https://github.com/Sohex/musefs/blob/main/contrib/systemd/musefs.conf.example) for systemd has the common ones, with comments.

**Only on the command line:**

| Command | Flags |
| ------- | ----- |
| all | `-v` (use [`RUST_LOG`](troubleshooting.md#raising-log-detail)) |
| `mount` | `--fallback`, `--dry-run` |
| `scan` | the targets, `--exclude` |
| `revalidate` | the targets, `--exclude`, `--recursive`, `--confirm`, `--dry-run` |
| `migrate` | `--exclude`, `--snapshot`, `--no-snapshot`, `--repair`, `--vacuum`, `--revalidate` |

**Retired in 2.0.0.** `scan` refuses to start, with exit code `1`, while one of these is set to anything but an
empty value, `false` included. Delete the line:

| Variable | Use instead |
| -------- | ----------- |
| `MUSEFS_REVALIDATE` | The command `musefs revalidate` |
| `MUSEFS_FAST` | `MUSEFS_MATCH=fast` |
| `MUSEFS_STRICT` | `MUSEFS_MATCH=strict` |

## Running as a service

[systemd](../integrations/systemd.md) has units that mount at login and scan every day.
