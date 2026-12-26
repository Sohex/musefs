#!/bin/sh
# Stand up a FreeBSD VM locally (qemu/KVM) and run the FUSE e2e suite in it.
#
# Self-contained and credential-free: downloads the official FreeBSD VM image
# into .scratch/, boots it headless, and drives it over the serial console as
# root (the plain image has an empty root password — no SSH, no keys). The repo
# is handed to the VM over a throwaway HTTP server on qemu's user-net gateway
# (10.0.2.2), then the SAME in-guest scripts CI runs (provision.sh + run-e2e.sh)
# execute over the console. Everything lives under the gitignored
# .scratch/freebsd/.
#
# provision.sh runs once, into a "golden" image with the packages and the toolchain
# installed, and each run starts from a throwaway overlay of that. The golden image is
# made again when provision.sh or the release changes, and after GOLDEN_DAYS, so that the
# packages and the Rust toolchain do not fall behind those of CI.
#
# Host prerequisites (see the FreeBSD e2e section at https://sohex.github.io/musefs/contributing/setup.html#freebsd-e2e):
#   qemu-system-x86_64, qemu-img, curl, xz, python3
#   /dev/kvm for acceleration (works without it, just far slower)
#
# Usage:  sh scripts/freebsd-vm/run-local.sh
# Env overrides: FREEBSD_REL (default 14.5-RELEASE), VM_MEM (4096), VM_SMP (4),
#   VM_DISK (30G), HTTP_PORT (18080), RUN_TIMEOUT (2700 seconds), GOLDEN_DAYS (14;
#   0 makes the golden image again), PROBE (set: only prove that the VM can be driven).
set -eu

REL="${FREEBSD_REL:-14.5-RELEASE}"
MEM="${VM_MEM:-4096}"
SMP="${VM_SMP:-4}"
DISK_SIZE="${VM_DISK:-30G}"
HTTP_PORT="${HTTP_PORT:-18080}"
RUN_TIMEOUT="${RUN_TIMEOUT:-2700}"
GOLDEN_DAYS="${GOLDEN_DAYS:-14}"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
HERE="$ROOT/scripts/freebsd-vm"
WORK="$ROOT/.scratch/freebsd"
mkdir -p "$WORK"

# The BASIC-CLOUDINIT image directs its console to the serial line (the plain
# image does not), which is what lets us drive it over the serial socket. We do
# NOT use cloud-init itself — just the serial getty + empty root password.
IMG="FreeBSD-$REL-amd64-BASIC-CLOUDINIT-ufs.qcow2"
URL="https://download.freebsd.org/releases/VM-IMAGES/$REL/amd64/Latest/$IMG.xz"
BASE="$WORK/base-$REL-cloudinit.qcow2"
GOLDEN="$WORK/golden.qcow2"
GOLDEN_KEY="$WORK/golden.key"
DISK="$WORK/disk.qcow2"
SOCK="$WORK/serial.sock"
CONSOLE="$WORK/console.log"
PIDFILE="$WORK/qemu.pid"
TARBALL="$WORK/repo.tgz"
HTTP_PIDFILE="$WORK/http.pid"

log() { printf '\n=== %s ===\n' "$*"; }

# shellcheck disable=SC2329  # invoked via 'trap cleanup EXIT INT TERM' below
cleanup() {
    for pf in "$PIDFILE" "$HTTP_PIDFILE"; do
        if [ -f "$pf" ]; then
            pid="$(cat "$pf" 2>/dev/null || true)"
            # Only kill if the PID is still one of *our* processes — a stale
            # pidfile (e.g. after a SIGKILL bypassed this trap) could otherwise
            # name a reused, unrelated host PID.
            if [ -n "${pid:-}" ] \
                && ps -p "$pid" -o command= 2>/dev/null | grep -qE 'qemu-system|http\.server'; then
                kill "$pid" 2>/dev/null || true
            fi
            rm -f "$pf"
        fi
    done
    rm -f "$SOCK"
}
trap cleanup EXIT INT TERM

# --- 1. Base image (download + decompress once; cached) --------------------
if [ ! -f "$BASE" ]; then
    log "Downloading FreeBSD $REL VM image"
    curl -fL --retry 3 -o "$BASE.xz" "$URL"
    log "Decompressing"
    unxz -f "$BASE.xz"   # -> $BASE
fi

# --- 2. Package the repo + serve it on the user-net gateway (10.0.2.2) ------
log "Packaging repo + starting HTTP server on 127.0.0.1:$HTTP_PORT"
tar -C "$ROOT" \
    --exclude=./target --exclude=./.git --exclude=./.scratch \
    --exclude='./**/target' -czf "$TARBALL" .
