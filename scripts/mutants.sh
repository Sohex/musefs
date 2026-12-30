#!/usr/bin/env bash
# Run cargo-mutants over the logic-bearing crates with a disk budget that fits a
# small VPS. Known-good cargo-mutants version: 27.1.0.
#
# musefs-fuse is mostly thin glue, but its src/convert.rs holds portable
# pure helpers (to_file_attr, assemble_dir_listing, cap_eff_has_sys_admin) that
# ARE mutation-tested: the `musefs-fuse` leg below mutates that one file with a
# plain mountless `cargo test`. The Filesystem adapter, session glue, and
# cfg(macos) platform code stay excluded via .cargo/mutants.toml, as does
# the `musefs` binary (a one-line entrypoint). musefs-cli has a leg that runs the
# tests of the binary too, among them those that stop a real mount, so it needs
# /dev/fuse + fusermount3.
# musefs-latencyfs is NOT thin (inode map, latency table, attr mapping, passthrough
# ops): it has its own leg below, which runs the crate's #[ignore]d mounted tests
# (`-- -- --include-ignored`) and so needs /dev/fuse + libfuse. The fast per-PR
# `--in-diff` gate leaves it out.
#
# Usage: scripts/mutants.sh [crate ...]   (default: the three in-scope logic crates)
#        scripts/mutants.sh --in-diff DIFF [leg ...]
#                     only the lines that DIFF changes, as a pull request does, and
#                     fail if a mutant survives. The legs are musefs-core, musefs-cli
#                     and `rest`, the other crates (default: all three).
# Env:   MUTANTS_TMP  scratch PARENT dir, MUST be OUTSIDE this repo (default: the
#                     system temp dir). cargo-mutants copies the source tree into
#                     a build dir under TMPDIR, so a scratch dir inside the repo
#                     gets copied into itself recursively ("File name too long").
#                     On a host whose /tmp is too small (e.g. a tmpfs), point this
#                     at a roomy directory outside the repo.
#        MUTANTS_LIST   set to 1 to only enumerate mutants (no build/run)
#        MUTANTS_CANARY set to 1 to cargo-CHECK mutants without running tests
#                       (--check): a fast CI canary that still exercises the real
#                       source-copy + scratch + output pipeline.
#        MUTANTS_SHARD  "INDEX/COUNT" (0-based, e.g. 0/4) to test only one shard
#                       of the generated mutants. Applies to EVERY crate in this
#                       invocation, so pair it with a single crate arg. CI uses it
#                       to split the long musefs-format leg across matrix jobs.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT" || exit 1

