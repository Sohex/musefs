#!/usr/bin/env bash
# Test the Picard plugin against a real Picard 2 or 3, on a Debian/Ubuntu CI runner.
#
# Called by ci.yml on every PR and by release-python.yml before a publish. Picard 2
# is the distribution's package. Picard 3 is not packaged there yet, so it is built
# from PyPI at the version contrib/picard/requirements-picard3.txt pins.
#
# Needs the musefs binary at target/debug/musefs: the e2e test scans and mounts with
# it. MUSEFS_REQUIRE_* turn a missing tool, or the wrong Picard, into a failure where
# a developer's machine would skip.
#
# Usage: scripts/test-picard.sh 2|3
set -euo pipefail
cd "$(dirname "$0")/.."

major="${1:-}"
venv="target/picard$major-venv"
case "$major" in
    2)
        ./scripts/apt-install.sh picard python3-venv fuse3 ffmpeg
        python3 -m venv --system-site-packages "$venv"
        # Debian installs Picard outside the interpreter's path.
        export PYTHONPATH=/usr/lib/picard
        ;;
    3)
        # The compiler and gettext build Picard; the libraries are what Qt links to.
        ./scripts/apt-install.sh python3-venv python3-dev gcc gettext fuse3 ffmpeg \
            libegl1 libgl1 libxkbcommon0 libdbus-1-3 libfontconfig1 libglib2.0-0t64
        python3 -m venv "$venv"
        "$venv/bin/pip" install -r contrib/picard/requirements-picard3.txt
        ;;
    *)
        echo "usage: $0 2|3" >&2
        exit 2
        ;;
esac
"$venv/bin/pip" install -r contrib/picard/requirements.txt

export MUSEFS_REQUIRE_PICARD="$major" MUSEFS_REQUIRE_BIN=1 QT_QPA_PLATFORM=offscreen
"$venv/bin/python" -m pytest contrib/picard/tests -v
"$venv/bin/python" -m pytest contrib/picard/tests -m e2e -v