python3 -m http.server "$HTTP_PORT" --bind 127.0.0.1 --directory "$WORK" \
    >/dev/null 2>&1 &
echo $! > "$HTTP_PIDFILE"

ACCEL=""
[ -e /dev/kvm ] && ACCEL="-accel kvm -cpu host"

# boot <disk>: headless, with the serial line on a unix socket.
boot() {
    rm -f "$SOCK"
    log "Booting VM from $(basename "$1") (headless; serial -> $SOCK, logged to $CONSOLE)"
    # shellcheck disable=SC2086
    qemu-system-x86_64 $ACCEL -m "$MEM" -smp "$SMP" -display none \
        -drive file="$1",if=virtio \
        -netdev user,id=n0 -device virtio-net,netdev=n0 \
        -serial unix:"$SOCK",server,nowait -daemonize -pidfile "$PIDFILE"
}

# guest <command>: run it over the serial console, and return its exit code.
guest() {
    python3 "$HERE/serial-run.py" "$SOCK" "$CONSOLE" "$RUN_TIMEOUT" "$1"
}

# Wait for the VM to power itself off, so that its filesystem is clean.
wait_for_poweroff() {
    pid="$(cat "$PIDFILE" 2>/dev/null || true)"
    n=0
    while [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; do
        n=$((n + 1))
        [ "$n" -gt 180 ] && return 1
        sleep 1
    done
    rm -f "$PIDFILE"
}

rm -f "$CONSOLE"

# In-guest: wait for DHCP, fetch the repo from the host gateway, unpack.
# No `set -e` and no `exit` here: serial-run.py appends `; echo MUSEFS_RC=$?`
# to capture the result, and `set -e`/`exit` would abort the shell before that
# marker prints (leaving the driver to hang). The `&&` chain propagates the
# first failure into $? instead; a give-up in the fetch loop just `break`s,
# leaving the absent tarball to fail the chain.
FETCH_REPO="n=0; rm -f /root/repo.tgz; until fetch -q -o /root/repo.tgz http://10.0.2.2:$HTTP_PORT/repo.tgz; do \
n=\$((n+1)); [ \$n -ge 30 ] && { echo REPO_FETCH_FAILED; break; }; sleep 2; done; \
rm -rf /root/musefs && mkdir -p /root/musefs && tar -xzf /root/repo.tgz -C /root/musefs && \
cd /root/musefs"

if [ -n "${PROBE:-}" ]; then
    # Validation mode: just prove serial root login works on this image.
    BACKING="$BASE"
    GUEST_CMD="id; uname -a; echo PROBE_OK"
else
    BACKING="$GOLDEN"
    GUEST_CMD="$FETCH_REPO && sh scripts/freebsd-vm/run-e2e.sh"

    # --- 3. Golden image: provisioned once, reused by later runs -----------
    # The key is written last, so an image that was cut short is never used. The disk's
    # size is part of it, since growfs runs on the first boot only.
    key="$REL $DISK_SIZE $(cksum < "$HERE/provision.sh")"
    if [ ! -f "$GOLDEN" ] || [ "$(cat "$GOLDEN_KEY" 2>/dev/null)" != "$key" ] \
        || [ "$GOLDEN_DAYS" -eq 0 ] \
        || [ -n "$(find "$GOLDEN_KEY" -mtime +"$((GOLDEN_DAYS - 1))")" ]; then
        log "Making the golden image (once per change of provision.sh, or $GOLDEN_DAYS days)"
        rm -f "$GOLDEN_KEY" "$GOLDEN"
        qemu-img create -f qcow2 -b "$BASE" -F qcow2 "$GOLDEN" "$DISK_SIZE" >/dev/null
        boot "$GOLDEN"
        guest "$FETCH_REPO && sh scripts/freebsd-vm/provision.sh && \
rm -rf /root/musefs /root/repo.tgz && { (sleep 5; shutdown -p now) & }"
        wait_for_poweroff || {
            echo "error: the VM did not power off, so its image may be damaged" >&2
            exit 1
        }
        printf '%s\n' "$key" > "$GOLDEN_KEY"
    fi
fi

# --- 4. Run in a fresh overlay disk (cheap reset) --------------------------
log "Creating overlay disk ($DISK_SIZE)"
rm -f "$DISK"
qemu-img create -f qcow2 -b "$BACKING" -F qcow2 "$DISK" "$DISK_SIZE" >/dev/null
boot "$DISK"

log "Running in the guest over the console (up to ${RUN_TIMEOUT}s)"
set +e
guest "$GUEST_CMD"
rc=$?
set -e

log "Done (exit code from the guest: $rc); powering VM off"
exit "$rc"
