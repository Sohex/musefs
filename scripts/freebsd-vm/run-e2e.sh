#!/bin/sh
# Build the workspace and run the FUSE end-to-end suite on FreeBSD.
# Run from the repo root after provision.sh. Requires the fusefs kernel module
# (loaded by provision.sh), /dev/fuse, and ffmpeg.
set -eu

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

# rustup installs cargo/rustc here (provision.sh); a fresh non-login shell
# doesn't have it on PATH yet.
export PATH="$HOME/.cargo/bin:$PATH"

# Fail loudly if ffmpeg is missing: the playback/ogg e2e tests skip silently
# without it, which would otherwise turn a missing dependency into a vacuous
# green run. (provision.sh installs it.)
command -v ffmpeg >/dev/null 2>&1 || {
    echo "error: ffmpeg not found — playback_pcm/ogg_read_through e2e would" >&2
    echo "       silently skip. Run scripts/freebsd-vm/provision.sh first." >&2
    exit 1
}

# fuser asserts, in debug builds only, that the kernel takes every byte of a message.
# FreeBSD's takes a dropped name without the NUL at its end and reports one byte less, having
# done what was asked, and the assertion then kills the refresh thread. Only here, since
# fuser's other assertions are of use elsewhere, and a profile cannot be for one platform.
# Remove this once fuser allows for it.
NO_FUSER_ASSERTS='profile.dev.package.fuser.debug-assertions=false'

# Full workspace (unit + integration, excludes the #[ignore]d FUSE e2e).
cargo test --config "$NO_FUSER_ASSERTS" --workspace

# The FUSE end-to-end tests (mount/read-through + ffmpeg decode/encode
# fidelity). Passthrough-specific e2e (the `metrics`-gated tests) are Linux-only
# and intentionally NOT run here: FreeBSD has no kernel passthrough, so
# StructureOnly falls back to daemon serving (verified by the standard suite).
cargo test --config "$NO_FUSER_ASSERTS" -p musefs-fuse --no-fail-fast -- --ignored
