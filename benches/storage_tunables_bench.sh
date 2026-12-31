#!/usr/bin/env bash
# Storage-tunables bench: measures whether --max-readahead-kib / --max-background /
# --keep-cache actually help musefs on slow backing storage. Backs the discussion in
# the benchmarks docs (https://sohex.github.io/musefs/benchmarks.html#storage-tunables). Negative result: only --keep-cache helps.
#
# These knobs are kernel<->FUSE parameters, so they only matter through a REAL kernel
# mount with a real reader (not the in-process Criterion benches). Mode MUST be
# synthesis: structure-only triggers kernel passthrough when privileged and bypasses
# the daemon read path entirely.
#
# Usage (reads drop the page cache between samples — needs root or passwordless sudo):
#   storage_tunables_bench.sh local      <backing-dir> [size_mib] [streams]
#   storage_tunables_bench.sh nfs        <export-dir>  <netem_ms_per_way> [size_mib] [streams]
#   storage_tunables_bench.sh window-cap <backing-dir> [size_mib] [streams]
#   storage_tunables_bench.sh prefetch   <export-dir>  <netem_ms_per_way> [size_mib] [streams]
#
#   local:      <backing-dir> is a real disk (e.g. an HDD) holding the corpus.
#   nfs:        <export-dir> is exported via loopback NFSv4 and `tc netem` adds
#               <netem_ms_per_way> per packet (~2x that as RPC RTT). Backing it on tmpfs
#               isolates the RPC tax; on HDD adds real seeks. Needs nfs-kernel-server + tc.
#   prefetch:   Phase-2 (--read-ahead-prefetch) A/B over the same NFS+netem backing
#               as `nfs`, but only the read-ahead rows, and across one or more
#               musefs binaries: set MUSEFS_PREFETCH_BINS to a space-separated
#               "label=/path/to/musefs" list to compare builds (e.g. a pre-fix
#               baseline against the working tree). Netem 0 measures local backing.
#               Added for issue #671, where Phase-2 evicted the window the reader
#               was inside and turned read-ahead into read amplification.
#   window-cap: sweeps the daemon-internal read-amplification window cap
#               (WINDOW_ABS_CAP) on real backing (issue #433). Builds one release
#               binary per value in $WINDOW_CAP_MIB (default "1 2 4 8 16"), patching
#               the const in place and restoring it after each build. Run this mode
#               as the *normal user* (it rebuilds via cargo); it uses `sudo` only to
#               drop the page cache. Point MUSEFS_BENCH_CORPUS_SRC at a real audio tree.
set -euo pipefail

MODE="${1:?usage: $0 local|nfs|prefetch|window-cap <dir> ...}"
# `git rev-parse` refuses a repo owned by another user ("dubious ownership"),
# which is exactly the case for the root-run modes, so fall back to the script's
# parent directory rather than failing before the first sample.
ROOT="$(git -C "$(dirname "$0")" rev-parse --show-toplevel 2>/dev/null)" || ROOT=""
[ -n "$ROOT" ] || ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/musefs"
RA="$ROOT/musefs-core/src/readahead.rs"
# window-cap (issue #433) builds its own per-cap-value binaries; the other modes
# need a prebuilt release binary.
[ "$MODE" = window-cap ] || [ -x "$BIN" ] || { echo "build first: cargo build --release -p musefs" >&2; exit 1; }

NFSMNT=/tmp/sp-nfsmnt
MMNT=/tmp/sp-musefs-mnt
DB=/tmp/sp-tunables.db
MP=""; NETEM=0; NFS_EXP=""
# The server and what systemd starts along with it, which does not stop with it:
# rpcbind would go on listening on every interface. The sockets come before their services.
NFS_UNITS=(nfs-server.service nfsdcld.service rpc-statd.service rpcbind.socket rpcbind.service gssproxy.service)
NFS_STARTED=() # those of them that were not running before
# Linux 6.12+ negotiates NFS LOCALIO: when client and server are the same host
# the client bypasses the RPC transport and does local I/O, so `tc netem` on `lo`
# never touches the data path and every "NFS" row silently measures local disk.
# The symptom is unmistakable — cold reads at GB/s while `ping 127.0.0.1` shows
# the injected RTT. Disabled for the run (affects new mounts) and restored on exit.
LOCALIO=/sys/module/nfs/parameters/localio_enabled
LOCALIO_SAVED=""
# Internal read-amplification window caps to sweep (WINDOW_ABS_CAP, MiB).
CAP_MIB="${WINDOW_CAP_MIB:-1 2 4 8 16}"

