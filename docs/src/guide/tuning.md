# Tuning & metrics

## Tuning

The defaults are sensible for most setups, including the two measured storage wins —
daemon-level backing read-ahead (`--read-ahead-budget-mib`, the single biggest win for
NFS/remote) and keeping the kernel page cache across opens (`--keep-cache`, on by
default [except on FreeBSD](installation.md#freebsd), ~3× faster reopen on HDD/NFS). The *kernel*-level read-ahead / background knobs have little
measurable effect (see [the storage-tunables benchmarks](../benchmarks.md#storage-tunables) for the methodology
and numbers).

| Flag | Default | What it does |
| ---- | ------- | ------------ |
| `--poll-interval-ms` | `1000` | Debounce window for detecting external DB edits. |
| `--read-ahead-budget-mib` | `64` | Per-mount RAM budget (MiB) for **backing read-ahead**: the daemon coalesces a stream's small FUSE reads into one large positioned read, so the backing client can pipeline/parallelize them. **The biggest lever for slow/high-latency backing** — ~5–6× single-stream throughput over a 200 ms-RTT NFS mount; neutral on local disk. Shared across all active streams with LRU eviction; `0` disables it. |
| `--read-ahead-prefetch` | disabled | Advanced: add background prefetch threads on top of read amplification. Worth enabling on **high-latency network backing** — over NFS at 200 ms round-trip it reads a single stream ~30% faster than amplification alone (6.3 → 8.2 MB/s) and finishes four concurrent streams ~5% sooner. Off by default because that is the only backing where it pays: on local disk and low-latency storage it reads the stream a second time speculatively (about 2x the backing bytes) for no gain. |
| `--keep-cache <true\|false>` | `true` (FreeBSD: `false`) | Keep the kernel page cache across opens. **On by default, [except on FreeBSD](installation.md#freebsd)** — it is the one measured storage win: repeat opens of a file are served from cache instead of re-read over slow storage (~3× faster reopen on HDD/NFS in our benches). A re-tag recorded in the store drops the affected files' cached pages at the mount's next refresh, whichever way this is set. An in-place rewrite of a *backing* file writes nothing to the store, so a file that is already open can keep serving its cached bytes; the next open fails with `EIO` if the rewrite changed the file's size, mtime, ctime or inode (a same-size rewrite in place on a filesystem with coarse timestamps can change none of them). Disable with `--keep-cache false` (e.g. on a memory-constrained host where the page cache is contended). |
| `--attr-ttl-ms` | `1000` | How long the kernel may trust cached entry/attr lookups. Higher cuts `lookup`/`getattr` traffic — useful for metadata-heavy clients (library scanners) over high-latency backing — but bounds how fast external edits become visible. |
| `--trust-backing-mtime` | disabled | Serve `getattr` from the metadata cache without re-statting the backing file. Worth setting only where a `stat` is expensive — NFS, SMB, a spun-down array — since the cache hit otherwise pays one synchronous round trip per track on every traversal after the first. `open` and every read that reaches musefs keep validating, so the flag lets no byte of a changed backing file through musefs; what goes stale is the size/mtime a `stat` reports for a backing file changed without a corresponding store update, until the next `open`. It has no bearing on pages the kernel already cached under `--keep-cache` (see that row). See [freshness](../architecture/tree-scanning.md#freshness-two-version-counters). |
| `--max-readahead-kib` | `512` | *Kernel* read-ahead window (clamped to the kernel maximum). Distinct from `--read-ahead-budget-mib` (the daemon-level read-ahead, which is the effective one): this kernel knob does **not** speed up musefs streaming, since reads reach the daemon in fixed FUSE-sized chunks regardless. On HDD, values well above the default can even hurt. Leave at the default unless your own profiling shows otherwise. |
| `--max-background` | `64` | Max outstanding background (read-ahead/async) requests the kernel keeps in flight. Does **not** bound foreground reads (those scale with client concurrency), so it has little effect on read throughput; left for completeness. |
| `--workers` | `0` (auto: 2× CPUs) | Worker threads for offloaded FUSE ops (reads, metadata synthesis). The auto default oversizes the pool because the work is I/O-bound. Each worker lazily opens its own read-only SQLite connection, so **steady-state memory scales with this** (see [Memory footprint](#memory-footprint)); lower it on memory-constrained or many-core hosts. With two or more, one worker is always left for reads; with `1`, a file that takes long to open holds up playback. A saturated pool slows metadata ops rather than failing them: over the 4096-job admission cap a `lookup`, `getattr` or `open` runs on the thread that submitted it, and `musefs_pool_over_cap_total` counts the jobs that met the cap. Reads are gated separately and are refused with `EAGAIN` once 1024 are in flight (see [Admission to the worker pool](../architecture/serving.md#admission-to-the-worker-pool)). |

Filename case-folding (`--case-insensitive`) is platform behaviour rather than
a performance knob — see [Platform support](installation.md#platform-support).

## Memory footprint

`--read-ahead-budget-mib` is the only direct byte-budget knob, but on a sizeable
library it is not the biggest number. Two other components dominate, and they grow
at different moments:

- **The virtual tree** — one node per rendered file and directory, plus the paths of the
  directories — is built at mount, held resident for the lifetime of the
  mount, and scales with the **track count**, not with I/O.
- **Per-worker SQLite read connections.** Metadata ops run on a worker pool
  (2× the CPU count by default; see `--workers`), and each worker lazily opens
  its own read-only connection the first time it serves a query. A full library
  enumeration — the first thing any media indexer does — touches every worker,
  so the daemon reaches its true steady state only *after* that first walk. This
  scales with the **worker count**, not the track count (bounded: each connection
  carries a 512 KiB page-cache cap plus roughly as much again in per-connection
  state). `--workers` is the lever: on a many-core host that serves few
  concurrent readers, `--workers 8` keeps the read path fully concurrent while
  capping this component at 8 connections. The cap is real: pool tasks run
  behind a panic boundary, so a worker is never retired and replaced by one
  that would open a connection of its own.

Measured on Linux, release build, 64 workers (32 CPUs):

| Library | RSS at mount | After full enumeration | Per track |
| ------- | ------------ | ---------------------- | --------- |
| 200,000 tracks / 22,000 directories (v1.3.0) | 451 MB steady / 475 MB peak | not measured | ~2.4 KB |
| same corpus, 2.0.0 | 376 MB | 621 MB | ~3.1 KB |

Size a host against the **post-enumeration steady state** — **~3 KB of RAM per
track** at this worker count, so ~310 MB at 100,000 tracks and ~3.1 GB at a
million — on top of the read-ahead budget (64 MiB by default). The peak
while the tree is built is no higher than the steady state after it, so the
plateau after the first full walk is the figure that matters.
The tree's own cost is dominated by rendered names and paths rather than by
audio, so a deeply nested `--template` (more path components, longer names)
raises it and a flatter one lowers it.

The 2.0.0 row was measured on a host with transparent hugepages set to
`always`, which inflates it: khugepaged collapses the allocator's sparsely-used
ranges into fully-resident 2 MB pages, worth about **+130 MB** on this corpus.
On such a host (check `/sys/kernel/mm/transparent_hugepage/enabled`), starting
the daemon with `_RJEM_MALLOC_CONF=thp:never` in the environment — or setting
the system policy to `madvise` — brought the post-enumeration figure down to
**477 MB (~2.4 KB per track)** with no measured cost.

From 2.0.0 the tree stores each name once and shares that one allocation with every
index keyed on it, which cut the tree's own resident cost from 1.71 KB to 1.28 KB per
track (−25%) on a 200,000-track build. A file's inode is now made from its track's id, so
the tree no longer keeps the path of every file to find its inode by. Only the
directories need one. With that, the same build takes 0.97 KB per track with short names,
and more is saved the deeper the template and the longer the names. (The table above was
measured before this.)

`musefs-core/tests/tree_footprint.rs` re-measures the per-track cost on every
`cargo test` run and fails above a ceiling, so a regression surfaces without a
full-mount run; set `MUSEFS_TREE_FOOTPRINT_TRACKS` to re-measure at library scale.

Gauges in the metrics surface below size a live mount:

- `musefs_process_resident_bytes` (Linux) is the whole-process RSS as the OS
  charges it — **the number to size against**, and the only one that sees every
  allocator in the process.
- `musefs_sqlite_memory_bytes` is what SQLite holds across all connections.
  SQLite is C and allocates through libc, so on a `jemalloc` build the
  `musefs_alloc_*` gauges **exclude it entirely** — `musefs_alloc_resident_bytes`
  is the Rust heap only, not an RSS proxy. Watch the process gauge for capacity
  and the difference between it and the allocator gauges for C-side growth.
- `musefs_tree_nodes` (live virtual-tree inodes: files plus directories) and
  `musefs_inode_paths` (directory paths kept for their inodes; those of directories that
  are gone stay until they outnumber the live ones) track the tree's share.

- `musefs_trees` is the number of those trees: 1, but for the moments when a refresh has
  just replaced one.
- `musefs_header_bytes_held` is what the headers of files take, those in the header cache
  (`musefs_cache_header_bytes`, up to 64 MiB) and those that only open files still hold.

## Metrics

`musefs mount` optionally exposes runtime telemetry through a synthetic
`.musefs-metrics/` directory at the mount root:

```bash
musefs mount /mnt/music --db library.db --expose-metrics   # or: MUSEFS_EXPOSE_METRICS=1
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

Serve-path failure warnings are rate-limited (a burst of 10 per 30-second
window; the rest drop to `debug`), so a mount that is failing fast logs far less
than it fails. `musefs_serve_warns_suppressed_total` counts what the limiter
dropped, which is the signal that separates "the serve path is quiet" from "the
serve path is failing faster than it can log". Suppression is bursty by
construction, so watch the counter's rate rather than any single sample, and
raise the log level to `debug` to see the individual failures behind it.

`--expose-metrics` (default off) is a **runtime** flag that gates the virtual
file; it is unrelated to the compile-time `metrics` cargo feature, which adds
syscall counters (opens, preads, etc.) to the output. The jemalloc allocator
stats require a build with the `jemalloc` feature, which is the default, and are not there on FreeBSD.

The `metrics` file advertises `st_size == 0` (like `/proc`), so use an
EOF-aware reader — `cat`, `head -c`, or the Prometheus textfile collector —
not a stat-and-`read`-by-size approach.
