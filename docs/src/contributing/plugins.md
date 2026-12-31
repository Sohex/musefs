# Python plugins

## Python plugins (contrib)

The four packages share one drift-guarded contract; see
[the contrib ecosystem](../architecture/tree-scanning.md#the-contrib-ecosystem) for the layout and
the [integration pages](../integrations/overview.md) for plugin-specific setup.

```bash
# python-musefs: self-contained
cd contrib/python-musefs && python -m pytest && ruff check . && ruff format --check .

# beets: install the local python-musefs first so the suite tests the working
# tree, not the PyPI release (see the beets integration page for the venv flow)
cd contrib/beets && pip install -e ../python-musefs && pip install -e ".[test]" && python -m pytest tests

# picard: no install needed (vendored + pythonpath=".")
cd contrib/picard && python -m pytest tests

# lidarr: install the local python-musefs first so the suite tests the working
# tree, not the PyPI release (see the lidarr integration page for the env flow)
cd contrib/lidarr && pip install -e ../python-musefs && pip install -e ".[test]" && python -m pytest tests
```

Gotchas that have bitten before:

- On PEP 668 "externally managed" systems, bare `pip install` fails — use a
  venv for the beets suite.
- The tests against Picard **skip** without an importable Picard and Qt. When
  touching the Picard plugin, set `MUSEFS_REQUIRE_PICARD=2` or `=3`, which makes that an
  error, and run the `e2e` tier too: it is the only one that loads the plugin as Picard
  does ([how](../integrations/picard.md#tests-against-a-real-picard)). CI runs both
  tiers on both versions through `scripts/test-picard.sh`.
- Inside Picard the plugin is `picard.plugins.musefs`, so it must import its own
  files relatively. `from musefs...` works in the unit tests and nowhere else.
- The Lidarr integration is gated by two automated tiers, both deterministic
  and network-free (Lidarr's metadata server is mocked too):
  - **PR check — `.github/workflows/lidarr-smoke.yml`** (`scripts/lidarr-smoke.sh`):
    a fast smoke that proves the Custom Script exec path on a real Lidarr (its
    Test event) and runs the content leg (`musefs-lidarr-sync` tag-writes,
    `musefs-lidarr-import` symlink, served-mount tags, unchanged bytes) against a
    local mock Lidarr API. Runs on PRs touching the Lidarr surface.
  - **Release gate — `.github/workflows/lidarr-e2e.yml`** (`scripts/lidarr-e2e/run-e2e.sh`):
    the full real-instance e2e. A real Lidarr, driven by local
    metadata/indexer/qBittorrent mocks, performs a genuine **download-client
    import** of a real CC0 album as a `NewDownload`, firing `OnReleaseImport`,
    which execs the real musefs scripts; the served mount is then asserted to
    carry Lidarr-supplied metadata the backing file lacked, bytes unchanged. It
    then replaces the file with an upgrade and asserts the mount shows the track
    once, with the new audio. It runs once per link mode (`LINK_MODE`); the hardlink
    run also deletes the finished download and asserts the file still serves. Then
    come the other events, each checked in the store and at the mount: a rename, an
    upgrade from MP3 to FLAC, an album and an artist deleted with their files, and an
    album deleted whose files are kept. Last come the rarer ones: `--all` with an import while
    it runs, an album deleted while its import is synced, an upgrade in which musefs refuses
    one of two files, and a switch to the other link mode and back. For the syncs to overlap,
    the first is held inside its scan until the second says that it waits. The downloads have to stay as they were. The two modes can run side by
    side, with a `LIDARR_HOST_PORT` and a `MOCK_PORT` for each. This
    **gates the Python `py-v*` publish** and closes what used to be the manual
    download-client gap. The vendored CC0 fixture is `scripts/lidarr-e2e/fixtures/`.
- `musefs_common/schema.py` is **generated** from `musefs-db/src/schema.rs`.
  After a schema change:
  `MUSEFS_REGEN_SCHEMA_PY=1 cargo test -p musefs-db schema_py`, then
  re-vendor Picard's copy with
  `python contrib/python-musefs/vendor_to_picard.py`. Drift is enforced by a
  `musefs-db` unit test and the Picard vendor-sync test.
- `MAX_ART_BYTES` in `contrib/python-musefs/src/musefs_common/constants.py`
  is **hand-mirrored** from `musefs-db/src/limits.rs` and
  `musefs-core/src/scan.rs` — update all three together. Tests on both sides
  fail if they part.