cleanup() {
  [ -n "$MP" ] && kill "$MP" 2>/dev/null || true
  sleep 0.5
  [ "$NETEM" = 1 ] && tc qdisc del dev lo root 2>/dev/null || true
  mountpoint -q "$MMNT" && { fusermount3 -u "$MMNT" 2>/dev/null || umount -l "$MMNT" 2>/dev/null; } || true
  if [ -n "$NFS_EXP" ]; then
    mountpoint -q "$NFSMNT" && umount -l "$NFSMNT" 2>/dev/null || true
    exportfs -u localhost:"$NFS_EXP" 2>/dev/null || true
    [ "${#NFS_STARTED[@]}" -eq 0 ] || systemctl stop "${NFS_STARTED[@]}" 2>/dev/null || true
  fi
  if [ -n "$LOCALIO_SAVED" ]; then echo "$LOCALIO_SAVED" > "$LOCALIO" 2>/dev/null || true; fi
  # window-cap patches WINDOW_ABS_CAP in-place to build each variant; always
  # restore the source so an interrupt can't leave the tree modified.
  [ -n "${RA:-}" ] && git -C "$ROOT" checkout -- "$RA" 2>/dev/null || true
}
trap cleanup EXIT

make_wav() { local p="$1" m="$2" d r; [ -f "$p" ] && return 0
  d=$(( m*1024*1024 )); r=$(( d+36 ))
  # shellcheck disable=SC2059  # generated hex-escape format string, by design
  { printf 'RIFF'; printf "$(printf '\\x%02x\\x%02x\\x%02x\\x%02x' $((r&255)) $((r>>8&255)) $((r>>16&255)) $((r>>24&255)))"
    printf 'WAVEfmt \x10\x00\x00\x00\x01\x00\x02\x00\x44\xac\x00\x00\x10\xb1\x02\x00\x04\x00\x10\x00data'
    printf "$(printf '\\x%02x\\x%02x\\x%02x\\x%02x' $((d&255)) $((d>>8&255)) $((d>>16&255)) $((d>>24&255)))"
    # Incompressible payload: a /dev/zero corpus on a compressing fs (btrfs
    # compress=zstd) collapses to a tiny cached extent, so cold reads never hit
    # the platter and the "HDD" rows measure decompression, not backing latency.
    dd if=/dev/urandom bs=1M count="$m" 2>/dev/null; } >> "$p"; }

gen_corpus() { # $1=backing-dir $2=size_mib $3=streams
  mkdir -p "$1"
  # Real-file corpus: with MUSEFS_BENCH_CORPUS_SRC set, copy the largest audio
  # files from that tree (biggest first, streams+1 of them) instead of synthetic
  # WAVs. Real already-compressed audio is incompressible and representative, so
  # a compressing backing fs can't collapse it into a cached extent. `cp -n` makes
  # reruns reuse the copy.
  if [ -n "${MUSEFS_BENCH_CORPUS_SRC:-}" ]; then
    local n=$(( $3 + 1 ))
    # Already populated by a prior run with at least as many streams? Skip the
    # rescan of the (large) source tree. Count via `-printf '.' | wc -c` (wc
    # consumes all input, so no early pipe close under pipefail) across every
    # copied extension, and require >= streams+1 distinct files so a rerun after
    # a SMALLER bench still tops up the corpus.
    if [ "$(find "$1" -maxdepth 1 -type f \
      \( -iname '*.flac' -o -iname '*.mp3' -o -iname '*.m4a' -o -iname '*.ogg' -o -iname '*.opus' \) \
      -printf '.' 2>/dev/null | wc -c)" -ge "$n" ]; then
      return 0
    fi
    # Optional size cap (MiB): pick the biggest real tracks UNDER it. High-RTT NFS
    # rows need a normal ~50 MiB track (a 1 GiB file would take ~15 min/sample);
    # local rows leave it unset to get one large file for a long, stable read.
    local maxb=0
    [ -n "${MUSEFS_BENCH_CORPUS_MAX_MIB:-}" ] && maxb=$(( MUSEFS_BENCH_CORPUS_MAX_MIB * 1024 * 1024 ))
    # Capture-then-copy: `head` closing the pipe early would SIGPIPE `find`/`sort`
    # and trip `pipefail`, so collect the list in a substitution (|| true) first.
    local list
    list=$(find "$MUSEFS_BENCH_CORPUS_SRC" -type f \
      \( -iname '*.flac' -o -iname '*.mp3' -o -iname '*.m4a' -o -iname '*.ogg' -o -iname '*.opus' \) \
      -printf '%s\t%p\n' 2>/dev/null | awk -v m="$maxb" -F'\t' 'm==0 || $1<=m' |
      sort -rn | head -n "$n" | cut -f2-) || true
    while IFS= read -r f; do
      # --reflink=auto: on a CoW fs (btrfs/xfs) this shares extents with the
      # source instead of copying bytes, but the data still lives on the same
      # platter, so cold reads hit real backing. Falls back to a full copy off-CoW.
      [ -n "$f" ] && { cp --reflink=auto -n "$f" "$1/" 2>/dev/null || true; }
    done <<< "$list"
    return 0
  fi
  make_wav "$1/big.wav" "$2"
  local i; for i in $(seq 1 "$3"); do make_wav "$1/t$i.wav" 32; done
}

