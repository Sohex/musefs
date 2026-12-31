#!/bin/sh
# Lidarr Custom Script: runs the REAL musefs-lidarr-sync inside the
# Lidarr container (bind-mounted source + apk python3). It queries Lidarr's API
# for the imported album's metadata and writes those tags into the shared musefs
# store. It runs the host's musefs binary to scan; downloads/library are
# bind-mounted at identical host/container paths so realpaths match.
# Once a sync is done, /musefs/store/events.log gets a line with the event and the
# exit code, and sync.log has what Lidarr passed and what the sync said.
# With `--all`, as run by hand, the event is `All`.
# shellcheck source=/dev/null
[ -f /musefs/bin/env.sh ] && . /musefs/bin/env.sh
export MUSEFS_DB=/musefs/store/store.db
export MUSEFS_BIN=/musefs/bin/musefs
export MUSEFS_LIDARR_URL=http://localhost:8686
env | grep -i '^lidarr_' | sort >> /musefs/store/sync.log
python3 -c "import sys; sys.path[:0] = ['/musefs/lidarr-src', '/musefs/common-src']; from musefs_lidarr.cli_sync import main; sys.exit(main())" "$@" >> /musefs/store/sync.log 2>&1
rc=$?
event="$(env | sed -n 's/^lidarr_eventtype=//Ip')"
[ "$*" = --all ] && event=All
echo "$event $rc" >> /musefs/store/events.log
exit $rc