# Scratch parent. cargo-mutants copies the source tree into a build dir under
# TMPDIR, so the scratch parent MUST live OUTSIDE this repo — a dir inside the
# tree gets copied into itself recursively until the path overflows
# ("File name too long"). Default to the system temp dir; honor MUTANTS_TMP only
# if it points outside the repo. We never delete the parent (it may be shared,
# e.g. /tmp) — only the unique per-crate children we mktemp inside it.
SCRATCH_PARENT="${MUTANTS_TMP:-${TMPDIR:-/tmp}}"
case "$SCRATCH_PARENT" in
  "$ROOT" | "$ROOT"/*)
    echo "mutants: scratch dir must be outside the repo ($ROOT); cargo-mutants" \
         "copies the tree into it. Set MUTANTS_TMP to a roomy path outside the repo." >&2
    exit 1
    ;;
esac
mkdir -p "$SCRATCH_PARENT"
CREATED_TMPS=()
# shellcheck disable=SC2329  # invoked via 'trap cleanup EXIT' below
cleanup() {
  # Remove only the unique per-crate scratch children we created (never the
  # possibly-shared parent), even on abnormal exit.
  [ "${#CREATED_TMPS[@]}" -gt 0 ] && rm -rf "${CREATED_TMPS[@]}"
}
trap cleanup EXIT

OUT_ROOT="$ROOT/mutants-out"

# musefs-cli's mutants are tested with its own tests and with those of the binary, which
# alone see what a process prints and how it stops.
CLI_TESTS=(-- -p musefs --lib)
for test in cli scan logging migrate migrate_safety cli_process sigterm_unmount; do
  CLI_TESTS+=(--test "$test")
done
CLI_TESTS+=(-- --include-ignored)

# One leg of the per-PR gate. Unlike run_crate, a survivor makes it fail. Each file that
# changed counts here, not only those that the campaign lists below.
in_diff_leg() {
  local diff="$1" leg="$2"
  local args=(--in-diff "$diff") tests=()
  case "$leg" in
    musefs-core) args+=(-p musefs-core --features metrics) ;;
    musefs-cli) args+=(-p musefs-cli); tests=("${CLI_TESTS[@]}") ;;
    rest)
      args+=(--exclude 'musefs-core/**' --exclude 'musefs-cli/**'
        --exclude 'musefs-latencyfs/**')
      ;;
    *) echo "unknown leg: $leg" >&2; return 1 ;;
  esac
  [ -n "${MUTANTS_SHARD:-}" ] && args+=(--shard "$MUTANTS_SHARD")
  if [ "${MUTANTS_LIST:-0}" = "1" ]; then
    args+=(--list)
  else
    mkdir -p "$OUT_ROOT/in-diff/$leg"
    args+=(-j1 --output "$OUT_ROOT/in-diff/$leg")
  fi
  TMPDIR="$SCRATCH_PARENT" cargo mutants "${args[@]}" "${tests[@]}"
}

if [ "${1:-}" = "--in-diff" ]; then
  # An empty diff mutates nothing and exits 0, which looks like a pass.
  if ! grep -qs '^@@ ' "${2:-}"; then
    echo "mutants: no changed lines in '${2:-}'" >&2
    exit 1
  fi
  diff="$2"; shift 2
  [ "$#" -eq 0 ] && set -- musefs-core musefs-cli rest
  status=0
  for leg in "$@"; do
    in_diff_leg "$diff" "$leg" || status=$?
  done
  exit "$status"
fi

# Per-crate args. --test-workspace=true for musefs-db: its dependents' tests are
# cheap to build, so workspace-wide checking buys stronger mutant detection.
# =false for core/format: workspace mode pulls in criterion/proptest scratch
# builds that blew the disk/time budget in the audit; crate-local tests suffice.
#
# cargo-mutants 27.1.0 has no --target-dir; it builds inside a copy of the tree
# under TMPDIR. We point TMPDIR at a unique per-crate child so peak disk is one
# build tree at a time, removed before the next crate.
run_crate() {
  local crate="$1"; shift
  local out="$OUT_ROOT/$crate"
  # cargo-mutants' --output does a plain mkdir of the leaf, not mkdir -p, so the
  # parent must already exist (a real run fails with "create output parent
  # directory ... No such file or directory" otherwise; --list never creates it,
  # which is why the list-only smoke test missed this).
  mkdir -p "$out"
  local tmp
  tmp="$(mktemp -d "$SCRATCH_PARENT/${crate}.XXXXXX")" || {
    echo "mutants: mktemp -d failed under $SCRATCH_PARENT" >&2
    return 1
  }
  CREATED_TMPS+=("$tmp")
  echo "== mutants: $crate (scratch: $tmp) =="
  local args=(-p "$crate" --jobs 1 --output "$out")
  [ "${MUTANTS_LIST:-0}" = "1" ] && args+=(--list)
  [ "${MUTANTS_CANARY:-0}" = "1" ] && args+=(--check)
  [ -n "${MUTANTS_SHARD:-}" ] && args+=(--shard "$MUTANTS_SHARD")
  args+=("$@")
  TMPDIR="$tmp" cargo mutants "${args[@]}"
  local rc=$?
  rm -rf "$tmp"
  # Discovery run: surviving/timed-out mutants are the expected output, not a
  # failure. If cargo-mutants produced its report dir the crate ran fine, so
  # return success regardless of exit code; only a genuine error (no report,
  # e.g. a baseline build failure) propagates. The PR --in-diff gate calls
  # cargo-mutants directly and still fails on survivors.
  if [ -d "$out/mutants.out" ]; then
    return 0
  fi
  return "$rc"
}

status=0

crates=("$@")
[ "${#crates[@]}" -eq 0 ] && crates=(musefs-db musefs-core musefs-format)

# Collect every crate's result; do NOT abort on the first failure so the
# inventory stays complete. Exit non-zero at the end if any crate failed.
for crate in "${crates[@]}"; do
  case "$crate" in
    musefs-db)
      run_crate musefs-db --test-workspace=true --features mutants \
        --file musefs-db/src/schema.rs \
        --file musefs-db/src/lib.rs \
        --file musefs-db/src/tracks.rs \
        --file musefs-db/src/art.rs \
        --file musefs-db/src/tags.rs
      ;;
    musefs-core)
      # `metrics`: the tests that count reads, and what only they see, need it.
      run_crate musefs-core --test-workspace=false --features metrics \
        --file musefs-core/src/reader.rs \
        --file musefs-core/src/tree.rs \
        --file musefs-core/src/scan.rs \
        --file musefs-core/src/byte_budget.rs \
        --file musefs-core/src/facade.rs \
        --file musefs-core/src/ogg_index.rs
      ;;
    musefs-format)
      run_crate musefs-format --test-workspace=false --features fuzzing \
        --file musefs-format/src/flac.rs \
        --file musefs-format/src/mp3.rs \
        --file musefs-format/src/mp4.rs \
        --file musefs-format/src/wav.rs \
        --file musefs-format/src/ogg/mod.rs \
        --file musefs-format/src/ogg/page.rs \
        --file musefs-format/src/ogg/crc.rs \
        --file musefs-format/src/ogg/b64.rs
      ;;
    musefs-fuse)
      # Mountless: convert.rs's helpers are exercised by plain (non-#[ignore]d)
      # unit tests, so this leg needs no /dev/fuse or libfuse mount (unlike the
      # musefs-latencyfs leg). Scoped to the one in-scope file.
      run_crate musefs-fuse --test-workspace=false \
        --file musefs-fuse/src/convert.rs
      ;;
    musefs-cli)
      run_crate musefs-cli "${CLI_TESTS[@]}"
      ;;
    musefs-latencyfs)
      # Every test in this crate is #[ignore]d (it mounts a real passthrough
      # FUSE), so the trailing `-- -- --include-ignored` forwards through
      # cargo-mutants -> cargo test -> the test harness to run them. Needs
      # /dev/fuse + libfuse on the runner (the CI leg installs fuse3).
      run_crate musefs-latencyfs --test-workspace=false \
        --file musefs-latencyfs/src/lib.rs \
        -- -- --include-ignored
      ;;
    *)
      echo "unknown crate: $crate" >&2; status=1; continue
      ;;
  esac
  # cargo-mutants exits non-zero when mutants survive (2) or on error (>2).
  rc=$?
  [ "$rc" -ne 0 ] && status=$rc
done

exit "$status"
