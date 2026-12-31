# Architecture overview

How musefs works inside. To use it, see the [User Guide](../guide/quick-start.md).

| To find out | Read |
| ----------- | ---- |
| How a file is put together from the store and the original | [The serving model](serving.md) |
| What is in the store, and what other tools may write | [The SQLite store](store.md) |
| How changes are noticed, how the tree is built, how a scan works | [Freshness, tree & scanning](tree-scanning.md) |
| What each format keeps and loses | [Formats](../formats/overview.md) |
| What musefs promises, and which tests show it | [Guarantees](../contributing/guarantees.md) |
| How to build, test and send a change | [Contributing](../contributing/setup.md) |

## Design overview

musefs is a read-only passthrough FUSE filesystem with one cardinal invariant:
**original audio bytes are never copied or modified.** A served file is not a
transcoded or rewritten copy — it is assembled on the fly by splicing a
freshly generated metadata region in front of positioned reads of the
untouched backing file. The SQLite store is the source of truth for tags, art,
and each file's audio byte range; the backing directory is the source of truth
for the audio itself.

## Crate layout

A strict layered Cargo workspace; dependencies point one way only:

```
musefs-db   ─┐                 SQLite store: schema/migrations, tracks/tags/art access
musefs-format┘← (db)           format byte-surgery: metadata synthesis + RegionLayout
        ↑
musefs-core ← (db, format)     orchestration: virtual tree, resolution, scanning, refresh
        ↑
musefs-fuse ← (core)           thin FUSE adapter (fuser)
        ↑
musefs-cli  ← (core, fuse, db) clap commands library (scan/mount logic)
musefs      ← (cli, fuse)      thin binary entrypoint; published as `musefs`
```

The binary's `musefs-fuse` edge is optional: it comes with the default
`jemalloc` feature, so the binary can install the allocator-stats probe.

`musefs-core` is the integration layer — cross-cutting logic belongs there.
`musefs-fuse`, `musefs-cli`, and the `musefs` binary crate are deliberately
thin; the FUSE adapter's job is translating kernel requests into core calls
(and dispatching blocking reads onto a worker pool with per-thread reusable
buffers, so a slow backing read never stalls the FUSE dispatch thread).

The workspace also carries `musefs-latencyfs`, a dev/bench-only crate
(`publish = false`): a latency-injecting passthrough FUSE filesystem used by
the [benchmarks harness](../benchmarks.md) to simulate slow backing stores. It
is not part of the shipping dependency graph (core uses it only as a
dev-dependency).