case "$MODE" in
  local)
    BACKING="${2:?need backing dir}"; SIZE="${3:-512}"; STREAMS="${4:-16}"
    gen_corpus "$BACKING/backing" "$SIZE" "$STREAMS"
    SCANDIR="$BACKING/backing"
    echo "local backing=$BACKING ($(stat -f -c %T "$BACKING"))  size=${SIZE}MiB  streams=$STREAMS" ;;
  nfs|prefetch)
    NFS_EXP="${2:?need export dir}"; NETEM_MS="${3:?need netem ms/way}"; SIZE="${4:-96}"; STREAMS="${5:-16}"
    gen_corpus "$NFS_EXP/backing" "$SIZE" "$STREAMS"
    mkdir -p "$NFSMNT"
    for u in "${NFS_UNITS[@]}"; do systemctl is-active --quiet "$u" || NFS_STARTED+=("$u"); done
    systemctl start nfs-server
    # Must happen BEFORE the mount: LOCALIO is negotiated at mount time. The switch
    # is there only once the module is loaded, which the first mount would do.
    modprobe nfs 2>/dev/null || true
    if [ -w "$LOCALIO" ] && [ "$(cat "$LOCALIO")" != N ]; then
      LOCALIO_SAVED="$(cat "$LOCALIO")"; echo N > "$LOCALIO"
    fi
    # tmpfs has no id of its own to export under, so it is given one.
    exportfs -o rw,sync,no_subtree_check,insecure,no_root_squash,fsid=957 localhost:"$NFS_EXP"
    mount -t nfs -o vers=4.2 localhost:"$NFS_EXP" "$NFSMNT"
    SCANDIR="$NFSMNT/backing"
    echo "$MODE export=$NFS_EXP ($(stat -f -c %T "$NFS_EXP"))  netem=${NETEM_MS}ms/way  size=${SIZE}MiB  streams=$STREAMS  localio=$(cat "$LOCALIO" 2>/dev/null || echo n/a)" ;;
  window-cap)
    BACKING="${2:?need backing dir}"; SIZE="${3:-512}"; STREAMS="${4:-8}"
    gen_corpus "$BACKING/backing" "$SIZE" "$STREAMS"
    SCANDIR="$BACKING/backing"
    echo "window-cap backing=$BACKING ($(stat -f -c %T "$BACKING"))  size=${SIZE}MiB  streams=$STREAMS  caps=[$CAP_MIB]MiB" ;;
  *) echo "unknown mode: $MODE" >&2; exit 2 ;;
esac

mkdir -p "$MMNT"
# window-cap scans inside its own section (after building a binary); the scan is
# independent of the read-ahead window so any variant binary produces the same DB.
if [ "$MODE" != window-cap ]; then
  rm -f "$DB"; "$BIN" scan "$SCANDIR" --db "$DB" >/dev/null   # scan before adding netem
fi
if { [ "$MODE" = nfs ] || [ "$MODE" = prefetch ]; } && [ "$NETEM_MS" != 0 ]; then
  tc qdisc add dev lo root netem delay "${NETEM_MS}ms"; NETEM=1
fi

# shellcheck disable=SC2016  # '$title' is a musefs output-template literal, not a shell var
mount_mode() { local m="$1"; shift; "$BIN" mount "$MMNT" --db "$DB" --mode "$m" --template '$title' "$@" >/dev/null 2>&1 & MP=$!
  local f=""; for _ in $(seq 1 60); do f=$(find "$MMNT" -type f 2>/dev/null|head -1); [ -n "$f" ] && break; sleep 0.25; done; }
