# Test tiers

`cargo test` is enough for most changes. Which other tests to run:

| If you change | Run |
| ------------- | --- |
| anything in Rust | `cargo test`, and the [in-diff mutation gate](#mutation-testing) for logic |
| the mount, or what is cached | `cargo test -p musefs-fuse -- --ignored`, [coherence](#cache-coherence-on-a-real-mount) and [slow disks](#slow-disks-and-long-runs) |
| how a format is read or written | [interop](#independent-reader-interop-mutagen-and-taglib), [decoders](#independent-decoders), [validators](#validators) and [fuzzing](#coverage-guided-fuzzing) |
| the API of `musefs-format`, `-core` or `-db` | [the fuzz build](#coverage-guided-fuzzing) |
| the store or its schema | the [contract round trip](#external-writer-contract-round-trip) and the [plugins' tests](plugins.md) |
| a command, or how long it takes | [commands at size](#commands-at-size) |
| how changed files are noticed | [other filesystems](#libraries-on-other-filesystems) |
| dependencies | [advisories and licenses](#dependency-advisories--licenses) |

CI runs these on a pull request, some only if it touches what they are about. The fuzz build is one: it runs for
`musefs-format/` and `fuzz/`, so after a change to the API of `musefs-core` or `musefs-db`, run it yourself. Once a week, it runs the harnesses that
take a seed on random ones ([`harnesses.yml`](https://github.com/Sohex/musefs/blob/main/.github/workflows/harnesses.yml)).

## What a test has to be

The suite had thousands of tests, mutation testing and fuzzing when seven reviews found 36
faults in 2.0.0 ([#861](https://github.com/Sohex/musefs/issues/861)). Hence:

- **What a test compares with does not share the code it checks.** A second parser of ours
  agrees with the first about a file that both read wrong. Ask another decoder, the
  filesystem, the kernel, SQLite, or a fresh mount.
- **Watch it fail.** Take the fix out, or break what it covers, before you trust it.
- **The test chooses the workers, the CPUs and the size of the library.** A pool of 32
  hides what one worker shows, and ten files hide what 10,000 do.
- **Something else runs meanwhile.** Whatever reads and then writes needs a test in which
  another program comes in between.

Mutation testing shows that a test notices when a line changes. It cannot show that a line
is missing, or that what was meant is wrong. Fuzzing finds crashes, and what its own check
can see. Neither finds a race, or what is slow.

A new feature goes into the harness that checks its promise:

| What it touches | Harness |
| --- | --- |
| What the mount or the kernel caches, what a refresh reports | `musefs-fuse/tests/coherence.rs` |
| What waits for a disk, what stays in memory | `musefs-fuse/tests/slow_disks.rs` |
| What changes or deletes tracks and tags | `musefs-core/src/scan/second_writer_tests.rs`, `musefs-core/tests/data/prune_cases.json` |
| What a writer may store | `musefs-core/tests/data/limit_cases.json` |
| The schema, `migrate` | `musefs-cli/tests/migrate_safety.rs`, `musefs/tests/{migrate_killed,upgrade_from_release}.rs` |
| Where the audio of a file is | `musefs-core/tests/decoders.rs` |
| A command, or a mode of the mount | `musefs/tests/{originals,at_size,failures}.rs` |
| How musefs tells that a file changed | `musefs/tests/library_filesystems.rs` |
| Who can use the mount | `musefs/tests/shared_mount.rs` |
| The Lidarr plugin | `contrib/lidarr/tests/{test_overlap,test_ownership,test_shared,test_at_size}.py` |
| The beets plugin | `contrib/beets/tests/{test_foreign_tags,test_at_size}.py` |

[Guarantees](guarantees.md) says what each of them shows.

## Test tiers beyond `cargo test`

In the order of: the mount and the library, files and formats, the store and the plugins, and then mutation testing,
performance, sanitizers, dependencies and coverage. `musefs-core/tests/tree_footprint.rs` runs with `cargo test`: it
fails if the tree takes more memory per track, and `MUSEFS_TREE_FOOTPRINT_TRACKS` sets how large a library it builds.

`cargo test` builds with `opt-level = 1`, which makes the tests faster. Overflow checks and debug
assertions stay on. If a debugger shows variables as optimised out, or a backtrace lacks functions,
set `CARGO_PROFILE_TEST_OPT_LEVEL=0`.

### Property tests

`proptest` invariants — panic-freedom, the byte-identical-audio guarantee,
tag round-trip stability — live in `musefs-format/tests/proptest_*.rs` and
`musefs-core/tests/proptest_read_fidelity.rs`. The format-layer suites are
gated on the `fuzzing` feature, which `musefs-format`'s self-dev-dependency
enables for all of its own test builds — so a plain
`cargo test -p musefs-format` runs them.

The same pattern keeps the rest of the test scaffolding out of the published
API. `musefs-core`, `musefs-db` and `musefs-fuse` each have a `test-support`
feature gating the hooks their tests reach across the crate boundary — the
whole-file oracle scan, the `*_for_test` methods, `CoreError::every_variant_for_test`,
the allocating readers and default-option shims no production path calls, and
in `musefs-fuse` the background-session mount plus the mount seams
(`FuseConfig`'s forced admission, directory-handle and stateless-listing caps,
and the worker-pool route trace) that let a mounted test put the daemon in a
state it cannot otherwise reach on demand. Each is switched on by a
self-dev-dependency (plus `musefs-core`'s dev-dependency on `musefs-db`, and
`musefs-fuse`'s on `musefs-core`), so no flag is needed. `musefs-format` gates
its equivalents, such as the Ogg page-header oracle, behind `fuzzing`. A new
test hook goes behind that feature when an integration test needs it, and is
`#[cfg(test)] pub(crate)` when only the crate's own unit tests do. A plain
`cargo build` does not compile any of it; check such a change with
`cargo clippy --workspace` as well as `--all-targets`. A seam with a
`#[cfg(not(feature = "test-support"))]` twin also needs the crate's library
built without its dev-dependencies, as `cargo clippy -p <crate> --lib` does,
because every test build turns the feature on.

### Coverage-guided fuzzing

The `fuzz/` crate is **excluded from the workspace**: workspace-wide build,
test, and clippy do not compile it, so a signature change can break fuzz
targets without anything failing locally. It depends on `musefs-format`, and
the `serve` target also on `musefs-core` and `musefs-db`. CI's fuzz `smoke` job
(`cargo +nightly fuzz build`) catches a break, but on PRs it triggers only on
`musefs-format/**` and `fuzz/**`, so a `musefs-core` or `musefs-db` API change
can break the fuzz build with nothing in the PR noticing. Check locally before
pushing an API change to any of the three:

```bash
cargo install cargo-fuzz                          # one-time; needs nightly
cargo +nightly fuzz build                         # what the CI smoke job runs
cargo +nightly fuzz run <target>                  # flac|mp3|mp4|ogg|wav|ogg_page|b64|vorbiscomment|serve
cargo +nightly fuzz coverage <target>             # confirm coverage reaches the parser
cargo run --manifest-path fuzz/Cargo.toml --bin generate_seeds   # (re)build seeds
```

### Fuzz crash regressions

When you fix a fuzz-found crash:

1. Drop the reproducer bytes into `fuzz/regressions/<target>/` (one file per
   reproducer). The per-PR fuzz `smoke` job's replay step runs every committed
   reproducer with `cargo +nightly fuzz run <target> <files> -- -runs=0` — a
   deterministic single pass that fails the build if any known input panics
   again. This is separate from `fuzz/corpus/`, which `cargo fuzz cmin`
   minimizes (and would prune reproducers from).
2. Where the crash exposed a real logic/behavior defect, also add a focused
   behavioral test for that logic in the owning crate's suite (the pre-commit
   hook gates it). The byte replay proves the exact input no longer panics; the
   behavioral test documents and locks in the fix. They are not interchangeable.

Coverage notes: the per-format targets also drive the bounded/ceiling probers
(`*_bounded`, `read_structure_from`) and assert a
differential oracle against the full-buffer parse. The `serve` target fuzzes the
read-time serve path (`read_at_with_file` over adversarial layouts, including
`serve_ogg_window`/`OggArtSlice`); it builds a DB + temp backing file per
input, so it is slower per execution than the format targets, but it is
smoke-run per PR alongside them and runs in the scheduled campaign. The `serve`
target also exercises hostile DB rows (negative/oversized geometry,
invalid formats, orphaned/oversized art, stale binary-tag handles, content-version
mismatch) via the `musefs-db` `fuzzing`-gated `with_raw_conn`, plus binary-tag
streaming and distinct Opus/Vorbis/OggFLAC fixtures.

### Slow disks and long runs

`musefs-fuse/tests/slow_disks.rs` mounts a library whose files are on a filesystem that
waits before it answers (`musefs-latencyfs`), and times what else the mount and the store
have to do meanwhile. It also keeps folders and files open over many refreshes and compares
the mount's own gauges with what they should be. Every case prints the longest wait it saw.

```bash
cargo test -p musefs-fuse --test slow_disks -- --ignored --nocapture --test-threads=1
```

### Commands at size

`musefs/tests/at_size.rs` runs each command on 1,000 files and on 8,000, prints what it
took, and fails if that is more than three times what is in proportion. The plugins have
a `test_at_size.py` each.

```bash
cargo test -p musefs --test at_size -- --ignored --nocapture
MUSEFS_AT_SIZE=10000 cargo test -p musefs --test at_size -- --ignored --nocapture  # and 80,000
```

### Libraries on other filesystems

`musefs/tests/library_filesystems.rs` puts a library on FAT32, exFAT, NFS 4 and 3, and SMB
with `serverino` and `noserverino`, each mounted by the kernel. It scans, edits, plays,
remounts, changes files and scans again. An untouched file has to play after a remount, a
changed one is refused until `revalidate`, and edited tags stay.

```bash
# needs sudo without a password, Samba, cifs-utils, an NFS server, exfatprogs and dosfstools
cargo test -p musefs --test library_filesystems -- --ignored
```

It has to be named: `cargo test -p musefs -- --ignored` leaves it out, and so does
`cargo clippy --all-targets`, so CI lints it by itself. It starts a Samba of its own, and takes
back its mounts and its NFS export at the end.

What it does not see: a NAS of another make, the clients of macOS and FreeBSD, and files that
are written through the mount. With NFS 4.2 and Linux 7.0 on both sides, such a file can get
another time when the client is done with it, after it was scanned
([more in the guide](../guide/storage.md#songs-copied-to-a-nas-over-nfs-42)).

### A mount that is shared

`musefs/tests/network_share.rs` shares a mount over NFS 4.2, NFS 3 and SMB, each with a client that
has listed it. After a retag and after a new song, the client has to list the new names within 20
seconds. Samba runs with the setting that [the guide](../guide/mounting.md#over-smb) gives, so this
shows that the advice still holds. It has to be named too, and needs what `library_filesystems` needs, but for
the tools for drives.

```bash
cargo test -p musefs --test network_share -- --ignored
```

It does not try SMB with directory leases, or files that the server drops from its cache.

### A mount that other accounts use

`musefs/tests/shared_mount.rs` mounts as you, and reads as you, as root and as `nobody`. It has to be
named too, and needs `sudo` without a password. `/etc/fuse.conf` has to exist. The test puts one of
its own over it, which only its own processes see.

```bash
cargo test -p musefs --test shared_mount -- --ignored
```

### Cache coherence on a real mount

`musefs-fuse/tests/coherence.rs` mounts a small library and takes it through random edits:
retags, names that change hands, folders that move, files that are rewritten, replaced,
added and deleted. Files stay open throughout, and are read while the refresh runs. After
each refresh, everything the mount serves is compared with a second musefs on the same
store that has no kernel in front of it. It runs with `--keep-cache` and without, on one
worker, on a mount that folds case, with a change log that is emptied, and with tracks
that `--skip-on-missing` hides.

```bash
cargo test -p musefs-fuse --test coherence -- --ignored           # the fixed seeds
MUSEFS_COHERENCE_SEED=7 MUSEFS_COHERENCE_STEPS=200 cargo test -p musefs-fuse --test coherence -- --ignored
```

Pull requests run the fixed seeds, in the `e2e` job. `harnesses.yml` runs random ones for
half an hour every week. A failure prints its seed and what led up to it. Add the seed to
`SEEDS` along with the fix, with enough steps to get to the one that failed.

Anything that changes what the mount caches, or what a refresh reports, belongs in this
harness. If you extend it, mind what it touches while it waits. A listing renews what the
kernel holds, and two of the faults it was built for
([#838](https://github.com/Sohex/musefs/issues/838),
[#839](https://github.com/Sohex/musefs/issues/839)) could not be seen by a test that set
off the refresh that way. The header of the file has the rest of the rules. To see that a
new check works, break the code it covers, and watch it fail.

### Independent-reader interop (mutagen and TagLib)

Asserts that independent ecosystem readers see the tags musefs
synthesizes, across all five formats: mutagen, and TagLib, which many players
use. mutagen refuses big-endian RIFX
outright, so the RIFX WAV fixture is read through libsndfile (the
`soundfile` package) instead, which also decodes its samples against the
source's:

```bash
pip install -r tests/interop/requirements.txt pytest
MUSEFS_INTEROP_DIR=/tmp/i cargo test -p musefs-core --test interop_emit -- --ignored emit_interop_fixtures
MUSEFS_INTEROP_DIR=/tmp/i cargo test -p musefs-core --test composition -- --ignored emit_composition_fixtures
MUSEFS_INTEROP_DIR=/tmp/i python -m pytest tests/interop
```

TagLib does not show everything: it reads no tags from RIFX, lists only the first of several
values in one comment, and has no value for some tags of an M4A.
`tests/interop/test_taglib.py` names those, and fails if one is added or goes away.

### Independent decoders

`musefs-core/tests/decoders.rs` takes files from real encoders, damages them or makes them
ambiguous, and has decoders that know nothing of musefs play the source and the served
file. What one plays of the source it has to play of the served file, unless the scan has
refused it. A comparison of bytes cannot find that musefs is wrong about where the audio is.

```bash
# needs ffmpeg, lame, flac, mpg123, sox, faad and opusdec
cargo test -p musefs-core --test decoders -- --ignored
MUSEFS_DECODERS_SEED="7 8" MUSEFS_DECODERS_KEEP=/tmp/kept \
  cargo test -p musefs-core --test decoders -- --ignored
```

CI runs it on fixed seeds, and weekly on random ones. Before you take a failure for a fault
of musefs, look at the kept files with a second decoder: some have quirks of their own,
which the test lists. A new format or shape of file belongs in `SOURCES`
(`musefs-core/tests/common/encoded.rs`) or `DAMAGES`.

### Validators

Players forgive a wrong size or checksum. `musefs-core/tests/validators.rs` asks tools that
look at how a file is built: `ogginfo` and `opusinfo` for Ogg, `mp3val` for MP3, MediaInfo and
ExifTool for M4A, and ExifTool for WAV. The files are those of the decoder test, undamaged, as
musefs serves them before an edit, with other tags, and with a cover. A tool may not complain
of one if it does not of the source. FLAC is left to `flac`, in the decoder test.

```bash
# needs ffmpeg, lame, ogginfo, opusinfo, mp3val, mediainfo and exiftool
cargo test -p musefs-core --test validators -- --ignored
```

A second test damages served files, and fails if the tools do not notice. If it fails after an
update of one, that tool sees less than it did, or says it in other words.

What they do not see: neither tool for M4A is a strict validator, and a chunk offset far past
the end, or a damaged `hdlr` of the tags, got by them. ExifTool reads no big-endian WAV
(RIFX), and `mp3val` no MP3 in free format. ExifTool's remark that an ID3 tag lacks a
terminating frame is ignored, since a tag need not have padding.

### Composition of metadata representations

`musefs-core/tests/composition.rs` covers files that hold their metadata in
several places at once: several ID3v2 tags, a FLAC behind ID3 tags, a WAV with
INFO lists and an `id3 ` chunk, an MP4 with keyed metadata
([#777](https://github.com/Sohex/musefs/issues/777)). A fixture declares the rows
the store must hold and the values that lose. The shared oracle then edits each
key and each class of metadata in turn, and after every edit requires that no
superseded value is left anywhere in the served file, that the file scans back to
the edited store, and that its audio is untouched. Add a fixture there for any new
representation. The interop suite above has mutagen and TagLib read the edited files too.

### External-writer contract round trip

CI's `contract` job mandatorily proves the Python -> Rust DB contract: it builds
the binary, runs each binary-only plugin's `musefs_bin` tier with
`MUSEFS_REQUIRE_BIN=1` (a missing binary fails instead of skipping), and runs the
round-trip harness. The harness is the single source of truth, run locally with:

```bash
pip install -r tests/contract/requirements.txt pytest && pip install -e contrib/python-musefs
bash scripts/contract-roundtrip.sh
```

It scans real ffmpeg-generated audio (so `musefs scan` owns the track geometry),
writes tags/art through `musefs_common.store`, synthesizes the served bytes via
`cargo test --test contract_emit`, and asserts with mutagen that the Python tags
and art survived. That includes picture geometry: one FLAC's art is linked with
a six-field `replace_track_art` row whose dimensions come from the image header,
plus a depth and colour count on the same link, and its served `PICTURE` block
must carry exactly those; another's is linked with a four-field row and must
serve every geometry field as 0. Picard's `musefs_bin` tier runs in the same job: its path-gate
tests import the bundled `musefs._common`, not the system-Picard environment.

The job also runs the beets `e2e` tier (`python -m pytest contrib/beets/tests -m
e2e`), the only test that drives the whole chain: generated audio, `beet
import`, a retag, `beet musefs`, a real FUSE mount, and tags plus byte-identical
audio read back from it. It is deselected by default because it needs `ffmpeg`,
the built binary, `/dev/fuse` and a `fusermount3`/`fusermount` helper. Under
`MUSEFS_REQUIRE_BIN=1` a missing one fails the tier rather than skipping it: for
a while it ran in no job at all, and a guard that skipped hid it
([#728](https://github.com/Sohex/musefs/issues/728)).

The Picard plugin has an `e2e` tier of the same kind, in the `picard` job, which runs once
on Picard 2 and once on Picard 3. It installs the plugin into the real application and
syncs a file from its context menu
([details](../integrations/picard.md#tests-against-a-real-picard)). No release of the
plugin before 2.0.0 loaded in Picard, and the tests of the time could not show it,
because they imported the plugin themselves
([#833](https://github.com/Sohex/musefs/issues/833)).

### Failure-path fault injection

The reader and DB error paths are exercised under simulated runtime faults.
`musefs_core::metrics::set_backing_fault(BackingFault::{Eio,ShortRead})`
installs a process-global fault at the positioned backing-read site, cleared by
the returned RAII guard. It is test scaffolding: it needs both the `metrics`
feature and `musefs-core`'s `test-support`, which the self-dev-dependency and
`musefs-fuse`'s dev-dependency switch on, so a build of the published `metrics`
feature does not carry it. Because it is global, the tests run in their own
`metrics`-gated binaries.

```bash
cargo test -p musefs-core --features metrics --test reader_faults
cargo test -p musefs-core --test backing_changed_fault   # real file mutation
cargo test -p musefs-core --test db_corruption_fault      # byte-corrupt DB
cargo test -p musefs-fuse --features metrics -- --ignored # EIO through the mount (needs /dev/fuse)
```

`BackingChanged` (re-validated in `HeaderCache::resolve`) and DB corruption are
driven by real conditions, not the seam. `ENOSPC`/read-only faults are write-path
concerns and are out of scope for the read-time suite.

### Mutation testing

cargo-mutants changes the code in small ways and looks whether a test fails for each. Before you push a change to logic,
run the **in-diff gate**, as CI does. It mutates only the lines your branch changed:

```bash
git diff "$(git merge-base main HEAD)...HEAD" -- '*.rs' > mutants.diff
scripts/mutants.sh --in-diff mutants.diff
```

It has four legs, and a name after the diff runs only that one:

- `musefs-core`, with the `metrics` feature, which the tests that count reads need;
- `musefs-cli`, with its own tests and those of the `musefs` binary, which see what a process prints. Two of them stop a real
  mount, so this leg needs `/dev/fuse` and `fusermount3`;
- `musefs-fuse`, with `metrics` and with the tests that mount, so it needs the same two;
- `rest`, the other crates but `musefs-latencyfs`, each with its own tests.

What survived is in `mutants-out/in-diff/<leg>/mutants.out/missed.txt`.

- **Check the exit status directly.** Don't pipe the run through
  `tail`/`grep` — that masks the exit code.
- **Scratch space and memory.** cargo-mutants copies the source tree into a
  scratch dir under `TMPDIR`/`MUTANTS_TMP` (which must be *outside* the
  repo). For a small in-diff mutant set, the default tmpfs `/tmp` is fine —
  and faster. For *large* sets (a full-crate campaign), some mutants are
  allocation bombs (e.g. a constant-return on a parser position helper spins
  a collect-loop) that can OOM the host before the test timeout fires.
  `scripts/mutants.sh` limits each process to 4 GB, so that the test fails instead. If you
  run `cargo mutants` yourself, nothing does. The limit is not for all of them together, so put
  `TMPDIR` on real disk and run inside a memory-capped cgroup, e.g.

  ```bash
  mkdir -p ~/.cache/musefs-mutants-tmp
  TMPDIR="$HOME/.cache/musefs-mutants-tmp" systemd-run --user --scope --collect \
      -p MemoryMax=10G -p MemorySwapMax=0 \
      scripts/mutants.sh --in-diff mutants.diff
  ```

  `scripts/mutants.sh` also supports sharding (`MUTANTS_SHARD=i/n`). CI shards
  every crate's scheduled campaign into ~50-mutant shards, and the per-PR
  in-diff gate the same way, each leg on its own, but into at least five if a leg has
  more than 5 mutants, though a sharded
  local workflow hasn't been built out.

#### Which crates are mutated

`scripts/mutants.sh` wraps `cargo-mutants` for the logic-bearing crates;
the scheduled campaign has a leg each for `musefs-db`, `musefs-core`,
`musefs-format`, `musefs-fuse`, `musefs-cli` and `musefs-latencyfs`. `.cargo/mutants.toml`'s
`exclude_globs` permanently exclude `musefs/**` and the
feature-gated `musefs-core/src/metrics.rs`. All other files are mutated, so a new one
needs no entry anywhere, but for `musefs-latencyfs`: `scripts/mutants.sh` names its one file. `musefs-fuse`, `musefs-cli` and `musefs-latencyfs` need
`/dev/fuse` to kill their mutants, so their legs install `fuse3` and
run the mounted `#[ignore]`d tests.

Not on Linux, or not without root, are a few mutants of `musefs-fuse/src/platform/`: each is in the list with
that reason. The `e2e` job runs the tests of kernel passthrough as root.

#### Leaving a mutant out

- Known-unkillable mutant classes get a *documented* `exclude_re` in
  `.cargo/mutants.toml`, not test contortions. Note that cargo-mutants
  mutates `const` initializer expressions too — a constant is not a hiding
  place for arithmetic the gate flags.
- **`exclude_re` entries are guarded against drift**, as follows.

#### The guard on exclusions

A few exclusions must
pin a specific `file:line:col:` (the operator+function alone isn't unique in
the function); those coordinates rot silently when `cargo fmt` shifts the
code, and a stale anchor can re-point onto a *killable* mutant — a silent
false pass. `scripts/check_mutant_anchors.py` prevents that: it lists the
full unfiltered mutant set (`cargo mutants --no-config --list --json`) and
re-validates every `exclude_re` entry. It runs in the per-PR `in-diff-plan` job
(`.github/workflows/mutants.yml`) and its unit tests run in CI's
`python-musefs` job. Run it locally with:

```bash
cargo mutants --no-config --list --json > /tmp/mutants-list.json
python3 scripts/check_mutant_anchors.py --mutants-json /tmp/mutants-list.json
```

Each entry carries a machine-checked `# guard:` comment on the line directly
above it:
- **`file:line:col` anchors** — `# guard: op="<" fn="probe_file" rows=3`. The
  guard asserts the matched mutants all share that operator and function,
  occupy one site, and number exactly `rows` (use `fn=""` for a const-level
  site with no enclosing function). A *narrowing* entry (one that embeds a
  replacement to leave same-site siblings killable) sets `rows` to that
  subset's size.
- **description anchors** — `# guard: count=N` (default 1) asserts the entry
  matches mutants spanning exactly `N` distinct sites; this is what catches a
  newly-added killable sibling silently joining the match set. A bare
  single-site description entry needs no tag.

**When the guard fails:** a `found none` message means a line:col anchor drifted
— re-anchor it to the current coordinates from the listing **and re-confirm
the mutant there is still genuinely equivalent** (a reformat can change
surrounding logic, not just line numbers). A `count`/`rows` mismatch means a
sibling appeared or disappeared — investigate before bumping the number.

Pure `cargo fmt`/line-shift drift can often be repaired automatically with
`python3 scripts/check_mutant_anchors.py --fix`, which re-points an anchor to
its current coordinates by operator+function. It only does so when the mapping
is unambiguous — every same-operator site in the function is anchored, so the
positional match is exact. An anchor that pins one of several same-operator
sites (the usual reason it is a `file:line:col` anchor rather than a
description) cannot be derived from the tag alone, so `--fix` leaves it for
manual re-anchoring and reports `can't auto-derive the coordinate`; it also
declines when a site was added or removed. Always eyeball the resulting diff
before committing.

Every new `file:line:col` exclusion needs a `# guard:` tag (the guard rejects
an untagged one), and `exclude_re` patterns must stay within the
Rust-regex/Python-`re` shared subset the guard allows (`\. \d + | ^ ( ) *`,
no inline `(?...)` groups).

### Performance regression gating

`cargo test -p musefs-core --features metrics` includes
`tests/perf_counters.rs`: golden assertions on deterministic work counters
(`preads`, `pread_bytes`, `scan_bytes_read`, art/binary-tag chunks) for the
read/serve and ingest paths, plus a `tree.rs` unit test pinning the refresh
rebuild count as size-invariant. These are a hard gate — a legitimate change to
read/ingest/refresh work must update the golden numbers in the same PR. They run
on every non-doc PR via CI's `check` job. Constant-factor (wall-clock) changes
are surfaced separately by the warn-only `perf-ab` job (below).

The A/B benchmark runs only on PRs that change `musefs-core/src/**` or
`musefs-format/src/**`. The `perf-ab` job runs `scripts/perf-ab.sh`, which
benches the base and PR commits back-to-back on one runner and posts a
`critcmp` delta as a sticky PR comment (for a fork PR, which cannot be commented
on, the delta lands in the job summary only). It is **warn-only** and not a
required check — GH runner noise makes wall-clock unfit for hard gating.
Reproduce locally with the same `scripts/perf-ab.sh <base-sha> out.md`.

### Concurrency + sanitizers

Concurrent-reader coverage exists at two levels:

```bash
cargo test -p musefs-core --test concurrent_reads          # core: HeaderCache + WAL reads (default suite)
cargo test -p musefs-fuse --test concurrent_reads -- --ignored  # mount: DbPool::PerThread (needs /dev/fuse)
```

The core binary also carries the read-ahead pool's budget-accounting stress
(`readahead_*`, #628): 16 threads register/read/deregister streams against a
4 MiB budget so eviction fires constantly, then assert
`charged == Σ(registered buffers' bytes.len())` at quiescence — the
invariant #536 restored. It lives in this binary precisely so the sanitizer
legs below reach it; the serve-path tests around it run with read-ahead
disabled. Rounds
default to a sanitizer-friendly 24 per thread;
`MUSEFS_READAHEAD_STRESS_ROUNDS=200` soaks it locally.

CI runs the core test under **AddressSanitizer** (`asan` job) and both tests under
**ThreadSanitizer** (`tsan` job). Both have to pass. ASan is ABI-compatible with
an uninstrumented std, but TSan is not — so the TSan command needs `-Zbuild-std`
(and the `rust-src` component) to rebuild std with the sanitizer. Reproduce
locally with:

```bash
rustup toolchain install nightly
rustup component add rust-src --toolchain nightly   # for TSan's -Zbuild-std
RUSTFLAGS="-Zsanitizer=address" ASAN_OPTIONS="detect_leaks=0" \
  cargo +nightly test -p musefs-core --test concurrent_reads --target x86_64-unknown-linux-gnu
RUSTFLAGS="-Zsanitizer=thread" \
  TSAN_OPTIONS="halt_on_error=0 suppressions=$PWD/scripts/tsan-suppressions.txt" \
  cargo +nightly test -p musefs-core -Zbuild-std --test concurrent_reads --target x86_64-unknown-linux-gnu
```

TSan cannot instrument the C code linked in (the bundled SQLite), so it does not see
how SQLite guards its own memory. It used to report a `data race` between `walIndexWriteHdr`
and `walIndexTryHdr` (`sqlite3.c`) on about one run in five. That is SQLite's WAL-index
header, which it reads without a lock on purpose and then checks, and its source says of
both functions that TSan can report them wrongly.
`scripts/tsan-suppressions.txt` leaves out those two and nothing else.

A red `tsan` job is a finding, then. If the report names other functions of `sqlite3.c`
and no musefs code, look in SQLite's source for `TSAN` before you add a line to that file, which
needs a [sign-off](conventions.md#changes-that-need-the-maintainers-sign-off).

### Dependency advisories & licenses

Two supply-chain gates run in CI and are worth reproducing locally before a
dependency bump:

```bash
cargo install cargo-audit
# Same 0.19 pin both CI jobs use — the config schema shifts across minor releases.
cargo install cargo-deny --locked --version '^0.19'
cargo audit                                                    # root Cargo.lock, RUSTSEC advisories
# advisories + licenses + bans + sources, as ci.yml's deny job runs it
cargo deny check --deny advisory-not-detected --deny license-not-encountered
# the fuzz lockfile, as audit.yml runs it
cargo deny --manifest-path fuzz/Cargo.toml check --config deny.toml \
  --allow advisory-not-detected advisories
```

`audit.yml` runs `rustsec/audit-check` (root lockfile only) plus the third
command above, because `fuzz/` is a separate workspace with its own lockfile
that neither the action nor the `ci.yml` `cargo-deny` job would otherwise see.
`cargo-deny` adds the license allow-list, which `cargo-audit` does not check.

Advisories with no upgrade path are allow-listed **with a written rationale at
the ignore site** — `.cargo/audit.toml` for `cargo-audit`/the action,
`deny.toml` for `cargo-deny` (both lists must agree). An `unmaintained`
advisory on a compile-time-only or unreachable dependency is a candidate; a
`vulnerability` is not — those get fixed. `cargo-deny` reports
`advisory-not-detected` for an ignore whose crate is absent from the lockfile
being scanned, and `license-not-encountered` for an allowed license nothing
uses. The `ci.yml` `deny` job promotes both to errors, so a stale entry in
`deny.toml` fails the gate: remove it in the same change that drops the crate
or license. `deny.toml` is authored against the root graph, so the fuzz scan
in `audit.yml` allows `advisory-not-detected` instead; an entry that applies
only to the fuzz lockfile belongs in a separate config, not the root list.

### Coverage

```bash
cargo install cargo-llvm-cov
cargo llvm-cov --workspace --exclude musefs-fuse --exclude musefs-latencyfs --open
cargo llvm-cov --workspace --exclude musefs-fuse --exclude musefs-latencyfs --lcov --output-path lcov.info
```

`musefs-fuse` and `musefs-latencyfs` are excluded because these FUSE crates'
tests need a real mount; their behavior is covered by the separate `e2e` CI
job rather than `llvm-cov`. The CI `e2e` job also runs the binary-level
`cargo test -p musefs -- --ignored` and
`cargo test -p musefs-latencyfs -- --ignored` suites so they cannot silently
rot (they require `/dev/fuse` + `fusermount3`). CI (`coverage.yml`) runs this on
every PR, on pushes to `main`, and on `v*` tags (which regenerate `coverage-ok`
for the release gate), and uploads to Codecov (`CODECOV_TOKEN` repo secret).
There is no trigger-level path filter: a `changes` job skips the coverage run
when every changed path is under `docs/` or ends in `.md`, and the
`coverage-ok` aggregator still reports.
