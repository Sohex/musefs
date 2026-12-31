# Tuning & metrics

## Tuning

**Most people need to change nothing.** The two settings that help most with slow storage are on by default:
read-ahead, and keeping files in the kernel's cache ([not on FreeBSD](installation.md#freebsd)).

| If | Try |
| -- | --- |
| Your library is on a NAS far away, with a long round trip | `--read-ahead-prefetch` |
| Listing folders wakes a sleeping disk, or is slow over NFS or SMB | `--trust-backing-mtime`, or a higher `--attr-ttl-ms` |
| musefs takes too much memory | A lower `--workers`, such as `8` ([Memory footprint](#memory-footprint)) |
| The kernel's cache is short of memory | `--keep-cache false` |
| Edits should show up sooner | A lower `--poll-interval-ms` and `--attr-ttl-ms` |

All the flags:

| Flag | Default | What it does |
| ---- | ------- | ------------ |
| [`--read-ahead-budget-mib`](#read-ahead) | `64` | Memory for reading ahead, in MiB, for all open files together. `0` turns it off. |
| [`--read-ahead-prefetch`](#read-ahead) | off | Reads further ahead in the background. |
| [`--keep-cache <true\|false>`](#the-kernels-cache) | `true` (FreeBSD: `false`) | Keeps files in the kernel's cache after they are closed. |
| [`--attr-ttl-ms`](#names-sizes-and-times) | `1000` | How long the kernel may go by a name, size or time that it knows. |
| [`--trust-backing-mtime`](#names-sizes-and-times) | off | Answers `stat` without asking the disk again. |
| [`--poll-interval-ms`](#how-soon-edits-show-up) | `1000` | How often musefs looks for edits in the store. |
| [`--workers`](#workers) | `0` (two for each CPU) | How many things musefs does at once. |
| [`--max-readahead-kib`](#two-that-seldom-help) | `512` | How far the kernel reads ahead. |
| [`--max-background`](#two-that-seldom-help) | `64` | How many requests the kernel sends in the background. |

The [benchmarks](../benchmarks.md#storage-tunables) have the measurements behind this page.

### Read-ahead

A player asks for a file in small pieces, and over a network each costs a round trip. So musefs reads one large
piece ahead. Over NFS with a round trip of 200 ms that made a single stream five to six times as fast, and with 50 ms
about a third faster. On a hard disk it was between no difference and 24% faster. The memory is shared by all open files, and those that were read longest ago give
theirs up first.

`--read-ahead-prefetch` adds threads that read further ahead. **It is worth it only on a network with a long round
trip**: at 200 ms, one stream was about 30% faster again (6.3 to 8.2 MB/s), and four at once were done about 5%
sooner. With a round trip of 50 ms it was about 10% faster. On a hard disk it made one stream about 9% slower.

### The kernel's cache

With `--keep-cache`, a file that is opened again comes from memory. That was three to five times as fast from a hard
disk or NFS.

- **After an edit in the store**, the mount's next refresh drops what is cached of the files concerned, with this
  setting on or off. On FreeBSD, with this setting on, the kernel can go on serving the old contents
  ([what to do](installation.md#freebsd)). On macOS it can as well, whatever this is set to
  ([more](installation.md#macos)).
- **If an original is rewritten in place**, the store does not know. A file that is open can go on being served from
  the cache. The next time it is opened, that fails with an I/O error (`EIO`) if the file's size, times or inode
  changed. On a filesystem with coarse times, a rewrite of the same size can change none of them.

### Names, sizes and times

- **`--attr-ttl-ms`**: a higher value saves requests, which helps programs that go through the whole library over a
  slow network. Edits take as long as that to show up.
- **`--trust-backing-mtime`** saves one look at the original for each file that is listed. Use it only where that is
  slow: NFS, SMB, or disks that spin down. If an original changes without the store knowing, its size and time can
  be out of date until it is opened. Every open, and every read that reaches musefs, still checks the file's size, times and
  inode, and refuses it if one changed. A rewrite that changes none of them is not noticed, nor is what the kernel has
  cached checked ([above](#the-kernels-cache)).

### How soon edits show up

musefs looks for edits in the store every `--poll-interval-ms`, whether or not the mount is in use, and then refreshes the
mount. The interval counts from the end of the last look that went well. If a look or a refresh fails, musefs tries again
within about a second.

- **A script that looks at the mount right after a sync** has to wait for the interval and for the refresh itself. A look
  that comes too early may get the old names, and is not held up.
- **With `0`**, each listing, lookup or `stat` that reaches musefs can have it look at once, but is itself answered as
  things were before. A mount that nobody uses looks once a second.
- **A higher value** saves work while a long scan or sync writes to the store. The mount refreshes up to once per interval
  then, and with `--case-insensitive` each refresh goes through the whole library.

What the kernel has cached of an edited file or name is dropped at the refresh, except
[on FreeBSD](installation.md#freebsd) and [macOS](installation.md#macos), where it can stay for longer.

### Workers

Files are read and prepared by a pool of workers. There are more of them than CPUs, since they mostly wait for the
disk. Each keeps a connection to the store, so **memory grows with their number**.

With two or more, one is always left for reads. **With `1`, a file that takes long to open holds up playback.**

If there is more to do than the pool can take, things get slower and do not fail, apart from reads: those are refused
with `EAGAIN` once 1024 are under way
([details](../architecture/serving.md#admission-to-the-worker-pool)). `musefs_pool_over_cap_total` counts how often
the pool was full.

### Two that seldom help

- **`--max-readahead-kib`** makes no difference that we could measure while musefs reads ahead itself, which is the
  default. The kernel also has a maximum of its own, which differs between systems, and uses that for anything larger. On
  Linux, `cat /sys/class/bdi/$(mountpoint -d /mnt/music)/read_ahead_kb` prints what it uses for a mount.
- **`--max-background`** does not limit the reads that a program waits for, so it makes little difference to one song. Over NFS, 16 at once were slower with `16` than with the default.

## Memory footprint

**Reckon with about 3 KB for each track**, and the read-ahead budget (64 MiB) on top: about 310 MB for 100,000 tracks
and 3.1 GB for a million. That is with 64 workers, on a machine with 32 CPUs. musefs reaches it once something has
gone through the whole library, as a media server does first.

Two things take most of it:

- **The tree of names**, one entry for each file and folder, from the moment it is mounted. It grows with the number
  of tracks. Deep templates and long names take more.
- **The workers' connections to the store**, each about 1 MiB. A connection is made when a worker first needs it.
  `--workers 8` is still plenty if few people play at once.

Measured on Linux with 64 workers:

| Library | After mounting | After going through all of it | Per track |
| ------- | -------------- | ----------------------------- | --------- |
| 200,000 tracks in 22,000 folders, 1.3.0 | 451 MB (475 MB at most) | not measured | ~2.4 KB |
| the same, 2.0.0 | 376 MB | 621 MB | ~3.1 KB |

- **Huge pages make it larger.** The 2.0.0 row is from a machine where they are set to `always`, which adds about
  130 MB here. See `/sys/kernel/mm/transparent_hugepage/enabled`. With `_RJEM_MALLOC_CONF=thp:never` in the
  environment of musefs, or the system set to `madvise`, it came to **477 MB (~2.4 KB per track)**, at no cost that we
  could measure.
- **The tree has become smaller since that measurement.** By itself it now takes 0.97 KB per track with short names, and
  took 1.71 KB in 1.3.0.

### Watching it

With [metrics](#metrics) on:

| Gauge | What it says |
| ----- | ------------ |
| `musefs_process_resident_bytes` | All the memory of the process (Linux). **Go by this one.** |
| `musefs_sqlite_memory_bytes` | What SQLite holds. The `musefs_alloc_*` gauges do not count that. |
| `musefs_alloc_resident_bytes` | What the Rust side holds |
| `musefs_tree_nodes` | Files and folders in the tree |
| `musefs_inode_paths` | Paths of folders. Those of folders that are gone stay until they outnumber the others. |
| `musefs_trees` | 1, but for the moments when a refresh has just replaced a tree |
| `musefs_header_bytes_held` | The made-up starts of files: those in the cache (`musefs_cache_header_bytes`, up to 64 MiB) and those of open files |

## Metrics

With `--expose-metrics` (or `MUSEFS_EXPOSE_METRICS=1`), the mount has a file with counters in the format of Prometheus:

```bash
musefs mount /mnt/music --db library.db --expose-metrics
cat /mnt/music/.musefs-metrics/metrics
```

```text
# HELP musefs_uptime_seconds Seconds since the mount started.
# TYPE musefs_uptime_seconds gauge
musefs_uptime_seconds 60
# HELP musefs_handles_open Open file handles in the core slab.
# TYPE musefs_handles_open gauge
musefs_handles_open 3
# HELP musefs_cache_header_hits_total Raw header-cache key hits; a hit may still trigger a content-version rebuild.
# TYPE musefs_cache_header_hits_total counter
musefs_cache_header_hits_total 100
```

**The file shows a size of 0**, like those in `/proc`. Read it with something that reads to the end, such as `cat` or the
textfile collector of Prometheus.

`musefs_serve_warns_suppressed_total` is worth watching. The log has at most
[10 warnings in 30 seconds](troubleshooting.md#the-serve-path-warn-limiter), and this counts those that were left out. If
it rises, more is failing than the log shows.

- The figures on memory from jemalloc are there unless musefs was built without it, and not on FreeBSD.
- A build with the cargo feature `metrics` adds counters for system calls. That feature and this flag have nothing else
  to do with each other.