mount_m() { mount_mode synthesis "$@"; }
umount_m() { kill "$MP" 2>/dev/null||true; for _ in $(seq 1 20); do kill -0 "$MP" 2>/dev/null||break; sleep 0.25; done; MP=""; }
drop() { sync; if [ "$(id -u)" -eq 0 ]; then echo 3 > /proc/sys/vm/drop_caches
  else sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'; fi; }
# Build a musefs release binary with WINDOW_ABS_CAP patched to $1 MiB, restore the
# source, and stash the binary at a per-cap path (echoed). #433.
build_cap() { local c="$1" out="/tmp/sp-musefs-cap${1}mib"
  git -C "$ROOT" checkout -- "$RA"
  sed -i -E "s|(pub const WINDOW_ABS_CAP: u64 =).*;|\1 ${c} * 1024 * 1024;|" "$RA"
  ( cd "$ROOT" && cargo build --release -p musefs -q )
  git -C "$ROOT" checkout -- "$RA"
  cp "$BIN" "$out"; echo "$out"; }
# The read-ahead the kernel really uses for the mount, in KiB.
kernel_ra() { cat "/sys/class/bdi/$(mountpoint -d "$MMNT")/read_ahead_kb"; }
biggest() { find "$MMNT" -type f -printf '%s\t%p\n'|sort -rn|head -1|cut -f2-; }
secs() { dd if="$1" of=/dev/null bs=1M 2>&1|tail -1|awk '{for(i=1;i<=NF;i++) if($i=="copied,") print $(i+1)}'; }
cold_mbps() { local v; v="$(biggest)"; local o
  o=$(for _ in 1 2 3; do drop
    dd if="$v" of=/dev/null bs=1M 2>&1|tail -1|awk '{b=$1}{for(i=1;i<=NF;i++) if($i=="copied,")s=$(i+1)}END{if(s>0)printf "%.1f\n",b/1e6/s}'
  done|sort -n|sed -n 2p); echo "${o:-0}"; }

# The kernel/mount-knob sweeps below are the #256 investigation; window-cap (#433)
# runs its own section instead — the cap is a daemon-internal const, not a knob.
if [ "$MODE" = local ] || [ "$MODE" = nfs ]; then
echo "## read_ahead_budget (cold single-stream MB/s; issue #255)"
printf '%-24s %10s\n' config MBps
# off (ra=0) vs the default Phase-1 read amplification (ra=64, prefetch off).
for rb in 0 64; do mount_m --read-ahead-budget-mib "$rb"; printf '%-24s %10s\n' "synthesis ra=${rb}MiB" "$(cold_mbps)"; umount_m; done
# Phase 1+2: opt into the background prefetch threads (off by default; #255 found
# they add overhead without benefit, so this row should not beat ra=64 alone).
mount_m --read-ahead-budget-mib 64 --read-ahead-prefetch
printf '%-24s %10s\n' "synthesis ra=64 +prefetch" "$(cold_mbps)"; umount_m
# Reference ceiling: structure-only triggers kernel FUSE passthrough when
# privileged, serving the backing fd directly (no daemon, no daemon read-ahead).
mount_mode structure-only; printf '%-24s %10s\n' "passthrough (kernel)" "$(cold_mbps)"; umount_m

# The kernel caps what a mount may ask for, at 256 KiB where this was last measured
# (Linux 7.4), so a column says what it uses. 4096 is the control: it has to match 512.
# Without the daemon's own read-ahead as well, which would hide what the kernel's does.
echo "## max_readahead-kib (cold single-stream MB/s)"
printf '%-16s %10s %10s %10s\n' readahead kernel_kib ra=64MiB ra=0
for ra in 16 128 512 4096; do
  mount_m --max-readahead-kib "$ra"; k="$(kernel_ra)"; on="$(cold_mbps)"; umount_m
  mount_m --max-readahead-kib "$ra" --read-ahead-budget-mib 0; off="$(cold_mbps)"; umount_m
  printf '%-16s %10s %10s %10s\n' "$ra" "$k" "$on" "$off"
done

echo "## max_background ($STREAMS concurrent cold streams, wall s)"
printf '%-16s %10s\n' max_background wall_s
for mb in 16 64 128; do
  mount_m --max-background "$mb"
  mapfile -t files < <(find "$MMNT" -type f ! -path "$(biggest)")
  drop; t0=$(date +%s.%N); pids=()
  for f in "${files[@]:0:$STREAMS}"; do dd if="$f" of=/dev/null bs=1M 2>/dev/null & pids+=("$!"); done
  wait "${pids[@]}"; t1=$(date +%s.%N); umount_m
  printf '%-16s %10s\n' "$mb" "$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f",b-a}')"
done

