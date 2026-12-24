#!/bin/sh
# OnReleaseImport custom script: runs the REAL musefs-lidarr-sync inside the
# Lidarr container (bind-mounted source + apk python3). It queries Lidarr's API
# for the imported album's metadata and writes those tags into the shared musefs
# store. It runs the host's musefs binary to scan; downloads/library are
# bind-mounted at identical host/container paths so realpaths match.
# shellcheck source=/dev/null
[ -f /musefs/bin/env.sh ] && . /musefs/bin/env.sh
export MUSEFS_DB=/musefs/store/store.db
export MUSEFS_BIN=/musefs/bin/musefs
export MUSEFS_LIDARR_URL=http://localhost:8686
exec python3 -c "import sys; sys.path[:0] = ['/musefs/lidarr-src', '/musefs/common-src']; from musefs_lidarr.cli_sync import main; sys.exit(main())"