echo "## keep_cache (cold then reopen, s)"
printf '%-16s %10s %10s\n' keep_cache cold_s reopen_s
for kc in false true; do
  mount_m --keep-cache "$kc"; v="$(biggest)"; drop
  c=$(secs "$v"); r=$(secs "$v"); umount_m
  printf '%-16s %10s %10s\n' "$kc" "$c" "$r"
done
fi  # end kernel-knob sweeps (local|nfs)

if [ "$MODE" = prefetch ]; then
  # Phase-2 A/B (#671). `MUSEFS_PREFETCH_BINS` is a "label=path" list so a
  # pre-fix baseline binary and the working tree can be measured back to back on
  # one corpus, one netem setting and one scan.
  read -ra PF_BINS <<< "${MUSEFS_PREFETCH_BINS:-current=$BIN}"
  for entry in "${PF_BINS[@]}"; do
    [ -x "${entry#*=}" ] || { echo "not executable: ${entry#*=}" >&2; exit 1; }
  done

  echo "## prefetch (cold single-stream MB/s; higher is better)"
  printf '%-12s %-12s %10s\n' build config MBps
  for entry in "${PF_BINS[@]}"; do
    BIN="${entry#*=}"
    mount_m --read-ahead-budget-mib 0
    printf '%-12s %-12s %10s\n' "${entry%%=*}" "off" "$(cold_mbps)"; umount_m
    mount_m --read-ahead-budget-mib 64
    printf '%-12s %-12s %10s\n' "${entry%%=*}" "phase1" "$(cold_mbps)"; umount_m
    mount_m --read-ahead-budget-mib 64 --read-ahead-prefetch
    printf '%-12s %-12s %10s\n' "${entry%%=*}" "phase1+2" "$(cold_mbps)"; umount_m
  done

  if [ "$STREAMS" -gt 0 ]; then
    echo "## prefetch ($STREAMS concurrent cold streams, wall s; lower is better)"
    printf '%-12s %-12s %10s\n' build config wall_s
    for entry in "${PF_BINS[@]}"; do
      BIN="${entry#*=}"
      for cfg in phase1 phase1+2; do
        if [ "$cfg" = phase1 ]; then mount_m --read-ahead-budget-mib 64
        else mount_m --read-ahead-budget-mib 64 --read-ahead-prefetch; fi
        mapfile -t files < <(find "$MMNT" -type f ! -path "$(biggest)")
        drop; t0=$(date +%s.%N); pids=()
        for f in "${files[@]:0:$STREAMS}"; do dd if="$f" of=/dev/null bs=1M 2>/dev/null & pids+=("$!"); done
        wait "${pids[@]}"; t1=$(date +%s.%N); umount_m
        printf '%-12s %-12s %10s\n' "${entry%%=*}" "$cfg" \
          "$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f",b-a}')"
      done
    done
  fi
fi

if [ "$MODE" = window-cap ]; then
  # Sweep the daemon-internal read-amplification window cap (WINDOW_ABS_CAP) on
  # real spinning media (#433). Each cap value is its own release build; the
  # source is patched in place and restored after every build (and on exit).
  echo "## window_cap build (one release binary per cap value)"
  declare -A CAPBIN; SCANBIN=""
  for c in $CAP_MIB; do
    printf '  building cap=%s MiB ... ' "$c" >&2
    CAPBIN[$c]="$(build_cap "$c")"; [ -z "$SCANBIN" ] && SCANBIN="${CAPBIN[$c]}"
    echo "ok" >&2
  done
  rm -f "$DB"; "$SCANBIN" scan "$SCANDIR" --db "$DB" >/dev/null

  echo "## window_cap (cold single-stream MB/s; default mount = amplification on, prefetch off)"
  printf '%-12s %10s\n' cap_MiB MBps
  for c in $CAP_MIB; do
    BIN="${CAPBIN[$c]}"; mount_m
    printf '%-12s %10s\n' "$c" "$(cold_mbps)"; umount_m
  done

  if [ "$STREAMS" -gt 0 ]; then
    echo "## window_cap ($STREAMS concurrent cold streams, aggregate wall s)"
    printf '%-12s %10s\n' cap_MiB wall_s
    for c in $CAP_MIB; do
      BIN="${CAPBIN[$c]}"; mount_m
      mapfile -t files < <(find "$MMNT" -type f ! -path "$(biggest)")
      drop; t0=$(date +%s.%N); pids=()
      for f in "${files[@]:0:$STREAMS}"; do dd if="$f" of=/dev/null bs=1M 2>/dev/null & pids+=("$!"); done
      wait "${pids[@]}"; t1=$(date +%s.%N); umount_m
      printf '%-12s %10s\n' "$c" "$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f",b-a}')"
    done
  fi
fi
